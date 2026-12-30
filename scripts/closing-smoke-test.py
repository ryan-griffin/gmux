#!/usr/bin/env python3
"""Check that closing and quitting confirm busy panes when the daemon closes them."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import socket
import time

from cargo_test_support import cargo_binary
from test_support import AppFixture, assert_stays, create_tab_when_connected, scenario, wait_for
from wayland_test_support import WaylandInput, ensure_wayland_session

ensure_wayland_session()
RETURN, TAB = 0xff0d, 0xff09
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)


@contextmanager
def delayed_saves(fixture):
    """Hold the execution lock behind a rename, so that later layout changes wait for its save."""
    with (fixture.config / ".execution.json.lock").open("a") as lock, socket.socket(socket.AF_UNIX) as connection:
        fcntl.flock(lock, fcntl.LOCK_EX)
        tab = fixture.rpc("list", client=False)["tabs"][-1]["id"]
        name = f"Waiting {time.monotonic_ns()}"
        connection.settimeout(8)
        connection.connect(fixture.env["GMUX_SOCKET"])
        connection.sendall((json.dumps(dict(method="rename", tab=tab, name=name)) + "\n").encode())
        wait_for(lambda: any(t["name"] == name for t in fixture.rpc("list", client=False)["tabs"]))
        yield
        fcntl.flock(lock, fcntl.LOCK_UN)
        assert json.loads(connection.makefile("rb").readline())["ok"]


with AppFixture(dict(desktop_notifications=False), prefix="gmux-closing-", env={"GTK_A11Y": "none"}) as fixture, \
        AppFixture(prefix="gmux-closing-remote-") as remote, (artifacts / "closing-smoke.log").open("w") as log:
    gtk = cargo_binary("gmux-gtk")
    address = remote.start_server(cargo_binary("gmux"), stdout=log, stderr=log)
    app = fixture.start_app(gtk, stdout=log, stderr=log)
    kept = create_tab_when_connected(fixture.env["GMUX_SOCKET"], name="Kept", directory=str(fixture.path))
    native = WaylandInput()

    def panes(owner=fixture):
        return [p["id"] for t in owner.rpc("list", client=False)["tabs"] for p in t["panes"]]

    def busy(pane, owner=fixture):
        return owner.rpc("metadata", client=False, pane=pane)["meta"]["busy"]

    # Both daemons number their panes from the start.
    daemons = {owner: owner.rpc("list", client=False)["daemon"] for owner in (fixture, remote)}

    def active(pane, owner=fixture):
        view = fixture.rpc("list")
        tab = next((t for t in view["tabs"] if t["reference"] == view["active_reference"]), None)
        return tab and (tab["reference"]["daemon"], tab["active_pane"]) == (daemons[owner], pane)

    def focused(pane, owner=fixture):
        view = fixture.rpc("renderer-info")
        return active(pane, owner) and view["window_active"] and view["viewport"]["focused"]

    def new_tab(name, owner=fixture):
        options = {} if owner is fixture else dict(connection="server")
        created = fixture.rpc("new", name=name, directory=str(owner.path), **options)
        wait_for(lambda: active(created["pane"], owner))
        wait_for(lambda: not busy(created["pane"], owner))
        return created

    def run(pane, command, owner=fixture):
        owner.rpc("send", client=False, pane=pane, text=command, enter=True)
        wait_for(lambda: busy(pane, owner))

    def process(file):
        return int(wait_for(lambda: file.exists() and file.read_text().strip()))

    def alive(pid):
        return Path(f"/proc/{pid}").exists()

    def confirming(pane, owner=fixture):
        """Whether a dialog has taken the focus from the pane."""
        return active(pane, owner) and not focused(pane, owner)

    fixture.rpc("connection-add", name="server", address=address, authentication=dict(mode="none"))
    wait_for(lambda: any(r["name"] == "server" for r in fixture.rpc("connection-list")["remotes"]))

    for owner, place in ((fixture, "local"), (remote, "remote")):
        with scenario(f"a {place} job started while a close waits is confirmed before it ends"):
            if owner is remote:
                new_tab("Remote kept", remote)
            for action in ("close", "close-active-tab"):
                created = new_tab("Later job", owner)
                pane, pid = created["pane"], owner.path / f"later-{action}"
                # The job starts in a pane that GTK has not selected.
                target = owner.rpc("split", client=False, pane=pane)["pane"] if action != "close" else pane
                wait_for(lambda: focused(pane, owner))
                with delayed_saves(owner):
                    # Repeating the action must not ask twice.
                    fixture.rpc("action", name=action)
                    fixture.rpc("action", name=action)
                    time.sleep(.3)
                    assert pane in panes(owner), "The close did not wait for the pending save"
                    run(target, f"sh -c 'echo $$ > {pid}; exec sleep 120'", owner)
                    job = process(pid)
                wait_for(lambda: pane not in panes(owner) or confirming(pane, owner))
                assert alive(job) and pane in panes(owner), "Closing ended a job without confirmation"
                native.tap(RETURN)
                wait_for(lambda: focused(pane, owner), message="The default response did not cancel closing")
                assert alive(job) and pane in panes(owner)
                # An explicit close does not ask.
                fixture.rpc("close-tab", tab=created["tab"], **({} if owner is fixture else dict(connection="server")))
                wait_for(lambda: pane not in panes(owner) and not alive(job))
                wait_for(lambda: not active(pane, owner))

    with scenario("a busy pane is confirmed without waiting for a pending save"):
        pane = new_tab("Busy")["pane"]
        run(pane, "sleep 120")
        for action in ("close", "close-active-tab", "quit"):
            wait_for(lambda: focused(pane))
            with delayed_saves(fixture):
                fixture.rpc("action", name=action)
                wait_for(lambda: confirming(pane), message="The confirmation waited for the save")
                native.tap(RETURN)
                wait_for(lambda: focused(pane), message="The default response did not cancel closing")
            assert pane in panes() and app.poll() is None
        fixture.rpc("close", pane=pane)
        wait_for(lambda: not active(pane))

    with scenario("quitting confirms a job in a tab whose creation is still being saved"):
        before = set(panes())
        file = fixture.path / "building"
        with (fixture.config / ".execution.json.lock").open("a") as lock, socket.socket(socket.AF_UNIX) as connection:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for pane in before:
                # Only the new pane is busy.
                if busy(pane):
                    fixture.rpc("send", client=False, pane=pane, text="\x03")
                    wait_for(lambda: not busy(pane))
            connection.settimeout(12)
            connection.connect(fixture.env["GMUX_SOCKET"] + ".ui")
            connection.sendall(b'{"method":"new","name":"building"}\n')
            building = wait_for(lambda: next(iter(set(panes()) - before), None))
            run(building, f"sh -c 'echo $$ > {file}; exec sleep 120'")
            job = process(file)
            assert "building" not in [t["name"] for t in fixture.rpc("list")["tabs"]]
            fixture.rpc("action", name="quit")
            time.sleep(.3)
            fcntl.flock(lock, fcntl.LOCK_UN)
            wait_for(lambda: app.poll() is not None or not alive(job) or confirming(building))
            time.sleep(.5)
            assert app.poll() is None and alive(job), "Quitting ended a job without confirmation"
        wait_for(lambda: confirming(building))
        native.tap(RETURN)
        # The new tab can appear after the dialog, which returns the focus to the earlier one.
        wait_for(lambda: fixture.rpc("renderer-info")["viewport"]["focused"],
                 message="The default response did not cancel quitting")
        assert app.poll() is None and alive(job) and building in panes()
        fixture.rpc("close", client=False, pane=building)
        wait_for(lambda: not alive(job))

    with scenario("quitting without busy panes stops the daemon at once"):
        fixture.rpc("action", name="quit")
        assert app.wait(timeout=8) == 0
        wait_for(lambda: not os.path.exists(fixture.env["GMUX_SOCKET"]))

    with scenario("repeating a confirmed quit does not ask again"):
        app = fixture.start_app(gtk, stdout=log, stderr=log)
        pane = create_tab_when_connected(fixture.env["GMUX_SOCKET"], name="Busy", directory=str(fixture.path))["pane"]
        wait_for(lambda: focused(pane))
        run(pane, "sleep 120")
        with delayed_saves(fixture):
            fixture.rpc("action", name="quit")
            wait_for(lambda: confirming(pane))
            # Keys after an early Tab are dropped until the dialog has opened.
            time.sleep(.6)
            native.tap(TAB)
            native.tap(RETURN)
            wait_for(lambda: focused(pane), message="The dialog did not confirm quitting")
            fixture.rpc("action", name="quit")
            assert_stays(lambda: focused(pane), .5, message="Repeating a confirmed quit asked again")
        assert app.wait(timeout=8) == 0
    native.close()

print("PASS: closing and quitting confirm busy panes")
