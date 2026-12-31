#!/usr/bin/env python3
"""Wait for commands in real Bash and Zsh panes, locally and over TCP."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
from pathlib import Path
import shutil
import signal
import subprocess

from cargo_test_support import cargo_binary
from test_support import AppFixture, assert_stays, scenario, wait_for

root = Path(__file__).resolve().parent.parent
binary = cargo_binary("gmux")


class Waits:
    """A daemon whose panes run one shell, with a client that reaches it over TCP."""
    def __init__(self, fixture, client):
        self.fixture, self.client = fixture, client

    def pane(self, ready=True):
        pane = self.fixture.rpc("new", directory=str(self.fixture.home))["pane"]
        if ready:
            wait_for(lambda: self.phase(pane) == "input")
        return pane

    def phase(self, pane):
        return self.fixture.rpc("metadata", pane=pane)["meta"]["command"]["phase"]

    def type(self, pane, text, enter=True):
        self.fixture.rpc("send", pane=pane, text=text, enter=enter)

    def screen(self, pane):
        return self.fixture.rpc("read", pane=pane)["text"]

    def active(self):
        return self.fixture.rpc("status")["waits"]

    def start(self, pane, text=None, *flags, remote=False, env=None):
        command = ["send", text, "--wait"] if text is not None else ["wait"]
        prefix = ["--connection", "server"] if remote else []
        source = self.client if remote else self.fixture
        return subprocess.Popen([str(binary), "--json", *prefix, *command, "--pane", str(pane), *map(str, flags)],
                                env=dict(source.env, **(env or {})), text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def finish(self, process, timeout=15):
        output, errors = process.communicate(timeout=timeout)
        assert output, errors
        reply = json.loads(output)
        assert (reply["outcome"] == "finished") == ("error" not in reply), reply
        return process.returncode, reply

    def check(self, pane, text, outcome, code=None, *flags, sent=True, remote=False, env=None):
        status, reply = self.finish(self.start(pane, text, *flags, remote=remote, env=env))
        expected = dict(pane=pane, outcome=outcome, exit_code=code)
        if text is not None and sent is not None:
            expected["sent"] = sent
        reply.pop("error", None)
        assert reply == expected, (reply, expected, self.screen(pane))
        assert status == (code if outcome == "finished" else 124 if outcome == "timeout" else 125), status


def statuses(w, remote):
    pane = w.pane(ready=False)
    # The shell is still starting, and must not lose the text or report its own startup.
    w.check(pane, "(exit 3)", "finished", 3, remote=remote)
    w.check(pane, None, "finished", 3, remote=remote)
    for text, code in (("true", 0), ("false", 1), ("true\nfalse\n(exit 4)", 4), ("sleep 5 &", 0),
                       ("for i in 1 2; do\n  false\ndone\n(exit 5)", 5), ("printf '\\033c'; (exit 6)", 6),
                       ("printf '\\033[?1049h'; (exit 7)", 7), ("printf '\\033[?1049l'", 0)):
        w.check(pane, text, "finished", code, remote=remote)
    # The previous command's status is never the answer for one that was just submitted.
    for code in range(10, 15):
        w.type(pane, f"sleep .1; (exit {code})")
        w.check(pane, None, "finished", code, remote=remote)
        w.check(pane, f"(exit {code + 10})", "finished", code + 10, remote=remote)
    w.type(pane, "sleep .1; (exit 9)", enter=False)
    w.fixture.rpc("key", pane=pane, keys=["enter"])
    w.check(pane, None, "finished", 9, remote=remote)


def busy(w, remote):
    pane = w.pane()
    w.type(pane, "sleep 100")
    wait_for(lambda: w.phase(pane) == "running")
    w.check(pane, "echo NOT_SENT", "busy", sent=False, remote=remote)
    w.check(pane, None, "timeout", None, "--timeout", ".3", remote=remote)
    assert w.phase(pane) == "running"
    waiting = [w.start(pane, remote=remote) for _ in range(3)]
    wait_for(lambda: w.active() >= 3)
    w.type(pane, "\x1a", enter=False)
    for process in waiting:
        status, reply = w.finish(process)
        assert (status, reply["exit_code"]) == (148, 148), reply
    w.check(pane, "kill %%", "finished", 0, remote=remote)
    assert "NOT_SENT" not in w.screen(pane)
    w.check(pane, "sleep 100", "timeout", None, "--timeout", ".5", remote=remote)
    w.type(pane, "\x03", enter=False)
    w.check(pane, None, "finished", 130, remote=remote)
    if w.fixture.env["SHELL"].endswith("zsh"):
        # A command can prompt with the shell's own line editor. Earlier prompts stay on
        # the screen, so each has its own text.
        for prompt, command, answer in (("ASK1>", "x=; vared -p 'ASK1> ' x", "a"),
                                        ("ASK2>", "x=prefilled; vared -p 'ASK2> ' x", "b"),
                                        ("ASK3>", "PS3='ASK3> '; select x in a; do break; done", "1")):
            waiting = w.start(pane, f"{command}; (exit 7)", remote=remote)
            wait_for(lambda: f"\n{prompt}" in "\n" + w.screen(pane))
            w.check(pane, "NOT_SENT", "busy", sent=False, remote=remote)
            w.type(pane, answer)
            assert w.finish(waiting)[0] == 7


def not_started(w, remote):
    pane = w.pane()
    if remote and w.fixture.env["SHELL"].endswith("zsh"):
        # Some themes redraw the prompt on Enter.
        w.check(pane, "zle-line-finish() { zle reset-prompt }; zle -N zle-line-finish", "finished", 0)
    w.check(pane, "  \n", "error", sent=False, remote=remote)
    w.check(pane, "if )", "not-started", remote=remote)
    w.check(pane, "echo 'unfinished", "not-started", remote=remote)
    w.check(pane, "echo NOT_SENT", "busy", sent=False, remote=remote)
    w.type(pane, "\x03", enter=False)
    w.check(pane, "(exit 9)", "finished", 9, remote=remote)
    assert "NOT_SENT" not in w.screen(pane)


def endings(w, remote):
    pane = w.pane()
    w.check(pane, "exit 7", "closed", remote=remote)
    pane = w.pane()
    waiting = w.start(pane, "sleep 100", remote=remote)
    wait_for(lambda: w.phase(pane) == "running")
    w.fixture.rpc("close", pane=pane)
    assert w.finish(waiting)[1]["outcome"] == "closed"
    pane = w.pane()
    # An integrated shell inside this one takes over the prompt.
    w.check(pane, w.fixture.env["SHELL"], "no-status", remote=remote)
    w.check(pane, "(exit 8)", "finished", 8, remote=remote)
    w.check(pane, "exit 9", "finished", 9, remote=remote)


def check_shell(shell):
    executable = shutil.which(shell)
    assert executable, f"Install {shell} to run the wait suite"
    with AppFixture(prefix=f"gmux-{shell}-wait-") as f, AppFixture(prefix="gmux-wait-client-") as client:
        f.env.update(SHELL=executable, ZDOTDIR=str(f.home), GMUX_RESOURCES_DIR=str(root / "data"))
        # Nested shells load the hooks themselves.
        startup = 'PS1="PROMPT> "\nsource "$GMUX_RESOURCES_DIR/shell-integration/{}"\n'
        (f.home / ".zshrc").write_text(startup.format("zsh/ghostty-integration"))
        (f.home / ".bashrc").write_text(startup.format("bash/ghostty.bash"))
        (f.home / ".bash_profile").write_text(". ~/.bashrc\n")
        address = f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run([str(binary), "connection", "add", address, "--name", "server", "--auth", "none"],
                       env=client.env, check=True, stdout=subprocess.DEVNULL)
        w = Waits(f, client)
        cases = [statuses, busy, not_started, endings]
        with ThreadPoolExecutor(8) as pool:
            for result in [pool.submit(case, w, remote) for case in cases for remote in (False, True)]:
                result.result()
        assert w.active() == 0


@contextmanager
def lifecycle():
    """Yield a pane that runs integrated Bash, which starts only when a file appears."""
    with AppFixture(prefix="gmux-wait-") as f, AppFixture(prefix="gmux-wait-client-") as client:
        f.env.update(SHELL=shutil.which("bash"), GMUX_RESOURCES_DIR=str(root / "data"))
        (f.home / ".bash_profile").write_text("while [[ -e ~/hold ]]; do sleep .05; done\nPS1='PROMPT> '\n")
        address = f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run([str(binary), "connection", "add", address, "--name", "server", "--auth", "none"],
                       env=client.env, check=True, stdout=subprocess.DEVNULL)
        w = Waits(f, client)
        yield w, w.pane()


def interrupted_callers():
    with lifecycle() as (w, pane):
        hold = w.fixture.home / "hold"
        hold.touch()
        starting = w.pane(ready=False)
        for remote in (False, True):
            for target, text in ((starting, "echo NOT_SENT"), (starting, None)):
                waiting = w.start(target, text, remote=remote)
                wait_for(lambda: w.active() == 1)
                waiting.terminate()
                assert waiting.wait(timeout=5) == -signal.SIGTERM
                waiting.communicate()
                wait_for(lambda: w.active() == 0)
        w.check(starting, "echo NOT_SENT", "timeout", None, "--timeout", ".3", sent=None)
        hold.unlink()
        wait_for(lambda: w.phase(starting) == "input")
        assert_stays(lambda: "NOT_SENT" not in w.screen(starting), .2, message="An abandoned wait sent its text")
        # Interrupting a wait leaves its command running.
        waiting = w.start(pane, "sleep 100")
        wait_for(lambda: w.phase(pane) == "running")
        waiting.kill()
        waiting.communicate()
        wait_for(lambda: w.active() == 0)
        assert w.phase(pane) == "running"


def usage():
    with lifecycle() as (w, pane):
        env = dict(w.fixture.env, GMUX_PANE=str(pane), GMUX_DAEMON=w.fixture.rpc("_hello")["daemon"])
        def run(*args, env=env):
            return subprocess.run([str(binary), *map(str, args)], env=env, text=True, capture_output=True, timeout=15)
        for command in (("wait",), ("send", "true", "--wait")):
            result = run(*command)
            assert result.returncode == 125 and "--pane" in result.stderr, result
            result = run(*command, "--pane", pane)
            assert result.returncode == 125 and "runs in that pane" in result.stderr, result
            result = run("--connection", "server", *command, "--pane", pane, env=dict(w.client.env,
                         GMUX_PANE=str(pane), GMUX_DAEMON=env["GMUX_DAEMON"]))
            assert result.returncode == 125 and "runs in that pane" in result.stderr, result
            result = run(*command, "--pane", 999)
            assert result.returncode == 125 and "does not exist" in result.stderr, result
        # Pane IDs repeat across daemons.
        env["GMUX_DAEMON"] = "0" * 32
        result = run("send", "echo output; (exit 3)", "--wait", "--pane", pane)
        assert (result.returncode, result.stdout, result.stderr) == (3, "", ""), result
        result = run("rpc", json.dumps(dict(method="wait", pane=pane, text="(exit 4)")))
        assert result.returncode == 4 and json.loads(result.stdout)["exit_code"] == 4, result
        for prefix, source in ((), w.fixture), (("--connection", "server"), w.client):
            for daemon, status in ((w.fixture.rpc("_hello")["daemon"], 4), ("0" * 32, 125)):
                result = run(*prefix, "rpc", json.dumps(dict(method="wait", pane=pane, daemon=daemon)), env=source.env)
                assert result.returncode == status, result
                assert status == 4 or "another daemon" in json.loads(result.stdout)["error"], result
        result = run("wait", "--pane", pane, env=dict(env, GMUX_SOCKET=str(w.fixture.path / "missing")))
        assert result.returncode == 125 and "Cannot connect" in result.stderr, result
        w.check(pane, "bind 'set enable-bracketed-paste off'", "finished", 0)
        w.check(pane, "true\nfalse", "unsupported", sent=False)
        w.check(pane, "false", "finished", 1)


def unsupported_shell():
    # This shell loads no hooks.
    with AppFixture(prefix="gmux-wait-plain-") as f:
        f.start(binary, "serve", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        wait_for(lambda: f.rpc("status"))
        w = Waits(f, None)
        pane = w.pane(ready=False)
        with ThreadPoolExecutor(2) as pool:
            list(pool.map(lambda text: w.check(pane, text, "unsupported", sent=False), ("echo NOT_SENT", None)))
        assert "NOT_SENT" not in w.screen(pane)


def many_and_long_waits():
    with lifecycle() as (w, pane):
        w.type(pane, "sleep 24; (exit 5)")
        wait_for(lambda: w.phase(pane) == "running")
        # Outlast the limits on other requests: 32 connections, 64 at once, and 21 seconds.
        waiting = [w.start(pane, remote=index % 2) for index in range(64)]
        wait_for(lambda: w.active() == 64)
        for remote in (False, True):
            w.check(pane, None, "error", remote=remote)
        assert subprocess.run([str(binary), "--connection", "server", "list"], env=w.client.env,
                              stdout=subprocess.DEVNULL, timeout=5).returncode == 0
        for process in waiting:
            status, reply = w.finish(process, timeout=40)
            assert (status, reply["outcome"]) == (5, "finished"), reply
        assert w.active() == 0


def stopped_daemon():
    for crash, outcome in ((False, "daemon-stopped"), (True, "disconnected")):
        with lifecycle() as (w, pane):
            waiting = [w.start(pane, "sleep 100")]
            wait_for(lambda: w.phase(pane) == "running")
            waiting += [w.start(pane), w.start(pane, remote=True)]
            wait_for(lambda: w.active() == 3)
            if crash:
                w.fixture.processes[0].kill()
                Path(w.fixture.env["GMUX_SOCKET"]).unlink()
            else:
                w.fixture.stop()
            for process, sent in zip(waiting, ({"sent": True}, {}, {})):
                status, reply = w.finish(process)
                assert reply.pop("error")
                assert (status, reply) == (125, dict(pane=pane, outcome=outcome, exit_code=None, **sent)), reply


CHECKS = {
    "Bash waits return each command's own status, or why there is none": lambda: check_shell("bash"),
    "Zsh waits return each command's own status, or why there is none": lambda: check_shell("zsh"),
    "interrupting a wait leaves its command running and its held text unsent": interrupted_callers,
    "waits need an explicit pane other than the caller's": usage,
    "a shell without integration fails without running anything": unsupported_shell,
    "long waits hold no connections, slots, or deadlines of other requests": many_and_long_waits,
    "waits report a stopped or crashed daemon": stopped_daemon,
}


def check(item):
    name, run = item
    with scenario(name):
        run()


# Most of the time goes to waiting, so the checks share it.
with ThreadPoolExecutor(len(CHECKS)) as checks:
    list(checks.map(check, CHECKS.items()))
