#!/usr/bin/env python3
"""Check native window creation, shared layouts, local navigation, and detach."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import os
import fcntl
import json
import time
from pathlib import Path
import sys
from unittest.mock import patch

import gi
gi.require_version("Gdk", "4.0")
gi.require_version("GioUnix", "2.0")
from gi.repository import Gdk, Gio, GioUnix, GLib

from clipboard_test_support import check_html
from progress_test_support import ProgressProbe
from cargo_test_support import cargo_binary
from test_support import AppFixture, assert_stays, create_tab_when_connected, directory_value, scenario, stop_process, wait_for
from wayland_test_support import compositor_paused, ensure_wayland_session, WaylandInput

ensure_wayland_session()
root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)

with AppFixture(dict(desktop_notifications=False), prefix="gmux-multi-window-", env={"GTK_A11Y": "none"}) as fixture, (artifacts / "multi-window-smoke.log").open("w") as log:
    app = fixture.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
    first = fixture.rpc("windows")["windows"][0]["id"]
    created = create_tab_when_connected(fixture.env["GMUX_SOCKET"], window=first, name="Original", directory=str(root))
    pane, tab = created["pane"], created["tab"]
    pane_reference = dict(daemon=created["daemon"], id=pane)

    def state(window):
        return fixture.rpc("list", window=window)

    def resources():
        lines = Path(f"/proc/{app.pid}/status").read_text().splitlines()
        result = {key.rstrip(":"): int(next(line.split()[1] for line in lines if line.startswith(key)))
                  for key in ("VmRSS:", "Threads:")}
        result["fds"] = len(list(Path(f"/proc/{app.pid}/fd").iterdir()))
        return result

    def wait_for_resources(ready, message):
        result = {}
        def check():
            result.update(resources())
            return ready(result)
        try:
            wait_for(check)
        except AssertionError as error:
            raise AssertionError(f"{message}: {result}") from error
        return result

    def settled_resources():
        """Wait for state saves, which can outlive their window, and for steady counts."""
        saves = (fixture.config / "clients/gtk").resolve()
        previous, since = None, 0
        def settled(result):
            nonlocal previous, since
            saving = any(Path(os.readlink(fd)).is_relative_to(saves) for fd in Path(f"/proc/{app.pid}/fd").iterdir())
            counts = None if saving else (result["fds"], result["Threads"])
            if counts is None or counts != previous:
                previous, since = counts, time.monotonic()
                return False
            return time.monotonic() - since >= .3
        return wait_for_resources(settled, "Open files and threads did not settle")

    with scenario("CLI and window action create additional windows over existing sessions"):
        launcher = fixture.start(cargo_binary("gmux-gtk"), "--new-window", stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        windows = wait_for(lambda: (windows if len(windows := fixture.rpc("windows")["windows"]) == 2 else None))
        second = next(w["id"] for w in windows if w["id"] != first)
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 2 and state(second)["tabs"])
        assert [t["id"] for t in state(first)["tabs"]] == [t["id"] for t in state(second)["tabs"]] == [tab]
        fixture.rpc("action", window=second, name="new-window")
        windows = wait_for(lambda: (windows if len(windows := fixture.rpc("windows")["windows"]) == 3 else None))
        third = next(w["id"] for w in windows if w["id"] not in (first, second))
        fixture.rpc("detach", window=third)
        wait_for(lambda: len(fixture.rpc("windows")["windows"]) == 2)
        assert app.poll() is None

    with scenario("desktop New Window action opens another window over existing sessions"):
        daemon_pid = fixture.rpc("status")["pid"]
        # Use the built executable and private fixture state for the same GIO
        # action launch GNOME uses from its icon menu and on middle-click.
        launch_env = dict(fixture.env, PATH=str(cargo_binary("gmux-gtk").parent) + os.pathsep + fixture.env["PATH"])
        with patch.dict(os.environ, launch_env):
            desktop = GioUnix.DesktopAppInfo.new_from_filename(str(root / "data/dev.gmux.Gmux.desktop"))
            assert desktop is not None
            assert "new-window" in desktop.list_actions()
            assert desktop.get_action_name("new-window") == "New Window"
            desktop.launch_action("new-window", Gio.AppLaunchContext())
            windows = wait_for(lambda: (windows if len(windows := fixture.rpc("windows")["windows"]) == 3 else None))
        third = next(w["id"] for w in windows if w["id"] not in (first, second))
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 3 and state(third)["tabs"])
        assert fixture.rpc("status")["pid"] == daemon_pid
        for window in (first, second, third):
            view = state(window)
            assert [t["id"] for t in view["tabs"]] == [tab]
            assert [p["id"] for p in view["tabs"][0]["panes"]] == [pane]
        fixture.rpc("detach", window=third)
        wait_for(lambda: len(fixture.rpc("windows")["windows"]) == 2)
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 2)
        assert app.poll() is None

    with scenario("new tabs appear and select together while other windows receive execution updates"):
        lock_path = fixture.config / "clients/gtk/.state.json.lock"
        # Creating a tab in a workspace waits for its assignment to be saved.
        workspace = fixture.rpc("workspace-add", name="Creations")["workspace"]
        with lock_path.open("w") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                pending = pool.submit(fixture.rpc, "new", window=first, name="Atomic insertion", workspace=workspace)
                observed = wait_for(lambda: next((t for t in state(second)["tabs"]
                                                 if t["name"] == "Atomic insertion"), None))
                assert not pending.done(), "Creation did not wait for its workspace assignment"
                assert_stays(lambda: [t["id"] for t in state(first)["tabs"]] == [tab]
                             and state(first)["active_tab"] == tab, .2,
                             message="The new tab moved the old selection before it could be selected")
                assert state(second)["active_tab"] == tab
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
            created = pending.result(timeout=12)
        view = state(first)
        assert view["tabs"][0]["id"] == view["active_tab"] == created["tab"] == observed["id"], view
        fixture.rpc("close-tab", window=first, tab=created["tab"])
        wait_for(lambda: len(state(second)["tabs"]) == 1)

    with scenario("overlapping creations keep the selection in place until the latest tab is ready"):
        execution_lock = fixture.config / ".execution.json.lock"
        with lock_path.open("w") as desktop, execution_lock.open("w") as execution, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(desktop, fcntl.LOCK_EX)
            try:
                earlier = pool.submit(fixture.rpc, "new", window=first, name="Earlier creation", workspace=workspace)
                wait_for(lambda: any(t["name"] == "Earlier creation" for t in state(second)["tabs"]))
                wait_for(lambda: "Earlier creation" in (fixture.config / "execution.json").read_text())
                fcntl.flock(execution, fcntl.LOCK_EX)
                try:
                    # Activating the action returns once the window has started the creation. A
                    # socket request replies only when it ends, so the earlier one could end first.
                    Gio.bus_get_sync(Gio.BusType.SESSION, None).call_sync(
                        "dev.gmux.Gmux", f"/dev/gmux/Gmux/window/{first}", "org.gtk.Actions", "Activate",
                        GLib.Variant("(sava{sv})", ("new", [], {})), None, Gio.DBusCallFlags.NONE, 5000, None)
                    fcntl.flock(desktop, fcntl.LOCK_UN)
                    first_created = earlier.result(timeout=12)
                    # The daemon has accepted the second command, but its reply
                    # cannot complete until this execution save is released.
                    latest = wait_for(lambda: next((t["id"] for t in fixture.rpc("list", client=False)["tabs"]
                                                    if t["id"] not in (tab, first_created["tab"])), None))
                    assert_stays(lambda: [t["id"] for t in state(first)["tabs"]] == [tab]
                                 and state(first)["active_tab"] == tab, .2,
                                 message="An earlier creation moved the selection while the latest was pending")
                finally:
                    fcntl.flock(execution, fcntl.LOCK_UN)
            finally:
                fcntl.flock(desktop, fcntl.LOCK_UN)
        wait_for(lambda: state(first)["active_tab"] == latest, message="The latest creation was not selected")
        view = state(first)
        assert [t["id"] for t in view["tabs"]] == [latest, first_created["tab"], tab], view
        for created in (latest, first_created["tab"]):
            fixture.rpc("close-tab", window=first, tab=created)
        wait_for(lambda: len(state(second)["tabs"]) == 1)

    with scenario("navigation while a creation saves keeps the later window selection"):
        # The second window confirms execution while the first defers its new row.
        # Focusing the existing pane, even though it was already active, expresses
        # a later user choice and must cancel the eventual creation reveal.
        with lock_path.open("w") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                pending = pool.submit(fixture.rpc, "new", window=first, name="Keep my selection", workspace=workspace)
                wait_for(lambda: any(t["name"] == "Keep my selection" for t in state(second)["tabs"]))
                assert not pending.done()
                fixture.rpc("focus", window=first, pane=pane)
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
            created = pending.result(timeout=12)
        wait_for(lambda: any(t["id"] == created["tab"] for t in state(first)["tabs"]))
        assert state(first)["active_tab"] == tab, "A delayed creation stole focus after navigation"
        fixture.rpc("close-tab", window=first, tab=created["tab"])
        wait_for(lambda: len(state(second)["tabs"]) == 1)

    with scenario("a failed workspace save still reports the created tab"):
        desktop_path = fixture.config / "clients/gtk/state.json"
        saved = desktop_path.read_bytes()
        with lock_path.open("w") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                pending = pool.submit(fixture.rpc, "new", window=first, name="Unsaved insertion",
                                      workspace=workspace)
                observed = wait_for(lambda: next((t for t in state(second)["tabs"]
                                                 if t["name"] == "Unsaved insertion"), None))
                desktop_path.write_text("invalid JSON")
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
            try:
                created = pending.result(timeout=12)
                assert created["tab"] == observed["id"] and created["workspace"] is None, created
                assert "Could not add the tab to its workspace" in created["warning"], created
                wait_for(lambda: any(t["id"] == observed["id"] for t in state(first)["tabs"]))
            finally:
                desktop_path.write_bytes(saved)
        fixture.rpc("close-tab", window=first, tab=observed["id"])
        wait_for(lambda: len(state(second)["tabs"]) == 1)
        fixture.rpc("workspace-remove", workspace=workspace)

    with scenario("each window copies its own selection with both GTK MIME representations"), WaylandInput() as native:
        temporary = fixture.rpc("new", window=first, name="Clipboard selections")
        selected_pane = temporary["pane"]
        wait_for(lambda: len(state(second)["tabs"]) == 2)
        for window in [first, second]:
            fixture.rpc("focus", window=window, pane=selected_pane)
        probe = ProgressProbe(fixture, selected_pane)
        def output(text, color):
            probe.write("\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07"
                        + f"\x1b[38;2;{color}m" + text + "\x1b[0m\r\n\x1b]133;D;0\x07")
        output("first <界>e\u0301", "17;34;51")
        fixture.rpc("action", window=first, name="select-output")
        wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=selected_pane)["viewport"]["selection"])
        output("second &🙂", "68;85;102")
        fixture.rpc("action", window=second, name="select-output")
        wait_for(lambda: fixture.rpc("renderer-info", window=second, pane=selected_pane)["viewport"]["selection"])
        for window, text in [(first, "first <界>e\u0301"), (second, "second &🙂"), (first, "first <界>e\u0301")]:
            fixture.rpc("action", window=window, name="copy")
            wait_for(lambda: native.clipboard_text() == text)
            check_html(dict(text=text, html=native.clipboard_text("text/html")))
        fixture.rpc("close-tab", tab=temporary["tab"])
        for window in [first, second]:
            fixture.rpc("focus", window=window, pane=pane)

    with scenario("shared tabs and workspaces preserve each window's UI choices"):
        workspace = fixture.rpc("workspace-add", window=first, name="Shared workspace", directory=str(root))["workspace"]
        other = fixture.rpc("new", window=first, name="Project", workspace=workspace)
        wait_for(lambda: len(state(second)["tabs"]) == 2 and len(state(second)["workspaces"]) == 1)
        assert state(first)["active_tab"] == other["tab"] and state(second)["active_tab"] == tab
        fixture.rpc("filter", window=first, workspace=workspace)
        fixture.rpc("filter", window=second, value="all")
        fixture.rpc("action", window=second, name="sidebar")
        fixture.rpc("search-tabs", window=second, query="Original")
        assert state(first)["sidebar_visible"] and not state(second)["sidebar_visible"]
        assert state(first)["tab_search"] == "" and state(second)["tab_search"] == "Original"
        fixture.rpc("rename", window=first, tab=tab, name="Original renamed")
        wait_for(lambda: next(t for t in state(second)["tabs"] if t["id"] == tab)["name"] == "Original renamed")
        assert state(first)["filter"] == {"workspace": workspace}
        assert state(second)["filter"] == "all"
        assert state(first)["active_tab"] == other["tab"] and state(second)["active_tab"] == tab
        fixture.rpc("search-tabs", window=second, query="")
        fixture.rpc("filter", window=first, value="all")
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("deleting a selected empty workspace selects a tab in every window"):
        for query, selected in (("", {tab, other["tab"]}), ("Project", {other["tab"]}), ("no match", {None})):
            empty = fixture.rpc("workspace-add", window=first, name="Empty")["workspace"]
            for window in (first, second):
                wait_for(lambda: len(state(window)["workspaces"]) == 2)
                fixture.rpc("search-tabs", window=window, query=query)
                fixture.rpc("filter", window=window, workspace=empty)
                assert state(window)["active_tab"] is None
            fixture.rpc("workspace-remove", window=first, workspace=empty)
            for window in (first, second):
                view = wait_for(lambda: view if (view := state(window))["filter"] == "all" else None)
                assert view["active_tab"] in selected, (query, view)
                shown = fixture.rpc("renderer-info", window=window)["terminal"]
                assert shown == (None if query == "no match" else "gsk"), (query, shown)
        for window in (second, first):
            fixture.rpc("search-tabs", window=window, query="")
            fixture.rpc("focus", window=window, pane=pane)

    def type_text(text):
        for char in text:
            native.key(ord(char), True)
            native.key(ord(char), False)

    def start_focus_taker():
        """Take focus with a small window, since covered windows may not draw."""
        return fixture.start(sys.executable, "-c", """
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk
app = Gtk.Application()
def activate(app):
    window = Gtk.ApplicationWindow(application=app, default_width=200, default_height=200)
    window.present()
app.connect("activate", activate)
app.run()
""", stdout=log, stderr=log)

    with scenario("shared changes keep typing in the tab search and leave its narrow sidebar open"), WaylandInput() as native:
        split = fixture.rpc("split", window=first, pane=pane)
        fixture.rpc("resize", window=first, width=500, height=600)
        wait_for(lambda: state(first)["sidebar_collapsed"]
                 and fixture.rpc("renderer-info", window=first)["window_size"] == [500, 600])
        # Crossing the breakpoint hides the content for a frame, then restores its focus.
        time.sleep(.3)
        fixture.rpc("action", window=first, name="search-tabs")
        wait_for(lambda: fixture.rpc("renderer-info", window=first)["window_active"])
        query = ""
        changes = [("rename", dict(tab=other["tab"], name="Changed elsewhere")),
                   ("rename", dict(tab=tab, name="Renamed elsewhere")), ("close", dict(pane=split["pane"]))]
        for text, (method, change) in zip("ren", changes):
            type_text(text)
            query += text
            wait_for(lambda: state(first)["tab_search"] == query, message=f"The search did not receive {text!r}")
            fixture.rpc(method, client=False, **change)
            wait_for(lambda: all(t["name"] == change["name"] for t in state(first)["tabs"] if t["id"] == change["tab"])
                     if method == "rename" else
                     len(next(t for t in state(first)["tabs"] if t["id"] == tab)["panes"]) == 1)
            assert state(first)["sidebar_visible"], "A shared change closed the sidebar"
        type_text("a")
        wait_for(lambda: state(first)["tab_search"] == "rena", message="A closed pane moved focus or selected the query")
        fixture.rpc("search-tabs", window=first, query="")
        fixture.rpc("rename", window=first, tab=other["tab"], name="Project")
        fixture.rpc("resize", window=first, width=1120, height=740)
        wait_for(lambda: not state(first)["sidebar_collapsed"])
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("using the sidebar in a narrow window keeps its wide visibility and the saved default"), WaylandInput() as native:
        def saved():
            return json.loads(fixture.settings_path.read_text())["show_sidebar"]
        def resize(width, collapsed, visible):
            fixture.rpc("resize", window=first, width=width, height=740)
            wait_for(lambda: (state(first)["sidebar_collapsed"], state(first)["sidebar_visible"]) == (collapsed, visible),
                     message=f"Resizing to {width} did not leave the sidebar {'open' if visible else 'closed'}")
            time.sleep(.3)  # Crossing the breakpoint hides the content for a frame
        def search_tabs():
            fixture.rpc("action", window=first, name="search-tabs")
            wait_for(lambda: state(first)["sidebar_visible"]
                     and fixture.rpc("renderer-info", window=first)["window_active"])
            time.sleep(.3)
        def terminal_focused():
            wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=pane)["viewport"]["focused"],
                     message="Resizing did not leave the terminal focused")
        # The other window hid its sidebar last, so the saved default differs from this window.
        assert state(first)["sidebar_visible"] and not saved()
        resize(500, True, False)
        search_tabs()
        type_text("o")
        wait_for(lambda: state(first)["tab_search"] == "o")
        resize(1120, False, True)
        type_text("r")
        wait_for(lambda: state(first)["tab_search"] == "or", message="Widening moved focus or selected the query")
        fixture.rpc("search-tabs", window=first, query="")
        for visible in (True, False):
            if not visible:
                fixture.rpc("action", window=first, name="sidebar")
                fixture.rpc("action", window=second, name="sidebar")
                wait_for(saved, message="Showing the sidebar in a wide window was not saved")
            default = saved()
            if visible:
                search_tabs()
            resize(500, True, False)
            terminal_focused()
            search_tabs()
            assert saved() == default, "Opening the overlay changed the saved default"
            native.key(Gdk.KEY_Return, True)
            native.key(Gdk.KEY_Return, False)
            wait_for(lambda: not state(first)["sidebar_visible"], message="Picking a tab left the overlay open")
            resize(1120, False, visible)
            terminal_focused()
            assert saved() == default, "Using the overlay changed the saved default"
        resize(500, True, False)
        search_tabs()
        resize(1120, False, False)
        terminal_focused()
        fixture.rpc("action", window=first, name="sidebar")
        fixture.rpc("action", window=second, name="sidebar")
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("crossing the breakpoint keeps newly requested focus"), WaylandInput() as native:
        def cross(width):
            fixture.rpc("resize", window=first, width=width, height=740)
            # Poll without sleeping to act within the frame that crosses the breakpoint.
            deadline = time.monotonic() + 5
            while state(first)["sidebar_collapsed"] != (width == 500):
                assert time.monotonic() < deadline, f"Resizing to {width} did not cross the breakpoint"
        def check_search(message):
            time.sleep(.3)
            type_text("o")
            wait_for(lambda: state(first)["tab_search"] == "o", message=message)
            fixture.rpc("search-tabs", window=first, query="")
        other_pane = fixture.rpc("split", window=first, pane=pane)["pane"]
        for width in (500, 1120):
            fixture.rpc("focus", window=first, pane=pane)
            wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=pane)["viewport"]["focused"])
            cross(width)
            fixture.rpc("focus", window=first, pane=other_pane)
            time.sleep(.3)
            assert fixture.rpc("renderer-info", window=first, pane=other_pane)["viewport"]["focused"], (
                f"Resizing to {width} overrode a newly focused pane")
        cross(500)
        fixture.rpc("action", window=first, name="search-tabs")
        check_search("Narrowing took focus from the tab search")
        cross(1120)
        check_search("Widening moved focus from the tab search")
        # Shared updates also restore focus, so they must not end the crossing early.
        resizing = True
        def rename():
            while resizing:
                for name in ("Changed during resize", "Project"):
                    fixture.rpc("rename", client=False, tab=other["tab"], name=name)
        with ThreadPoolExecutor(1) as executor:
            renames = executor.submit(rename)
            try:
                for _ in range(3):
                    cross(500)
                    fixture.rpc("action", window=first, name="search-tabs")
                    time.sleep(.3)
                    cross(1120)
                    check_search("A shared update during a crossing moved focus from the tab search")
            finally:
                resizing = False
            renames.result()
        fixture.rpc("close", window=first, pane=other_pane)
        fixture.rpc("focus", window=first, pane=pane)

    # `compositor_paused` needs a window that is idle, so without a blinking cursor, and
    # drawn by Cairo, since GPU drivers wait for the compositor while drawing.
    with AppFixture(dict(desktop_notifications=False), prefix="gmux-paused-", env={
            "GTK_A11Y": "none", "GMUX_APP_ID": "dev.gmux.Gmux.Paused", "GSK_RENDERER": "cairo"}) as paused:
        settings = paused.path / "config/gtk-4.0/settings.ini"
        settings.parent.mkdir(parents=True)
        settings.write_text("[Settings]\ngtk-cursor-blink=false\n")
        paused.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
        paused_pane = create_tab_when_connected(paused.env["GMUX_SOCKET"], directory=str(root))["pane"]

        def info():
            return paused.rpc("renderer-info")
        def wait_idle():
            def idle():
                frame = info()["frame_counter"]
                time.sleep(.2)
                return info()["frame_counter"] == frame
            wait_for(idle, message="The window kept drawing")
        def crossed(narrow):
            return paused.rpc("list")["sidebar_collapsed"] == narrow

        with scenario("crossing the breakpoint back within a frame keeps focus in the tab search"), WaylandInput() as native:
            paused.rpc("resize", width=1120, height=740)
            wait_for(lambda: info()["window_size"] == [1120, 740])
            paused.rpc("action", name="search-tabs")
            wait_for(lambda: info()["window_active"])
            wait_idle()
            # A whole frame at the narrow width would rightly move focus out of the hidden sidebar.
            with compositor_paused():
                paused.rpc("resize", width=500, height=740)
                wait_for(lambda: crossed(True), message="The paused window did not cross the breakpoint")
                paused.rpc("resize", width=1120, height=740)
            wait_for(lambda: crossed(False))
            time.sleep(.3)
            type_text("o")
            wait_for(lambda: paused.rpc("list")["tab_search"] == "o",
                     message="Crossing back moved focus from the tab search")

        with scenario("a resize requested in the frame of a focus change is applied"):
            paused.rpc("search-tabs", query="")
            paused.rpc("focus", pane=paused_pane)
            wait_for(lambda: info()["viewport"]["focused"])
            focus_taker = start_focus_taker()
            try:
                wait_for(lambda: not info()["window_active"])
                wait_idle()
                # Closing the other window activates the window with an event that repeats its old
                # size. Hold the window's next frame until it has the event and the request.
                with compositor_paused():
                    frame = info()["frame_counter"]
                    paused.rpc("search-tabs", query="o")
                    wait_for(lambda: info()["frame_counter"] > frame)
                    paused.rpc("resize", width=1000, height=700)
                    stop_process(focus_taker)
            finally:
                stop_process(focus_taker)
            wait_for(lambda: info()["window_active"])
            wait_idle()
            assert info()["window_size"] == [1000, 700], "The focus change discarded the requested size"

    with scenario("a terminal keeps receiving input when its tab's other panes change"), WaylandInput() as native:
        typed = fixture.rpc("new", window=first, name="Typing")
        def type_and_check(text):
            type_text(text)
            wait_for(lambda: text in fixture.rpc("read", pane=typed["pane"])["text"],
                     message=f"The focused terminal did not receive {text!r}")
        wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=typed["pane"])["viewport"]["focused"])
        wait_for(lambda: fixture.rpc("renderer-info", window=first)["window_active"])
        fixture.rpc("send", pane=typed["pane"], text="stty echo; printf 'ECHO %s\\n' ON; exec cat", enter=True)
        wait_for(lambda: "ECHO ON" in fixture.rpc("read", pane=typed["pane"])["text"])
        type_and_check("before")
        def panes():
            return len(next(t for t in state(first)["tabs"] if t["id"] == typed["tab"])["panes"])
        for index, how in enumerate(("close", "exit")):
            split = fixture.rpc("split", client=False, pane=typed["pane"])
            wait_for(lambda: panes() == 2)
            time.sleep(.2)  # GTK moves focus off a reparented widget after the change
            type_and_check(f"split{'ab'[index]}")
            if how == "close":
                fixture.rpc("close", client=False, pane=split["pane"])
            else:
                fixture.rpc("send", pane=split["pane"], text="exit", enter=True)
            wait_for(lambda: panes() == 1)
            time.sleep(.2)
            type_and_check(how)
        fixture.rpc("close-tab", window=first, tab=typed["tab"])
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("closing a dialog focuses the terminal shown after its focused pane was closed"), WaylandInput() as native:
        kept = fixture.rpc("new", window=first, name="Kept")
        fixture.rpc("send", pane=kept["pane"], text="stty echo; printf 'ECHO %s\\n' ON; exec cat", enter=True)
        wait_for(lambda: "ECHO ON" in fixture.rpc("read", pane=kept["pane"])["text"])
        def focused(pane):
            return fixture.rpc("renderer-info", window=first, pane=pane)["viewport"]["focused"]
        for text, target in (("pane", "split"), ("tab", "new")):
            closing = fixture.rpc(target, window=first, **(dict(pane=kept["pane"]) if target == "split" else {}))["pane"]
            wait_for(lambda: focused(closing) and fixture.rpc("renderer-info", window=first)["window_active"])
            fixture.rpc("action", window=first, name="palette")
            wait_for(lambda: not focused(closing), message="The command palette did not take focus")
            fixture.rpc("close", client=False, pane=closing)
            wait_for(lambda: all(p["id"] != closing for t in state(first)["tabs"] for p in t["panes"]))
            assert state(first)["active_tab"] == kept["tab"]
            assert not focused(kept["pane"]), "A shared change took focus from the command palette"
            native.key(0xff1b, True)  # Escape
            native.key(0xff1b, False)
            wait_for(lambda: focused(kept["pane"]), message=f"Closing the palette after its {text} closed did not focus the terminal")
            time.sleep(.5)  # GTK moves focus again if it was left in the closed dialog
            assert focused(kept["pane"]), "The terminal lost focus after the dialog was removed"
            type_text(text)
            wait_for(lambda: text in fixture.rpc("read", pane=kept["pane"])["text"], message="The terminal did not receive input")
        fixture.rpc("close-tab", window=first, tab=kept["tab"])
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("keys pressed while the command palette opens reach it"), WaylandInput() as native:
        def focused(pane):
            return fixture.rpc("renderer-info", window=first, pane=pane)["viewport"]["focused"]
        def panes():
            return next(t for t in state(first)["tabs"] if t["id"] == tab)["panes"]
        wait_for(lambda: focused(pane) and fixture.rpc("renderer-info", window=first)["window_active"])
        # Libadwaita maps the palette's content two frames after it opens.
        fixture.rpc("action", window=first, name="palette")
        native.tap(0xff1b)  # Escape
        wait_for(lambda: focused(pane), message="Escape did not close the opening palette")
        fixture.rpc("action", window=first, name="palette")
        type_text("split down")
        native.tap(0xff0d)  # Return
        wait_for(lambda: len(panes()) == 2, message="The opening palette lost its first keys")
        fixture.rpc("close", window=first, pane=next(p["id"] for p in panes() if p["id"] != pane))

    with scenario("a palette command does not run on the pane that replaced its target"), WaylandInput() as native:
        def tab_ids():
            return [t["id"] for t in state(first)["tabs"]]
        def replace_target(query):
            """Choose a palette command, then end the shell of the pane it was opened on."""
            chosen = fixture.rpc("new", window=first, name="Chosen")
            wait_for(lambda: focused(chosen["pane"]) and fixture.rpc("renderer-info", window=first)["window_active"])
            fixture.rpc("action", window=first, name="palette")
            type_text(query)
            fixture.rpc("send", client=False, pane=chosen["pane"], text="exit", enter=True)
            wait_for(lambda: chosen["tab"] not in tab_ids())
            assert state(first)["active_tab"] == kept["tab"]
            native.tap(Gdk.KEY_Return)
        kept = fixture.rpc("new", window=first, name="Kept")
        for query in ("close pane", "close tab"):
            replace_target(query)
            wait_for(lambda: kept["tab"] not in tab_ids() or focused(kept["pane"]), message="Enter did not close the palette")
            assert_stays(lambda: kept["tab"] in tab_ids(), .5, message=f"{query!r} closed the replacement pane")
        before = tab_ids()
        replace_target("new tab")
        added = wait_for(lambda: next((t for t in state(first)["tabs"] if t["id"] not in before), None),
                         message="A command without a pane did not run")
        for closing in (added["id"], kept["tab"]):
            fixture.rpc("close-tab", window=first, tab=closing)
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("pane shortcuts leave a hidden terminal alone while a search has focus"), WaylandInput() as native:
        def press(key):
            for modifier in (Gdk.KEY_Control_L, Gdk.KEY_Shift_L):
                native.key(modifier, True)
            native.tap(key)
            for modifier in (Gdk.KEY_Shift_L, Gdk.KEY_Control_L):
                native.key(modifier, False)
        def resize_to(width):
            fixture.rpc("resize", window=first, width=width, height=740)
            wait_for(lambda: state(first)["sidebar_collapsed"] == (width == 500))
            time.sleep(.3)  # Crossing the breakpoint hides the content for a frame
        def search_for(action):
            fixture.rpc("action", window=first, name=action)
            wait_for(lambda: not focused(hidden["pane"]) and fixture.rpc("renderer-info", window=first)["window_active"])
            time.sleep(.3)
        def pasted():
            text = fixture.rpc("read", pane=hidden["pane"])["text"]
            return any(word in text for word in ("clip", "snip", "found"))
        def close_from_search():
            """Press Close Pane in the tab search, and return once it was handled."""
            before = state(first)["tab_search"]
            press(Gdk.KEY_w)
            type_text("x")  # The app handles keys in order, but not together with RPC requests.
            wait_for(lambda: state(first)["tab_search"] != before, message="The tab search lost a key after the shortcut")
        def copied_from_find():
            # Until Find has text to copy, the clipboard belongs to this test, which cannot read it.
            press(Gdk.KEY_a)
            press(Gdk.KEY_c)
            return native.clipboard_text()
        hidden = fixture.rpc("new", window=first, name="Invisible")
        wait_for(lambda: focused(hidden["pane"]))
        # Different words keep the first copy from passing for the second.
        for width, word in ((1120, "clip"), (500, "snip")):
            resize_to(width)
            search_for("search-tabs")
            type_text(word)
            wait_for(lambda: state(first)["tab_search"] == word, message="The tab search did not receive its text")
            press(Gdk.KEY_a)
            press(Gdk.KEY_c)
            wait_for(lambda: native.clipboard_text() == word, message="The tab search did not copy its text")
            fixture.rpc("search-tabs", window=first, query="")
            press(Gdk.KEY_v)
            wait_for(lambda: state(first)["tab_search"] == word, message="The tab search did not paste its text")
            assert not pasted(), "A paste in the tab search reached the terminal"
            fixture.rpc("search-tabs", window=first, query="Project")
            close_from_search()
            assert_stays(lambda: hidden["tab"] in tab_ids(), .5, message="A shortcut closed a pane that the tab search hides")
            fixture.rpc("search-tabs", window=first, query="")
        # An open sidebar still covers the pane when the search is empty.
        close_from_search()
        assert_stays(lambda: hidden["tab"] in tab_ids(), .5, message="A shortcut closed a pane behind the sidebar")
        fixture.rpc("search-tabs", window=first, query="")
        resize_to(1120)
        fixture.rpc("focus", window=first, pane=hidden["pane"])
        wait_for(lambda: focused(hidden["pane"]))
        search_for("find")
        native.set_clipboard_text("found")
        press(Gdk.KEY_v)
        wait_for(lambda: copied_from_find() == "found", context=GLib.MainContext.default(), exceptions=(GLib.Error,),
                 message="Find did not paste the clipboard")
        assert_stays(lambda: not pasted(), .5, message="A paste in Find reached the terminal")
        press(Gdk.KEY_w)
        wait_for(lambda: hidden["tab"] not in tab_ids(), message="Find kept the shortcut from closing the visible pane")
        fixture.rpc("action", window=first, name="find")
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("keys pressed while editors and confirmations open reach them"), WaylandInput() as native:
        wait_for(lambda: focused(pane) and fixture.rpc("renderer-info", window=first)["window_active"])
        received = fixture.path / "early-keys"
        # Keep drawing frames. When idle, a dialog's first frame comes before the second key.
        output = "while :; do printf .; sleep .005; done"
        fixture.rpc("send", window=first, pane=pane, text=f"{output} & cat > {received}; kill $!\r")
        wait_for(received.exists)

        def enter_twice():
            # GTK ignores the second press while the first activates the default button.
            native.tap(0xff0d)
            time.sleep(.06)
            native.tap(0xff0d)

        def rename_tab():
            # Return once the dialog is presented, so that the next keys arrive while it opens.
            target = GLib.Variant("s", f"{created['daemon']}:{tab}")
            Gio.bus_get_sync(Gio.BusType.SESSION).call_sync(
                "dev.gmux.Gmux", f"/dev/gmux/Gmux/window/{first}", "org.gtk.Actions", "Activate",
                GLib.Variant("(sava{sv})", ("rename-tab", [target], {})),
                None, Gio.DBusCallFlags.NONE, 3000)

        def window_size():
            return fixture.rpc("renderer-info", window=first)["window_size"]

        def resize(size):
            fixture.rpc("resize", window=first, width=size[0], height=size[1])
            wait_for(lambda: window_size() == size)
            time.sleep(.3)
        original_size = window_size()
        # In a narrow window, the opening dialog becomes a bottom sheet between keys.
        for name, size in (("early", original_size), ("narrow", [420, 600]), ("sheet", [420, 600])):
            resize(size)
            rename_tab()
            for char in name:
                native.tap(ord(char))
                time.sleep(.012)
            enter_twice()
            wait_for(lambda: next(t for t in state(first)["tabs"] if t["id"] == tab)["name"] == name,
                     message=f"The rename dialog opening at {size} lost its first keys")
            wait_for(lambda: focused(pane))
        resize(original_size)
        # An early Tab moves to Cancel, which a later Enter activates.
        rename_tab()
        native.tap(ord("q"))
        native.tap(0xff09)
        time.sleep(.3)
        native.tap(0xff0d)
        wait_for(lambda: focused(pane))
        assert next(t for t in state(first)["tabs"] if t["id"] == tab)["name"] == name, "An early Tab was lost"

        # The first keys belong to the editor, not to the list that opened it.
        fixture.rpc("action", window=first, name="manage-workspaces")
        time.sleep(.5)
        native.tap(0xff0d)
        type_text("early")
        enter_twice()
        early = wait_for(lambda: next((w for w in state(first)["workspaces"] if w["name"] == "early"), None),
                         message="The opening workspace editor lost its first keys")
        time.sleep(.5)
        native.tap(0xff1b)
        wait_for(lambda: focused(pane), message="The second Enter opened another workspace editor")
        fixture.rpc("workspace-remove", workspace=early["id"])

        def cancel_closing(key, delay=0):
            fixture.rpc("action", window=first, name="close")
            wait_for(lambda: not focused(pane))
            time.sleep(delay)
            native.tap(key)
            wait_for(lambda: tab not in [t["id"] for t in state(first)["tabs"]] or focused(pane),
                     message="A key did not cancel the confirmation")
            assert tab in [t["id"] for t in state(first)["tabs"]], "A key confirmed closing the pane"
        for key in (0xff0d, 0x20, 0xff1b):
            cancel_closing(key)
        # In short windows, Libadwaita focuses the destructive button unless told otherwise.
        resize([900, 300])
        cancel_closing(0xff0d, delay=.5)
        resize(original_size)
        assert received.read_bytes() == b"", "An early key reached the terminal behind a dialog"
        fixture.rpc("send", window=first, pane=pane, text="\x03")

    with scenario("a late reply changes the view only if the user has not navigated"), WaylandInput() as native:
        def shown(target):
            return next(t for t in state(first)["tabs"] if t["id"] == target)
        def has(target):
            return any(p["id"] == target for t in state(first)["tabs"] for p in t["panes"])
        def daemon_panes():
            return {p["id"] for t in fixture.rpc("list", client=False)["tabs"] for p in t["panes"]}
        def window_active():
            return fixture.rpc("renderer-info", window=first)["window_active"]
        def act(name):
            fixture.rpc("action", window=first, name=name)
        def press(symbol, *modifiers):
            for modifier in modifiers:
                native.key(modifier, True)
            native.tap(symbol)
            for modifier in reversed(modifiers):
                native.key(modifier, False)
        @contextmanager
        def held_save():
            with execution_lock.open("w") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                yield
        def open_find():
            act("find")
            wait_for(lambda: not focused(pane), message="Find did not take focus")
        def open_search():
            act("search-tabs")
            wait_for(lambda: not focused(pane), message="Search Tabs did not take focus")
            type_text("loc")
            wait_for(lambda: state(first)["tab_search"] == "loc")
        def open_palette():
            act("palette")
            wait_for(lambda: not focused(pane), message="The command palette did not take focus")
        def visit_palette():
            open_palette()
            native.tap(0xff1b)  # Escape
            wait_for(lambda: focused(pane))
        def reactivate():
            taker = start_focus_taker()
            wait_for(lambda: not window_active(), message="The other window did not take focus")
            stop_process(taker)
            wait_for(lambda: window_active() and focused(pane), message="The window did not regain focus")

        fixture.rpc("focus", window=first, pane=pane)
        wait_for(lambda: focused(pane) and window_active())
        for shortcut, key in (("New Tab", Gdk.KEY_t), ("Split Right", Gdk.KEY_d)):
            for how, navigate, reveals in (("nothing else happened", lambda: None, True),
                                           ("the window was reactivated", reactivate, True),
                                           ("Find was opened", open_find, False),
                                           ("Search Tabs was opened", open_search, False),
                                           ("the palette was opened", open_palette, False),
                                           ("the palette was opened and closed", visit_palette, False)):
                case = f"{shortcut}, when {how}"
                before, tabs = daemon_panes(), len(state(first)["tabs"])
                with held_save():
                    press(key, Gdk.KEY_Control_L, Gdk.KEY_Shift_L)
                    created = wait_for(lambda: daemon_panes() - before, message=f"{case}: not created").pop()
                    navigate()
                wait_for(lambda: has(created), message=f"{case}: the new pane did not appear")
                # The window answers this after it has handled its earlier commands.
                fixture.rpc("rename", window=first, tab=tab, name="Original")
                view = state(first)
                active = next(t for t in view["tabs"] if t["id"] == view["active_tab"])["active_pane"]
                assert active == (created if reveals else pane), f"{case}: the wrong pane is selected"
                in_terminal = navigate not in (open_find, open_search, open_palette)
                wait_for(lambda: focused(active) == in_terminal,
                         message=f"{case}: keyboard focus is in the wrong place")
                if navigate is open_search:
                    type_text("x")
                    wait_for(lambda: state(first)["tab_search"] == "locx", message=f"{case}: the search lost its input")
                fixture.rpc("close", client=False, pane=created)
                wait_for(lambda: len(state(first)["tabs"]) == tabs and len(shown(tab)["panes"]) == 1)
                if in_terminal:
                    fixture.rpc("focus", window=first, pane=pane)  # Closing a tab selects its neighbor
                else:
                    native.tap(0xff1b)  # Close Find or the palette, or clear the tab search
                wait_for(lambda: focused(pane), message=f"{case}: focus did not return to the terminal")

        # The palette returns focus to Find as it closes. That is not a later choice.
        open_find()
        before = daemon_panes()
        with held_save():
            open_palette()
            type_text("new tab")
            native.tap(0xff0d)  # Return
            created = wait_for(lambda: daemon_panes() - before, message="The palette did not create a tab").pop()
            time.sleep(.3)  # The palette finishes closing
        wait_for(lambda: has(created), message="The tab chosen in the palette did not appear")
        wait_for(lambda: focused(created), message="A tab chosen in the palette did not receive focus")
        fixture.rpc("close", window=first, pane=created)
        fixture.rpc("focus", window=first, pane=pane)
        act("find")
        wait_for(lambda: focused(pane))

        # A rename closes its dialog and leaves the narrow sidebar, unless it was dismissed.
        size = fixture.rpc("renderer-info", window=first)["window_size"]
        fixture.rpc("resize", window=first, width=500, height=600)
        wait_for(lambda: state(first)["sidebar_collapsed"])
        time.sleep(.3)  # Crossing the breakpoint hides the content for a frame
        for dismissed in (False, True):
            act("search-tabs")
            wait_for(lambda: state(first)["sidebar_visible"] and not focused(pane))
            act("rename")
            name = f"Renamed {dismissed}"
            type_text(name)  # Replaces the selected name, even while the dialog opens
            with held_save():
                native.tap(0xff0d)
                wait_for(lambda: any(t["name"] == name for t in fixture.rpc("list", client=False)["tabs"]))
                if dismissed:
                    native.tap(0xff1b)
                    time.sleep(.5)
                    type_text("ren")
                    wait_for(lambda: state(first)["tab_search"] == "ren", message="Escape did not dismiss the dialog")
            if dismissed:
                wait_for(lambda: shown(tab)["name"] == name)
                fixture.rpc("rename", window=first, tab=tab, name=name)  # Later replies arrive in order
                assert state(first)["sidebar_visible"], "A dismissed rename closed the sidebar"
                type_text("a")
                wait_for(lambda: state(first)["tab_search"] == "rena", message="A dismissed rename took keyboard focus")
                fixture.rpc("search-tabs", window=first, query="")
                fixture.rpc("focus", window=first, pane=pane)
            else:
                wait_for(lambda: focused(pane) and not state(first)["sidebar_visible"],
                         message="A rename did not return to the terminal")
        fixture.rpc("resize", window=first, width=size[0], height=size[1])
        wait_for(lambda: not state(first)["sidebar_collapsed"])
        fixture.rpc("focus", window=first, pane=pane)

    with scenario("split topology syncs while the selected pane and zoom stay local"):
        split = fixture.rpc("split", window=first, pane=pane)
        wait_for(lambda: len(next(t for t in state(second)["tabs"] if t["id"] == tab)["panes"]) == 2)
        assert next(t for t in state(first)["tabs"] if t["id"] == tab)["active_pane"] == split["pane"]
        assert next(t for t in state(second)["tabs"] if t["id"] == tab)["active_pane"] == pane
        wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=split["pane"])["viewport"]["focused"],
                 message="The newly created split did not receive keyboard focus")
        before = fixture.rpc("renderer-info", window=second, pane=pane)["viewport"]["cell_height"]
        fixture.rpc("action", window=first, name="zoom-in")
        assert fixture.rpc("renderer-info", window=second, pane=pane)["viewport"]["cell_height"] == before
        fixture.rpc("close", window=first, pane=split["pane"])
        wait_for(lambda: next(t for t in state(second)["tabs"] if t["id"] == tab)["layout"] == {"Pane": pane_reference})

    with scenario("deleting a selected workspace returns every affected window to All Tabs"):
        kept = fixture.rpc("workspace-add", window=first, name="Remaining workspace", directory=str(root))["workspace"]
        fixture.rpc("move", window=first, tab=tab, workspace=kept)
        for window in (first, second):
            fixture.rpc("filter", window=window, workspace=workspace)
        fixture.rpc("workspace-remove", window=first, workspace=workspace)
        for window in (first, second):
            wait_for(lambda: state(window)["filter"] == "all")
            view = state(window)
            assert len(view["tabs"]) == 2 and all(t["visible"] for t in view["tabs"])
            assert view["active_tab"] == other["tab"]
            assert [w["id"] for w in view["workspaces"]] == [kept]
            assert next(t for t in view["tabs"] if t["id"] == tab)["workspace"] == kept
            assert next(t for t in view["tabs"] if t["id"] == other["tab"])["workspace"] is None
        assert state(first)["filter"] == "all"

    with scenario("clearing an inactive custom name uses each window's active pane title"):
        split = fixture.rpc("split", window=first, pane=other["pane"])
        wait_for(lambda: len(next(t for t in state(second)["tabs"] if t["id"] == other["tab"])["panes"]) == 2)
        titles = {other["pane"]: "Background first", split["pane"]: "Background second"}
        for identifier, title in titles.items():
            fixture.rpc("send", pane=identifier, text=f"printf '\\033]2;{title}\\007'", paste=True, enter=True)
            wait_for(lambda: fixture.rpc("metadata", pane=identifier)["meta"]["title"] == title)
        for window, identifier in ((first, other["pane"]), (second, split["pane"])):
            fixture.rpc("focus", window=window, pane=identifier)
            fixture.rpc("focus", window=window, pane=pane)
        fixture.rpc("rename", window=first, tab=other["tab"], name="Background custom")
        for window in (first, second):
            wait_for(lambda: next(t for t in state(window)["tabs"] if t["id"] == other["tab"])["name"] == "Background custom")
        fixture.rpc("reset-name", window=first, tab=other["tab"])
        for window, identifier in ((first, other["pane"]), (second, split["pane"])):
            wait_for(lambda: next(t for t in state(window)["tabs"] if t["id"] == other["tab"])["name"] == titles[identifier])
            assert state(window)["active_tab"] == tab, "Clearing a background name changed selection"
        fixture.rpc("close", window=first, pane=split["pane"])
        fixture.rpc("rename", window=first, tab=other["tab"], name="Project")

    with scenario("client organization saves without changing daemon execution"):
        execution = fixture.config / "execution.json"
        before = execution.read_bytes()
        fixture.rpc("workspace-edit", workspace=kept, name="Renamed workspace", directories={})
        fixture.rpc("move", tab=tab, workspace=None)
        assert execution.read_bytes() == before
        client_state = json.loads((fixture.config / "clients/gtk/state.json").read_text())
        assert client_state["catalog"]["workspaces"][0]["name"] == "Renamed workspace"

    with scenario("a directory-only CLI edit preserves a concurrent workspace rename"):
        with lock_path.open("w") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                rename = pool.submit(fixture.rpc, "workspace-edit", window=first, workspace=kept, name="Changed")
                wait_for(lambda: any("lock" in w.read_text() for w in Path(f"/proc/{app.pid}/task").glob("*/wchan")))
                edit = fixture.start(cargo_binary("gmux-gtk"), "workspace", "edit", str(kept),
                                     "--directory", str(root), stdout=log, stderr=log)
                assert_stays(lambda: edit.poll() is None and not rename.done(), .2,
                             message="Both workspace edits should wait for the lock")
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)
            rename.result(timeout=12)
            assert edit.wait(timeout=12) == 0
        for window in (first, second):
            def merged():
                saved = state(window)["workspaces"][0]
                return saved["name"] == "Changed" and saved["directories"].get(pane_reference["daemon"]) == directory_value(root)
            wait_for(merged)

    with scenario("batched daemon changes keep tab order consistent in every window"):
        batch = [fixture.rpc("new", client=False, name=name, directory=str(root))
                 for name in ("Batch one", "Batch two")]
        shown = lambda: [t["id"] for t in fixture.rpc("window-state")["session"]["tabs"]]
        wait_for(lambda: {created["tab"] for created in batch} <= {reference["id"] for reference in shown()})
        order = shown()
        for window in (first, second):
            wait_for(lambda: [t["reference"] for t in state(window)["tabs"]] == order)
        for created in batch:
            fixture.rpc("close-tab", client=False, tab=created["tab"])
        for window in (first, second):
            wait_for(lambda: len(state(window)["tabs"]) == 2)

    with scenario("repeated tab updates keep retained menu memory bounded across windows"):
        workspaces = [fixture.rpc("workspace-add", name=f"Refresh workspace {index}")["workspace"]
                      for index in range(5)]
        tabs = [fixture.rpc("new", window=first, name=f"Refresh tab {index}")["tab"] for index in range(8)]
        wait_for(lambda: len(state(second)["tabs"]) == 10 and len(state(second)["workspaces"]) == 6)
        for index in range(16):
            fixture.rpc("rename", window=first, tab=tab, name=f"Warmup {index}")
        wait_for(lambda: next(t for t in state(second)["tabs"] if t["id"] == tab)["name"] == "Warmup 15")
        before = resources()
        for index in range(96):
            fixture.rpc("rename", window=first, tab=tab, name=f"Updated tab {index}")
        wait_for(lambda: next(t for t in state(second)["tabs"] if t["id"] == tab)["name"] == "Updated tab 95")
        after = resources()
        assert after["VmRSS"] <= before["VmRSS"] + 8192, (before, after)
        (artifacts / "menu-update-resources.json").write_text(json.dumps(dict(before=before, after=after), indent=2) + "\n")
        for identifier in tabs:
            fixture.rpc("close-tab", window=first, tab=identifier)
        for identifier in workspaces:
            fixture.rpc("workspace-remove", workspace=identifier)
        for window in (first, second):
            wait_for(lambda: len(state(window)["tabs"]) == 2)

    with scenario("closing a window keeps the workspace of the tab it is creating"):
        workspace = fixture.rpc("workspace-add", name="Closing")["workspace"]
        closing = fixture.rpc("new-window")["window"]
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 3 and state(closing)["tabs"])
        with (fixture.config / ".execution.json.lock").open("a") as lock, ThreadPoolExecutor(max_workers=1) as pool:
            fcntl.flock(lock, fcntl.LOCK_EX)
            pending = pool.submit(fixture.rpc, "new", window=closing, name="Closing", workspace=workspace, check=False)
            wait_for(lambda: any(t["name"] == "Closing" for t in fixture.rpc("list", client=False)["tabs"]))
            fixture.rpc("detach", window=closing)
            # The daemon's save is still blocked, but the caller and workspace know the tab.
            created = pending.result(timeout=2)
            assert created["outcome"] == "started", created
            wait_for(lambda: any(t["id"] == created["tab"] and t["workspace"] == workspace
                                 for t in state(second)["tabs"]))
        fixture.rpc("close-tab", window=second, tab=created["tab"])
        fixture.rpc("workspace-remove", workspace=workspace)

    with scenario("closing a window with a blocked state save keeps other windows responsive"):
        closing = fixture.rpc("new-window")["window"]
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 3)
        lock_path = fixture.config / "clients/gtk/.state.json.lock"
        with lock_path.open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            fixture.rpc("detach", window=closing)
            wait_for(lambda: len(fixture.rpc("windows", timeout=1)["windows"]) == 2)
            before = time.monotonic()
            sidebar = state(second)["sidebar_visible"]
            fixture.rpc("action", window=second, name="sidebar", timeout=1)
            assert fixture.rpc("list", window=second, timeout=1)["sidebar_visible"] != sidebar
            (artifacts / "window-close-blocked-save.json").write_text(json.dumps(dict(
                other_window_response_ms=(time.monotonic() - before) * 1000), indent=2) + "\n")
        # Let the queued save finish, including the work held by the closed window.
        workspace = fixture.rpc("workspace-add", name="After blocked save")["workspace"]
        fixture.rpc("workspace-remove", workspace=workspace)

    with scenario("closed windows release client workers and subscriptions"):
        def cycle():
            created = fixture.rpc("new-window")["window"]
            wait_for(lambda: fixture.rpc("status")["local_clients"] == 3)
            fixture.rpc("detach", window=created)
            wait_for(lambda: fixture.rpc("status")["local_clients"] == 2)
        for _ in range(2): cycle()
        before = settled_resources()
        def released_resources():
            # A leak stays above the limits, but a slow save only delays the release.
            return wait_for_resources(lambda after: after["fds"] <= before["fds"] + 2
                                      and after["Threads"] <= before["Threads"] + 2,
                                      f"Closed windows kept files or threads. Before: {before}, after")
        for _ in range(8): cycle()
        after_warmup = released_resources()
        for _ in range(8): cycle()
        after = released_resources()
        (artifacts / "client-window-resources.json").write_text(json.dumps(dict(before=before, after_eight_cycles=after_warmup, after_sixteen_cycles=after), indent=2) + "\n")

    with scenario("returning to a window keeps alerts unread until its terminal has focus"), WaylandInput() as native:
        def unread():
            return fixture.rpc("metadata", pane=pane)["meta"]["unread_sequence"]
        def window_active():
            return fixture.rpc("renderer-info", window=first)["window_active"]
        fixture.rpc("focus", window=first, pane=pane)
        for action in ("preferences", "rename", "find", None):
            wait_for(lambda: focused(pane) and window_active())
            if action:
                fixture.rpc("action", window=first, name=action)
                wait_for(lambda: not focused(pane), message=f"{action} did not take focus")
                time.sleep(.5)  # Let the dialog finish opening
            focus_taker = start_focus_taker()
            try:
                wait_for(lambda: not window_active())
                fixture.rpc("notify", pane=pane, message="build ready")
                wait_for(unread)
                wait_for(lambda: next(t for t in state(first)["tabs"] if t["id"] == tab)["unread"])
            finally:
                stop_process(focus_taker)
            wait_for(window_active, message="Closing the other window did not return to Gmux")
            if action:
                assert_stays(unread, .5, message=f"Returning to {action} marked the alert read")
                native.tap(0xff1b)  # Escape
            wait_for(lambda: not unread(), message=f"Returning to the terminal from {action} kept its alert unread")

    with scenario("requests without a window use the last active one while another app has focus"):
        def default_window():
            """Identify the default window by its tab search, which windows do not share."""
            return fixture.rpc("list")["tab_search"]
        wait_for(window_active)
        for window, name in ((first, "first"), (second, "second")):
            fixture.rpc("search-tabs", window=window, query=name)
        focus_taker = start_focus_taker()
        try:
            wait_for(lambda: not window_active())
            assert default_window() == "first", "Losing focus changed the default window"
            opened = fixture.rpc("new-window")["window"]
            fixture.rpc("search-tabs", window=opened, query="opened")
            wait_for(lambda: fixture.rpc("renderer-info", window=opened)["window_active"])
            assert default_window() == "opened"
            fixture.rpc("detach", window=opened)
            wait_for(lambda: len(fixture.rpc("windows")["windows"]) == 2)
            assert default_window() == "first", "Closing the default window did not select the one active before it"
        finally:
            stop_process(focus_taker)
        for window in (first, second):
            fixture.rpc("search-tabs", window=window, query="")

    with scenario("closing one window leaves the other window and all shells alive"):
        daemon_pid = fixture.rpc("status")["pid"]
        fixture.rpc("focus", window=second, pane=pane)
        fixture.rpc("focus", window=first, pane=pane)
        wait_for(lambda: fixture.rpc("renderer-info", window=first, pane=pane)["window_active"])
        for window, dimensions in ((first, [1000, 740]), (second, [760, 540])):
            fixture.rpc("resize", window=window, width=dimensions[0], height=dimensions[1])
            wait_for(lambda: fixture.rpc("renderer-info", window=window, pane=pane)["window_size"] == dimensions)

        def requested_grid(window):
            view = fixture.rpc("renderer-info", window=window, pane=pane)["viewport"]
            return [int(view["width"] // view["cell_width"]), int(view["height"] // view["cell_height"])]

        owner_grid, survivor_grid = requested_grid(first), requested_grid(second)
        assert owner_grid != survivor_grid, "Window fixtures must request different grids"
        wait_for(lambda: fixture.rpc("metadata", pane=pane)["meta"]["size"] == owner_grid)
        # Take focus from the app before closing the owner so the survivor cannot repair
        # its size through a new focus event or a resize request.
        focus_taker = start_focus_taker()
        try:
            wait_for(lambda: not any(w["active"] for w in fixture.rpc("windows")["windows"]))
            assert focus_taker.poll() is None, "The window with focus exited"
            fixture.rpc("detach", window=first)
            wait_for(lambda: fixture.rpc("status")["local_clients"] == 1)
            wait_for(lambda: fixture.rpc("metadata", pane=pane)["meta"]["size"] == survivor_grid,
                     message="Closing the size owner did not apply the unfocused survivor's cached grid")
        finally:
            stop_process(focus_taker)
        wait_for(lambda: len(fixture.rpc("windows")["windows"]) == 1)
        wait_for(lambda: fixture.rpc("status")["local_clients"] == 1)
        assert app.poll() is None and fixture.rpc("status")["pid"] == daemon_pid
        fixture.rpc("send", window=second, pane=pane, text="printf 'SECOND_WINDOW_INPUT\\n'", paste=True, enter=True)
        wait_for(lambda: "SECOND_WINDOW_INPUT" in fixture.rpc("read", window=second, pane=pane)["text"])
        fixture.rpc("detach", window=second)
        assert app.wait(timeout=8) == 0
        wait_for(lambda: not fixture.rpc("status")["local_clients"])
        assert fixture.rpc("status")["pid"] == daemon_pid
        assert len(fixture.rpc("list")["tabs"]) == 2

    with scenario("an explicit startup directory selects a new tab in the saved workspace"):
        # Save a workspace filter and an existing selection before restarting.
        app = fixture.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
        wait_for(lambda: any(t["id"] == tab for t in fixture.rpc("list")["tabs"]))
        fixture.rpc("move", tab=tab, workspace=kept)
        fixture.rpc("filter", workspace=kept)
        fixture.rpc("detach")
        assert app.wait(timeout=8) == 0
        previous = {t["id"] for t in fixture.rpc("list")["tabs"]}
        directory = fixture.path / os.fsdecode(b"startup-\xff")
        directory.mkdir()
        (fixture.path / "startup-\ufffd").mkdir()
        started = time.monotonic()
        app = fixture.start_app(cargo_binary("gmux-gtk"), "--directory", directory, stdout=log, stderr=log)
        first = fixture.rpc("windows")["windows"][0]["id"]
        created = wait_for(lambda: next((t for t in state(first)["tabs"] if t["id"] not in previous), None))
        wait_for(lambda: state(first)["active_tab"] == created["id"])
        view = state(first)
        created = next(t for t in view["tabs"] if t["id"] == created["id"])
        assert view["filter"] == {"workspace": kept}
        assert created["workspace"] == kept and created["visible"]
        assert created["panes"][0]["directory"] == directory_value(directory), created
        (artifacts / "directory-startup.json").write_text(json.dumps(dict(elapsed_ms=(time.monotonic() - started) * 1000), indent=2) + "\n")

        relative = fixture.path / "relative-launch"
        relative.mkdir()
        control = Path(fixture.env["GMUX_SOCKET"] + ".ui")
        pending = control.with_suffix(".ui-starting")
        control.rename(pending)
        try:
            launcher = fixture.start(cargo_binary("gmux-gtk"), "--new-window", "--directory", relative.name,
                                     cwd=fixture.path, stdout=log, stderr=log)
            assert launcher.wait(timeout=8) == 0
        finally:
            pending.rename(control)
        windows = wait_for(lambda: (windows if len(windows := fixture.rpc("windows")["windows"]) == 2 else None))
        second = next(w["id"] for w in windows if w["id"] != first)
        opened = wait_for(lambda: next((t for t in state(second)["tabs"] if t["id"] not in previous | {created["id"]}), None))
        wait_for(lambda: state(second)["active_tab"] == opened["id"])
        opened = next(t for t in state(second)["tabs"] if t["id"] == opened["id"])
        assert opened["workspace"] == kept and opened["visible"]
        assert opened["panes"][0]["directory"] == str(relative)
        assert state(first)["active_tab"] == created["id"], "Opening a directory in a new window changed the first window's selection"
        nested = directory / os.fsdecode(b"nested-\xfe")
        nested.mkdir()
        launcher = fixture.start(cargo_binary("gmux-gtk"), "--directory", nested.name, cwd=directory,
                                 stdout=log, stderr=log)
        assert launcher.wait(timeout=8) == 0
        known = previous | {created["id"], opened["id"]}
        launched = wait_for(lambda: next((t for t in state(second)["tabs"] if t["id"] not in known), None))
        assert launched["panes"][0]["directory"] == directory_value(nested), launched
        for window in (first, second):
            fixture.rpc("detach", window=window)
        assert app.wait(timeout=8) == 0

print("PASS: native windows share terminals and layout while navigation and UI stay independent")
