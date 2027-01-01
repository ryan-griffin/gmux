#!/usr/bin/env python3
"""Run programs instead of the login shell in new panes, locally and over TCP."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys

from cargo_test_support import cargo_binary
from test_support import AppFixture, assert_stays, directory_value, scenario, wait_for

root = Path(__file__).resolve().parent.parent
binary = cargo_binary("gmux")
REMOTE = ("--connection", "server")
# Reports what a pane's program received, then waits for a line of input.
PROBE = """#!{python}
import json, os, sys
report = dict(arguments=[os.fsencode(value).hex() for value in sys.argv[1:]], directory=os.getcwd(),
              environment=dict(os.environ), terminal=os.isatty(0) and os.isatty(1))
with open(os.environ["HOME"] + "/report.part", "w") as file:
    json.dump(report, file)
os.rename(file.name, os.environ["HOME"] + "/report")
input()
"""


@contextmanager
def daemon():
    """Yield a daemon, a client that reaches it over TCP, and a function that runs the CLI on either."""
    with AppFixture(prefix="gmux-command-") as f, AppFixture(prefix="gmux-command-client-") as client:
        programs = f.home / "programs"
        programs.mkdir()
        probe = programs / "probe"
        probe.write_text(PROBE.format(python=sys.executable))
        probe.chmod(0o755)
        f.env.update(SHELL=shutil.which("bash"), PATH=f"{programs}:{f.env['PATH']}", GMUX_RESOURCES_DIR=str(root / "data"))
        address = f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run([str(binary), "connection", "add", address, "--name", "server", "--auth", "none"],
                       env=client.env, check=True, stdout=subprocess.DEVNULL)

        def gmux(*args, remote=False, check=True, **env):
            prefix, source = (REMOTE, client) if remote else ((), f)
            result = subprocess.run([str(binary), "--json", *prefix, *args], env=dict(source.env, **env),
                                    capture_output=True, text=True, timeout=20)
            if check:
                assert result.returncode == 0, result
                return json.loads(result.stdout)
            return result

        yield f, gmux


def panes(f):
    return {pane["id"]: pane for tab in f.rpc("list")["tabs"] for pane in tab["panes"]}


def exact_programs():
    arguments = ["", "two words", "it's \"quoted\"", "$HOME `id` *", "back\\slash", "line\nbreak", "--json", "--", "-p", "é",
                 os.fsdecode(b"\xff")]
    with daemon() as (f, gmux):
        work = f.home / "work"
        work.mkdir()
        report = f.home / "report"

        def launched(pane):
            # The report also tells that the program ran on the daemon's machine.
            received = wait_for(lambda: report.exists() and json.loads(report.read_text()))
            report.unlink()
            assert received["arguments"] == [os.fsencode(value).hex() for value in arguments], received
            assert received["directory"] == str(work) and received["terminal"], received
            environment = received["environment"]
            assert environment["GMUX_PANE"] == str(pane) and "CALLER" not in environment, environment
            assert environment["PATH"] == f"{f.env['PATH']}:{binary.parent}", environment["PATH"]
            assert panes(f)[pane]["title"] == "probe"

        for remote in (False, True):
            # The caller's own environment has neither the program nor an effect on it.
            source = dict(remote=remote, PATH="/usr/bin:/bin", CALLER="1")
            tab = gmux("new", "--name", "Probe", "--directory", str(work), "--", "probe", *arguments, **source)
            launched(tab["pane"])
            assert f.rpc("list")["tabs"][0]["name"] == "Probe"
            split = gmux("split", "--pane", str(tab["pane"]), "--down", "--", "probe", *arguments, **source)
            launched(split["pane"])
            assert f.rpc("list")["tabs"][0]["layout"]["Split"]["vertical"]
            for method, target in (("new", dict(directory=str(work))), ("split", dict(pane=tab["pane"]))):
                request = json.dumps(dict(method=method, command=["probe", *map(directory_value, arguments)], **target))
                launched(gmux("rpc", request, **source)["pane"])


def failed_launches():
    with daemon() as (f, gmux):
        plain = f.home / "plain"
        plain.write_text("not executable")
        gone = f.home / "gone"
        gone.mkdir()
        pane = f.rpc("new", directory=str(gone))["pane"]
        wait_for(lambda: panes(f)[pane]["directory"] == str(gone))
        before = f.rpc("_state")["execution"]
        for remote in (False, True):
            for program, reason in (("missing-program", "daemon's PATH"), ("/missing/program", "No such file"),
                                    (str(plain), "Permission denied"), ("", "empty program name")):
                for command in (("new",), ("split", "--pane", str(pane))):
                    result = gmux(*command, "--", program, "argument", remote=remote, check=False)
                    assert result.returncode == 1 and reason in result.stderr, result
        gone.rmdir()
        # A shell falls back to the home directory, where a program could do harm.
        result = gmux("split", "--pane", str(pane), "--", "touch", "WRONG", check=False)
        assert result.returncode == 1 and "no longer exists" in result.stderr, result
        assert not (f.home / "WRONG").exists()
        assert f.rpc("_state")["execution"] == before


def waits():
    with daemon() as (f, gmux):
        keep = f.rpc("new")["pane"]

        def wait(pane, remote=False):
            result = gmux("wait", "--pane", str(pane), "--timeout", "15", remote=remote, check=False)
            return result.returncode, json.loads(result.stdout)["outcome"]

        for remote in (False, True):
            # Markers from inside a program do not end the wait.
            script = r"printf '\033]133;A\a\033]133;B\a\033]133;C\a\033]133;D;9\a\033]133;A\a\033]133;B\aREADY'; read x; exit $x"
            pane = gmux("split", "--pane", str(keep), "--", "sh", "-c", script, remote=remote)["pane"]
            wait_for(lambda: "READY" in f.rpc("read", pane=pane)["text"])
            refused = gmux("send", "NOT_SENT", "--wait", "--pane", str(pane), remote=remote, check=False)
            reply = json.loads(refused.stdout)
            assert (refused.returncode, reply["outcome"], reply["sent"]) == (125, "unsupported", False), reply
            assert "instead of a shell" in reply["error"], reply
            with ThreadPoolExecutor(1) as pool:
                waiting = pool.submit(wait, pane, remote)
                wait_for(lambda: f.rpc("status")["waits"] == 1)
                assert_stays(lambda: not waiting.done(), .2, message="A marker ended the wait")
                assert "NOT_SENT" not in f.rpc("read", pane=pane)["text"]
                f.rpc("send", pane=pane, text="7", enter=True)
                assert waiting.result() == (7, "finished")
            wait_for(lambda: set(panes(f)) == {keep})
            pane = gmux("new", "--", "sh", "-c", "kill -TERM $$", remote=remote)["pane"]
            assert wait(pane, remote) == (128 + signal.SIGTERM, "finished")
        # The program can end before its creator waits. Its status stays available.
        quick = [gmux("new", "--", "sh", "-c", f"exit {code}")["pane"] for code in range(3)]
        wait_for(lambda: set(panes(f)) == {keep})
        for code, pane in enumerate(quick):
            assert wait(pane) == wait(pane, remote=True) == (code, "finished")
        for args in (("read", "--pane"), ("send", "x", "--wait", "--pane")):
            result = gmux(*args, str(quick[0]), check=False)
            assert "does not exist" in result.stderr + result.stdout, result
        # Closing a pane interrupts its program, so there is no status.
        pane = gmux("new", "--", "sleep", "100")["pane"]
        gmux("close", "--pane", str(pane))
        assert wait(pane) == (125, "error")


def busy_and_restart():
    with daemon() as (f, gmux):
        work = f.home / "work"
        work.mkdir()
        runs = f.home / "runs"
        pane = gmux("new", "--directory", str(work), "--", "sh", "-c", 'echo run >> "$0"; echo OUTPUT; read x', str(runs))["pane"]
        wait_for(lambda: "OUTPUT" in f.rpc("read", pane=pane)["text"])
        assert panes(f)[pane]["busy"]
        result = gmux("stop", check=False)
        assert result.returncode == 1 and f"Pane {pane} is busy" in result.stderr, result
        assert f.rpc("close", pane=pane, if_idle=True)["ok"] is False
        # A shell given as the program is idle at its prompt, like the login shell.
        shell = gmux("new", "--", "bash", "--norc", "-i")["pane"]
        wait_for(lambda: not panes(f)[shell]["busy"])
        assert f.rpc("close", pane=shell, if_idle=True)["ok"]
        gmux("stop", "--force")
        f.start(binary, "serve", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        restored = wait_for(lambda: panes(f))
        assert list(restored) == [pane] and restored[pane]["directory"] == str(work), restored
        assert "OUTPUT" in f.rpc("read", pane=pane)["text"]
        reply = wait_for(lambda: gmux("send", '[ "$PWD" = ~/work ] && exit 0', "--wait", "--pane", str(pane), check=False).stdout)
        assert json.loads(reply)["outcome"] == "closed", reply
        assert runs.read_text() == "run\n", "Restarting ran the command again"


CHECKS = {
    "programs get exact arguments and the daemon's environment": exact_programs,
    "a program that cannot start leaves no pane": failed_launches,
    "waits return the status of a pane's program": waits,
    "programs keep panes busy and do not run again after a restart": busy_and_restart,
}


def check(item):
    name, run = item
    with scenario(name):
        run()


with ThreadPoolExecutor(len(CHECKS)) as checks:
    list(checks.map(check, CHECKS.items()))
