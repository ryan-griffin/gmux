#!/usr/bin/env python3
"""Check direct remote clients, authentication, saved destinations, and daemon isolation."""
from contextlib import closing, contextmanager
import json
import os
from pathlib import Path
import secrets
import shlex
import signal
import socket
import subprocess
import time

from cargo_test_support import cargo_binary
from stream_test_support import clipboard_value, Client, PROTOCOL_VERSION
from test_support import AppFixture, directory_value, scenario, wait_for, rpc

binary = cargo_binary("gmux")
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)


def command(fixture, *args, check=True):
    output = [] if "read" in args else ["--json"]
    result = subprocess.run([str(binary), *output, *map(str, args)], env=fixture.env,
                            text=True, capture_output=True, timeout=15)
    assert (result.returncode == 0) == check, result.stderr or result.stdout
    if not check:
        return result.stderr
    if "read" in args:
        return {"text": result.stdout}
    return json.loads(result.stdout)


def handshake(address, **params):
    connection = socket.create_connection(("127.0.0.1", int(address.rsplit(":", 1)[1])), 6)
    connection.settimeout(6)
    reader = connection.makefile("rb")
    connection.sendall((json.dumps(dict(version=PROTOCOL_VERSION, channel="control", **params)) + "\n").encode())
    return connection, reader, json.loads(reader.readline())


def no_local_daemon(fixture):
    assert not Path(fixture.env["GMUX_SOCKET"]).exists()
    for name in ("daemon-id.json", "execution.json", "remote-access.json", "daemon.log"):
        assert not (fixture.config / name).exists(), name


with (artifacts / "remote-smoke.log").open("w") as log, \
        AppFixture(prefix="gmux-server-") as server, \
        AppFixture(prefix="gmux-client-") as client, \
        AppFixture(prefix="gmux-other-") as other, \
        AppFixture(prefix="gmux-settings-") as settings:
    token = secrets.token_hex(32)
    token_file = server.path / "token"
    token_file.write_text(token + "\n")
    token_file.chmod(0o600)
    with scenario("connection and remote access settings work without local execution"):
        listing = command(client, "connection", "list")
        assert listing["local"]["daemon"] is None and listing["running"] is False
        assert listing["remotes"] == []
        assert command(client, "rpc", json.dumps(dict(method="local-daemon-stop")))["ok"]
        hostname = listing["hostname"]
        command(client, "connection", "edit", "local", "--name", "desktop")
        assert command(client, "connection", "list")["local"]["name"] == "desktop"
        assert "cannot be removed" in command(client, "connection", "remove", "desktop", check=False)
        assert "cannot be removed" in command(client, "connection", "remove", "local", check=False)
        for flags in (("--address", "127.0.0.1:1"), ("--auth", "none")):
            assert "gmux remote-access" in command(client, "connection", "edit", "local", *flags, check=False)
        assert "required" in command(client, "connection", "edit", "local", check=False)
        command(client, "connection", "edit", "desktop", "--use-hostname")
        assert command(client, "connection", "list")["local"]["name"] == hostname
        no_local_daemon(client)

        assert command(settings, "connection", "list")["running"] is False
        assert "required" in command(settings, "remote-access", "on", check=False)
        command(settings, "remote-access", "--listen-address", "127.0.0.1")
        assert command(settings, "connection", "list")["remote_access"]["listen_address"] == "127.0.0.1:7331"
        command(settings, "rpc", json.dumps(dict(method="remote-access-set", remote_access=dict(
            enabled=False, listen_address="::1", authentication=dict(mode="none")))))
        assert command(settings, "connection", "list")["remote_access"]["listen_address"] == "[::1]:7331"
        command(settings, "remote-access", "--listen-address", "127.0.0.1:0")
        assert command(settings, "connection", "list")["remote_access"]["enabled"] is False
        # Incoming settings do not depend on the outgoing connection catalog.
        (settings.config / "connections.json").write_text("broken client settings")
        command(settings, "remote-access", "on", "--listen-address", "127.0.0.1:0", "--auth", "token", "--token-file", token_file)
        status = command(settings, "rpc", json.dumps({"method":"remote-access-get"}))
        assert status["remote_access"]["enabled"] and status["running"] is False
        assert status["bound_address"] is None
        command(settings, "remote-access", "off")
        status = command(settings, "rpc", json.dumps({"method":"remote-access-get"}))
        assert status["remote_access"]["enabled"] is False
        assert status["remote_access"]["listen_address"] == "127.0.0.1:0"
        assert status["remote_access"]["authentication"]["mode"] == "token"
        assert (settings.config / "connections.json").read_text() == "broken client settings"
        assert not Path(settings.env["GMUX_SOCKET"]).exists()
        assert not (settings.config / "daemon-id.json").exists()
        assert not (settings.config / "execution.json").exists()

    with scenario("serving uses saved incoming settings with explicit authentication"):
        command(server, "remote-access", "on", "--listen-address", "127.0.0.1:0",
                "--auth", "token", "--token-file", token_file)
        process = server.start(binary, "serve", stdout=log, stderr=log)
        address = wait_for(lambda: server.rpc("status")["bound_address"])
        identity = server.rpc("_hello")["daemon"]
        command(other, "remote-access", "on", "--listen-address", "127.0.0.1:0", "--auth", "none")
        other_process = other.start(binary, "serve", stdout=log, stderr=log)
        other_address = wait_for(lambda: other.rpc("status")["bound_address"])
        other_identity = other.rpc("_hello")["daemon"]

    with scenario("failed local edits preserve both connection names and incoming settings"):
        before = command(server, "connection", "list")
        catalog_path = server.config / "connections.json"
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1", 0))
            occupied.listen()
            address_in_use = f"127.0.0.1:{occupied.getsockname()[1]}"
            error = server.rpc("connection-edit", connection="local", name="must-not-save",
                               remote_access=dict(listen_address=address_in_use), check=False)["error"]
            assert "Address already in use" in error
        after = command(server, "connection", "list")
        assert after["local"]["name"] == before["local"]["name"]
        assert after["remote_access"] == before["remote_access"]
        assert not catalog_path.exists()
        assert "Connection name" in server.rpc("connection-edit", connection="local", name="bad name",
                                               remote_access=dict(enabled=False), check=False)["error"]
        assert command(server, "connection", "list")["remote_access"] == before["remote_access"]

    with scenario("remote daemons expose only authenticated execution"):
        for supplied in (None, secrets.token_hex(32)):
            connection, reader, reply = handshake(address, token=supplied)
            assert reply == {"error": "Authentication failed"}, reply
            assert reader.read(1) == b""
            reader.close()
            connection.close()
        connection, reader, reply = handshake(address, token=token, daemon=other_identity)
        assert reply == {"error": "Remote connection identity changed"}, reply
        reader.close()
        connection.close()
        connection, reader, reply = handshake(address, token=token)
        assert reply["daemon"] == identity
        for request in (dict(method="workspace-add", name="No"), dict(method="connection-list"),
                        dict(method="remote-access-get"), dict(method="_connection-call", connection="No", request=dict(method="state")),
                        dict(method="send", text="No")):
            connection.sendall((json.dumps(request) + "\n").encode())
            assert "error" in json.loads(reader.readline()), request
        connection.sendall(b'{"method":"state"}\n')
        state = json.loads(reader.readline())
        assert state["daemon"] == identity
        reader.close()
        connection.close()
        for method in ("connection-list", "connection-add", "_connection-call", "workspace-add"):
            assert "error" in rpc(server.env["GMUX_SOCKET"], method, client=False, check=False)

    with scenario("saved connections run CLI commands without a local daemon"):
        command(client, "connection", "add", address, "--name", "server", "--auth", "token", "--token-file", token_file)
        own = command(client, "--connection", "server", "new", "--name", "Remote job", "--directory", "/tmp")
        pane = own["pane"]
        assert own["daemon"] == identity
        assert command(client, "--connection", "server", "list")["tabs"][0]["id"] == own["tab"]
        assert command(client, "--connection", "server", "status")["daemon"] == identity
        assert command(client, "status", "--connection", "server")["daemon"] == identity
        assert "Only the local" in command(client, "connection", "edit", "server", "--use-hostname", check=False)
        assert "omit --connection" in command(client, "--connection", "server", "remote-access", "off", check=False)
        # The calling shell's tab ID is local, so it cannot select a remote tab.
        inherited = subprocess.run([str(binary), "--connection", "server", "rename", "Wrong"], capture_output=True,
                                   env=dict(client.env, GMUX_TAB=str(own["tab"])), text=True, timeout=15)
        assert inherited.returncode and "explicit --tab" in inherited.stderr, inherited
        command(client, "--connection", "server", "send", "printf '%s%s\\n' DIRECT_CLIENT_ OK", "--pane", pane, "--enter")
        wait_for(lambda: "DIRECT_CLIENT_OK" in command(client, "--connection", "server", "read", "--pane", pane)["text"].splitlines())
        assert "explicit --pane" in command(client, "--connection", "server", "read", check=False)
        assert "absolute" in command(client, "--connection", "server", "new", "--directory", "relative", check=False)
        no_local_daemon(client)
        catalog_path = client.config / "connections.json"
        catalog = json.loads(catalog_path.read_text())
        assert catalog["remotes"][0]["daemon"] == identity
        assert token not in catalog_path.read_text()
        assert catalog_path.stat().st_mode & 0o777 == 0o600
        assert not (server.config / "connections.json").exists()

    with scenario("JSON destination fields fail instead of running a command on the local daemon"), \
            AppFixture(prefix="gmux-local-") as local:
        process = local.start(binary, "serve", stdout=log, stderr=log)
        wait_for(lambda: local.rpc("status")["pid"] == process.pid)
        command(local, "connection", "add", address, "--name", "server", "--auth", "token", "--token-file", token_file)
        tab = local.rpc("new", name="Local")
        before = local.rpc("state")["execution"]
        for request in (dict(method="send", pane=tab["pane"], text="echo DO_NOT_SEND", enter=True),
                        dict(method="split", pane=tab["pane"]), dict(method="new"), dict(method="stop"),
                        dict(method="status"), dict(method="local-daemon-stop"), dict(method="remote-access-get")):
            for selector in ("server", None, 22):
                error = command(local, "rpc", json.dumps(dict(request, connection=selector)), check=False)
                configuration = request["method"] in ("local-daemon-stop", "remote-access-get")
                assert ("omit connection" if configuration else "--connection") in error, error
            assert "window field" in command(local, "rpc", json.dumps(dict(request, window=1)), check=False)
        nested = dict(method="_connection-call", connection="server", request=dict(method="stop", connection="server"))
        assert "--connection" in command(local, "rpc", json.dumps(nested), check=False)
        # The daemon also protects clients that write to its socket.
        assert "connection field" in local.rpc("stop", connection="server", check=False)["error"]
        assert process.poll() is None and local.rpc("state")["execution"] == before
        assert "DO_NOT_SEND" not in local.rpc("read", pane=tab["pane"])["text"]
        assert command(local, "--connection", "server", "rpc", '{"method":"status"}')["daemon"] == identity
        for method in ("connection-edit", "connection-remove"):
            request = json.dumps(dict(method=method, connection="server"))
            assert "omit --connection" in command(local, "--connection", "server", "rpc", request, check=False)
        forwarded = dict(method="_connection-call", connection="server", request=dict(method="status"))
        assert command(local, "rpc", json.dumps(forwarded))["daemon"] == identity

    with scenario("a name shared by this computer and a saved remote selects neither"), \
            AppFixture(prefix="gmux-renamed-") as renamed:
        process = renamed.start(binary, "serve", stdout=log, stderr=log)
        wait_for(lambda: renamed.rpc("status")["pid"] == process.pid)
        command(renamed, "connection", "edit", "local", "--name", "desktop")
        command(renamed, "connection", "add", address, "--name", hostname, "--auth", "token", "--token-file", token_file)
        assert command(renamed, "--connection", hostname, "status")["daemon"] == identity
        # Without its saved name, the local connection takes the hostname.
        path = renamed.config / "connections.json"
        catalog = json.loads(path.read_text())
        del catalog["local_name"]
        path.write_text(json.dumps(catalog))
        saved = path.read_bytes()
        forwarded = dict(method="_connection-call", connection=hostname, request=dict(method="stop"))
        for args in (("--connection", hostname, "stop"), ("--connection", hostname, "new"), ("rpc", json.dumps(forwarded)),
                     ("connection", "edit", hostname, "--name", "wrong"), ("connection", "remove", hostname)):
            error = command(renamed, *args, check=False)
            assert "matches both" in error and "--connection local" in error, error
        edit = dict(method="connection-edit", connection=hostname, name="pinned")
        assert "matches both" in command(renamed, "rpc", json.dumps(edit), check=False)
        assert path.read_bytes() == saved
        assert process.poll() is None and renamed.rpc("list")["tabs"] == []
        assert command(renamed, "--connection", "local", "status")["pid"] == process.pid
        # An editor's daemon identity still selects the remote.
        assert command(renamed, "rpc", json.dumps(dict(edit, daemon=identity)))["daemon"] == identity
        edited = json.loads(path.read_text())
        assert "local_name" not in edited and [r["name"] for r in edited["remotes"]] == ["pinned"]
        path.write_bytes(saved)
        # The rename suggested by the error makes the remote reachable again.
        command(renamed, "connection", "edit", "local", "--name", "desktop")
        assert command(renamed, "--connection", hostname, "status")["daemon"] == identity

    with scenario("connection token files preserve non-UTF-8 Unix paths"), \
            AppFixture(prefix="gmux-raw-client-") as raw_client:
        raw_token_file = raw_client.path / os.fsdecode(b"token-\xff")
        raw_token_file.write_text(token + "\n")
        raw_token_file.chmod(0o600)
        command(raw_client, "connection", "add", address, "--name", "raw-token",
                "--auth", "token", "--token-file", raw_token_file)
        assert command(raw_client, "--connection", "raw-token", "list")["tabs"][0]["id"] == own["tab"]
        catalog = json.loads((raw_client.config / "connections.json").read_text())
        assert catalog["remotes"][0]["authentication"]["file"] == directory_value(raw_token_file)
        with closing(Client(raw_client, own["pane"], connection="raw-token")) as stream:
            stream.until(lambda header: header.get("frame") is not None)

    with scenario("local and remote reads export the same styled history row"):
        command(client, "--connection", "server", "send",
                r"printf '\033c\033[1;31mstyled界\033[0m\n'; printf 'line\n%.0s' {1..60}; echo EXPORT_DONE",
                "--pane", pane, "--enter")
        wait_for(lambda: "EXPORT_DONE" in server.rpc("read", pane=pane)["text"].splitlines())
        for fixture, selector in ((server, ()), (client, ("--connection", "server"))):
            request = dict(method="read", pane=pane, start=0, end=0)
            assert command(fixture, *selector, "rpc", json.dumps(request)) == {"text": "styled界"}
            styled = command(fixture, *selector, "rpc", json.dumps(dict(request, ansi=True)))["text"]
            assert "\x1b[1m" in styled and styled.endswith("styled界\x1b[0m"), repr(styled)
            assert command(fixture, *selector, "read", "--pane", pane, "--start", 0,
                           "--end", 0, "--ansi")["text"] == styled + "\n"

    with scenario("raw send submits input independently of paste and RPC retains JSON text replies"):
        for fixture, selector, label in ((server, (), "local"), (client, ("--connection", "server"), "remote")):
            marker = server.path / f"raw-enter-{label}"
            request = dict(method="send", pane=pane, text=f"printf done > {shlex.quote(str(marker))}", enter=True)
            command(fixture, *selector, "rpc", json.dumps(request))
            wait_for(lambda: marker.exists() and marker.read_text() == "done",
                     message=f"{label} raw input did not honor enter")
            response = command(fixture, *selector, "rpc", json.dumps(dict(method="read", pane=pane)))
            assert isinstance(response["text"], str), response
            # With no attached view, copy returns an empty string, still inside JSON.
            assert command(fixture, *selector, "rpc", json.dumps(dict(method="copy", pane=pane))) == {"text": ""}

    with scenario("local and remote streams preserve keyboard and mouse actions"):
        probe = server.path / "input.py"
        probe.write_text("""import os, sys, termios, tty
from pathlib import Path
flags, output, ready, size = sys.argv[1:]
old = termios.tcgetattr(0)
data = bytearray()
try:
    tty.setraw(0)
    mode = '\\x1b[?1000h\\x1b[?1006h' if flags == 'mouse' else f'\\x1b[?1049h\\x1b[?1h\\x1b[>{flags}u'
    os.write(1, f'{mode}\\x1b]2;{ready}\\x07'.encode())
    while len(data) < int(size):
        data.extend(os.read(0, int(size) - len(data)))
finally:
    os.write(1, b'\\x1b[?1000l\\x1b[?1006l' if flags == 'mouse' else b'\\x1b[<u\\x1b[?1l\\x1b[?1049l')
    termios.tcsetattr(0, termios.TCSANOW, old)
Path(output).write_bytes(data)
""")
        @contextmanager
        def input_probe(remote, mode, expected):
            output = server.path / f"input-{remote}-{mode}"
            stream = Client(client, pane, connection="server") if remote else Client(server, pane)
            try:
                stream.send("paste", text="python3 " + " ".join(map(shlex.quote,
                    map(str, [probe, mode, output, output.name, len(expected)]))), enter=True)
                ready = stream.until(lambda h: h.get("meta", {}).get("title") == output.name)
                assert ready["meta"]["modes"][2] == (mode != "mouse")
                yield stream
                wait_for(output.exists)
                assert output.read_bytes() == expected, (remote, mode, output.read_bytes(), expected)
            finally:
                stream.close()

        for remote in (False, True):
            expected = (b"\x1b[<66;2;2M\x1b[<67;2;2M"
                        b"\x1b[<144;2;2M\x1b[<144;2;2m\x1b[<137;2;2M\x1b[<137;2;2m")
            with input_probe(remote, "mouse", expected) as stream:
                for button, mods in [(6, 0), (7, 0), (8, 2), (9, 4)]:
                    for action in ([0, 1] if button >= 8 else [0]):
                        stream.send("mouse", position=[15, 26], metrics=[10, 20], button=button,
                                    mods=mods, action=action, pressed=button >= 8)

            for flags, expected in [(31, b"\x1b[1;1:1A\x1b[1;1:3A\x1b[97;;97u\x1b[97;1:2;97u\x1b[97;1:2;97u\x1b[97;1:3u"
                                        b"\x1b[57435;5u\x1b[57435;5:2u\x1b[57435;5:2u\x1b[57435;5:3u"
                                        b"\x1b[49:33;130;33u\x1b[49:33;130:2;33u\x1b[49;130:3u!"),
                                    (0, b"\x1bOAaaa!!!")]:
                with input_probe(remote, flags, expected) as stream:
                    for action in ("press", "release"):
                        stream.send("key", name="Up", unshifted=0, mods=0, action=action, text="")
                    for action in ("press", "repeat", "repeat", "release"):
                        stream.send("key", name="a", unshifted=97, mods=0, action=action,
                                    text="" if action == "release" else "a")
                    for name in ("AudioNext", "Back"):
                        for action in ("press", "repeat", "repeat", "release"):
                            stream.send("key", name=name, unshifted=0, mods=2, action=action, text="")
                    for action in ("press", "repeat", "release"):
                        stream.send("key", name="exclam", physical=2, unshifted=49, consumed_mods=1,
                                    mods=33, action=action, text="" if action == "release" else "!")
                    # A trailing byte proves that legacy release emitted nothing.
                    stream.send("input", bytes=[ord("!")])

    with scenario("any client can consume viewport packets and send input over direct TCP"):
        stream = Client(client, pane, connection="server")
        stream.until(lambda header: header.get("frame") is not None)
        assert server.rpc("status")["remote_clients"] == 1
        assert not server.rpc("status")["local_clients"]
        # A sole pane is still not an implicit target for a remote stream.
        for target in ({}, {"pane": None}):
            request = dict(method="paste", text="printf 'MISSING_REMOTE_PANE\\n'", enter=True, **target)
            stream.socket.sendall((json.dumps(request) + "\n").encode())
            rejected = stream.until(lambda header: header.get("error") and "explicit pane" in header.get("error"))
            assert rejected["meta"]["id"] == pane
        stream.send("paste", text="printf '%s%s\\n' VIEWPORT_CLIENT_ OK", clipboard=False, enter=True)
        # The independent protocol client uses the same daemon execution as the CLI.
        wait_for(lambda: "VIEWPORT_CLIENT_OK" in command(client, "--connection", "server", "read", "--pane", pane)["text"].splitlines())
        assert "MISSING_REMOTE_PANE" not in command(client, "--connection", "server", "read", "--pane", pane)["text"]
        paste = "printf '%s%s\\n' HEARTBEAT_ PASTE_OK"
        stream.send("paste-begin", size=len(paste), enter=True)
        stream.send("paste-data", text=paste[:12])
        stream.socket.sendall(b'{"method":"ping"}\n')
        stream.send("paste-data", text=paste[12:])
        stream.send("paste-end")
        stream.output("HEARTBEAT_PASTE_OK")
        assert stream.heartbeats == 1, "A connection heartbeat did not receive its own reply"
        stream.send("paste", text="printf '\\033[3J\\033[2J\\033[H01界éZ\\r\\nabcdef\\r\\n'", enter=True)
        stream.until(lambda h: h.get("frame") is not None and stream.text().startswith("01界éZ"))
        stream.send("select", start=[4, 1], end=[3, 0], mode="rectangle", serial=19)
        selected = stream.until(lambda h: h.get("selection_serial") == 19)
        assert selected["selection"] == dict(start=3, end=stream.frame["cols"] + 4, shape="rectangle"), selected
        stream.send("copy")
        assert clipboard_value(stream.until(lambda h: h.get("event_type") == "clipboard")) == dict(
            destination="clipboard", content=dict(text="界é\nde"))
        stream.close()
        wait_for(lambda: server.rpc("status")["remote_clients"] == 0)
        no_local_daemon(client)

    with scenario("catalog edits are atomic and cannot silently replace a pinned daemon"):
        command(client, "connection", "edit", "local", "--name", "desktop")
        command(client, "connection", "edit", "server", "--name", hostname)
        assert "already in use" in command(client, "connection", "edit", "local", "--use-hostname", check=False)
        command(client, "connection", "edit", hostname, "--name", "server")
        command(client, "connection", "edit", "local", "--use-hostname")
        saved = catalog_path.read_bytes()
        assert "identity changed" in command(client, "connection", "edit", "server", "--address", other_address, "--auth", "none", check=False)
        assert catalog_path.read_bytes() == saved
        command(client, "connection", "edit", "server", "--name", "renamed")
        assert command(client, "--connection", "renamed", "list")["tabs"][0]["id"] == own["tab"]
        assert "does not exist" in command(client, "--connection", "server", "list", check=False)
        command(client, "connection", "remove", "renamed")
        command(client, "connection", "add", other_address, "--name", "renamed", "--auth", "none")
        stale = dict(method="_connection-call", connection="renamed", daemon=identity, request=dict(method="close-tab", tab=own["tab"]))
        assert "identity changed" in command(client, "rpc", json.dumps(stale), check=False)
        saved = catalog_path.read_bytes()
        for method in ("connection-edit", "connection-remove"):
            stale = dict(method=method, connection="renamed", daemon=identity)
            if method == "connection-edit":
                stale["name"] = "stale-editor"
            assert "identity changed" in command(client, "rpc", json.dumps(stale), check=False)
            assert catalog_path.read_bytes() == saved
        # A rename made while a new address is being checked survives.
        moved = "localhost:" + other_address.rsplit(":", 1)[1]
        edit = dict(method="connection-edit", connection="renamed", daemon=other_identity, address=moved)
        os.kill(other_process.pid, signal.SIGSTOP)
        try:
            checking = subprocess.Popen([str(binary), "rpc", json.dumps(edit)], env=client.env,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            time.sleep(.3)
            command(client, "connection", "edit", "renamed", "--name", "moved")
            assert checking.poll() is None
        finally:
            os.kill(other_process.pid, signal.SIGCONT)
        _, error = checking.communicate(timeout=15)
        assert checking.returncode == 0, error
        remote, = command(client, "connection", "list")["remotes"]
        assert (remote["name"], remote["address"]) == ("moved", moved)
        command(client, "connection", "edit", "moved", "--name", "renamed")
        assert server.rpc("list")["tabs"][0]["id"] == own["tab"]
        assert other.rpc("list")["tabs"] == []
        no_local_daemon(client)
        # Renaming and removing are local edits and work while the remote is offline.
        other.rpc("stop")
        assert other_process.wait(timeout=10) == 0
        command(client, "connection", "edit", "renamed", "--name", "offline")
        command(client, "connection", "remove", "offline")
        # A stale remote editor cannot change a local alias that reuses its name.
        command(client, "connection", "edit", "local", "--name", "offline")
        stale = dict(method="connection-edit", connection="offline", daemon=other_identity, name="stale-editor")
        assert "identity changed" in command(client, "rpc", json.dumps(stale), check=False)
        assert command(client, "connection", "list")["local"]["name"] == "offline"
        command(client, "connection", "edit", "local", "--use-hostname")
        assert command(client, "connection", "list")["remotes"] == []
        no_local_daemon(client)

    with scenario("a daemon starts independently of corrupt outgoing client settings"):
        (other.config / "connections.json").write_text("broken client settings")
        other_process = other.start(binary, "serve", stdout=log, stderr=log)
        wait_for(lambda: other.rpc("status")["pid"] == other_process.pid)
        assert command(other, "status")["pid"] == other_process.pid
        assert command(other, "status", "--connection", "local")["pid"] == other_process.pid
        assert command(other, "rpc", json.dumps({"method":"remote-access-get"}))["running"] is True
        assert (other.config / "connections.json").read_text() == "broken client settings"

    with scenario("local remote access persists separately and shuts down existing remote streams"):
        command(client, "connection", "add", address, "--name", "server", "--auth", "token", "--token-file", token_file)
        stream = Client(client, pane, connection="server")
        stream.until(lambda header: header.get("frame") is not None)
        command(server, "remote-access", "off")
        wait_for(lambda: server.rpc("status")["remote_clients"] == 0)
        assert server.rpc("status")["bound_address"] is None
        assert json.loads((server.config / "remote-access.json").read_text())["enabled"] is False
        assert not (server.config / "connections.json").exists()
        stream.close()
        command(server, "remote-access", "on", "--listen-address", "127.0.0.1:0", "--auth", "token", "--token-file", token_file)
        next_address = server.rpc("status")["bound_address"]
        command(client, "connection", "edit", "server", "--address", next_address)
        assert command(client, "--connection", "server", "list")["tabs"][0]["id"] == own["tab"]
        server.rpc("stop")
        assert process.wait(timeout=10) == 0
        process = server.start(binary, "serve", stdout=log, stderr=log)
        next_address = wait_for(lambda: server.rpc("status")["bound_address"])
        assert server.rpc("_hello")["daemon"] == identity
        command(client, "connection", "edit", "server", "--address", next_address)
        assert command(client, "--connection", "server", "list")["tabs"][0]["id"] == own["tab"]
        no_local_daemon(client)

print("Remote smoke test passed")
