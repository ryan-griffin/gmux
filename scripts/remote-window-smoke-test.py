#!/usr/bin/env python3
"""Check GTK tabs across connections, workspace ownership, routing, and detach."""
import fcntl
import base64
import json
import os
import signal
import shutil
import socket
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import shlex
import subprocess
import time

from cargo_test_support import cargo_binary
from test_support import AppFixture, create_tab_when_connected, directory_value, in_deleted_directory, rpc, scenario, wait_for
from wayland_test_support import ensure_wayland_session, WaylandInput

ensure_wayland_session()
daemon, cli = cargo_binary("gmux"), cargo_binary("gmux-gtk")
root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)


def start(fixture, log, address="127.0.0.1:0"):
    command(fixture, "remote-access", "on", "--listen-address", address, "--auth", "none")
    process = fixture.start(daemon, "serve", stdout=log, stderr=log)
    wait_for(lambda: fixture.rpc("status")["pid"] == process.pid)
    return process


def type_line(native, text):
    for char in text:
        native.tap(ord(char))
    native.tap(0xff0d)  # Return


def command(fixture, *args, check=True, cwd=None, env=None):
    binary = daemon if args[0] in ("connection", "remote-access") else cli
    output = ["--json"] if check else []
    result = subprocess.run([str(binary), *output, *map(str, args)], env=env or fixture.env, cwd=cwd,
                            text=True, capture_output=True, timeout=10)
    assert (result.returncode == 0) == check, result.stderr or result.stdout
    return json.loads(result.stdout) if check else result.stderr


with scenario("a tab that replaced the only remote tab while disconnected is selected after reconnecting"), \
        (artifacts / "remote-replacement-window-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False, local_daemon_enabled=False), env={"GTK_A11Y": "none"}) as receiver, \
        AppFixture() as server:
    start(server, log)
    original = server.rpc("new", name="First")
    address = server.rpc("status")["bound_address"]
    command(receiver, "connection", "add", address, "--name", "server", "--auth", "none")
    receiver.start(cli, stdout=log, stderr=log)
    wait_for(lambda: receiver.rpc("renderer-info")["gtk"])
    windows = [receiver.rpc("windows")["windows"][0]["id"], receiver.rpc("new-window")["window"]]

    def showing(window, tab, connected=True):
        view = receiver.rpc("list", window=window)
        return (view["active_tab"] == tab and [t["id"] for t in view["tabs"] if t["visible"]] == [tab]
                and view["tabs"][0]["connected"] == connected)

    for window in windows:
        wait_for(lambda: showing(window, original["tab"]))
    remote_access = server.rpc("connection-list")["remote_access"]
    server.rpc("connection-edit", connection="local", remote_access=dict(remote_access, enabled=False))
    for window in windows:
        wait_for(lambda: showing(window, original["tab"], connected=False))
    server.rpc("close-tab", tab=original["tab"])
    replacement = server.rpc("new", name="Replacement")
    server.rpc("connection-edit", connection="local", remote_access=dict(remote_access, listen_address=address))
    for window in windows:
        wait_for(lambda: [t["id"] for t in receiver.rpc("list", window=window)["tabs"]] == [replacement["tab"]])
        assert showing(window, replacement["tab"]), receiver.rpc("list", window=window)
        assert receiver.rpc("renderer-info", window=window)["terminal"] == "gsk"

with scenario("a standalone GTK client aggregates remotes and owns workspaces without local execution"), \
        (artifacts / "remote-only-window-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False), env={"GTK_A11Y": "none"}) as receiver, \
        AppFixture() as server, AppFixture() as other:
    (server.home / "project").mkdir()
    server_process,other_process=(start(fixture,log) for fixture in (server,other))
    original = server.rpc("new", name="Server")
    second = other.rpc("new", name="Other")
    command(receiver, "connection", "add", server.rpc("status")["bound_address"], "--name", "server", "--auth", "none")
    command(receiver, "connection", "add", other.rpc("status")["bound_address"], "--name", "other", "--auth", "none")
    assert "running GTK app" in command(receiver, "workspace", "list", check=False)
    # Tab management also works directly when no GUI is open.
    command(receiver, "rename", "--tab", original["tab"], "Before GUI", "--connection", "server")
    assert server.rpc("list")["tabs"][0]["name"] == "Before GUI"
    command(receiver, "rename", "--reset", "--tab", original["tab"], "--connection", "server")
    assert not server.rpc("_state")["execution"]["tabs"][0]["custom_name"]
    command(receiver, "rename", "--tab", original["tab"], "Server", "--connection", "server")
    temporary = command(receiver, "new", "--connection", "server")
    command(receiver, "close", "--tab", temporary["tab"], "--connection", "server")
    assert [tab["id"] for tab in server.rpc("list")["tabs"]] == [original["tab"]]
    with scenario("GTK CLI RPC preserves JSON and reports JSON target fields without a running app"):
        request = json.dumps(dict(method="read", pane=original["pane"]))
        assert isinstance(command(server, "rpc", request)["text"], str)
        assert isinstance(command(receiver, "--connection", "server", "rpc", request)["text"], str)
        for method, field in (("read", "pane"), ("move", "tab")):
            error = command(receiver, "--connection", "server", "rpc", json.dumps(dict(method=method)), check=False)
            assert f"explicit {field} field" in error and f"--{field}" not in error, error
    with scenario("GTK CLI RPC preserves connection targets for configuration and direct calls"):
        def configuration(method, **fields):
            return command(receiver, "rpc", json.dumps(dict(method=method, **fields)))

        configuration("connection-edit", connection="local", name="desktop")
        assert configuration("connection-list")["local"]["name"] == "desktop"
        assert configuration("_connection-call", connection="server", request=dict(method="status"))["daemon"] == original["daemon"]
        # Daemon settings have strict fields. The GTK router must consume its
        # own connection selector before validating and forwarding the request.
        assert configuration("scrollback", connection="server", max_lines=1234)["applied"]
        assert server.rpc("scrollback")["limits"]["max_lines"] == 1234
        assert other.rpc("scrollback")["limits"]["max_lines"] == "unlimited"
        reset = command(receiver, "--connection", "server", "rpc",
                        json.dumps(dict(method="scrollback", max_lines="default")))
        assert reset["limits"]["max_lines"] == "unlimited"
        assert not (receiver.config / "daemon-settings.json").exists()
        configuration("connection-edit", connection="other", name="temporary")
        configuration("connection-remove", connection="temporary")
        assert [remote["name"] for remote in configuration("connection-list")["remotes"]] == ["server"]
        configuration("connection-add", name="other", address=other.rpc("status")["bound_address"], authentication=dict(mode="none"))
        configuration("connection-edit", connection="local", name=None)
        conflict = json.dumps(dict(method="rename", connection="other", tab=original["tab"], name="Wrong"))
        assert "not both" in command(receiver, "--connection", "server", "rpc", conflict, check=False)
    with scenario("GTK CLI rejects a name shared by this computer and a saved remote"):
        catalog_path = receiver.config / "connections.json"
        saved = catalog_path.read_bytes()
        catalog = json.loads(saved)
        assert "local_name" not in catalog
        hostname = catalog["remotes"][0]["name"] = configuration("connection-list")["hostname"]
        catalog_path.write_text(json.dumps(catalog))
        for args in (("--connection", hostname, "rename", "--tab", original["tab"], "Wrong"),
                     ("rpc", json.dumps(dict(method="stop", connection=hostname))),
                     ("workspace", "add", "--name", "Wrong", "--connection-directory", f"{hostname}=/tmp")):
            assert "matches both" in command(receiver, *args, check=False)
        catalog_path.write_bytes(saved)
    assert server.rpc("list")["tabs"][0]["name"] == "Server"
    # No sibling daemon executable and no native terminal library are available to this client.
    standalone = receiver.path / "client-only/gmux-gtk"
    standalone.parent.mkdir()
    shutil.copy2(cli, standalone)
    linkage = subprocess.check_output(["ldd", str(standalone)], text=True)
    assert "libghostty" not in linkage, linkage
    receiver.set_settings(dict(local_daemon_enabled=False))
    app = receiver.start(standalone, "--connection", "server", stdout=log, stderr=log)
    wait_for(lambda: receiver.rpc("renderer-info")["gtk"])
    wait_for(lambda: len(receiver.rpc("list")["tabs"]) == 2)
    assert {t["connection"] for t in receiver.rpc("list")["tabs"]} == {"server", "other"}
    # Starting a local daemon would not help a caller that has no saved connections.
    refused = command(receiver, "wait", "--pane", original["pane"], check=False,
                      env=dict(receiver.env, XDG_CONFIG_HOME=str(receiver.path / "no-connections")))
    assert "neither saved nor" in refused, refused
    with scenario("a remote terminal writes Unicode to its GTK frontend's clipboard"), WaylandInput() as native:
        receiver.rpc("focus", pane=original["pane"])
        text = "REMOTE_OSC52_界🙂e\u0301\n"
        sequence = b'\x1b]52;c;' + base64.b64encode(text.encode()) + b'\x1b\\'
        code = "import os; os.write(1," + repr(sequence) + ")"
        server.rpc("send", pane=original["pane"], text="python3 -c " + shlex.quote(code), enter=True)
        wait_for(lambda: native.clipboard_text() == text)
    assert isinstance(command(receiver, "rpc", json.dumps(dict(method="read", pane=original["pane"])))["text"], str)
    for relative in ("relative", os.fsdecode(b"relative-\xff")):
        assert "absolute" in command(receiver, "new", "--directory", relative, check=False)
    created = command(receiver, "new", "--directory", "~/project")
    assert next(tab for tab in server.rpc("list")["tabs"] if tab["id"] == created["tab"])["panes"][0]["directory"] == str(server.home / "project")
    command(receiver, "close", "--connection", "server", "--tab", created["tab"])
    wait_for(lambda: len(receiver.rpc("list")["tabs"]) == 2)
    with scenario("launch options select existing and new windows without a local daemon"):
        first = receiver.rpc("windows")["windows"][0]["id"]
        launcher = receiver.start(standalone, "--connection", "other", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        assert receiver.rpc("list", window=first)["daemon"] == second["daemon"]
        created = command(receiver, "new")
        assert created["daemon"] == second["daemon"]
        command(receiver, "close", "--connection", "other", "--tab", created["tab"])
        launcher = receiver.start(standalone, "--new-window", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        inherited = next(w["id"] for w in receiver.rpc("windows")["windows"] if w["id"] != first)
        assert receiver.rpc("list", window=inherited)["daemon"] == second["daemon"]
        receiver.rpc("detach", window=inherited)
        wait_for(lambda: len(receiver.rpc("windows")["windows"]) == 1)
        assert "does not exist" in command(receiver, "--new-window", "--connection", "missing", check=False)
        # Local execution is disabled, so selecting it must not replace the working default.
        for selection in ((), ("--directory", "/tmp"), ("--new-window",), ("--new-window", "--directory", "/tmp")):
            assert "Local execution is not enabled" in command(receiver, *selection, "--connection", "local", check=False)
        assert [w["id"] for w in receiver.rpc("windows")["windows"]] == [first]
        assert receiver.rpc("list", window=first)["daemon"] == second["daemon"]
        for via_gio in (False, True):
            control = Path(receiver.env["GMUX_SOCKET"] + ".ui")
            pending = control.with_suffix(".ui-starting")
            # Exercise activation while the process owns its GApplication name but
            # the CLI cannot yet reach its app socket, as during window startup.
            if via_gio:
                control.rename(pending)
            try:
                launcher = receiver.start(standalone, "--new-window", "--connection", "server", "--directory", "~/project", stdout=log, stderr=log)
                assert launcher.wait(timeout=8) == 0
            finally:
                if via_gio:
                    pending.rename(control)
            another = next(w["id"] for w in receiver.rpc("windows")["windows"] if w["id"] != first)
            assert receiver.rpc("list", window=first)["daemon"] == second["daemon"]
            assert receiver.rpc("list", window=another)["daemon"] == original["daemon"]
            created = wait_for(lambda: next((t for t in server.rpc("list")["tabs"] if t["id"] != original["tab"]), None))
            assert created["panes"][0]["directory"] == str(server.home / "project")
            # The server lists the tab before this client hears about it.
            wait_for(lambda: any(t["connection"] == "server" and t["id"] == created["id"]
                                 for t in receiver.rpc("list")["tabs"]))
            command(receiver, "close", "--connection", "server", "--tab", created["id"])
            receiver.rpc("detach", window=another)
            wait_for(lambda: len(receiver.rpc("windows")["windows"]) == 1)
        # A failed activation is reported to its caller. The app's exit status is checked when it closes.
        control.rename(pending)
        try:
            error = command(receiver, "--connection", "missing", check=False)
        finally:
            pending.rename(control)
        assert "Connection missing does not exist" in error and "Could not start" not in error, error
        assert receiver.rpc("list", window=first)["daemon"] == second["daemon"]
        launcher = receiver.start(standalone, "--connection", "server", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
    for connection in ("local", "server"):
        for args in (("quit",), ("screenshot", str(receiver.path / "unexpected.png")), ("workspace", "add", "--name", "Unexpected"), ("focus", "--workspace", "1")):
            assert "omit --connection" in command(receiver, *args, "--connection", connection, check=False)
    assert app.poll() is None and server_process.poll() is None
    other_path = other.path / os.fsdecode(b"project=\xff")
    other_path.mkdir()
    workspace = command(receiver, "workspace", "add", "--name", "Remote project",
                        "--connection-directory", "server=~/project",
                        "--connection-directory", f"other={other_path}")["workspace"]
    assert receiver.rpc("list")["workspaces"][0]["directories"][original["daemon"]] == "~/project"
    command(receiver, "workspace", "edit", workspace, "--name", "Build", "--connection-directory", "server=~/build")
    definition = receiver.rpc("list")["workspaces"][0]
    assert definition["name"] == "Build"
    assert definition["directories"] == {original["daemon"]: "~/build", second["daemon"]: directory_value(other_path)}
    temporary = command(receiver, "workspace", "add", "--name", "Temporary")["workspace"]
    receiver.rpc("move", connection="other", tab=second["tab"], workspace=temporary)
    listed = {item["id"]: item["name"] for item in command(receiver, "workspace", "list")["workspaces"]}
    assert listed == {workspace: "Build", temporary: "Temporary"}, listed
    command(receiver, "workspace", "remove", temporary)
    assert next(tab for tab in receiver.rpc("list")["tabs"] if tab["connection"] == "other")["workspace"] is None
    assert other.rpc("list")["tabs"][0]["id"] == second["tab"]
    receiver.rpc("move", connection="server", tab=original["tab"], workspace=workspace)
    command(receiver, "connection", "edit", "server", "--name", "renamed")
    wait_for(lambda: any(t["connection"] == "renamed" and t["workspace"] == workspace for t in receiver.rpc("list")["tabs"]))
    command(receiver, "send", "printf '%s%s\\n' REMOTE_ONLY_ INPUT", "--pane", original["pane"], "--enter", "--connection", "renamed")
    wait_for(lambda: "REMOTE_ONLY_INPUT" in server.rpc("read", pane=original["pane"])["text"].splitlines())
    with scenario("heartbeats detect a stopped daemon while its host keeps acknowledging TCP"):
        def resources(pid):
            fields = Path(f"/proc/{pid}/stat").read_text().split()
            return dict(cpu_ticks=sum(map(int, fields[13:15])), rss_pages=int(fields[23]),
                        threads=len(list(Path(f"/proc/{pid}/task").iterdir())))

        time.sleep(.5)
        snapshots = server.rpc("status")["snapshots"]
        before_idle = dict(client=resources(app.pid), daemon=resources(server_process.pid))
        time.sleep(11)
        after_idle = dict(client=resources(app.pid), daemon=resources(server_process.pid))
        assert server.rpc("status")["snapshots"] == snapshots, "Heartbeats extracted terminal viewports"
        (artifacts / "heartbeat-idle.json").write_text(json.dumps(dict(
            seconds=11, clock_ticks_per_second=os.sysconf("SC_CLK_TCK"),
            before=before_idle, after=after_idle,
            cpu_ticks={name: after_idle[name]["cpu_ticks"] - before_idle[name]["cpu_ticks"] for name in before_idle},
        ), indent=2) + "\n")
        marker = server.path / "heartbeat-job-pid"
        command(receiver, "send", "sleep 120 & echo $! > " + shlex.quote(str(marker)),
                "--pane", original["pane"], "--enter", "--connection", "renamed")
        wait_for(lambda: marker.is_file())
        job = int(marker.read_text())
        started = time.monotonic()
        os.kill(server_process.pid, signal.SIGSTOP)
        try:
            wait_for(lambda: any(t["connection"] == "renamed" and not t["connected"]
                                 for t in receiver.rpc("list")["tabs"]), timeout=40,
                     message="A daemon stopped on a responsive host remained connected")
            elapsed = time.monotonic() - started
            # The timeout starts at the last reply, up to one probe interval
            # before SIGSTOP, rather than when the daemon was stopped.
            assert 20 <= elapsed < 40, elapsed
            assert any(t["connection"] == "other" and t["connected"] for t in receiver.rpc("list")["tabs"])
            os.kill(job, 0)
            (artifacts / "heartbeat-stall.json").write_text(json.dumps(dict(detection_seconds=elapsed), indent=2) + "\n")
        finally:
            os.kill(server_process.pid, signal.SIGCONT)
        wait_for(lambda: any(t["connection"] == "renamed" and t["connected"]
                             for t in receiver.rpc("list")["tabs"]), timeout=20)
        os.kill(job, 0)
        command(receiver, "send", f"kill {job}", "--pane", original["pane"], "--enter", "--connection", "renamed")
    os.kill(server_process.pid,signal.SIGSTOP)
    try:
        before=time.monotonic()
        receiver.rpc("detach")
        assert app.wait(timeout=2)==0
        assert time.monotonic()-before<2,"Remote-only close waited for its default daemon"
    finally:
        os.kill(server_process.pid,signal.SIGCONT)
    app=receiver.start(standalone,"--connection","renamed","--directory","~/project",stdout=log,stderr=log)
    wait_for(lambda:len(receiver.rpc("list")["tabs"])==3)
    assert receiver.rpc("list")["workspaces"][0]["directories"] == definition["directories"]
    created=next(t for t in server.rpc("list")["tabs"] if t["id"]!=original["tab"])
    assert created["panes"][0]["directory"]==str(server.home/"project")
    command(receiver,"close","--connection","renamed","--tab",created["id"])
    wait_for(lambda:len(receiver.rpc("list")["tabs"])==2)
    with scenario("removing an offline connection frees pending directory launch slots"):
        command(server, "remote-access", "off")
        wait_for(lambda: any(t["connection"] == "renamed" and not t["connected"]
                             for t in receiver.rpc("list")["tabs"]))
        ui_socket = receiver.env["GMUX_SOCKET"] + ".ui"
        for _ in range(128):
            rpc(ui_socket, "launch", directory="~/project")
        assert "queue is full" in command(receiver, "--connection", "other", "--directory", "~/project", check=False)
        assert receiver.rpc("list")["daemon"] == original["daemon"]
        receiver.rpc("connection-remove", connection="renamed")
        wait_for(lambda: [t["connection"] for t in receiver.rpc("list")["tabs"]] == ["other"])
        rpc(ui_socket, "launch", directory="/tmp")
        wait_for(lambda: len(other.rpc("list")["tabs"]) == 2)
        launched = next(t for t in other.rpc("list")["tabs"] if t["id"] != second["tab"])
        other.rpc("close-tab", tab=launched["id"])
    with scenario("new windows open without connections after the last selected remote is removed"):
        launcher = receiver.start(standalone, "--connection", "other", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        first = receiver.rpc("windows")["windows"][0]["id"]
        # Inheriting the default must not depend on the window having noticed the removal.
        command(receiver, "connection", "remove", "other")
        for _ in range(2):
            launcher = receiver.start(standalone, "--new-window", stdout=log, stderr=log)
            assert launcher.wait(timeout=8) == 0
            opened = next(w["id"] for w in receiver.rpc("windows")["windows"] if w["id"] != first)
            assert receiver.rpc("list", window=opened)["daemon"] is None
            receiver.rpc("detach", window=opened)
            wait_for(lambda: receiver.rpc("list", window=first)["tabs"] == [])
            wait_for(lambda: len(receiver.rpc("windows")["windows"]) == 1)
        assert "does not exist" in command(receiver, "--new-window", "--connection", "other", check=False)
    assert "No connection is selected" in command(receiver, "--directory", "/tmp", check=False)
    receiver.rpc("workspace-add", name="Offline organization")
    assert len(receiver.rpc("list")["workspaces"]) == 2
    assert app.poll() is None
    receiver.rpc("action", name="quit")
    assert app.wait(timeout=10) == 0
    with scenario("a rejected initial directory leaves no window after dismissing the error"), WaylandInput() as native:
        rejected = receiver.start(standalone, "--directory", "/tmp", stdout=log, stderr=subprocess.PIPE, text=True)
        def dismiss_error():
            if rejected.poll() is not None:
                return True
            native.key(0xff1b, True)
            native.key(0xff1b, False)
        wait_for(dismiss_error)
        assert rejected.returncode != 0 and "No connection is selected" in rejected.stderr.read()
    assert server.rpc("list")["tabs"][0]["id"] == original["tab"]
    assert other.rpc("list")["tabs"][0]["id"] == second["tab"]
    assert not Path(receiver.env["GMUX_SOCKET"]).exists()
    assert not (receiver.config / "daemon-id.json").exists()
    assert not (receiver.config / "execution.json").exists()
    assert not (receiver.config / "daemon.log").exists()
    assert (receiver.config / "clients/gtk/state.json").exists()
    with scenario("inherited pane IDs reach a local daemon that no window shows"):
        receiver.start(daemon, "serve", stdout=log, stderr=log)
        wait_for(lambda: receiver.rpc("status"))
        unseen = receiver.rpc("new")["pane"]
        inherited = dict(receiver.env, GMUX_PANE=str(unseen), GMUX_DAEMON=receiver.rpc("status")["daemon"])
        for running in (False, True):
            if running:
                receiver.start(standalone, stdout=log, stderr=log)
                wait_for(lambda: receiver.rpc("renderer-info", check=False).get("gtk"))
                assert receiver.rpc("list")["tabs"] == []
            assert command(receiver, "links", env=inherited)["hyperlinks"]["targets"] == []
            subprocess.run([str(cli), "read"], env=inherited, check=True, stdout=subprocess.DEVNULL, timeout=10)
            # Neither the app nor the daemon accepts a target from another daemon's shell.
            for method in ("read", "links"):
                refused = command(receiver, method, env=dict(inherited, GMUX_DAEMON="0" * 32), check=False)
                assert "another daemon" in refused, refused
        assert "does not exist" in command(receiver, "links", env=dict(inherited, GMUX_PANE="999"), check=False)


with scenario("the saved tab restores when its connection arrives after a startup fallback"), \
        (artifacts / "tab-selection-restore-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False), env={"GTK_A11Y": "none"}) as receiver, \
        AppFixture() as server:
    server_process = start(server, log)
    remote = server.rpc("new", name="Saved selection")
    command(receiver, "connection", "add", server.rpc("status")["bound_address"],
            "--name", "server", "--auth", "none")
    app = receiver.start_app(cli, stdout=log, stderr=log)
    local = create_tab_when_connected(receiver.env["GMUX_SOCKET"], name="Startup fallback",
                                      directory=str(receiver.home))
    wait_for(lambda: len(receiver.rpc("list")["tabs"]) == 2)
    receiver.rpc("focus", connection="server", pane=remote["pane"])
    expected = dict(daemon=remote["daemon"], id=remote["tab"])
    fallback = dict(daemon=local["daemon"], id=local["tab"])

    def restart_disconnected():
        """Reopen the app while the connection of its saved tab does not respond."""
        receiver.rpc("detach")
        assert app.wait(timeout=8) == 0
        saved = json.loads((receiver.config / "clients/gtk/state.json").read_text())
        assert saved["desktop"]["active"] == expected
        os.kill(server_process.pid, signal.SIGSTOP)
        restarted = receiver.start_app(cli, stdout=log, stderr=log)
        wait_for(lambda: receiver.rpc("list")["active_reference"] == fallback)
        return restarted

    try:
        app = restart_disconnected()
        # Publish another snapshot while the saved connection is still pending.
        receiver.rpc("rename", tab=local["tab"], name="Fallback updated")
    finally:
        os.kill(server_process.pid, signal.SIGCONT)
    wait_for(lambda: receiver.rpc("list")["active_reference"] == expected,
             message="The startup fallback replaced the saved tab selection")
    with scenario("typing in the startup fallback keeps it selected and focused"), WaylandInput() as native:
        try:
            app = restart_disconnected()
            wait_for(lambda: receiver.rpc("renderer-info")["window_active"])
            type_line(native, "touch before")
            wait_for(lambda: (receiver.home / "before").exists())
        finally:
            os.kill(server_process.pid, signal.SIGCONT)
        wait_for(lambda: any(t["reference"] == expected and t["connected"] for t in receiver.rpc("list")["tabs"]))
        assert receiver.rpc("list")["active_reference"] == fallback
        type_line(native, "touch after")
        wait_for(lambda: (receiver.home / "after").exists(), message="The saved tab took keyboard focus")
    receiver.rpc("detach")
    assert app.wait(timeout=8) == 0


with scenario("queued directory launches open in the workspace they were requested in"), \
        (artifacts / "queued-launch-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False), env={"GTK_A11Y": "none"}) as receiver, \
        AppFixture() as server, WaylandInput() as native:
    start(server, log)
    address = server.rpc("status")["bound_address"]
    server.rpc("new", name="Existing")
    command(receiver, "connection", "add", address, "--name", "server", "--auth", "none")
    app = receiver.start_app(cli, stdout=log, stderr=log)
    requested = receiver.rpc("workspace-add", name="Requested")["workspace"]
    elsewhere = receiver.rpc("workspace-add", name="Elsewhere")["workspace"]
    staying = create_tab_when_connected(receiver.env["GMUX_SOCKET"], workspace=elsewhere,
                                        directory=str(receiver.home))
    first, second = server.path / "first", server.path / "second"
    first.mkdir()
    second.mkdir()

    def view():
        return receiver.rpc("list")

    def set_remote_access(enabled):
        command(server, "remote-access", "on" if enabled else "off",
                "--listen-address", address, "--auth", "none")

    def connected():
        return any(t["connected"] for t in view()["tabs"] if t["connection"] == "server")

    def queue_launches(*directories):
        """Launch directories on the disconnected server from the Requested workspace."""
        wait_for(connected)
        set_remote_access(False)
        wait_for(lambda: not connected())
        receiver.rpc("filter", workspace=requested)
        for directory in directories:
            launcher = receiver.start(cli, "--connection", "server", "--directory", str(directory),
                                      stdout=log, stderr=log)
            assert launcher.wait(timeout=8) == 0

    def reconnect(*directories):
        """Return the launched tabs in order once the window shows them."""
        set_remote_access(True)

        def opened():
            tabs = {t["panes"][0]["directory"]: t for t in view()["tabs"] if t["connected"]}
            return all(str(d) in tabs for d in directories) and [tabs[str(d)] for d in directories]
        return wait_for(opened)

    def close(*tabs):
        for tab in tabs:
            server.rpc("close-tab", tab=tab["id"])
        wait_for(lambda: len(view()["tabs"]) == 2)

    queue_launches(first)
    receiver.rpc("filter", workspace=elsewhere)
    receiver.rpc("focus", connection="local", pane=staying["pane"])
    launched, = reconnect(first)
    assert launched.get("workspace") == requested
    assert view()["active_reference"] == dict(daemon=staying["daemon"], id=staying["tab"])
    assert view()["filter"] == {"workspace": elsewhere}
    wait_for(lambda: receiver.rpc("renderer-info")["window_active"])
    type_line(native, "touch marker")
    wait_for(lambda: (receiver.home / "marker").exists(), message="A queued launch took keyboard focus")
    close(launched)

    # Without navigation, the window shows the latest launch.
    queue_launches(first, second)
    launched = reconnect(first, second)
    assert [t.get("workspace") for t in launched] == [requested, requested]
    wait_for(lambda: view()["active_reference"] == launched[1]["reference"])
    close(*launched)

    # Removing a workspace keeps its tabs, including those still to open.
    queue_launches(first)
    receiver.rpc("workspace-remove", workspace=requested)
    launched, = reconnect(first)
    assert launched.get("workspace") is None
    wait_for(lambda: view()["active_reference"] == launched["reference"])
    receiver.rpc("detach")
    assert app.wait(timeout=8) == 0


with scenario("initial directories wait for the enabled local daemon while remotes connect"), \
        (artifacts / "remote-startup-routing-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False), env={"GTK_A11Y": "none"}) as receiver, \
        AppFixture() as server:
    start(server, log)
    original = server.rpc("new", name="Existing remote")
    command(receiver, "connection", "add", server.rpc("status")["bound_address"],
            "--name", "server", "--auth", "none")
    with Path(receiver.env["GMUX_SOCKET"] + ".lock").open("a") as lock:
        # Keep local startup pending until a remote stream and a catalog edit
        # have both been observed by the window.
        fcntl.flock(lock, fcntl.LOCK_EX)
        app = receiver.start(cli, "--directory", "/tmp", stdout=log, stderr=log)
        wait_for(lambda: any(tab["connected"] for tab in receiver.rpc("list")["tabs"]))
        assert receiver.rpc("list")["daemon"] is None, "Local startup selected a remote default"
        command(receiver, "connection", "edit", "server", "--name", "renamed")
        wait_for(lambda: any(tab["connection"] == "renamed" for tab in receiver.rpc("list")["tabs"]))
        assert receiver.rpc("list")["daemon"] is None, "A catalog refresh selected a remote default"
        assert [tab["id"] for tab in server.rpc("list")["tabs"]] == [original["tab"]]
    local = wait_for(lambda: receiver.rpc("status"))
    wait_for(lambda: len(receiver.rpc("list")["tabs"]) == 2)
    listing = receiver.rpc("list")
    assert listing["daemon"] == local["daemon"]
    created = next(tab for tab in listing["tabs"] if tab["reference"]["daemon"] == local["daemon"])
    assert created["panes"][0]["directory"] == "/tmp"
    assert [tab["id"] for tab in server.rpc("list")["tabs"]] == [original["tab"]]
    receiver.rpc("detach")
    assert app.wait(timeout=10) == 0


with (artifacts / "remote-window-smoke.log").open("w") as log, \
        AppFixture(dict(desktop_notifications=False), prefix="gmux-window-a-", env={"GTK_A11Y": "none"}) as a, \
        AppFixture(prefix="gmux-window-b-") as b, AppFixture(prefix="gmux-window-c-") as c:
    pa, pb, pc = (start(f, log) for f in (a, b, c))
    assert "running GTK app" in command(a, "quit", check=False)
    assert pa.poll() is None, "GTK quit without a window stopped the daemon"
    addresses = [f.rpc("status")["bound_address"] for f in (a, b, c)]
    local_name = a.rpc("connection-list")["local"]["name"]
    identities = [f.rpc("_hello")["daemon"] for f in (a, b, c)]
    branches = ["local-branch", "server-branch", "other-branch"]
    for fixture, branch_name in zip((a, b, c), branches):
        subprocess.run(["git", "-C", str(fixture.path), "init", "--initial-branch=" + branch_name],
                       check=True, capture_output=True)
    own = [f.rpc("new", name=name, directory=str(f.path)) for f, name in zip((a, b, c), ("Local", "Server", "Other"))]
    assert len({t["pane"] for t in own}) == 1
    (a.path / "relative").mkdir()

    def close_opened(tab):
        """Close a local tab and return the directory it opened in."""
        opened = next(t for t in a.rpc("list", client=False)["tabs"] if t["id"] == tab)
        command(a, "close", "--connection", "local", "--tab", tab)
        return opened["panes"][0]["directory"]

    def check_caller_directories():
        """CLI and RPC paths resolve from the caller, which needs its own directory only for relative ones."""
        def new(directory):
            yield [cli, "--json", "new", "--directory", directory]
            yield [cli, "rpc", json.dumps(dict(method="new", directory=str(directory)))]

        def run(command, **options):
            return subprocess.run(list(map(str, command)), env=a.env, capture_output=True, text=True, timeout=10, **options)

        def opened(result):
            assert result.returncode == 0, result
            created = json.loads(result.stdout)
            return close_opened(created["tab"])

        target, deleted = a.path / "relative", a.path / "deleted"
        for request in new("relative"):
            assert opened(run(request, cwd=a.path)) == str(target)
            result = run(in_deleted_directory(deleted, *request))
            assert result.returncode and "working directory" in result.stderr, result
        for request in new(target):
            assert opened(run(in_deleted_directory(deleted, *request))) == str(target)
        assert "empty path" in command(a, "rpc", '{"method":"new","directory":""}', cwd=a.path, check=False)

    check_caller_directories()
    with scenario("requests for a window fail instead of reaching the local daemon when GTK is closed"):
        before = a.rpc("_state")["execution"]
        target = dict(window=1, pane=own[0]["pane"])
        for request in (dict(method="send", text="echo DO_NOT_SEND", enter=True, **target),
                        dict(method="read", **target), dict(method="new", window=1), dict(method="list", window=1)):
            assert "GTK app is not running" in command(a, "rpc", json.dumps(request), check=False)
        assert "omit window" in command(a, "rpc", '{"method":"stop","window":1}', check=False)
        assert pa.poll() is None and a.rpc("_state")["execution"] == before
        assert "DO_NOT_SEND" not in a.rpc("read", pane=own[0]["pane"])["text"]
        assert command(a, "rpc", '{"method":"list"}')["tabs"]
    app = a.start_app(cli, stdout=log, stderr=log)
    first = a.rpc("windows")["windows"][0]["id"]

    with scenario("a running app opens and saves directories relative to the calling shell"):
        check_caller_directories()
        previous = {tab["id"] for tab in a.rpc("list", client=False)["tabs"]}
        target = a.path / "relative"
        for start_launch in (
            lambda: a.start(*in_deleted_directory(a.path / "deleted", cli, "--directory", target), stdout=log, stderr=log),
            lambda: a.start(cli, "rpc", json.dumps(dict(method="launch", directory=target.name)), cwd=a.path, stdout=log, stderr=log),
        ):
            assert start_launch().wait(timeout=10) == 0
            opened = wait_for(lambda: next((t for t in a.rpc("list", client=False)["tabs"] if t["id"] not in previous), None))
            assert close_opened(opened["id"]) == str(target)
        result = subprocess.run(in_deleted_directory(a.path / "deleted", cli, "--directory", target.name), env=a.env,
                                capture_output=True, text=True, timeout=10)
        assert result.returncode and "working directory" in result.stderr, result
        workspace = command(a, "rpc", json.dumps(dict(method="workspace-add", name="Relative", directory=target.name)),
                            cwd=a.path)["workspace"]
        created = command(a, "new", "--workspace", workspace)
        assert close_opened(created["tab"]) == str(target)
        nested = target / "nested"
        nested.mkdir()
        command(a, "rpc", json.dumps(dict(method="workspace-edit", workspace=workspace, directory=nested.name)), cwd=target)
        created = command(a, "new", "--workspace", workspace)
        assert close_opened(created["tab"]) == str(nested)
        command(a, "workspace", "remove", workspace)

    with scenario("malformed or unsupported destinations fail in a running app"):
        for selector in (22, True, {}, ["local"], None):
            request = dict(method="rename", tab=own[0]["tab"], connection=selector, name="Wrong")
            assert "Invalid connection name" in a.rpc(**request, check=False)["error"]
            assert "Invalid connection name" in command(a, "rpc", json.dumps(request), check=False)
            assert "Invalid connection name" in command(a, "rpc", json.dumps(dict(request, window=first)), check=False)
        assert a.rpc("list", client=False)["tabs"][0]["name"] == "Local"
        for method in ("windows", "new-window"):
            assert "omit window" in a.rpc(method, window=first, check=False)["error"]
        assert "omit window" in command(a, "rpc", json.dumps(dict(method="status", window=first)), check=False)
        request = json.dumps(dict(method="read", pane=own[0]["pane"], window=first))
        assert "omit window" in command(a, "--connection", "local", "rpc", request, check=False)
        assert [w["id"] for w in a.rpc("windows")["windows"]] == [first]

    def view(window=first):
        return a.rpc("list", window=window)

    def tab(daemon_id, tab_id, window=first):
        return next(t for t in view(window)["tabs"] if t["reference"] == dict(daemon=daemon_id, id=tab_id))

    def references(window=first):
        return [t["reference"] for t in view(window)["tabs"]]

    with scenario("runtime remote definitions add all hosts to one sidebar with qualified IDs"):
        for name, address in zip(("server", "other"), addresses[1:]):
            command(a, "connection", "add", address, "--name", name, "--auth", "none")
        wait_for(lambda: len(view()["tabs"]) == 3)
        assert {t["connection"] for t in view()["tabs"]} == {local_name, "server", "other"}
        assert all(t["visible"] and t["connected"] for t in view()["tabs"])
        assert tab(identities[1], own[1]["tab"]).get("workspace") is None
        assert view()["workspaces"] == []
        existing = [f.rpc("list", client=False)["tabs"][0] for f in (a, b, c)]
        expected = sorted(existing, key=lambda t: (-t["created_at"], t["reference"]["daemon"], -t["id"]))
        assert references() == [t["reference"] for t in expected], "Imported tabs must use their original creation times"

    with scenario("window pane queries return daemon metadata and command output"):
        local_pane = own[0]["pane"]
        request = json.dumps(dict(method="metadata", pane=local_pane))
        assert command(a, "rpc", request)["meta"]["id"] == local_pane
        output = r"printf '\033]133;A\007$ \033]133;B\007cmd\n\033]133;C\007GTK_RPC_OUTPUT\n\033]133;D;0\007\033]133;A\007$ \033]133;B\007'"
        a.rpc("send", pane=local_pane, text=output, enter=True)
        wait_for(lambda: a.rpc("command-output", pane=local_pane, check=False).get("text") == "GTK_RPC_OUTPUT")
        request = json.dumps(dict(method="command-output", pane=local_pane))
        assert command(a, "rpc", request)["text"] == "GTK_RPC_OUTPUT"

    with scenario("local commands and inherited shell targets stay local with a remote default"):
        launcher = a.start(cli, "--connection", "server", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        assert view()["daemon"] == identities[1]
        # Shell markers give each daemon's pane its own last status.
        def waited(*selector, fixture):
            result = subprocess.run([str(cli), "wait", "--pane", str(own[fixture]["pane"]), *selector],
                                    env=a.env, text=True, capture_output=True, timeout=10)
            return result.returncode
        for index, fixture in enumerate((a, b)):
            fixture.rpc("send", client=False, pane=own[index]["pane"], enter=True,
                        text=rf"printf '\033]133;C\a\033]133;D;{40 + index}\a\033]133;A\a\033]133;B\a'")
        wait_for(lambda: waited(fixture=1) == 41 and waited("--connection", "local", fixture=0) == 40)
        # A remote missing from the caller's connections is not mistaken for this computer.
        refused = command(a, "send", "echo DO_NOT_SEND", "--wait", "--pane", own[0]["pane"], check=False,
                          env=dict(a.env, XDG_CONFIG_HOME=str(a.path / "no-connections")))
        assert "neither saved nor" in refused, refused
        assert "DO_NOT_SEND" not in a.rpc("read", client=False, pane=own[0]["pane"])["text"]
        remote_execution = b.rpc("_state")["execution"]
        command(a, "rename", "--connection", "local", "--tab", own[0]["tab"], "Explicit local")
        assert a.rpc("list", client=False)["tabs"][0]["name"] == "Explicit local"
        created_local = command(a, "new", "--connection", "local", "--directory", str(a.path))
        assert created_local["daemon"] == identities[0]
        a.rpc("focus", connection="local", pane=created_local["pane"])
        a.rpc("action", name="split-down")
        assert len(tab(identities[0], created_local["tab"])["panes"]) == 2
        command(a, "close", "--connection", "local", "--tab", created_local["tab"])
        inherited = dict(a.env, GMUX_PANE=str(own[0]["pane"]), GMUX_TAB=str(own[0]["tab"]),
                         GMUX_DAEMON=identities[0])
        split = command(a, "split", env=inherited)
        assert split["daemon"] == identities[0]
        command(a, "close", env=dict(inherited, GMUX_PANE=str(split["pane"])))
        workspace = a.rpc("workspace-add", name="Shell target")["workspace"]
        # The same IDs from another daemon's shell are refused, unless given as options.
        before = a.rpc("_state", client=False)["execution"]
        foreign = dict(inherited, GMUX_DAEMON=identities[1])
        unknown = {key: value for key, value in inherited.items() if key != "GMUX_DAEMON"}
        for env, reason in ((foreign, "another daemon"), (unknown, "GMUX_DAEMON is missing")):
            for selector in ((), ("--connection", "local")):
                for args in (("split",), ("send", "WRONG"), ("key", "x"), ("read",), ("links",), ("notify", "Wrong"), ("close",),
                             ("rename", "Wrong"), ("move", "--workspace", workspace)):
                    refused = command(a, *args, *selector, env=env, check=False)
                    option = "--tab" if args[0] in ("rename", "move") else "--pane"
                    assert reason in refused and "explicit" in refused and option in refused, refused
        assert a.rpc("_state", client=False)["execution"] == before
        assert tab(identities[0], own[0]["tab"])["workspace"] is None
        command(a, "move", "--connection", "local", "--tab", own[0]["tab"], "--workspace", workspace, env=foreign)
        assert tab(identities[0], own[0]["tab"])["workspace"] == workspace
        command(a, "move", "--connection", "local", "--tab", own[0]["tab"], env=foreign)
        command(a, "move", "--workspace", workspace, env=inherited)
        assert tab(identities[0], own[0]["tab"])["workspace"] == workspace
        a.rpc("workspace-remove", workspace=workspace)
        assert b.rpc("_state")["execution"] == remote_execution
        command(a, "rename", "--connection", "local", "--tab", own[0]["tab"], "Local")
        launcher = a.start(cli, "--connection", "local", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        assert view()["daemon"] == identities[0]
        assert waited(fixture=0) == 40 and waited("--connection", "server", fixture=1) == 41
        # The time limit also covers asking an app that does not answer.
        path = a.path / "silent.sock"
        with socket.socket(socket.AF_UNIX) as silent:
            silent.bind(f"{path}.ui")
            silent.listen()
            result = subprocess.run([str(cli), "wait", "--pane", "1", "--timeout", ".5"],
                                    env=dict(a.env, GMUX_SOCKET=str(path)), capture_output=True, timeout=5)
            assert result.returncode == 124, result

    with scenario("read and links use the displayed viewport for inherited and explicit pane IDs"):
        shown = a.rpc("new", connection="local", name="Links")
        inherited = dict(a.env, GMUX_PANE=str(shown["pane"]), GMUX_DAEMON=identities[0])

        def inspect(*selector, env=a.env):
            text = subprocess.run([str(cli), "read", *selector], env=env, check=True, text=True,
                                  capture_output=True, timeout=10).stdout
            return text.split(), command(a, "links", *selector, env=env)["hyperlinks"]["targets"]

        def link(name):
            return rf"\033]8;;https://example.com/{name}\007LINK_{name}\033]8;;\007\n"

        def shows(name):
            text, targets = inspect(env=inherited)
            return f"LINK_{name}" in text and targets == [f"https://example.com/{name}"]

        output = f"printf '\\033]133;A\\007{link('EARLIER')}'; seq 200; printf '{link('LATEST')}'"
        a.rpc("send", pane=shown["pane"], text=output, enter=True)
        wait_for(lambda: shows("LATEST"))
        a.rpc("action", name="previous-prompt")
        for connection in ("server", "local"):
            # The inherited ID means this computer even when the window defaults to a remote.
            launcher = a.start(cli, "--connection", connection, stdout=log, stderr=log)
            assert launcher.wait(timeout=8) == 0
            wait_for(lambda: shows("EARLIER"), message=f"An inherited ID missed the view with default {connection}")
        assert inspect("--pane", str(shown["pane"])) == inspect(env=inherited)
        styled = subprocess.run([str(cli), "read", "--ansi"], env=inherited, check=True, text=True,
                                capture_output=True, timeout=10).stdout
        assert "LINK_EARLIER" in styled and "LINK_LATEST" not in styled
        for method in ("read", "links"):
            displayed = a.rpc(method, pane=shown["pane"])
            assert a.rpc(method, pane=shown["pane"], connection="local") == displayed
            assert a.rpc(method, connection="local") == displayed
            error = a.rpc(method, connection="server", check=False)["error"]
            assert "Specify a pane on the selected connection" in error, error
        # A pane in a hidden tab has no viewport, so both report the daemon's current view.
        a.rpc("focus", connection="server", pane=own[1]["pane"])
        a.rpc("send", pane=shown["pane"], text=f"printf '\\033[2J\\033[H{link('HIDDEN')}'", enter=True)
        wait_for(lambda: shows("HIDDEN"))
        text, targets = inspect("--pane", str(shown["pane"]))
        assert "LINK_HIDDEN" in text and targets == ["https://example.com/HIDDEN"], (text, targets)
        a.rpc("close-tab", tab=shown["tab"])
        wait_for(lambda: len(view()["tabs"]) == 3)

    with scenario("explicit local selectors reject implicit targets on an active remote tab"):
        assert view()["daemon"] == identities[0]
        a.rpc("focus", connection="server", pane=own[1]["pane"])
        before = [fixture.rpc("_state", client=False)["execution"] for fixture in (a, b, c)]
        clean_env = {key: value for key, value in a.env.items() if key not in ("GMUX_PANE", "GMUX_TAB")}
        for connection in ("local", local_name):
            for method, target in (("split", "pane"), ("close", "pane"), ("move", "tab")):
                error = command(a, method, "--connection", connection, check=False, env=clean_env)
                assert f"Specify a {target} on the selected connection" in error, error
                params = {"workspace": None} if method == "move" else {}
                error = a.rpc(method, connection=connection, check=False, **params)
                assert f"Specify a {target} on the selected connection" in error["error"], error
        assert [fixture.rpc("_state", client=False)["execution"] for fixture in (a, b, c)] == before
        assert all(item["workspace"] is None for item in view()["tabs"])

    with scenario("GTK CLI renames, resets, and closes tabs on the selected connection"):
        original_names = ["Local", "Server", "Other"]
        for index, connection in ((0, "local"), (1, "server")):
            fixture = (a, b)[index]
            target = own[index]["tab"]
            renamed = command(a, "rename", "--tab", target, "CLI renamed", "--connection", connection)
            assert renamed["daemon"] == identities[index], renamed
            wait_for(lambda: tab(identities[index], target)["name"] == "CLI renamed")
            assert fixture.rpc("list", client=False)["tabs"][0]["name"] == "CLI renamed"
            for other in range(3):
                if other != index:
                    assert tab(identities[other], own[other]["tab"])["name"] == original_names[other]
            reset = command(a, "rename", "--reset", "--tab", target, "--connection", connection)
            assert reset["daemon"] == identities[index], reset
            assert not fixture.rpc("_state", client=False)["execution"]["tabs"][0]["custom_name"]
            wait_for(lambda: tab(identities[index], target)["name"] != "CLI renamed")
            command(a, "rename", "--tab", target, original_names[index], "--connection", connection)
            wait_for(lambda: tab(identities[index], target)["name"] == original_names[index])
            temporary = command(a, "new", "--connection", connection)
            command(a, "split", "--pane", temporary["pane"], "--connection", connection)
            closed = command(a, "close", "--tab", temporary["tab"], "--connection", connection)
            assert closed["daemon"] == identities[index], closed
            wait_for(lambda: len(view()["tabs"]) == 3)
            assert [item["id"] for item in fixture.rpc("list", client=False)["tabs"]] == [target]

    with scenario("pending command replies keep their daemon when the window default changes"):
        with (b.config / ".execution.json.lock").open("a") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                pending = pool.submit(command, a, "rename", "--connection", "server",
                                      "--tab", own[1]["tab"], "Pending rename")
                wait_for(lambda: b.rpc("list")["tabs"][0]["name"] == "Pending rename")
                assert not pending.done(), "The command replied before its save completed"
                launcher = a.start(cli, "--connection", "other", stdout=log, stderr=log)
                assert launcher.wait(timeout=8) == 0
                assert view()["daemon"] == identities[2]
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
            renamed = pending.result(timeout=5)
            assert renamed["daemon"] == identities[1], renamed
        command(a, "rename", "--connection", "server", "--tab", own[1]["tab"], "Server")
        launcher = a.start(cli, "--connection", "local", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        assert view()["daemon"] == identities[0]

    with scenario("disconnected GTK callers cancel queued tabs but keep the workspace of a created one"):
        @contextmanager
        def request(**body):
            with socket.socket(socket.AF_UNIX) as connection:
                connection.settimeout(8)
                connection.connect(a.env["GMUX_SOCKET"] + ".ui")
                connection.sendall((json.dumps(body) + "\n").encode())
                yield connection

        workspace = a.rpc("workspace-add", name="Disconnected")["workspace"]
        daemon_names = lambda: [item["name"] for item in a.rpc("_state", client=False)["execution"]["tabs"]]
        def assigned(daemon, workspace):
            saved = json.loads((a.config / "clients/gtk/state.json").read_text())["assignments"]
            return any(tab["daemon"] == daemon and target == workspace for tab, target in saved)
        with (a.config / ".execution.json.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with request(method="new", name="Created", workspace=workspace):
                wait_for(lambda: "Created" in daemon_names())
                wait_for(lambda: assigned(identities[0], workspace))
            # The blocked save still occupies GTK's local queue.
            with request(method="new", name="Queued", workspace=workspace,
                         _gmux_deadline_ns=time.monotonic_ns() + 200_000_000) as expired:
                assert json.loads(expired.makefile("rb").readline())["outcome"] == "not_started"
            with request(method="new", name="Queued", workspace=workspace):
                pass
        # A later local command proves that GTK has passed both queued requests.
        created = wait_for(lambda: next((item["id"] for item in view()["tabs"] if item["name"] == "Created"), None))
        a.rpc("close-tab", tab=created, connection="local")
        assert "Queued" not in daemon_names()
        # A remote daemon also reports its tab before saving it.
        with (b.config / ".execution.json.lock").open("a") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            pending = pool.submit(command, a, "new", "--connection", "server", "--name", "Remote", "--workspace", workspace)
            wait_for(lambda: assigned(identities[1], workspace))
            assert not pending.done(), "The command replied before its save completed"
            fcntl.flock(lock, fcntl.LOCK_UN)
            created = pending.result(timeout=5)["tab"]
        command(a, "close", "--tab", created, "--connection", "server")
        wait_for(lambda: len(view()["tabs"]) == 3)
        a.rpc("workspace-remove", workspace=workspace)

    with scenario("local and remote tabs show the owning active pane's branch and share subscriptions between windows"):
        for index in range(3):
            wait_for(lambda: tab(identities[index], own[index]["tab"])["branch"] == branches[index])
        second = a.rpc("new-window")["window"]
        wait_for(lambda: references(second) == references())
        for index, fixture in enumerate((a, b, c)):
            wait_for(lambda: tab(identities[index], own[index]["tab"], second)["branch"] == branches[index])
            info = fixture.rpc("status")
            assert info["git_subscribers"] == 2 and info["git"]["workers"] == 2
        subprocess.run(["git", "-C", str(b.path), "symbolic-ref", "HEAD", "refs/heads/remote-updated"],
                       check=True, capture_output=True)
        for window in (first, second):
            wait_for(lambda: tab(identities[1], own[1]["tab"], window)["branch"] == "remote-updated")
            assert tab(identities[0], own[0]["tab"], window)["branch"] == "local-branch"
        branches[1] = "remote-updated"
        other_directory = b.path / "different-pane"
        other_directory.mkdir()
        subprocess.run(["git", "-C", str(other_directory), "init", "--initial-branch=pane-branch"],
                       check=True, capture_output=True)
        split = a.rpc("split", window=first, connection="server", pane=own[1]["pane"])
        a.rpc("focus", window=first, connection="server", pane=split["pane"])
        b.rpc("send", pane=split["pane"], text="cd " + shlex.quote(str(other_directory)), paste=True, enter=True)
        wait_for(lambda: tab(identities[1], own[1]["tab"])["branch"] == "pane-branch")
        assert tab(identities[1], own[1]["tab"], second)["branch"] == "remote-updated"
        a.rpc("focus", window=first, connection="server", pane=own[1]["pane"])
        wait_for(lambda: tab(identities[1], own[1]["tab"])["branch"] == "remote-updated")
        b.rpc("close", pane=split["pane"])
        a.rpc("detach", window=second)
        for fixture in (a, b, c):
            wait_for(lambda: fixture.rpc("status")["git_subscribers"] == 1)

    with scenario("tabs created by other clients appear first in every receiving window without changing selection"):
        observer = a.rpc("new-window")["window"]
        wait_for(lambda: references(observer) == references())
        selections = [view(window)["active_reference"] for window in (first, observer)]
        original = references()
        prefix = []
        created_elsewhere = []
        for fixture, identity in ((b, identities[1]), (c, identities[2])):
            created_elsewhere.append((fixture, fixture.rpc("new", name="External tab")))
            prefix.insert(0, dict(daemon=identity, id=created_elsewhere[-1][1]["tab"]))
            for window in (first, observer):
                wait_for(lambda: references(window) == prefix + original)
            assert [view(window)["active_reference"] for window in (first, observer)] == selections
        for fixture, created_tab in created_elsewhere:
            fixture.rpc("close-tab", tab=created_tab["tab"])
        for window in (first, observer):
            wait_for(lambda: references(window) == original)
        a.rpc("detach", window=observer)
        wait_for(lambda: len(a.rpc("windows")["windows"]) == 1)

    with scenario("removing a definition detaches its rows and preserves its execution"):
        command(a, "connection", "remove", "other")
        wait_for(lambda: len(view()["tabs"]) == 2)
        wait_for(lambda: c.rpc("status")["remote_clients"] == 0)
        assert c.rpc("list")["tabs"][0]["id"] == own[2]["tab"]
        command(a, "connection", "add", addresses[2], "--name", "other", "--auth", "none")
        wait_for(lambda: len(view()["tabs"]) == 3)

    with scenario("explicit remote commands never infer local targets or ignore a connection selector"):
        a.rpc("focus", pane=own[0]["pane"])
        before = [f.rpc("_state", client=False)["execution"] for f in (a, b, c)]
        for method, params in [
            ("split", {}), ("close", {}), ("move", {"workspace": None}),
            ("metadata", {"pane": own[1]["pane"]}),
            ("send", {"pane": own[1]["pane"], "text": "DO_NOT_SEND"}),
            ("workspace-add", {"name": "Do not create"}),
        ]:
            assert "error" in a.rpc(method, connection="server", check=False, **params)
        for args in [("split",), ("close",), ("rpc", '{"method":"split"}')]:
            result = subprocess.run([str(cli), "--connection", "server", *args],
                env=dict(a.env, GMUX_PANE=str(own[0]["pane"])),
                text=True, capture_output=True, timeout=10)
            assert result.returncode != 0, result.stdout
        assert [f.rpc("_state", client=False)["execution"] for f in (a, b, c)] == before
        split = command(a, "--connection", "server", "split", "--pane", own[1]["pane"])
        assert split["daemon"] == identities[1]
        closed = command(a, "--connection", "server", "close", "--pane", split["pane"])
        assert closed["daemon"] == identities[1], closed
        wait_for(lambda: len(tab(identities[1], own[1]["tab"])["panes"]) == 1)

    with scenario("panes created through the app can run a program instead of a shell"):
        for selector, fixture in ((("--connection", "local"), a), (("--connection", "server"), b)):
            created = command(a, "new", *selector, "--name", "Program", "--", "sh", "-c", 'read x; exit "$1"', "sh", "3")
            split = command(a, "split", *selector, "--pane", created["pane"], "--", "sleep", "100")
            daemon_id = identities[0 if fixture is a else 1]
            assert created["daemon"] == split["daemon"] == daemon_id
            wait_for(lambda: [p["title"] for p in tab(daemon_id, created["tab"])["panes"]] == ["sh", "sleep"])
            refused = command(a, "new", *selector, "--", "missing-program", check=False)
            assert "daemon's PATH" in refused, refused
            fixture.rpc("send", client=False, pane=created["pane"], text="", enter=True)
            result = subprocess.run([str(cli), "wait", *selector, "--pane", str(created["pane"])],
                                    env=a.env, capture_output=True, timeout=10)
            assert result.returncode == 3, result
            command(a, "close", *selector, "--pane", split["pane"])
            wait_for(lambda: all(t["reference"] != dict(daemon=daemon_id, id=created["tab"]) for t in view()["tabs"]))

    with scenario("explicit remote creation keeps All Tabs visible and targets the chosen connection"):
        assert "error" in a.rpc("filter", connection="server", check=False)
        assert view()["filter"] == "all"
        assert all(t["visible"] for t in view()["tabs"])
        a.rpc("new", connection="server")
        selected = next(t for t in view()["tabs"] if t["reference"] == view()["active_reference"])
        created = dict(tab=selected["id"], pane=selected["active_pane"])
        assert selected["reference"]["daemon"] == identities[1]
        assert selected["panes"][0]["directory"] == str(Path(b.env["HOME"])), "New Tab inherited the selected pane's directory"
        assert len(a.rpc("_state", client=False)["execution"]["tabs"]) == 1
        assert len(b.rpc("_state")["execution"]["tabs"]) == 2
        a.rpc("send", text="printf '\\n%s%s\\n' REMOTE_UI_ INPUT", paste=True, enter=True)
        wait_for(lambda: "REMOTE_UI_INPUT" in b.rpc("read", pane=created["pane"])["text"].splitlines())
        wait_for(lambda: "REMOTE_UI_INPUT" in a.rpc("read")["text"].splitlines(), message="Remote viewport did not reach GTK")
        styled = a.rpc("read", ansi=True)["text"]
        assert "REMOTE_UI_INPUT" in styled and styled.endswith("\x1b[0m"), repr(styled)
        assert "REMOTE_UI_INPUT" not in a.rpc("read", pane=own[0]["pane"])["text"]
        a.rpc("action", name="split-down")
        assert view()["active_reference"]["daemon"] == identities[1]
        wait_for(lambda: len(tab(identities[1], created["tab"])["panes"]) == 2)
        # An implicit command uses the selected remote pane.
        assert a.rpc("close")["daemon"] == identities[1]
        wait_for(lambda: len(tab(identities[1], created["tab"])["panes"]) == 1)

    with scenario("All Tabs creates locally when a remote tab is selected"):
        remote_counts = [len(f.rpc("list")["tabs"]) for f in (b, c)]
        for method in ("action", "new"):
            a.rpc("filter", value="all")
            a.rpc("focus", connection="server", pane=own[1]["pane"])
            assert view()["active_reference"]["daemon"] == identities[1]
            assert view()["filter"] == "all"
            if method == "action":
                a.rpc(method, name="new")
            else:
                assert a.rpc(method)["daemon"] == identities[0]
            current = view()
            selected = next(t for t in current["tabs"] if t["reference"] == current["active_reference"])
            assert selected["reference"]["daemon"] == identities[0]
            assert selected .get("workspace") is None
            assert selected["panes"][0]["directory"] == str(Path(a.env["HOME"]))
            assert [len(f.rpc("list")["tabs"]) for f in (b, c)] == remote_counts

    with scenario("receiving workspaces span hosts without altering the remote desktop"):
        workspace = a.rpc("workspace-add", name="Mixed", directory=str(a.path))["workspace"]
        a.rpc("focus", connection="server", pane=created["pane"])
        a.rpc("move", workspace=workspace)
        a.rpc("focus", pane=own[0]["pane"])
        a.rpc("move", workspace=workspace)
        a.rpc("filter", workspace=workspace)
        assert {t["connection"] for t in view()["tabs"] if t["visible"]} == {local_name, "server"}
        command(a, "--connection", "server", "focus", "--pane", created["pane"])
        a.rpc("filter", workspace=workspace)
        assert view()["active_reference"]["daemon"] == identities[1]
        local = a.rpc("new", name="Workspace local")
        assert local["daemon"] == identities[0] and local["workspace"] == workspace
        assert tab(identities[0], local["tab"])["panes"][0]["directory"] == str(a.path)
        a.rpc("filter", value="all")
        added = a.rpc("new", connection="server", name="Workspace remote")
        a.rpc("move", workspace=workspace)
        a.rpc("filter", workspace=workspace)
        assert added["daemon"] == identities[1] and added .get("workspace") is None
        assert tab(identities[1], added["tab"])["workspace"] == workspace
        assert next(t for t in b.rpc("_state")["execution"]["tabs"] if t["id"] == added["tab"]).get("workspace") is None
        a.rpc("filter", value="all")
        a.rpc("search-tabs", query="other")
        assert [t["connection"] for t in view()["tabs"] if t["visible"]] == ["other"]
        a.rpc("filter", workspace=workspace)
        assert view()["active_tab"] is None
        a.rpc("action", name="search-tabs")
        a.rpc("search-tabs", query="")
        assert view()["active_reference"] in [t["reference"] for t in view()["tabs"] if t["visible"]]
        with WaylandInput() as native:
            for letter in "zzzz":
                native.key(ord(letter), True)
                native.key(ord(letter), False)
            wait_for(lambda: not any(t["visible"] for t in view()["tabs"]))
        a.rpc("search-tabs", query="")
        a.rpc("filter", value="all")
        a.rpc("screenshot", path=str(artifacts / "remote-window.png"))

    with scenario("CLI remote creation applies receiver directories and workspace membership in an open window"):
        a.rpc("workspace-edit", workspace=workspace, name="Mixed",
              directories={identities[0]: str(a.path), identities[1]: str(b.path)})
        created_cli = command(a, "--connection", "server", "new", "--workspace", workspace)
        assert created_cli["workspace"] == workspace
        routed_tab = wait_for(lambda: next((t for t in view()["tabs"]
            if t["reference"] == dict(daemon=identities[1], id=created_cli["tab"])), None))
        wait_for(lambda: tab(identities[1], created_cli["tab"])["workspace"] == workspace)
        assert routed_tab["panes"][0]["directory"] == str(b.path)
        assert next(t for t in b.rpc("_state")["execution"]["tabs"] if t["id"] == created_cli["tab"]).get("workspace") is None
        b.rpc("close", pane=created_cli["pane"])
        wait_for(lambda: all(t["reference"] != dict(daemon=identities[1], id=created_cli["tab"]) for t in view()["tabs"]))
        a.rpc("workspace-edit", workspace=workspace, name="Mixed", directories={identities[0]: str(a.path)})

    with scenario("notifications distinguish identical pane IDs on different hosts"):
        a.rpc("focus", connection="other", pane=own[2]["pane"])
        before = references()
        b.rpc("notify", pane=own[1]["pane"], title="Job", message="Remote origin alert")
        wait_for(lambda: tab(identities[1], own[1]["tab"])["unread"])
        assert references() == before, "Notifications must not reorder tabs"
        assert not tab(identities[0], own[0]["tab"])["unread"]
        assert not tab(identities[2], own[2]["tab"])["unread"]
        a.rpc("focus", connection="server", pane=own[1]["pane"])
        wait_for(lambda: not b.rpc("list")["tabs"][-1]["unread"])
        assert references() == before, "Reading notifications must not reorder tabs"
        command(a, "notify", "--title", "Job", "GUI_ACTIVE_REMOTE", env={key:value for key,value in a.env.items() if key != "GMUX_PANE"})
        assert not tab(identities[0], own[0]["tab"])["unread"]

    with scenario("explicit local IDs still target local execution while a remote pane is selected"):
        extra = a.rpc("_command", command=dict(method="new", name="Later local", directory=str(a.path)))["result"]
        wait_for(lambda: any(t["reference"] == dict(daemon=identities[0], id=extra["tab"]) for t in view()["tabs"]))
        a.rpc("focus", connection="other", pane=own[2]["pane"])
        a.rpc("send", pane=extra["pane"], text="printf '\\n%s%s\\n' LOCAL_ID_ ROUTING", paste=True, enter=True)
        wait_for(lambda: "LOCAL_ID_ROUTING" in a.rpc("read", pane=extra["pane"])["text"].splitlines())
        assert "LOCAL_ID_ROUTING" not in c.rpc("read", pane=own[2]["pane"])["text"]
        local_split = a.rpc("split", pane=extra["pane"])
        assert local_split["daemon"] == identities[0]
        a.rpc("close", pane=local_split["pane"])

    with scenario("local and remote tab churn preserves routing and rejects closed references"):
        a.rpc("filter", value="all")
        references = {(t["reference"]["daemon"], t["reference"]["id"]) for t in view()["tabs"]}
        for params, identity in (({}, identities[0]), ({"connection": "server"}, identities[1])):
            for index in range(12):
                created = a.rpc("new", name=f"Temporary {index}", **params)
                assert created["daemon"] == identity
                split = a.rpc("split", pane=created["pane"], **params)
                assert split["daemon"] == identity
                a.rpc("close-tab", tab=created["tab"], **params)
                wait_for(lambda: {(t["reference"]["daemon"], t["reference"]["id"]) for t in view()["tabs"]} == references)
                assert "error" in a.rpc("focus", pane=split["pane"], check=False, **params)
        assert all(t["connected"] for t in view()["tabs"])

    with scenario("a stalled remote leaves local and other connections responsive and cannot delay closing"):
        blocked_window = a.rpc("new-window")["window"]
        wait_for(lambda: len(view(blocked_window)["tabs"]) == len(view()["tabs"]))
        a.rpc("filter", window=blocked_window, value="all")
        os.kill(pb.pid, signal.SIGSTOP)
        try:
            with ThreadPoolExecutor(max_workers=1) as pool:
                pending = pool.submit(a.rpc, "new", window=blocked_window, connection="server",
                                      name="Slow remote creation", timeout=10)
                time.sleep(0.1)
                assert not pending.done()
                before = time.monotonic()
                local = a.rpc("new", window=blocked_window, name="Local during remote wait")
                other = a.rpc("new", window=blocked_window, connection="other", name="Other during remote wait")
                assert time.monotonic() - before < 2, "A stalled remote blocked unrelated connections"
                assert local["daemon"] == identities[0] and other["daemon"] == identities[2]
                os.kill(pb.pid, signal.SIGCONT)
                slow = pending.result(timeout=3)
                assert view(blocked_window)["active_reference"] == dict(daemon=identities[2], id=other["tab"]), "An earlier slow creation stole focus"
                a.rpc("close-tab", window=blocked_window, tab=local["tab"])
                a.rpc("close-tab", window=blocked_window, connection="other", tab=other["tab"])
                a.rpc("close-tab", window=blocked_window, connection="server", tab=slow["tab"])
                os.kill(pb.pid, signal.SIGSTOP)
                pending = pool.submit(a.rpc, "rename", window=blocked_window, connection="server",
                                      tab=added["tab"], name="Rename while paused", timeout=10, check=False)
                time.sleep(0.1)
                assert not pending.done()
                before = time.monotonic()
                a.rpc("detach", window=blocked_window)
                wait_for(lambda: all(w["id"] != blocked_window for w in a.rpc("windows")["windows"]), timeout=2)
                assert time.monotonic() - before < 2, "Closing waited for the stalled remote"
                try:
                    result = pending.result(timeout=2)
                    assert "error" in result, result
                except (ValueError, OSError):
                    # Destroying the window may close its public reply socket.
                    pass
        finally:
            os.kill(pb.pid, signal.SIGCONT)
        wait_for(lambda: b.rpc("status")["remote_clients"] == 1)
        wait_for(lambda: c.rpc("status")["remote_clients"] == 1)
        # The daemon may finish a rename it already accepted before frontend cancellation.
        a.rpc("rename", connection="server", tab=added["tab"], name="Remote after resume")

    with scenario("multiple windows retain independent selections and release streams on detach"):
        second = a.rpc("new-window")["window"]
        wait_for(lambda: len(view(second)["tabs"]) == len(view()["tabs"]))
        for f in (b, c):
            wait_for(lambda: f.rpc("status")["remote_clients"] == 2)
        a.rpc("focus", window=first, connection="other", pane=own[2]["pane"])
        a.rpc("focus", window=second, connection="server", pane=added["pane"])
        assert view()["active_reference"]["daemon"] == identities[2]
        assert view(second)["active_reference"] == dict(daemon=identities[1], id=added["tab"])
        selections = [view(window)["active_reference"] for window in (first, second)]
        command(a, "connection", "edit", "local", "--name", "desktop")
        for window in (first, second):
            wait_for(lambda: tab(identities[0], own[0]["tab"], window)["connection"] == "desktop")
        for binary in (daemon, cli):
            listed = subprocess.check_output([str(binary), "list", "--json", "--connection", "desktop"],
                                             env=a.env, text=True, timeout=10)
            assert json.loads(listed)["daemon"] == identities[0]
        assert [view(window)["active_reference"] for window in (first, second)] == selections
        command(a, "connection", "edit", "local", "--use-hostname")
        for window in (first, second):
            wait_for(lambda: tab(identities[0], own[0]["tab"], window)["connection"] == local_name)
        command(a, "connection", "edit", "server", "--name", "renamed")
        for window in (first, second):
            wait_for(lambda: tab(identities[1], added["tab"], window)["connection"] == "renamed")
            assert tab(identities[1], added["tab"], window)["workspace"] == workspace
        assert [view(window)["active_reference"] for window in (first, second)] == selections
        assert b.rpc("status")["remote_clients"] == 2
        a.rpc("send", window=second, text="printf '\\nMULTI_WINDOW_REMOTE_EDIT\\n'", paste=True, enter=True)
        wait_for(lambda: "MULTI_WINDOW_REMOTE_EDIT" in b.rpc("read", pane=added["pane"])["text"].splitlines())
        command(a, "connection", "edit", "renamed", "--name", "server")
        for window in (first, second):
            wait_for(lambda: tab(identities[1], added["tab"], window)["connection"] == "server")
        a.rpc("detach", window=first)
        wait_for(lambda: len(a.rpc("windows")["windows"]) == 1)
        for f in (b, c):
            wait_for(lambda: f.rpc("status")["remote_clients"] == 1)
        a.rpc("detach", window=second)
        assert app.wait(timeout=10) == 0
        for f in (b, c):
            wait_for(lambda: f.rpc("status")["remote_clients"] == 0)
        assert "error" in a.rpc("focus", connection="server", pane=added["pane"], check=False)
        saved = json.loads((a.config / "clients/gtk/state.json").read_text())["desktop"]
        assert len({(t["reference"]["daemon"], t["reference"]["id"]) for t in saved["tabs"]}) == len(saved["tabs"])
        def layout_panes(layout):
            if "Pane" in layout:
                return [layout["Pane"]]
            split = layout["Split"]
            return layout_panes(split["first"]) + layout_panes(split["second"])

        for saved_tab in saved["tabs"]:
            panes = layout_panes(saved_tab["layout"])
            assert all(p["daemon"] == saved_tab["reference"]["daemon"] for p in panes)
            assert saved_tab["active"] in panes
        assert saved["active"] == dict(daemon=identities[1], id=added["tab"])
        app = a.start_app(cli, stdout=log, stderr=log)
        first = a.rpc("windows")["windows"][0]["id"]
        wait_for(lambda: view()["active_reference"] == saved["active"])
        assert tab(identities[1], added["tab"])["workspace"] == workspace

    with scenario("window creation rejects disconnected streams before starting remote shells"):
        before = b.rpc("_state")["execution"]
        remote_access = b.rpc("connection-list")["remote_access"]
        remote_access["enabled"] = False
        b.rpc("connection-edit", connection="local", remote_access=remote_access)
        wait_for(lambda: not tab(identities[1], added["tab"])["connected"])
        for args in (("new",), ("split", "--pane", str(added["pane"]))):
            result = subprocess.run([str(cli), "--connection", "server", *args], env=a.env,
                                    text=True, capture_output=True, timeout=10)
            assert result.returncode != 0 and "Wait for reconnection" in result.stderr, result
        assert b.rpc("_state")["execution"] == before, "A rejected creation started a remote shell"
        assert not tab(identities[1], added["tab"])["connected"]
        remote_access.update(enabled=True, listen_address=addresses[1])
        b.rpc("connection-edit", connection="local", remote_access=remote_access)
        wait_for(lambda: tab(identities[1], added["tab"])["connected"])
        assert b.rpc("_state")["execution"] == before

    with scenario("queued directory launches retain their destination across default changes"):
        remote_access["enabled"] = False
        b.rpc("connection-edit", connection="local", remote_access=remote_access)
        wait_for(lambda: not tab(identities[1], added["tab"])["connected"])
        original = {t["id"] for t in b.rpc("list")["tabs"]}
        local_before = a.rpc("_state", client=False)["execution"]
        for path in (b.path, b.path.parent):
            launcher = a.start(cli, "--connection", "server", "--directory", str(path), stdout=log, stderr=log)
            assert launcher.wait(timeout=8) == 0
        launcher = a.start(cli, "--connection", "local", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        remote_access["enabled"] = True
        b.rpc("connection-edit", connection="local", remote_access=remote_access)
        def launched():
            return [t for t in b.rpc("list")["tabs"] if t["id"] not in original]
        wait_for(lambda: len(launched()) == 2)
        assert {t["panes"][0]["directory"] for t in launched()} == {str(b.path), str(b.path.parent)}
        assert a.rpc("_state", client=False)["execution"] == local_before
        for t in launched():
            b.rpc("close-tab", tab=t["id"])

    with scenario("offline startup automatically reconnects every window and preserves organization"):
        original_times = {t["id"]: t["created_at"] for t in b.rpc("list")["tabs"]}
        b.rpc("stop")
        assert pb.wait(timeout=10) == 0
        wait_for(lambda: not tab(identities[1], added["tab"])["connected"])
        assert tab(identities[1], added["tab"])["branch"] == ""
        assert tab(identities[1], added["tab"])["connection"] == "server", "Connectivity changed the routable connection name"
        a.rpc("filter", value="all")
        local = a.rpc("new", name="Local while disconnected")
        assert local["daemon"] == identities[0]
        a.rpc("detach")
        assert app.wait(timeout=10) == 0
        saved = json.loads((a.config / "clients/gtk/state.json").read_text())["desktop"]
        refs = [(t["reference"]["daemon"], t["reference"]["id"]) for t in saved["tabs"]]
        assert len(set(refs)) == len(refs), "Offline tabs were duplicated by presentation save"
        before = time.monotonic()
        app = a.start_app(cli, stdout=log, stderr=log)
        assert time.monotonic() - before < 3, "Offline host delayed local startup"
        first = a.rpc("windows")["windows"][0]["id"]
        second_window = a.rpc("new-window")["window"]
        time.sleep(3.5)
        before_idle = Path(f"/proc/{app.pid}/stat").read_text().split()
        idle_threads = len(list(Path(f"/proc/{app.pid}/task").iterdir()))
        idle_fds = len(list(Path(f"/proc/{app.pid}/fd").iterdir()))
        time.sleep(1)
        after_idle = Path(f"/proc/{app.pid}/stat").read_text().split()
        (artifacts / "remote-recovery-idle.json").write_text(json.dumps(dict(
            windows=2, cpu_ticks=sum(map(int, after_idle[13:15])) - sum(map(int, before_idle[13:15])),
            clock_ticks_per_second=os.sysconf("SC_CLK_TCK"),
            threads=idle_threads, file_descriptors=idle_fds,
            rss_pages=int(after_idle[23]),
        ), indent=2) + "\n")
        pb = start(b, log, addresses[1])
        wait_for(lambda: any(t["reference"] == dict(daemon=identities[1], id=added["tab"]) and t["connected"] for t in view()["tabs"]))
        wait_for(lambda: all(t["connected"] for t in a.rpc("list", window=second_window)["tabs"]))
        a.rpc("detach", window=second_window)
        assert tab(identities[1], added["tab"])["workspace"] == workspace
        assert {t["id"]: t["created_at"] for t in b.rpc("list")["tabs"]} == original_times
        timestamps = [t["created_at"] for t in view()["tabs"]]
        assert timestamps == sorted(timestamps, reverse=True), "Reconnecting must preserve creation order"

    with scenario("an enabled local daemon restarts while GTK and remote jobs keep running"):
        marker = c.path / "job-pid"
        c.rpc("send", pane=own[2]["pane"], text="sleep 120 & echo $! > " + shlex.quote(str(marker)), paste=True, enter=True)
        wait_for(lambda: marker.is_file())
        pid = int(marker.read_text())
        local_pid = a.rpc("status")["pid"]
        a.rpc("stop")
        assert pa.wait(timeout=10) == 0
        assert app.poll() is None
        wait_for(lambda: a.rpc("status")["pid"] != local_pid)
        wait_for(lambda: all(t["connected"] for t in view()["tabs"]
                             if t["reference"]["daemon"] == identities[0]))
        a.rpc("detach")
        assert app.wait(timeout=10) == 0
        assert pc.poll() is None and pb.poll() is None
        assert Path(f"/proc/{pid}").exists()
        for f in (b, c):
            wait_for(lambda: f.rpc("status")["remote_clients"] == 0)

print("PASS: native tabs across connections, filters, ownership, routing, reconnect, and local Quit")
