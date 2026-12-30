#!/usr/bin/env python3
"""Check detached startup, duplicate rejection, saved settings, and startup errors."""
import json
import fcntl
import os
from pathlib import Path
import resource
import shutil
import socket
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing

from cargo_test_support import cargo_binary
from daemon_test_support import stop_daemon
from stream_test_support import Client
from test_support import AppFixture, scenario, wait_for

binary = cargo_binary("gmux")
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)


def launch(fixture, *args, status=0, background=True, timeout=12):
    mode = ("--background",) if background else ()
    process = fixture.start(binary, "serve", *mode, *args,
                            cwd=fixture.path, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    # A detached daemon must close the launcher's pipes.
    stdout, stderr = process.communicate(timeout=timeout)
    assert process.returncode == status, (mode, args, process.returncode, stdout, stderr)
    return process.pid, stderr


def incoming(fixture, *args):
    result = subprocess.run([str(binary), "--json", "connection", "edit", "local", *map(str, args)],
                            env=fixture.env, cwd=fixture.path, capture_output=True, text=True, timeout=12)
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


with AppFixture() as fixture, scenario("stream startup preserves a live listener and recovers stale sockets"):
    path = fixture.env["GMUX_SOCKET"]
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(path + ".stream")
        listener.listen(0)
        _, error = launch(fixture, status=1, background=False)
        assert "already listening" in error and not Path(path).exists(), error
        # The first probe filled the backlog.
        _, error = launch(fixture, status=1, background=False, timeout=3)
        assert "already listening" in error and not Path(path).exists(), error
        listener.accept()[0].close()
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(path + ".stream")
    launch(fixture)
    stop_daemon(path)
    assert not Path(path + ".stream").exists()


with AppFixture() as fixture, scenario("shutdown preserves replaced control and stream paths"):
    daemon = fixture.start(binary, "serve")
    wait_for(lambda: fixture.rpc("status")["pid"] == daemon.pid)
    control = Path(fixture.env["GMUX_SOCKET"])
    stream = Path(str(control) + ".stream")
    for path in (control, stream):
        path.rename(str(path) + ".old")
    control.write_text("replacement")
    with socket.socket(socket.AF_UNIX) as replacement:
        replacement.bind(str(stream))
        daemon.terminate()
        assert daemon.wait(timeout=5) == 0
        assert control.read_text() == "replacement" and stream.is_socket()
    control.unlink()


with AppFixture() as fixture, scenario("running out of descriptors delays new clients without stopping the daemon"):
    daemon = fixture.start(binary, "serve")
    wait_for(lambda: fixture.rpc("status")["pid"] == daemon.pid)
    pane = fixture.rpc("new")["pane"]
    used = {int(name) for name in os.listdir(f"/proc/{daemon.pid}/fd")}
    available = min(set(range(len(used) + 1)) - used)
    limits = resource.prlimit(daemon.pid, resource.RLIMIT_NOFILE)
    resource.prlimit(daemon.pid, resource.RLIMIT_NOFILE, (available, limits[1]))
    with socket.socket(socket.AF_UNIX) as peer, socket.socket(socket.AF_UNIX) as stream:
        peer.settimeout(5)
        peer.connect(fixture.env["GMUX_SOCKET"])
        peer.sendall(b'{"method":"status"}\n')
        stream.connect(fixture.env["GMUX_SOCKET"] + ".stream")
        time.sleep(0.2)
        assert daemon.poll() is None, "Running out of descriptors stopped the daemon"
        resource.prlimit(daemon.pid, resource.RLIMIT_NOFILE, limits)
        assert json.loads(peer.makefile().readline())["pid"] == daemon.pid
    with closing(Client(fixture, pane)):
        assert fixture.rpc("status")["pid"] == daemon.pid


with AppFixture(shell_script="#!/bin/sh\ngmux status --json > status.json && exec sleep 20\n") as fixture, scenario("pane CLI resolves relative daemon socket"):
    deep = fixture.path / ("d" * 110)
    deep.mkdir()
    socket_name = "s" * 99
    client_env = dict(fixture.env, GMUX_SOCKET=str(deep / socket_name))
    daemon = subprocess.Popen([binary, "serve"], cwd=deep, env=dict(fixture.env, GMUX_SOCKET=socket_name))
    fixture.processes.append(daemon)

    def request(method, **params):
        result = subprocess.run([binary, "rpc", json.dumps(dict(method=method, **params))],
                                env=client_env, capture_output=True, text=True, timeout=5)
        assert result.returncode == 0, result.stderr
        return json.loads(result.stdout)

    wait_for(lambda: (deep / (socket_name + ".stream")).is_socket())
    assert request("status")["pid"] == daemon.pid
    request("new", directory=str(fixture.config))
    wait_for(lambda: (fixture.config / "status.json").stat().st_size)
    assert json.loads((fixture.config / "status.json").read_text())["pid"] == daemon.pid
    assert request("stop")["ok"]
    daemon.wait(timeout=5)


with AppFixture() as fixture, scenario("only the gmux directory needs to be writable"):
    fixture.config.parent.chmod(0o555)
    try:
        incoming(fixture, "--listen-address", "127.0.0.1:0")
        launch(fixture)
        assert fixture.rpc("remote-access-get")["remote_access"]["listen_address"] == "127.0.0.1:0"
    finally:
        fixture.config.parent.chmod(0o755)


with AppFixture() as fixture:
    with scenario("a socket alias attaches while the daemon is still restoring"):
        alias = str(fixture.path / "alias")
        for suffix in ("", ".stream"):
            Path(alias + suffix).symlink_to(fixture.env["GMUX_SOCKET"] + suffix)
        with (fixture.config / ".daemon-id.json.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            fixture.start(binary, "serve")
            wait_for(lambda: Path(alias + ".stream").is_socket())
            hardlink = str(fixture.path / "hardlink")
            for suffix in ("", ".stream"):
                os.link(fixture.env["GMUX_SOCKET"] + suffix, hardlink + suffix)
            Path(fixture.env["GMUX_SOCKET"] + ".lock").unlink()
            wrong = subprocess.run([binary, "rpc", '{"method":"local-daemon-start"}'],
                                   env=dict(fixture.env, GMUX_SOCKET=alias + ".stream"),
                                   capture_output=True, timeout=3)
            assert wrong.returncode == 3, wrong
            with ExitStack() as connections:
                # Fill the control queue so aliases must also survive a rejected start.
                for _ in range(32):
                    peer = connections.enter_context(socket.socket(socket.AF_UNIX))
                    peer.connect(hardlink)
                    peer.sendall(b'{"method":"_hello"}\n')
                clients = [subprocess.Popen([binary, "rpc", '{"method":"local-daemon-start"}'],
                                            env=dict(fixture.env, GMUX_SOCKET=control),
                                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                           for control in (alias, hardlink, fixture.env["GMUX_SOCKET"])]
                fixture.processes.extend(clients)
                time.sleep(.65)
        for attach in clients:
            stdout, stderr = attach.communicate(timeout=3)
            assert attach.returncode == 0, (stdout, stderr)

    with scenario("replacing the state directory cannot redirect a live daemon's saves"):
        fixture.rpc("new", name="original")
        moved = fixture.path / "moved"
        fixture.config.rename(moved)
        shutil.copytree(moved, fixture.config)
        restored = (fixture.config / "execution.json").read_bytes()
        result = subprocess.run([binary, "serve", "--background"], timeout=3, capture_output=True,
                                env=dict(fixture.env, GMUX_SOCKET=str(fixture.path / "other")))
        assert result.returncode == 3, result
        fixture.rpc("new", name="after-move")
        stop_daemon(fixture.env["GMUX_SOCKET"])
        assert b"after-move" in (moved / "execution.json").read_bytes()
        assert (fixture.config / "execution.json").read_bytes() == restored
        launch(fixture)
        assert len(fixture.rpc("list")["tabs"]) == 1


with AppFixture(env={"DISPLAY": "", "WAYLAND_DISPLAY": ""}) as fixture, AppFixture() as client:
    with scenario("serve accepts launch options and rejects connection configuration flags"):
        for args in (("--listen-address", "127.0.0.1:0"), ("--auth", "none"), ("--token-file", "token")):
            _, error = launch(fixture, *args, status=2)
            assert "unexpected argument" in error, error
        assert not Path(fixture.env["GMUX_SOCKET"]).exists()

    with scenario("background serve returns with a ready daemon detached from its launcher"):
        launcher, _ = launch(fixture)
        info = fixture.rpc("status")
        pid = info["pid"]
        assert pid != launcher
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        assert int(fields[2]) == int(fields[3]) == pid, "Daemon is not its own process group and session"
        for descriptor in (0, 1):
            assert Path(f"/proc/{pid}/fd/{descriptor}").readlink() == Path("/dev/null")
        log = fixture.config / "daemon.log"
        assert Path(f"/proc/{pid}/fd/2").readlink() == log
        assert log.stat().st_mode & 0o777 == 0o600
        tab = subprocess.check_output([str(binary), "--json", "new", "--name", "Background job"], env=fixture.env, text=True)
        tab = json.loads(tab)
        assert fixture.rpc("list")["tabs"][0]["id"] == tab["tab"]

    with scenario("duplicate starts fail and concurrent starts produce exactly one successful launcher"):
        for background in (False, True):
            _, error = launch(fixture, status=3, background=background)
            assert "already running or starting" in error and "connection edit local" in error, error
            assert fixture.rpc("status")["pid"] == pid
            assert fixture.rpc("list")["tabs"][0]["id"] == tab["tab"]
        stop_daemon(fixture.env["GMUX_SOCKET"])
        children = [fixture.start(binary, "serve", "--background", stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True) for _ in range(4)]
        successes = 0
        for child in children:
            stdout, stderr = child.communicate(timeout=12)
            if child.returncode == 0:
                successes += 1
            else:
                assert child.returncode == 3 and "already running or starting" in stderr, (stdout, stderr)
        assert successes == 1, successes
        restarted = fixture.rpc("status")
        assert restarted["pid"] != pid
        assert restarted["daemon"] == info["daemon"]
        assert len(fixture.rpc("list")["tabs"]) == 1

    other_socket = str(fixture.config / ".daemon")
    alternate_env = dict(XDG_CONFIG_HOME=fixture.env["XDG_CONFIG_HOME"], GMUX_SOCKET=other_socket)
    with scenario("a second socket cannot claim live state or edit it as offline"), \
            AppFixture(env=alternate_env) as alternate:
        before = (fixture.config / "execution.json").read_bytes()
        with socket.socket(socket.AF_UNIX) as stale:
            stale.bind(other_socket + ".stream")
        os.mkfifo(other_socket + ".lock")
        for background in (False, True):
            _, error = launch(alternate, status=3, background=background, timeout=3)
            assert "already running or starting" in error, error
        acquire = subprocess.run([binary, "rpc", '{"method":"local-daemon-start"}'],
                                 env=alternate.env, capture_output=True, text=True, timeout=3)
        assert acquire.returncode == 3 and "already running or starting" in acquire.stderr, acquire
        edit = subprocess.run([binary, "connection", "edit", "local", "--listen-address", "127.0.0.1:0"],
                              env=alternate.env, capture_output=True, text=True, timeout=3)
        assert edit.returncode == 1 and "GMUX_SOCKET" in edit.stderr, edit
        assert not (fixture.config / "remote-access.json").exists()
        Path(other_socket + ".lock").unlink()
        assert not Path(other_socket).exists()
        assert Path(other_socket + ".stream").is_socket(), "Rejected startup removed the stale stream"
        assert fixture.rpc("status")["pid"] == restarted["pid"]
        assert (fixture.config / "execution.json").read_bytes() == before

    with scenario("a stream socket cannot hide a state conflict during the control handshake"):
        stream = fixture.env["GMUX_SOCKET"] + ".stream"
        with Path(stream + ".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            env = dict(fixture.env, GMUX_SOCKET=stream)
            start, attach = [subprocess.Popen([binary, *args], env=env, stderr=subprocess.PIPE, text=True)
                             for args in (("serve", "--background"), ("rpc", '{"method":"local-daemon-start"}'))]
            fixture.processes.extend((start, attach))
            stdout, stderr = start.communicate(timeout=3)
            assert start.returncode == 3 and "already running or starting" in stderr, (stdout, stderr)
            time.sleep(.5)
            assert attach.poll() is None, "Attach gave up during startup"
        stdout, stderr = attach.communicate(timeout=3)
        assert attach.returncode == 3 and "already running or starting" in stderr, (stdout, stderr)
        assert fixture.rpc("status")["pid"] == restarted["pid"]

    with scenario("stop waits for shutdown so another socket can immediately restart execution"):
        stopped = subprocess.run([str(binary), "--json", "stop"], env=fixture.env,
                                 capture_output=True, text=True, timeout=12, check=True)
        assert json.loads(stopped.stdout)["ok"]
        assert not Path(fixture.env["GMUX_SOCKET"]).exists()
        fixture.env["GMUX_SOCKET"] = other_socket
        launch(fixture)
        assert fixture.rpc("status")["daemon"] == info["daemon"]
        restored = fixture.rpc("list")["tabs"][0]
        assert restored["id"] == tab["tab"] and restored["panes"][0]["id"] == tab["pane"]

    with scenario("serve rejects a held startup lock before a control socket exists"):
        stop_daemon(fixture.env["GMUX_SOCKET"])
        with Path(fixture.env["GMUX_SOCKET"] + ".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for background in (False, True):
                _, error = launch(fixture, status=3, background=background, timeout=3)
                assert "already running or starting" in error, error
            assert not Path(fixture.env["GMUX_SOCKET"]).exists()
        launch(fixture)
        assert fixture.rpc("status")["daemon"] == info["daemon"]

    with scenario("GTK's launcher waits for startup races and attaches to the same daemon"):
        stop_daemon(fixture.env["GMUX_SOCKET"])
        with Path(fixture.env["GMUX_SOCKET"] + ".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            children = [fixture.start(binary, "rpc", '{"method":"local-daemon-start"}',
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                        for _ in range(2)]
            time.sleep(.3)
            assert all(child.poll() is None for child in children), "Attach gave up during startup"
        for child in children:
            stdout, stderr = child.communicate(timeout=12)
            assert child.returncode == 0, (stdout, stderr)
        running = fixture.rpc("status")["pid"]
        attached = subprocess.run([str(binary), "rpc", '{"method":"local-daemon-start"}'],
                                  env=fixture.env, capture_output=True, text=True, timeout=12)
        assert attached.returncode == 0, attached.stderr
        assert fixture.rpc("status")["pid"] == running

    with scenario("background serve uses saved incoming settings and token paths"):
        stop_daemon(fixture.env["GMUX_SOCKET"])
        token = fixture.path / "token"
        token.write_text("a" * 64 + "\n")
        incoming(fixture, "--remote-access", "true", "--listen-address", "127.0.0.1:0",
                 "--auth", "token", "--token-file", "token")
        launch(fixture)
        address = fixture.rpc("status")["bound_address"]
        subprocess.run([str(binary), "connection", "add", address, "--name", "server", "--auth", "token",
                        "--token-file", str(token)], env=client.env,
                       capture_output=True, text=True, timeout=12, check=True)
        result = subprocess.run([str(binary), "--json", "--connection", "server", "list"], env=client.env,
                                capture_output=True, text=True, timeout=12, check=True)
        assert json.loads(result.stdout)["daemon"] == info["daemon"]
        assert len(json.loads(result.stdout)["tabs"]) == 1
        assert not Path(client.env["GMUX_SOCKET"]).exists()

    with scenario("saved listener failures leave local execution available for live correction"):
        stop_daemon(fixture.env["GMUX_SOCKET"])
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1", 0))
            occupied.listen()
            address = f"127.0.0.1:{occupied.getsockname()[1]}"
            incoming(fixture, "--remote-access", "true", "--listen-address", address, "--auth", "none")
            launch(fixture)
            status = subprocess.run([str(binary), "--json", "connection", "list"], env=fixture.env,
                                    capture_output=True, text=True, timeout=12, check=True)
            assert "Address already in use" in json.loads(status.stdout)["remote_access_error"], status.stdout
            assert fixture.rpc("status")["bound_address"] is None
        running = fixture.rpc("status")["pid"]
        incoming(fixture, "--listen-address", "127.0.0.1:0")
        assert fixture.rpc("status")["pid"] == running
        assert fixture.rpc("status")["bound_address"]

    with scenario("remote access saves leave status and terminal streams responsive under a held file lock"):
        pane = fixture.rpc("list")["tabs"][0]["panes"][0]["id"]
        stream = Client(fixture, pane)
        stream.until(lambda header: header.get("frame") is not None)
        current = fixture.rpc("remote-access-get")
        settings = dict(current["remote_access"], enabled=False)
        latencies = []
        with ThreadPoolExecutor() as pool, (fixture.config / ".remote-access.json.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            pending = pool.submit(fixture.rpc, "remote-access-set", remote_access=settings)
            try:
                time.sleep(.1)
                assert not pending.done(), "The update bypassed the settings writer lock"
                for _ in range(5):
                    started = time.monotonic()
                    assert fixture.rpc("status", timeout=1)["pid"] == running
                    assert fixture.rpc("remote-access-get", timeout=1) == current
                    latencies.append((time.monotonic() - started) * 1000)
                started = time.monotonic()
                stream.send("paste", text="printf '\\nSETTINGS_LOCK_INPUT_OK\\n'", enter=True)
                stream.output("SETTINGS_LOCK_INPUT_OK")
                viewport_ms = (time.monotonic() - started) * 1000
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
                stream.close()
            assert pending.result(timeout=5)["ok"]
        assert fixture.rpc("status")["bound_address"] is None
        (artifacts / "remote-access-responsiveness.json").write_text(json.dumps(dict(
            status_and_settings_ms=latencies, viewport_input_ms=viewport_ms), indent=2) + "\n")

    with scenario("concurrent edits of different incoming settings both take effect"):
        for running in (True, False):
            incoming(fixture, "--remote-access", "true", "--listen-address", "127.0.0.1:0", "--auth", "none")
            if not running:
                stop_daemon(fixture.env["GMUX_SOCKET"])
            with ThreadPoolExecutor() as pool, (fixture.config / ".remote-access.json.lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                edits = [pool.submit(incoming, fixture, *change) for change in (
                    ("--remote-access", "false"), ("--listen-address", "127.0.0.2:0"))]
                time.sleep(.3)
                assert not any(edit.done() for edit in edits)
                fcntl.flock(lock, fcntl.LOCK_UN)
                for edit in edits:
                    edit.result()
            saved = json.loads((fixture.config / "remote-access.json").read_text())
            assert saved == dict(enabled=False, listen_address="127.0.0.2:0", authentication=dict(mode="none")), saved
            if running:
                assert fixture.rpc("status")["bound_address"] is None
        launch(fixture)
        pane = fixture.rpc("list")["tabs"][0]["panes"][0]["id"]

    with scenario("remote access with expected settings never starts with ones saved since"):
        token = str(fixture.path / "token")
        seen = dict(enabled=False, listen_address="127.0.0.1:0", authentication=dict(mode="token", file=token))
        def edit(name="unsaved", **changes):
            return subprocess.run([str(binary), "rpc", json.dumps(dict(
                method="connection-edit", connection="local", name=name, remote_access=changes))],
                env=fixture.env, capture_output=True, text=True, timeout=12)
        def saved():
            return json.loads((fixture.config / "remote-access.json").read_text())
        for running in (True, False):
            if not running:
                stop_daemon(fixture.env["GMUX_SOCKET"])
            incoming(fixture, "--remote-access", "false", "--listen-address", "127.0.0.1:0", "--auth", "token", "--token-file", token)
            if running:
                # The other edit is accepted first but not saved yet when this one arrives.
                with ThreadPoolExecutor() as pool, (fixture.config / ".remote-access.json.lock").open("a") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    other = pool.submit(incoming, fixture, "--auth", "none")
                    time.sleep(.3)
                    stale = pool.submit(edit, enabled=True, expected=seen)
                    time.sleep(.3)
                    assert not other.done() and not stale.done()
                    fcntl.flock(lock, fcntl.LOCK_UN)
                    other.result()
                    result = stale.result()
            else:
                incoming(fixture, "--auth", "none")
                result = edit(enabled=True, expected=seen)
            changed = dict(seen, authentication=dict(mode="none"))
            for changes in (None, dict(enabled=True, listen_address="127.0.0.2:0", expected=seen)):
                result = result if changes is None else edit(**changes)
                assert result.returncode and "were changed elsewhere" in result.stderr, result
                assert "no authentication" in result.stderr and "a" * 64 not in result.stderr
                assert saved() == changed
                if running:
                    assert fixture.rpc("status")["bound_address"] is None
            listing = subprocess.run([str(binary), "--json", "connection", "list"], env=fixture.env,
                                     capture_output=True, text=True, timeout=12, check=True)
            assert json.loads(listing.stdout)["local"]["name"] != "unsaved"
            # Nothing can connect while access stays off, and matching settings turn it on.
            for changes in (dict(listen_address="127.0.0.2:0", expected=seen), dict(enabled=True, expected=dict(changed, listen_address="127.0.0.2:0"))):
                result = edit(name=None, **changes)
                assert result.returncode == 0, result.stderr
            assert saved() == dict(enabled=True, listen_address="127.0.0.2:0", authentication=dict(mode="none"))
        launch(fixture)
        assert fixture.rpc("status")["bound_address"].startswith("127.0.0.2:")

    with scenario("live listener edits switch between loopback and wildcard addresses on the same port"):
        # A port chosen for loopback alone may be in use on another local address.
        incoming(fixture, "--remote-access", "true", "--listen-address", "0.0.0.0:0", "--auth", "none")
        port = fixture.rpc("status")["bound_address"].rsplit(":", 1)[1]
        address = f"127.0.0.1:{port}"
        for destination in (address, f"0.0.0.0:{port}"):
            incoming(fixture, "--listen-address", destination)
            assert fixture.rpc("status")["bound_address"] == destination
            assert fixture.rpc("remote-access-get")["remote_access"]["listen_address"] == destination
            connected = Client(fixture, pane, address=address)
            connected.until(lambda header: header.get("frame") is not None)
            connected.close()

    with scenario("the daemon validates saved execution and reports startup failure in its log"):
        stop_daemon(fixture.env["GMUX_SOCKET"])
        saved = (fixture.config / "execution.json").read_bytes()
        (fixture.config / "execution.json").write_text("{invalid")
        _, error = launch(fixture, status=1)
        assert "Daemon exited" in error and "daemon.log" in error, error
        assert str(fixture.config / "execution.json") in (fixture.config / "daemon.log").read_text()
        assert (fixture.config / "execution.json").read_text() == "{invalid"
        assert not Path(fixture.env["GMUX_SOCKET"]).exists()
        assert not Path(fixture.env["GMUX_SOCKET"] + ".stream").exists()
        (fixture.config / "execution.json").write_bytes(saved)
        launch(fixture)

    with scenario("invalid remote settings fail before saved shells start"):
        assert fixture.rpc("list")["tabs"]
        stop_daemon(fixture.env["GMUX_SOCKET"])
        (fixture.config / "remote-access.json").write_text("{invalid")
        fixture.env["SHELL"] = str(fixture.path / "missing-shell")
        _, error = launch(fixture, status=1, background=False)
        assert "remote-access.json" in error, error

print("PASS: detached readiness, duplicate rejection, saved settings, live correction, and startup errors")
