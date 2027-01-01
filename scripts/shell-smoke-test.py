#!/usr/bin/env python3
"""Exercise real Bash/Zsh startup and semantic shell state over daemon streams."""
import json
import os
from pathlib import Path
import pty
import shlex
import shutil
import subprocess

from clipboard_test_support import check_html
from cargo_test_support import cargo_binary
from progress_test_support import ProgressProbe
from stream_test_support import Client
from test_support import AppFixture, assert_stays, native_check, scenario, wait_for

root = Path(__file__).resolve().parent.parent
binary = cargo_binary("gmux")
native_check("shell-check", '-DGMUX_VERSION="test"')


def terminal_output(command, directory, env):
    """Return what the command writes to stdout and its controlling terminal."""
    primary, terminal = pty.openpty()
    try:
        # A session leader without a terminal acquires the first one it opens.
        command = ["sh", "-c", ': <>"$0"; exec "$@"', os.ttyname(terminal), *command]
        subprocess.run(command, cwd=directory, env=env, stdin=subprocess.DEVNULL, stdout=terminal,
                       stderr=subprocess.DEVNULL, start_new_session=True, timeout=10, check=True)
        os.write(terminal, b"\0")  # marks the end
        output = b""
        while not output.endswith(b"\0"):
            output += os.read(primary, 4096)
        return output[:-1]
    finally:
        os.close(primary)
        os.close(terminal)


def directory_reporting_security():
    # Each shell has a new session, no terminal but a private one, private startup
    # files, and captured output. Even a regression cannot reach a desktop clipboard.
    for shell in ("bash", "zsh"):
        executable = shutil.which(shell)
        assert executable, f"Install {shell} to run the shell integration suite"
        for locale in ("C", "C.UTF-8"):
            with AppFixture(prefix=f"gmux-{shell}-cwd-") as f:
                home = f.home
                for name in (r"back\a\e]52;c;SGVsbG8=\a",
                             "raw\x07\x1b]52;c;SGVsbG8=\x07\r\n\t\x7f", "ordinary space 界"):
                    directory = home / name
                    directory.mkdir()
                    host = "host\x07\x1b]52;c;SGVsbG8=\x07\r\n\t\x7f" + r"\a\e"
                    script = root / "data/shell-integration" / (
                        "bash/ghostty.bash" if shell == "bash" else "zsh/ghostty-integration")
                    if shell == "bash":
                        command = (f"source {shlex.quote(str(script))} >/dev/null; "
                                   "_ghostty_executing=; BLE_VERSION=fixture; "
                                   f"HOSTNAME={shlex.quote(host)}; __ghostty_precmd")
                        flags = ["--noprofile", "--norc", "-ic"]
                        prefix = b"\x1b]133;P;k=i\x07"
                    else:
                        command = (f"source {shlex.quote(str(script))} >/dev/null; "
                                   "_ghostty_deferred_init >/dev/null 2>&1; _ghostty_fd=1; "
                                   f"HOST={shlex.quote(host)}; _ghostty_report_pwd")
                        flags = ["-fic"]
                        prefix = b""
                    env = dict(f.env, ZDOTDIR=str(home), ENV="",
                               LC_ALL=locale, TERM="dumb", GHOSTTY_SHELL_FEATURES="")
                    command = [executable, *flags, command]
                    if shell == "bash":
                        actual = terminal_output(command, directory, env)
                    else:
                        actual = subprocess.run(command, cwd=directory, env=env, capture_output=True,
                                                start_new_session=True, timeout=10, check=True).stdout
                    clean = lambda text: "".join(c for c in text if ord(c) >= 32 and ord(c) != 127)
                    expected = prefix + b"\x1b]7;kitty-shell-cwd://" + (
                        clean(host) + clean(str(directory))).encode() + b"\x07"
                    assert actual == expected, (shell, locale, repr(actual))


with scenario("Bash/Zsh directory reports preserve backslashes and remove controls"):
    directory_reporting_security()


with scenario("Pane PATH preserves non-UTF-8 executable and inherited directories"):
    script = '#!/bin/sh\nprintf %s "$PATH" > path-bytes\nexec /bin/sleep 10\n'
    with AppFixture(shell_script=script) as f:
        bindir = f.path / os.fsdecode(b"bin-\xff")
        bindir.mkdir()
        executable = shutil.copy(binary, bindir)
        inherited = b"/tools-\xfe:/usr/bin::/bin"
        f.env["PATH"] = os.fsdecode(inherited)
        f.start(binary, "serve", executable=executable)
        wait_for(lambda: f.rpc("status"))
        f.rpc("new", directory=str(f.path))
        actual = wait_for(lambda: (f.path / "path-bytes").read_bytes())
        assert actual == os.fsencode(bindir.resolve()) + b":" + inherited, actual


def shell_fixture(shell, array=False, no_history=False, relative_resources=False):
    executable = shutil.which(shell)
    assert executable, f"Install {shell} to run the shell integration suite"
    with AppFixture(prefix=f"gmux-{shell}-") as f:
        home = f.home
        startup = f.path / "startup"
        hooks = f.path / "hooks"
        q = shlex.quote
        original_env = "" if array else "original-env"
        f.env.update(SHELL=executable, ENV=original_env,
                     ZDOTDIR=str(home), GMUX_RESOURCES_DIR="data" if relative_resources else str(root / "data"))
        f.env.pop("HISTFILE", None)
        if shell == "bash":
            (home / ".bash_profile").write_text(f"printf 'profile\\n' >> {q(str(startup))}\nsource ~/.bashrc\n")
            prompt_command = f"printf '%s\\n' \"$?\" >> {q(str(hooks))}"
            (home / ".bashrc").write_text(
                f"printf 'rc\\n' >> {q(str(startup))}\n"
                "PS1='GMUX-PROMPT> '\n"
                + ("HISTSIZE=0\n" if no_history else "")
                + (f"PROMPT_COMMAND=({q(prompt_command)})\n" if array else f"PROMPT_COMMAND={q(prompt_command)}\n")
                + f"PS0={q('$(echo preexec >> ' + q(str(hooks)) + ')')}\n"
                + "trap ':' DEBUG\n"
                + ('source "$GMUX_RESOURCES_DIR/shell-integration/bash/ghostty.bash"\n' if array else ""))
            script = '"$GMUX_RESOURCES_DIR/shell-integration/bash/ghostty.bash"'
        else:
            (home / ".zshenv").write_text(f"print env >> {q(str(startup))}\n")
            (home / ".zprofile").write_text(f"print profile >> {q(str(startup))}\n")
            (home / ".zshrc").write_text(
                f"print rc >> {q(str(startup))}\n"
                "PS1='GMUX-PROMPT> '\nRPROMPT='right'\nPS2='continued> '\n"
                f"precmd() {{ print $? >> {q(str(hooks))}; }}\n"
                f"preexec() {{ print preexec >> {q(str(hooks))}; }}\n")
            (home / ".zlogin").write_text(f"print login >> {q(str(startup))}\n")
            script = '"$GMUX_RESOURCES_DIR/shell-integration/zsh/ghostty-integration"'
        log = (f.path / "daemon.log").open("w")
        f.start(binary, "serve", cwd=root, stdout=log, stderr=log)
        wait_for(lambda: f.rpc("status"))
        pane = f.rpc("new", directory=str(home))["pane"]
        client = Client(f, pane)
        try:
            client.output("GMUX-PROMPT>")
            def meta():
                return f.rpc("metadata", pane=pane)["meta"]
            def expect_exit(code):
                return wait_for(lambda: (m := meta())["command"]["phase"] == "input"
                                and m["command"]["last_exit_code"] == code and m)
            assert meta()["command"]["phase"] == "input", meta()
            with scenario(f"{shell} login startup, hooks and exit status, array={array}, no_history={no_history}"):
                f.rpc("send", pane=pane, text="printf 'REAL_SHELL_OK\\n'; false", enter=True)
                m = expect_exit(1)
                assert not m["busy"], m
                assert m["command"]["command"] is None, m
                client.output("REAL_SHELL_OK")
                assert startup.read_text().splitlines() == (["profile", "rc"] if shell == "bash"
                                                            else ["env", "profile", "rc", "login"])
                assert "1" in hooks.read_text().splitlines(), hooks.read_text()
                assert "preexec" in hooks.read_text(), hooks.read_text()
                assert f.rpc("command-output", pane=pane)["text"] == "REAL_SHELL_OK"
                # Wait for the prompt hook so the unchanged status cannot make
                # this assertion pass before the empty line was processed.
                before = len(hooks.read_text().splitlines())
                f.rpc("send", pane=pane, text="", enter=True)
                wait_for(lambda: len(hooks.read_text().splitlines()) > before)
                expect_exit(1)
                assert f.rpc("command-output", pane=pane)["text"] == "REAL_SHELL_OK"
                own_output = f.path / "own-output"
                f.rpc("send", pane=pane, text=f"gmux output > {q(str(own_output))}", enter=True)
                wait_for(lambda: own_output.exists() and own_output.read_text() == "REAL_SHELL_OK\n")
                expect_exit(0)
            with scenario(f"{shell} repeated sourcing preserves prompt hooks and environment"):
                check = (f'[[ $ENV == {q(original_env)} && $HISTFILE == "$HOME/.bash_history" ]] && '
                         '''[[ $(trap -p DEBUG) == *"':' DEBUG"* ]]'''
                         if shell == "bash" else '[[ $ZDOTDIR == "$HOME" ]]')
                f.rpc("send", pane=pane, text=f"source {script}; source {script}; {check}", enter=True)
                expect_exit(0)
                f.rpc("send", pane=pane, text="printf 'AFTER_SOURCE\\n'; (exit 7)", enter=True)
                expect_exit(7)
                assert f.rpc("command-output", pane=pane)["text"] == "AFTER_SOURCE"
                assert "7" in hooks.read_text().splitlines()
            with scenario(f"{shell} multiline input, builtin busy state and command completion"):
                f.rpc("send", pane=pane, text="for word in a b; do\n printf '%s\\n' \"$word\"\ndone", enter=True)
                expect_exit(0)
                assert f.rpc("command-output", pane=pane)["text"] == "a\nb"
                # Use a distinct status so the preceding successful command
                # cannot satisfy this wait before the empty command finishes.
                f.rpc("send", pane=pane, text=":; (exit 23)", enter=True)
                expect_exit(23)
                f.rpc("send", pane=pane, text="printf 'BUILTIN_VISIBLE\\n'; read -r answer", enter=True)
                wait_for(lambda: (m := meta())["command"]["phase"] == "running" and m["busy"])
                assert not meta()["command"]["at_prompt"]
                # Zsh can echo this marker inside the command before printf
                # writes it. Wait for the actual output row, not that echo.
                client.until(lambda h: h.get("meta", {}).get("id") == pane and h.get("frame")
                             and any(line.rstrip() == "BUILTIN_VISIBLE" for line in client.text().splitlines()))
                output = f.rpc("command-output", pane=pane)["text"]
                assert output == "BUILTIN_VISIBLE", (output, meta(), client.text())
                f.rpc("send", pane=pane, text="answer", enter=True)
                expect_exit(0)
            with scenario(f"{shell} Clear Screen keeps unfinished input visible and out of the next output"):
                read = lambda: f.rpc("read", pane=pane)["text"].rstrip()
                def clear():
                    client.send("clear-screen")
                    client.until(lambda h: h.get("frame") and "GMUX-PROMPT>" in client.text().splitlines()[0]
                                 and h["frame"]["scrollback"]["total"] == h["frame"]["rows"])
                clear()
                assert read().split() in (["GMUX-PROMPT>"], ["GMUX-PROMPT>", "right"]), read()
                f.rpc("send", pane=pane, text="echo control; (exit 24)", enter=True)
                expect_exit(24)
                assert f.rpc("command-output", pane=pane)["text"] == "control"
                f.rpc("send", pane=pane, text="touch marker; echo 'one\ntwo'; ")
                wait_for(lambda: "two';" in read())
                clear()
                f.rpc("send", pane=pane, text="(exit 25)")
                wait_for(lambda: "(exit 25)" in read())
                lines = read().splitlines()
                assert lines[0].startswith("GMUX-PROMPT> touch marker; echo 'one"), lines
                assert not (home / "marker").exists()
                f.rpc("send", pane=pane, text="", enter=True)
                expect_exit(25)
                assert (home / "marker").exists()
                assert f.rpc("command-output", pane=pane)["text"] == "one\ntwo"
                if shell == "bash":
                    # Bash runs the first pasted command, then asks for the rest.
                    client.send("input", bytes=list(b"\x1b[200~echo first\nfor i in 1 2; do\x1b[201~\r"))
                    wait_for(lambda: read().splitlines()[-1].strip() == ">")
                    f.rpc("send", pane=pane, text="touch marker$i", enter=True)
                    wait_for(lambda: read().splitlines()[-2:][0].endswith("touch marker$i"))
                    clear()
                    assert "for i in 1 2; do" in read() and "touch marker$i" in read(), read()
                    f.rpc("send", pane=pane, text="echo loop$i; done; (exit 26)", enter=True)
                    expect_exit(26)
                    assert f.rpc("command-output", pane=pane)["text"] == "loop1\nloop2"
                    f.rpc("send", pane=pane, text="PS2=\"new$PS2\"", enter=True)
                    expect_exit(0)
                    f.rpc("send", pane=pane, text="echo \"${PS2@Q}\"; (exit 27)", enter=True)
                    expect_exit(27)
                    assert f.rpc("command-output", pane=pane)["text"].count("133;P") == 1
                    # A paste that runs a command and leaves another unfinished has one
                    # output. Markers in PS2 do nothing where Bash does not expand it.
                    client.send("input", bytes=list(b"\x1b[200~echo first\nfor i in 1 2; do\x1b[201~\r"))
                    wait_for(lambda: read().splitlines()[-1].strip() == "new>")
                    f.rpc("send", pane=pane, text="echo loop$i; done; (exit 28)", enter=True)
                    expect_exit(28)
                    assert f.rpc("command-output", pane=pane)["text"] == (
                        "first\nnew> echo loop$i; done; (exit 28)\nloop1\nloop2")
                    f.rpc("send", pane=pane, text="read answer; echo \"$PS2\"; echo after; (exit 29)", enter=True)
                    wait_for(lambda: meta()["command"]["phase"] == "running")
                    f.rpc("send", pane=pane, text="a\\", enter=True)
                    wait_for(lambda: read().splitlines()[-1].strip() == "new>")
                    f.rpc("send", pane=pane, text="b", enter=True)
                    expect_exit(29)
                    output = f.rpc("command-output", pane=pane)["text"].split()
                    assert output == ["a\\", "new>", "b", "new>", "after"], output
                    row = max(y for y, line in enumerate(read().splitlines()) if line == "after")
                    assert f.rpc("command-output", pane=pane, point=[0, row])["text"].split() == output
            with scenario(f"{shell} reconnect retains command status, restart starts a fresh shell"):
                client.close()
                client = Client(f, pane)
                state = client.until(lambda h: h.get("meta", {}).get("id") == pane)["meta"]
                assert state["command"]["phase"] == "input", state
                # CLI reads the same metadata and plain command output contract.
                result = subprocess.check_output([str(binary), "--json", "info", "--pane", str(pane)], env=f.env)
                assert json.loads(result)["meta"]["command"]["phase"] == "input"
                f.rpc("send", pane=pane, text="false", enter=True)
                expect_exit(1)
                client.close()
                f.stop()
                f.start(binary, "serve", cwd=root, stdout=log, stderr=log)
                wait_for(lambda: f.rpc("status"))
                wait_for(lambda: meta()["command"]["phase"] == "input")
                assert meta()["command"]["last_exit_code"] is None, meta()
        finally:
            client.close()
            f.stop()
            log.close()


for shell, options in [("bash", {}), ("bash", dict(array=True)),
                       ("bash", dict(no_history=True, relative_resources=True)), ("zsh", {})]:
    shell_fixture(shell, **options)


def busy_state(shell, integration):
    """Closing a pane asks for confirmation exactly when `_busy` reports true."""
    executable = shutil.which(shell)
    assert executable, f"Install {shell} to run the shell integration suite"
    label = f"{shell}, integration={integration}:"
    with AppFixture(prefix=f"gmux-{shell}-busy-") as f:
        f.env.update(SHELL=executable, ZDOTDIR=str(f.home), GMUX_RESOURCES_DIR=str(root / "data"),
                     GMUX_SHELL_INTEGRATION=str(int(integration)))
        startup = f.home / (".zshrc" if shell == "zsh" else ".bashrc")
        prompt = "PS1='GMUX-PROMPT> '\n"
        startup.write_text(prompt)
        (f.home / ".bash_profile").write_text(". ~/.bashrc\n")
        (f.home / "wait.sh").write_text("echo READY\nsleep 100\n")
        f.start(binary, "serve", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        wait_for(lambda: f.rpc("status"))
        busy = lambda: f.rpc("_busy", panes=[pane])["busy"]
        shows = lambda text: text in f.rpc("read", pane=pane)["text"].splitlines()

        at_prompt = lambda: f.rpc("read", pane=pane)["text"].rstrip().endswith("GMUX-PROMPT>")

        def send(text, enter=True):
            f.rpc("send", pane=pane, text=text, enter=enter)

        # The program itself reports that it is ready for keys such as Ctrl+Z.
        foreground = "sh -c 'echo READY; exec sleep 100'"
        pane = f.rpc("new", directory=str(f.home))["pane"]
        wait_for(at_prompt)
        with scenario(f"{label} background and suspended jobs are busy until they end"):
            assert not busy()
            send("sleep 100 &")
            wait_for(busy)
            assert f.rpc("metadata", pane=pane)["meta"]["busy"]
            send("kill %%")
            wait_for(lambda: not busy())
            send(foreground)
            wait_for(lambda: shows("READY"))
            send("\x1a", enter=False)
            wait_for(at_prompt)
            assert busy()
            send("kill %%")
            wait_for(lambda: not busy())
        with scenario(f"{label} processes that outlive the pane are not jobs"):
            send("nohup sleep 100 > nohup.log 2>&1 & echo $! > pid; (sleep 100 & echo $! >> pid)")
            pids = wait_for(lambda: len(p := (f.home / "pid").read_text().split()) == 2 and p)
            try:
                wait_for(lambda: not busy())
            finally:
                subprocess.run(["kill", *pids], check=True)
        with scenario(f"{label} a restarted shell is idle at its prompt"):
            key = "read -rsk1 answer" if shell == "zsh" else "read -rsn1 answer"
            menu = "answer=$(sh -c 'stty raw; echo >/dev/tty; echo STARTING >/dev/tty; head -c1; stty sane')"
            for restart, question in ((shell, f"echo STARTING; {key}"), (f"{shell} -l", menu)):
                startup.write_text(f"{question}\n{prompt}")
                send("clear")
                wait_for(lambda: at_prompt() and not shows("STARTING"))
                send(f"exec {restart}")
                wait_for(lambda: shows("STARTING"))
                assert_stays(busy, .2, message="A shell was idle while its startup files ran")
                send("")
                wait_for(lambda: not busy())
                send(foreground)
                wait_for(lambda: shows("READY"))
                assert busy()
                send("\x03", enter=False)
                wait_for(lambda: at_prompt() and not busy())
        startup.write_text(prompt)
        for command in (f"{shell} -c 'echo READY; read -r answer'", f"{shell} -ic 'echo READY; read -r answer'",
                        f"{shell} < wait.sh", f"{shell} wait.sh"):
            with scenario(f"{label} exec {command} is busy"):
                pane = f.rpc("new", directory=str(f.home))["pane"]
                wait_for(at_prompt)
                send(f"clear; exec {command}")
                wait_for(lambda: shows("READY"))
                assert busy()
                f.rpc("close", pane=pane)


for shell in ("bash", "zsh"):
    for integration in (True, False):
        busy_state(shell, integration)


def bash_prompt_hooks():
    """Existing prompt commands keep working beside Gmux's hook, whatever their syntax."""
    executable = shutil.which("bash")
    assert executable, "Install bash to run the shell integration suite"
    source = 'source "$GMUX_RESOURCES_DIR/shell-integration/bash/ghostty.bash"\n'
    with AppFixture(prefix="gmux-bash-hooks-") as f:
        f.env.update(SHELL=executable, GMUX_RESOURCES_DIR=str(root / "data"))
        f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        hooks, errors = f.home / "hooks", f.home / "errors"

        def lines():
            return hooks.read_text().splitlines() if hooks.exists() else []

        def open_pane(profile):
            hooks.unlink(missing_ok=True)
            # System startup files can make the variable an array.
            (f.home / ".bash_profile").write_text(f"unset PROMPT_COMMAND\n{profile}PS1='GMUX-PROMPT> '\n")
            pane = f.rpc("new", directory=str(f.home))["pane"]
            state = lambda: f.rpc("metadata", pane=pane)["meta"]
            wait_for(lambda: state()["command"]["phase"] == "input")

            def run(command, code):
                f.rpc("send", pane=pane, text=command, enter=True)
                wait_for(lambda: (c := state()["command"])["phase"] == "input" and c["last_exit_code"] == code)
            return pane, state, run

        hook = "echo \"$?:${PIPESTATUS[*]}\" >> ~/hooks"
        with scenario("Bash prompt hook ending in a comment sees the original statuses"):
            _, _, run = open_pane(f"PROMPT_COMMAND={shlex.quote(hook + ' # comment')}\n")
            run("(exit 3)", 3)
            run("false | true", 0)
            assert lines()[-2:] == ["3:3", "0:1 0"], lines()
            run("set -o posix", 0)
            run("(exit 3)", 3)
            assert lines()[-1] == "3:3", lines()
            # A shell without the integration can inherit the hook.
            run("export PROMPT_COMMAND; printf '(exit 5)\\n' | bash --norc -i", 5)
            assert lines()[-2].startswith("5:"), lines()
        with scenario("Bash integration works under set -u without a prompt hook, PS0 or PS2"):
            pane, _, run = open_pane("unset PS0 PS2\nset -u\n")
            run("echo hello; (exit 3)", 3)
            assert f.rpc("command-output", pane=pane)["text"] == "hello"
        with scenario("Bash guarded failures neither exit under set -e nor fire the ERR trap"):
            run("trap 'echo \"$BASH_COMMAND\" >> ~/errors' ERR; set -e", 0)
            run("test -d missing && cd missing", 1)
            run("(exit 0)", 0)
            assert not errors.exists(), errors.read_text()
        with scenario("Bash prompt hook string runs a CHLD trap no more often from Bash 5.3 on"):
            _, _, run = open_pane(f"PS0=\nPROMPT_COMMAND={shlex.quote(hook)}\n")
            run("trap 'echo x >> ~/children' CHLD", 0)
            run("(exit 3)", 3)
            run("(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 503 )) || [[ $(<~/children) == x ]]", 0)
        with scenario("Bash does not run text that REPLY holds at a prompt"):
            _, _, run = open_pane(f"shopt -s localvar_inherit\nPROMPT_COMMAND={shlex.quote(hook)}\n")
            run("REPLY=$'\\necho reply >> ~/hooks'; trap 'REPLY=$REPLY' DEBUG", 0)
            run("(exit 3)", 3)
            assert "reply" not in lines(), lines()
        with scenario("Bash prompt hook ending in & runs and keeps command tracking"):
            pane, state, run = open_pane("PROMPT_COMMAND='echo hook >> ~/hooks &'\n")
            run("(exit 4)", 4)
            wait_for(lambda: lines() == ["hook"] * 2)
            f.rpc("send", pane=pane, text="read -r answer", enter=True)
            wait_for(lambda: (m := state())["busy"] and m["command"]["phase"] == "running")
        with scenario("Bash integration survives PROMPT_COMMAND assignments after it was sourced"):
            assign = f"PROMPT_COMMAND={shlex.quote(hook)}\n"
            _, _, run = open_pane(source + "unset PROMPT_COMMAND\n" + assign)
            run("(exit 3)", 3)
            assert lines()[-1] == "3:3", lines()
            _, _, run = open_pane(source + 'PROMPT_COMMAND="echo before; $PROMPT_COMMAND"\n')
            run("(exit 6)", 6)
            _, _, run = open_pane(source + f'PROMPT_COMMAND="$PROMPT_COMMAND; "{shlex.quote(hook)}\n')
            run("false | true", 0)
            assert lines()[-1] == "0:1 0", lines()
            _, _, run = open_pane("PROMPT_COMMAND=(true)\n")
            run("PROMPT_COMMAND=:", 0)
            run("(exit 4)", 4)
            # The scalar is the first entry of an array.
            _, _, run = open_pane("PROMPT_COMMAND=(true)\n")
            run('PROMPT_COMMAND="true; $PROMPT_COMMAND"', 0)
            run("(exit 4)", 4)
            # A nested shell inherits the hook that its startup file adds to.
            rc = 'export PROMPT_COMMAND="echo \'nested\' >> ~/hooks; $PROMPT_COMMAND"\n' + source
            (f.home / ".bashrc").write_text(rc)
            pane, _, run = open_pane(rc)
            run("(exit 3)", 3)
            hooks.unlink()
            f.rpc("send", pane=pane, text="bash", enter=True)
            wait_for(lambda: lines() == ["nested"] * 2)
            run("(exit 5)", 5)
        with scenario("Bash markers stay out of redirected stdout and statuses are still tracked"):
            _, _, run = open_pane("")
            run("exec > out", 0)
            run("echo hello", 0)
            run("(exit 3)", 3)
            assert (f.home / "out").read_text() == "hello\n", (f.home / "out").read_bytes()
            run("exec >&-", 0)
            run("(exit 4)", 4)
        with scenario("Bash commands are tracked without promptvars, which can change during a session"):
            pane, state, run = open_pane("PS0=\nshopt -u promptvars\n")
            def check_tracking(code):
                f.rpc("send", pane=pane, text="echo hello; read -r answer", enter=True)
                wait_for(lambda: (m := state())["busy"] and m["command"]["phase"] == "running")
                f.rpc("send", pane=pane, text=f"(exit {code})", enter=True)
                wait_for(lambda: state()["command"]["phase"] == "input")
                run(f"echo hello; (exit {code})", code)
                assert f.rpc("command-output", pane=pane)["text"] == "hello"
            check_tracking(3)
            run("shopt -q promptvars", 1)
            run("PS1=\"CHANGED> $PS1\"; shopt -s promptvars", 0)
            run("[[ $PS1 == 'CHANGED> GMUX-PROMPT> ' ]] && (exit 5)", 5)
            check_tracking(4)
            run("shopt -u promptvars", 0)
            check_tracking(6)
        with scenario("Bash prompt hooks are not added again when ~/.bashrc is sourced twice"):
            # The check that direnv's hook uses.
            (f.home / ".bashrc").write_text(
                'direnv_hook() { echo direnv >> ~/hooks; }\n'
                '[[ ";${PROMPT_COMMAND[*]:-};" == *";direnv_hook;"* ]] || '
                'PROMPT_COMMAND="direnv_hook${PROMPT_COMMAND:+;$PROMPT_COMMAND}"\n')
            _, _, run = open_pane("PROMPT_COMMAND=true\n. ~/.bashrc\n")
            run(". ~/.bashrc; (exit 7)", 7)
            assert lines() == ["direnv"] * 2, lines()


bash_prompt_hooks()


def prompt_text_is_not_output(shell, name, startup, eol_mark=""):
    """Only the command's own text is exported, while hooks run and see its status."""
    executable = shutil.which(shell)
    assert executable, f"Install {shell} to run the shell integration suite"
    with scenario(f"{shell} command output excludes prompt text: {name}"), AppFixture(prefix=f"gmux-{shell}-text-") as f:
        f.env.update(SHELL=executable, ZDOTDIR=str(f.home), GMUX_RESOURCES_DIR=str(root / "data"))
        rc = ".bash_profile" if shell == "bash" else ".zshrc"
        (f.home / rc).write_text(f"unset PROMPT_COMMAND\n{startup}\nPS1='GMUX-PROMPT> '\n")
        f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pane = f.rpc("new", directory=str(f.home))["pane"]
        client = Client(f, pane)
        try:
            state = lambda: f.rpc("metadata", pane=pane)["meta"]["command"]
            wait_for(lambda: state()["phase"] == "input")

            def output():
                result = subprocess.run([str(binary), "output", "--pane", str(pane)],
                                        env=f.env, capture_output=True, text=True)
                return result.stdout.removesuffix("\n") if result.returncode == 0 else None

            # Alternate statuses, so that each wait needs its own command to finish.
            for command, code, expected in [
                ("echo hello", 0, "hello"), ("(exit 3)", 3, None), ("true", 0, None),
                ("printf value; (exit 4)", 4, "value"), ("printf 100%%", 0, "100%"),
                (r"printf '\tfirst\n\tsecond\n'; (exit 5)", 5, "        first\n        second"),
            ]:
                f.rpc("send", pane=pane, text=command, enter=True)
                wait_for(lambda: (c := state())["phase"] == "input" and c["last_exit_code"] == code)
                assert output() == expected, (command, output())
                client.output(f"HOOK:{code}")
                if expected == "value":
                    assert f"value{eol_mark}" in client.text(), client.text()
            client.send("select-output", point=None, copy="text", serial=1)
            h = client.until(lambda h: h.get("event_type") == "clipboard")
            assert h["content"]["text"] == "        first\n        second", h
            if shell == "zsh":
                f.rpc("send", pane=pane, text="PROMPT_EOL_MARK='<NEW>'; printf new", enter=True)
                wait_for(lambda: (c := state())["phase"] == "input" and c["last_exit_code"] == 0)
                f.rpc("send", pane=pane, text="printf newer; (exit 6)", enter=True)
                wait_for(lambda: (c := state())["phase"] == "input" and c["last_exit_code"] == 6)
                assert output() == "newer", output()
                client.output("newer<NEW>")
        finally:
            client.close()


HOOK = "echo HOOK:$?"
for args in [
    ("bash", "string", f"PROMPT_COMMAND={shlex.quote(HOOK)}"),
    # With functrace, the trap also prints in our command substitution.
    ("bash", "printing DEBUG trap", f"PROMPT_COMMAND={shlex.quote(HOOK)}\n"
     "set -T; trap 'printf \"\\\\e]0;%s\\\\a\" \"$BASH_COMMAND\"' DEBUG"),
    ("bash", "array", f"PROMPT_COMMAND=({shlex.quote(HOOK)} true)"),
    # The parts of bash-preexec that matter here: it runs these functions first.
    ("bash", "bash-preexec", "bash_preexec_imported=defined; precmd_functions=(hook)\n"
     "hook() { " + HOOK + "; }; status() { return $1; }\n"
     "__bp_precmd_invoke_cmd() { local s=$? f; for f in \"${precmd_functions[@]}\"; do status $s; $f; done; status $s; }\n"
     "PROMPT_COMMAND=__bp_precmd_invoke_cmd"),
    ("zsh", "default mark", f"precmd() {{ {HOOK}; }}", "%" if os.getuid() else "#"),
    ("zsh", "custom mark", f"h() {{ {HOOK}; }}; precmd_functions+=(h)\nPROMPT_EOL_MARK='<EOL>'", "<EOL>"),
    ("zsh", "empty mark", f"precmd() {{ {HOOK}; }}\nPROMPT_EOL_MARK=''"),
]:
    prompt_text_is_not_output(*args)

with scenario("Zsh Clear Screen keeps earlier input lines when a theme replaces the marked prompt"):
    with AppFixture(prefix="gmux-zsh-theme-") as f:
        f.env.update(SHELL=shutil.which("zsh"), ZDOTDIR=str(f.home), GMUX_RESOURCES_DIR=str(root / "data"))
        (f.home / ".zshrc").write_text(
            "PS2='continued> '\ntheme() { PS1=$'TOP\\nTHEME> ' }\nredraw() { zle reset-prompt }\n"
            "zle -N zle-line-init theme\nzle -N redraw\nbindkey '^X' redraw\n")
        f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pane = f.rpc("new", directory=str(f.home))["pane"]
        client = Client(f, pane)
        text = lambda: f.rpc("read", pane=pane)["text"]
        def check(*expected):
            wait_for(lambda: expected[-1] in text())
            client.send("clear-screen")
            client.barrier("cleared")
            assert all(line in text() for line in expected), text()
        try:
            wait_for(lambda: f.rpc("metadata", pane=pane)["meta"]["command"]["phase"] == "input")
            f.rpc("send", pane=pane, text=":", enter=True)
            wait_for(lambda: "THEME>" in text())
            f.rpc("send", pane=pane, text="touch marker; for i in 1 2", enter=True)
            wait_for(lambda: "continued>" in text())
            f.rpc("send", pane=pane, text="do echo $i")
            check("touch marker", "do echo $i")
            f.rpc("send", pane=pane, text="; done", enter=True)
            wait_for(lambda: text().rstrip().endswith("THEME>"))
            client.send("input", bytes=list(b"\x1b[200~touch marker\necho two\necho three\x1b[201~\x18"))
            check("touch marker", "echo two", "echo three")
            # A line can start with text, here on a first prompt without a marker.
            with (f.home / ".zshrc").open("a") as rc:
                rc.write("print -z $'touch marker\\necho four\\necho five'\n")
            client.close()
            pane = f.rpc("new", directory=str(f.home))["pane"]
            client = Client(f, pane)
            check("touch marker", "echo four", "echo five")
        finally:
            client.close()

with scenario("Zsh keeps outputs when a theme's hook always sets the prompt last"):
    with AppFixture(prefix="gmux-zsh-late-theme-") as f:
        f.env.update(SHELL=shutil.which("zsh"), ZDOTDIR=str(f.home), GMUX_RESOURCES_DIR=str(root / "data"))
        # Zsh takes unwrapped color codes for text and thinks that the prompt wraps.
        (f.home / ".zshrc").write_text(
            "colors=$'\\e[1;38;2;1;2;3m'; repeat 3 colors+=$colors\n"
            "theme() { PS1=$'TOP\\n'$colors$'LATE\\e[0m> '; precmd_functions=(${precmd_functions:#theme} theme) }\n"
            "precmd() { print -n temporary; precmd_functions+=(theme); unfunction precmd }\n"
            "redraw() { zle reset-prompt }\nzle -N redraw\nbindkey '^X' redraw\n")
        f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pane = f.rpc("new", directory=str(f.home))["pane"]
        client = Client(f, pane)
        state = lambda: f.rpc("metadata", pane=pane)["meta"]["command"]
        text = lambda: f.rpc("read", pane=pane)["text"]
        def run(command, code, output):
            f.rpc("send", pane=pane, text=command, enter=True)
            wait_for(lambda: state()["phase"] == "input" and state()["last_exit_code"] == code)
            assert f.rpc("command-output", pane=pane)["text"] == output, text()
        try:
            wait_for(lambda: state()["phase"] == "input")
            run("echo one; echo two; (exit 3)", 3, "one\ntwo")
            run("print -z echo queued; echo three; (exit 4)", 4, "three")
            wait_for(lambda: text().rstrip().endswith("LATE> echo queued"))
            assert "temporary" not in text(), text()
            assert "one\ntwo\nTOP\n" in text() and "\nthree\nTOP\n" in text(), text()
            client.send("clear-screen")
            client.barrier("cleared")
            assert text().split() == ["TOP", "LATE>", "echo", "queued"], text()
            run("; colors=; (exit 5)", 5, "queued")
            # A redraw keeps the outputs apart.
            client.send("input", bytes=list(b"echo typed\x18"))
            run("; (exit 6)", 6, "typed")
            client.send("input", bytes=list(b"echo typed\x18"))
            wait_for(lambda: text().rstrip().endswith("LATE> echo typed"))
            assert f.rpc("command-output", pane=pane)["text"] == "typed", text()
        finally:
            client.close()

with AppFixture(prefix="gmux-semantic-") as f:
    address = f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    pane = f.rpc("new", directory=str(f.path))["pane"]
    probe = ProgressProbe(f, pane)
    first, second = Client(f, pane), Client(f, pane, address=address)
    try:
        first.send("resize", cols=16, rows=3)
        first.barrier(1)
        probe.write("\x1bc" + "".join(
            f"\x1b]133;A\x07$ \x1b]133;B\x07cmd{i}\r\n\x1b]133;C;cmdline_url=cmd{i}\x07"
            f"\x1b]8;;https://example.test/{i}\x07result{i}\x1b]8;;\x07\r\n\x1b]133;D;{i}\x07"
            for i in range(8)) + "\x1b]133;A\x07$ \x1b]133;B\x07")
        for client in [first, second]:
            client.output("result7")
        with scenario("external OSC markers, independent views and command-output copy"):
            first.send("scroll-to", row=0, serial=1)
            first.until(lambda h: h.get("frame") and h.get("scroll_serial") == 1)
            first.send("prompt", previous=False, serial=2)
            h = first.until(lambda h: h.get("frame") and h.get("scroll_serial") == 2)
            assert h.get("frame")["scrollback"]["offset"] == 2, h
            first.send("select-output", point=[0, 3], copy="text-html", serial=1)
            h = first.until(lambda h: h.get("event_type") == "clipboard")
            assert check_html(h["content"], "result1").links == [("https://example.test/1", "result1")]
            second.send("copy")
            h = second.until(lambda h: h.get("error") is not None)
            assert "Select terminal text" in h.get("error"), h
            second.send("select-output", point=None, copy="text-html", serial=1)
            h = second.until(lambda h: h.get("event_type") == "clipboard")
            assert check_html(h["content"], "result7").links == [("https://example.test/7", "result7")]
            rich = json.loads(subprocess.check_output([str(binary), "output", "--pane", str(pane), "--html", "--json"], env=f.env, text=True))
            assert check_html(rich, "result7").links == [("https://example.test/7", "result7")]
            result = subprocess.check_output([str(binary), "output", "--pane", str(pane)], env=f.env, text=True)
            assert result.rstrip("\n") == "result7", repr(result)
            ansi = subprocess.check_output([str(binary), "output", "--pane", str(pane), "--ansi"],
                                           env=f.env, text=True)
            assert ansi == "\x1b[0mresult7\x1b[0m\n", repr(ansi)
        with scenario("captured output rejects reused cells without affecting another client"):
            first.send("resize", cols=40, rows=10)
            first.barrier(2)
            probe.write("\x1bc\x1b]133;A\x07$ \x1b]133;B\x07old\r\n"
                        "\x1b]133;C\x07old output\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07")
            first.send("anchor-output", point=[0, 1])
            first.barrier(3)
            probe.write("\x1b[10;1H.\x1b[2J\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07new\r\n"
                        "\x1b]133;C\x07new output\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07")
            first.send("select-output", point=None, anchored=True, copy="text", serial=2)
            h = first.until(lambda h: h.get("error") == "No command output available")
            assert h.get("selection_serial") == 2 and h.get("event_type") != "clipboard", h
            second.send("select-output", point=None, copy="text", serial=2)
            h = second.until(lambda h: h.get("event_type") == "clipboard")
            assert h["content"]["text"] == "new output", h
        with scenario("captured output rejects erasure inside a later command"):
            probe.write("\x1bc\x1b]133;A\x07$ \x1b]133;B\x07old\r\n"
                        "\x1b]133;C\x07old output\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07")
            first.send("anchor-output", point=[0, 1])
            first.barrier(4)
            probe.write("new\r\n\x1b]133;C\x07\x1b[10;1H.\x1b[2J\x1b[Hnew first\r\nnew second\r\n"
                        "\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07")
            first.send("select-output", point=None, anchored=True, copy="text", serial=3)
            h = first.until(lambda h: h.get("error") == "No command output available")
            assert h.get("selection_serial") == 3 and h.get("event_type") != "clipboard", h
            second.send("anchor-output", point=[0, 0])
            second.barrier(5)
            second.send("select-output", point=None, anchored=True, copy="text", serial=3)
            h = second.until(lambda h: h.get("event_type") == "clipboard")
            assert h["content"]["text"] == "new first\nnew second", h
        with scenario("partial events, alternate screen, reset and process fallback"):
            probe.burst(["\x1b]133;C;cmdline_", "url=partial%20command", "\x07"], .01)
            wait_for(lambda: f.rpc("metadata", pane=pane)["meta"]["command"]["command"] == "partial command")
            probe.write("\x1b[?1049h\x1b]133;D;99\x07\x1b]133;A\x07")
            first.send("select-output", point=None, copy=None, serial=4)
            h = first.until(lambda h: h.get("error") == "No command output available")
            assert h.get("selection_serial") == 4, h
            assert f.rpc("metadata", pane=pane)["meta"]["command"]["phase"] == "running"
            probe.write("\x1b[?1049l\x1bc")
            wait_for(lambda: f.rpc("metadata", pane=pane)["meta"]["command"]["phase"] == "unknown")
            assert f.rpc("metadata", pane=pane)["meta"]["busy"], "Foreground process fallback was lost"
    finally:
        first.close()
        second.close()

print("PASS: real shell startup/hooks, lifecycle, output, views, reconnect, restoration and fallback")
