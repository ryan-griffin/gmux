#!/usr/bin/env python3
"""Check the headless daemon, incremental transport, and optional native reconnect.

Run python3 scripts/daemon-smoke-test.py for headless checks, or
GTK_A11Y=none dbus-run-session -- python3 scripts/daemon-smoke-test.py --native.
"""
import argparse
import json
from functools import partial
import os
from pathlib import Path
from cargo_test_support import cargo_binary
from stream_test_support import Client, clipboard_value, decode_cells
from test_support import AppFixture, cpu_ticks, wait_for as shared_wait_for
import select
import re
import shlex
import socket
import subprocess
import time

parser = argparse.ArgumentParser()
parser.add_argument("--native", action="store_true")
parser.add_argument("--headless", action="store_true")
args = parser.parse_args()
root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)


wait_for = partial(shared_wait_for, exceptions=(OSError, ValueError, KeyError))


with AppFixture(prefix="gmux-execution-", env={"GTK_A11Y": "none"}) as fixture:
    temp, env = fixture.path, fixture.env
    log = (artifacts / "daemon-smoke.log").open("w")
    daemon = None
    app = None
    stream = None
    rpc = fixture.rpc

    def cli(*arguments, text=False):
        output = [] if text else ["--json"]
        result = subprocess.check_output([str(cargo_binary("gmux")), *output, *map(str, arguments)],
                                         env=dict(env, DISPLAY="", WAYLAND_DISPLAY=""), text=True)
        return result if text else json.loads(result)

    def start_daemon():
        # Prove the backend has no display requirement even during native checks.
        process = subprocess.Popen([str(cargo_binary("gmux")), "serve"],
                                   env=dict(env, DISPLAY="", WAYLAND_DISPLAY=""),
                                   stdout=log, stderr=log)
        wait_for(lambda: (temp / "socket.stream").exists())
        assert process.poll() is None
        return process

    def send(pane, text):
        return rpc("send", pane=pane, text=text, paste=True, enter=True)

    def attach():
        global stream
        stream = Client(fixture, pane, subscribe=False, graphics=False)

    def packet():
        while (record := stream.read_record()) is None:
            pass
        header, encoded_cells = record
        if frame := header.get("frame"):
            cells = decode_cells(encoded_cells)
            rows = len(header["rows"]) + len((header.get("cache") or {}).get("row_flags", []))
            assert len(cells) == rows * frame["cols"], header
            return header, cells
        assert not encoded_cells
        return header, []

    def screen(pane, predicate=lambda header, cells: True):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            header, cells = packet()
            if header.get("meta", {}).get("id") == pane and header.get("frame") and predicate(header, cells):
                return header, cells
        raise AssertionError("No matching viewport packet")

    def row_starts_with(header, cells, row, text):
        if row not in header["rows"]:
            return False
        cols = header["frame"]["cols"]
        start = header["rows"].index(row) * cols
        return "".join(cell[0] for cell in cells[start:start + cols]).startswith(text)

    def copy_reply(predicate):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            header, _ = packet()
            if (header.get("event_type") == "clipboard" or header.get("meta", {}).get("id") == pane) and predicate(header):
                return header
        raise AssertionError("No matching copy reply")

    try:
        if args.headless:
            result = subprocess.run([str(cargo_binary("gmux"))],
                                    env=dict(env, DISPLAY="", WAYLAND_DISPLAY=""),
                                    capture_output=True, text=True, timeout=5)
            assert result.returncode == 0 and "Usage: gmux" in result.stdout, result
            assert not (temp / "socket").exists(), "Launching the headless CLI must not start a daemon"
        daemon = start_daemon()
        first = cli("new", "--directory", root)
        pane = first["pane"]
        assert cli("status")["pid"] == daemon.pid
        # A daemon command must keep its meaning even while a client socket exists.
        with socket.socket(socket.AF_UNIX) as client_socket:
            client_socket.bind(str(temp / "socket.ui"))
            client_socket.listen()
            client_socket.setblocking(False)
            cli("rename", "--tab", first["tab"], "Shared terminal")
            cli("send", "--pane", pane, f"cd {shlex.quote(str(temp))}", "--enter")
            wait_for(lambda: cli("list")["tabs"][0]["panes"][0]["title"] == temp.name)
            assert cli("list")["tabs"][0]["name"] == "Shared terminal"
            cli("rename", "--reset", "--tab", first["tab"])
            assert cli("list")["tabs"][0]["name"] == temp.name
            cli("send", "--pane", pane, f"cd {shlex.quote(str(root))}", "--enter")
            wait_for(lambda: cli("list")["tabs"][0]["name"] == root.name)
            disposable = cli("new", "--name", "Disposable")
            # An explicit tab replaces the pane inherited from the calling shell.
            subprocess.run([str(cargo_binary("gmux")), "close", "--tab", str(disposable["tab"])],
                           env=dict(env, GMUX_PANE=str(pane)), check=True, timeout=10)
            assert len(cli("list")["tabs"]) == 1
            # An inherited target counts only on the daemon its shell belongs to.
            identity = rpc("status")["daemon"]
            tab = first["tab"]
            def inside(owner, *args):
                shell = dict(env, GMUX_PANE=str(pane), GMUX_TAB=str(tab))
                shell.pop("GMUX_DAEMON", None)
                if owner:
                    shell["GMUX_DAEMON"] = owner
                return subprocess.run([str(cargo_binary("gmux")), *args], env=shell, capture_output=True, text=True, timeout=10)
            def execution():
                return rpc("_state", client=False)["execution"]
            before = execution()
            for owner, reason in (("0" * 32, "another daemon"), (None, "GMUX_DAEMON is missing")):
                for attempt in (("split",), ("send", "WRONG"), ("key", "x"), ("read",), ("links",), ("notify", "Wrong"), ("close",),
                                ("rename", "Wrong"), ("rename", "--reset"), ("info",), ("output",),
                                ("--connection", "local", "close")):
                    refused = inside(owner, *attempt)
                    option = "--tab" if attempt[0] == "rename" else "--pane"
                    assert refused.returncode == 1 and reason in refused.stderr and "explicit" in refused.stderr and option in refused.stderr, refused
            assert execution() == before, "A refused command must not change anything"
            for owner in ("0" * 32, None):
                assert inside(owner, "read", "--pane", str(pane)).returncode == 0
                assert inside(owner, "rename", "--tab", str(tab), "--reset").returncode == 0
            assert inside(identity, "read").returncode == 0
            assert inside(identity, "rename", "--reset").returncode == 0
            try:
                client_socket.accept()
            except BlockingIOError:
                pass
            else:
                raise AssertionError("The daemon CLI connected to a frontend socket")
        (temp / "socket.ui").unlink()
        wait_for(lambda: rpc("list")["tabs"][0]["panes"][0]["title"])
        time.sleep(0.1)
        cli("send", "--pane", pane, "printf '\\033[2J\\033[HHEADLESS_READY'", "--enter")
        wait_for(lambda: "HEADLESS_READY" in cli("read", "--pane", pane, text=True))
        # Keys can interrupt a program. An unknown key keeps the whole request from being sent.
        send(pane, "sleep 60")
        wait_for(lambda: rpc("busy", client=False, panes=[pane])["busy"])
        assert cli("key", "--pane", pane, "ctrl+c") == {"ok": True}
        wait_for(lambda: not rpc("busy", client=False, panes=[pane])["busy"])
        refused = subprocess.run([str(cargo_binary("gmux")), "key", "--pane", str(pane), "W", "nope"],
                                 env=env, capture_output=True, text=True, timeout=10)
        assert refused.returncode == 1 and 'Unknown key "nope"' in refused.stderr, refused
        assert cli("key", *"echo", "space", *"KEYS+", "enter", "--pane", pane, text=True) == ""
        wait_for(lambda: "KEYS+" in cli("read", "--pane", pane, text=True).splitlines())
        send(pane, "printf '\\033[2J\\033[HHEADLESS_READY'")
        wait_for(lambda: cli("read", "--pane", pane, text=True).startswith("HEADLESS_READY"))
        # Without --json, replies are readable text on stdout with nothing on stderr.
        extra = cli("split", "--pane", pane, text=True)
        assert re.fullmatch(r"Created pane \d+\n", extra), extra
        extra = extra.split()[-1]
        for arguments, expected in [
            (("list",), rf"(?s)TAB .*\n {{5,}}{extra} +(Idle|Running) .*"),
            (("status",), rf"(?s)Host .*\nProcess ID +{daemon.pid}\n.*"),
            (("info", "--pane", extra), rf"(?s)Pane +{extra}\n.*"),
            (("links", "--pane", extra), r"No links\n"),
            (("history-limit",), r"Maximum bytes +\d+\nMaximum lines +unlimited\n"),
            (("connection", "list"), r"NAME .*\n.* This computer\n"),
            (("connection", "edit", "local", "--use-hostname"), r"Renamed this computer\n"),
            (("remote-access",), r"(?s)Remote access +Off\n.*Daemon +Running\n"),
            (("close", "--pane", extra), r""),
        ]:
            plain = subprocess.run([str(cargo_binary("gmux")), *arguments], env=env, capture_output=True,
                                   text=True, timeout=10)
            assert plain.returncode == 0 and not plain.stderr and re.fullmatch(expected, plain.stdout), plain
        # A closed pipe, as in `gmux read | head -1`, ends output quietly.
        for arguments in (("read", "--pane", str(pane)), ()):
            reader, writer = os.pipe()
            os.close(reader)
            piped = subprocess.run([str(cargo_binary("gmux")), *arguments], env=env, stdout=writer,
                                   stderr=subprocess.PIPE, timeout=10)
            os.close(writer)
            assert (piped.returncode, piped.stderr) == (0, b""), piped
        # The shell must see the new PTY size when a detached pane resizes itself.
        for request, (cols, rows) in [("31;92", (92, 31)), ("0;80", (80, 31)), ("24;0", (80, 24))]:
            send(pane, f"printf '\\033[8;{request}t'")
            wait_for(lambda: rpc("metadata", pane=pane)["meta"]["size"] == [cols, rows])
            send(pane, "stty size > " + shlex.quote(str(temp / "pty-size")))
            wait_for(lambda: (temp / "pty-size").read_text().strip() == f"{rows} {cols}")
        assert rpc("status")["snapshots"] == 0, "Detached output must not extract viewports"
        pid = rpc("status")["pid"]
        before = cpu_ticks(pid)
        time.sleep(1.1)
        idle_ticks = cpu_ticks(pid) - before
        assert idle_ticks <= 2, f"Idle daemon used {idle_ticks} scheduler ticks"

        attach()
        stream.send("subscribe", panes=[pane])
        header, cells = screen(pane)
        assert header["rows"] == list(range(header.get("frame")["rows"])), header
        assert row_starts_with(header, cells, 0, "HEADLESS_READY"), header
        # Selection commands and Copy share the frontend's ordered stream.
        # A missing selection must produce an error, never an empty copy packet.
        for selected in (False, True, False):
            if selected:
                stream.send("select", pane=pane, start=[0, 0], end=[4, 0])
            else:
                stream.send("clear-selection", pane=pane)
            stream.send("copy", pane=pane)
            reply = copy_reply(lambda header: header.get("event_type") == "clipboard" or header.get("error") is not None)
            if selected:
                assert clipboard_value(reply) == dict(destination="clipboard", content=dict(text="HEADL")) and reply.get("error") is None, reply
            else:
                assert reply.get("error") == "Select terminal text to copy it" and clipboard_value(reply) is None, reply
        # Selected whitespace is still a selection and may copy an empty string.
        stream.send("select", pane=pane, start=[0, 1], end=[0, 1])
        stream.send("copy", pane=pane)
        reply = copy_reply(lambda header: header.get("event_type") == "clipboard" or header.get("error") is not None)
        assert clipboard_value(reply) == dict(destination="clipboard", content=dict(text="")) and reply.get("error") is None, reply
        stream.send("clear-selection", pane=pane)
        while select.select([stream.socket], [], [], 0.1)[0]:
            packet()
        stream.send("input", pane=pane, bytes=list(b"printf '\\033[3;1HROW_DELTA'\r"))
        header, _ = screen(pane, lambda header, cells: row_starts_with(header, cells, 2, "ROW_DELTA"))
        assert header["rows"] == [2], f"Expected one changed row, received {header['rows']}"

        # Unsubscribe before counting hidden work. A late prompt frame from the
        # visible pane must not be mistaken for extraction of the hidden pane.
        stream.send("subscribe", panes=[])
        stream.send("test-hidden-ready", pane=pane)
        copy_reply(lambda header: header.get("error") and "test-hidden-ready" in header.get("error"))
        hidden = rpc("split", pane=pane)["pane"]
        count = rpc("status")["snapshots"]
        send(hidden, "for i in $(seq 1 300); do printf 'hidden %s\\n' \"$i\"; done")
        wait_for(lambda: "hidden 300" in rpc("read", pane=hidden)["text"])
        time.sleep(0.1)
        assert rpc("status")["snapshots"] == count, "Hidden output must not extract a render snapshot"
        stream.send("subscribe", panes=[hidden])
        header, cells = screen(hidden)
        assert len(header["rows"]) == header.get("frame")["rows"], "New subscription must resync every row"
        stream.send("scroll", pane=hidden, delta=-10000, bottom=False)
        header, cells = screen(hidden, lambda header, cells: len(header["rows"]) > 0)
        text = "".join(cell[0] for cell in cells)
        assert "hidden 1" in text, "Daemon must retain scrollback while hidden"
        assert header.get("frame")["scrollback"]["offset"] == 0
        assert header.get("frame")["scrollback"]["total"] > header.get("frame")["rows"]
        stream.send("scroll-to", pane=hidden, row=12, serial=42)
        header, cells = screen(hidden, lambda header, cells: header["scroll_serial"] == 42)
        assert header.get("frame")["scrollback"]["offset"] == 12
        stream.close()
        stream = None
        wait_for(lambda: not rpc("status")["local_clients"])

        # Raw terminal status query must receive a reply without a frontend.
        reply_file = temp / "reply"
        program = temp / "query.py"
        program.write_text("import os, tty, select\ntty.setraw(0)\nos.write(1,b'\\x1b[6n')\nassert select.select([0],[],[],3)[0]\nreply=os.read(0,128)\nopen(" + repr(str(reply_file)) + ", 'wb').write(reply)\n")
        send(pane, "python3 " + shlex.quote(str(program)) + "; stty sane -echo")
        wait_for(reply_file.exists)
        assert reply_file.read_bytes().startswith(b"\x1b[") and reply_file.read_bytes().endswith(b"R")

        if args.native:
            def start_app():
                process = subprocess.Popen([str(cargo_binary("gmux-gtk"))], env=env, stdout=log, stderr=log)
                wait_for(lambda: (temp / "socket.ui").exists() and rpc("status")["local_clients"])
                wait_for(lambda: rpc("renderer-info")["gtk"])
                wait_for(lambda: rpc("list")["tabs"])
                listed = rpc("list")
                identity = rpc("_hello")["daemon"]
                assert listed["daemon"] == identity
                assert listed["tabs"][0]["reference"] == dict(daemon=identity, id=first["tab"])
                assert listed["tabs"][0]["panes"][0]["reference"] == dict(daemon=identity, id=pane)
                return process

            app = start_app()
            shell_pid = temp / "shell.pid"
            progress = temp / "background-progress"
            send(pane, f"echo $$ > {shlex.quote(str(shell_pid))}; sleep 0.6; printf 'BACKGROUND_CONTINUED\\n'; echo done > {shlex.quote(str(progress))}")
            original_pid = wait_for(lambda: shell_pid.read_text().strip())
            # This calls the same close-request path as the titlebar button.
            rpc("detach")
            assert app.wait(timeout=8) == 0
            app = None
            wait_for(lambda: not rpc("status")["local_clients"])
            wait_for(progress.exists)
            assert rpc("status")["pid"] == pid
            assert "BACKGROUND_CONTINUED" in rpc("read", pane=pane)["text"]
            app = start_app()
            assert [p["id"] for p in rpc("list")["tabs"][0]["panes"]] == [pane, hidden]
            reattached_pid = temp / "reattached-shell.pid"
            send(pane, f"echo $$ > {shlex.quote(str(reattached_pid))}")
            reopened_pid = wait_for(lambda: reattached_pid.read_text().strip(),
                                    message="The reopened frontend did not get a fresh shell PID")
            assert reopened_pid == original_pid, "Reopen must reconnect to the same shell"
            rpc("screenshot", path=str(artifacts / "daemon-reattached.png"))
            # A frontend crash also leaves sessions running.
            app.kill()
            app.wait(timeout=8)
            app = None
            wait_for(lambda: not rpc("status")["local_clients"])
            assert Path(env["GMUX_SOCKET"] + ".ui").exists(), "Exercise a stale frontend socket"
            cli("send", "printf 'AFTER_FRONTEND_CRASH\\n'", "--pane", pane, "--enter")
            wait_for(lambda: "AFTER_FRONTEND_CRASH" in rpc("read", pane=pane)["text"])
            app = start_app()
            running_pid = temp / "running.pid"
            send(hidden, f"sleep 30 & echo $! > {shlex.quote(str(running_pid))}; fg")
            wait_for(running_pid.exists)
            command_pid = running_pid.read_text().strip()
            refused = subprocess.run([str(cargo_binary("gmux")), "stop"], env=env, capture_output=True, text=True, timeout=10)
            assert refused.returncode == 1 and f"Pane {hidden} is busy" in refused.stderr, refused
            assert rpc("status")["pid"] == pid
            # The calling pane does not count, but others still do.
            inherited = dict(item.split("=", 1) for item in
                             Path(f"/proc/{command_pid}/environ").read_text().split("\0") if "=" in item)
            identity = rpc("status")["daemon"]
            assert (inherited["GMUX_PANE"], inherited["GMUX_DAEMON"]) == (str(hidden), identity)
            # A pane of another daemon can have the same ID.
            for own, owner, code in ((pane, identity, 1), (hidden, "0" * 32, 1), (hidden, identity, 0)):
                inside = dict(env, GMUX_PANE=str(own), GMUX_DAEMON=owner)
                stopped = subprocess.run([str(cargo_binary("gmux")), "stop"], env=inside, capture_output=True, text=True, timeout=15)
                assert stopped.returncode == code, stopped
            assert daemon.wait(timeout=8) == 0
            daemon = None
            assert app.poll() is None, "Stopping execution must leave the client open"
            wait_for(lambda: rpc("renderer-info")["gtk"])
            wait_for(lambda: rpc("status")["pid"] != pid and rpc("status")["local_clients"])
            rpc("detach")
            assert app.wait(timeout=8) == 0
            app = None
            cli("stop")
            wait_for(lambda: not Path(f"/proc/{command_pid}").exists())
            wait_for(lambda: not Path(f"/proc/{original_pid}").exists())
        else:
            assert cli("stop", text=True) == "Stopped the daemon\n"
            assert daemon.wait(timeout=8) == 0
            daemon = None
        assert not (temp / "socket").exists() and not (temp / "socket.stream").exists()

        # Stopping the backend preserves the layout, then starts fresh shells.
        session_path = temp / "config/gmux/execution.json"
        saved = json.loads(session_path.read_text())
        identity = json.loads((temp / "config/gmux/daemon-id.json").read_text())["daemon"]
        saved["tabs"].append(dict(id=999997, created_at=1, name="Restored", custom_name=True,
            layout={"Pane":999998}, directories={"999998":str(root)}))
        saved_bytes = json.dumps(saved).encode()
        session_path.write_bytes(saved_bytes)
        daemon = start_daemon()
        restored = rpc("list")
        assert {t["id"]: t["created_at"] for t in restored["tabs"]} == {
            t["id"]: t["created_at"] for t in saved["tabs"]
        }, "Daemon restart must retain creation times"
        assert [p["id"] for p in restored["tabs"][0]["panes"]] == [pane, hidden]
        assert session_path.read_bytes() == saved_bytes, "Loading must not rewrite execution state"
        assert rpc("_hello")["daemon"] == identity, "Daemon identity must survive restart"
        attach()
        stream.send("subscribe", panes=[hidden])
        screen(hidden)
        stream.send("scroll-to", pane=hidden, row=0, serial=99)
        header, cells = screen(hidden, lambda header, cells: header["scroll_serial"] == 99)
        text = "".join(cell[0] for cell in cells)
        assert "hidden 1" in text, "Daemon restart must restore primary-screen history"
        stream.send("scroll", pane=hidden, delta=0, bottom=True)
        screen(hidden, lambda header, cells: header.get("frame")["scrollback"]["offset"] > 0)
        stream.close()
        stream = None
        restored_split = rpc("split", pane=pane)["pane"]
        assert restored_split > 999998, "New pane IDs must exceed every restored tab and pane ID"
        rpc("close", pane=restored_split)
        rpc("send", pane=pane, text="printf 'RESTORED_FOCUS_READY\\n'", paste=True, enter=True)
        wait_for(lambda: "RESTORED_FOCUS_READY" in rpc("read", pane=pane)["text"])
        daemon.terminate()
        assert daemon.wait(timeout=8) == 0
        daemon = None
        assert not (temp / "socket").exists(), "SIGTERM must clean up the socket"

        print(f"PASS: headless PTYs, {idle_ticks} idle CPU ticks, one-row packets, ordered copy with absent and blank selections, hidden-pane parsing without snapshots, subscription resync, retained scrollback, terminal replies, clean Stop/SIGTERM, and layout restore" + (", native close/reopen with identical shell PID, continued commands, frontend crash recovery, and an open client after daemon Stop" if args.native else ""))
    finally:
        if stream:
            stream.close()
        if app and app.poll() is None:
            app.terminate()
            app.wait(timeout=8)
        if daemon and daemon.poll() is None:
            daemon.terminate()
            daemon.wait(timeout=8)
        log.close()
