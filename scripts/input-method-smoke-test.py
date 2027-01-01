#!/usr/bin/env python3
"""Check that text composed with an input method reaches its program whole, along with the key that ends it."""
from contextlib import contextmanager
from pathlib import Path
import shlex
import subprocess
import time

from gi.repository import Gio, GLib

from cargo_test_support import cargo_binary
from test_support import AppFixture, create_tab_when_connected, delayed_saves, scenario, wait_for
from wayland_test_support import WaylandInput, ensure_wayland_session

ensure_wayland_session()
ROOT = Path(__file__).resolve().parent.parent
RETURN, BACKSPACE, CONTROL, SHIFT = 0xff0d, 0xff08, 0xffe3, 0xffe1

with AppFixture(dict(desktop_notifications=False), prefix="gmux-im-") as fixture, \
        (ROOT / "artifacts/input-method-smoke.log").open("w") as log, WaylandInput() as native:
    modules = fixture.path / "gtk/4.0.0/immodules"
    modules.mkdir(parents=True)
    flags = shlex.split(subprocess.check_output(["pkg-config", "--cflags", "--libs", "gtk4"], text=True))
    subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-Wall", "-Werror", ROOT / "scripts/input-method.c",
                    "-o", modules / "libim-gmux-test.so", *flags], check=True)
    fixture.env.update(GTK_A11Y="none", GTK_IM_MODULE="gmux-test", GTK_PATH=str(fixture.path / "gtk"))
    app = fixture.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
    create_tab_when_connected(fixture.env["GMUX_SOCKET"], name="First", directory=str(fixture.home))

    def panes():
        return {p["id"] for t in fixture.rpc("list", client=False)["tabs"] for p in t["panes"]}

    def focused(pane):
        view, info = fixture.rpc("list"), fixture.rpc("renderer-info")
        tab = next((t for t in view["tabs"] if t["reference"] == view["active_reference"]), None)
        return tab and tab["active_pane"] == pane and info["window_active"] and info["viewport"]["focused"]

    def type_text(text):
        for char in text:
            native.tap({"\n": RETURN, "\b": BACKSPACE}.get(char) or ord(char))

    def new_tab():
        native.key(CONTROL, True)
        native.key(SHIFT, True)
        native.tap(ord("t"))
        native.key(SHIFT, False)
        native.key(CONTROL, False)

    def act_on(action, target):
        window = fixture.rpc("windows")["windows"][0]["id"]
        Gio.bus_get_sync(Gio.BusType.SESSION).call_sync(
            "dev.gmux.Gmux", f"/dev/gmux/Gmux/window/{window}", "org.gtk.Actions", "Activate",
            GLib.Variant("(sava{sv})", (action, [GLib.Variant("s", target)], {})), None,
            Gio.DBusCallFlags.NONE, 3000)

    def received():
        return file.read_text()

    def expect_file(name, message):
        wait_for(lambda: (fixture.home / name).exists(), message=message)

    @contextmanager
    def created_tab(first_keys="", shown=True):
        """Type while a new tab is being created, then wait for it."""
        before = panes()
        with delayed_saves(fixture):
            type_text(first_keys)
            new_tab()
            yield
            time.sleep(.2)
        created, = wait_for(lambda: panes() - before)
        if shown:
            wait_for(lambda: focused(created))

    first, = panes()
    wait_for(lambda: focused(first))
    file = fixture.path / "received"
    fixture.rpc("send", client=False, pane=first, text=f"cat > {file}", enter=True)
    wait_for(file.exists)

    with scenario("the key that ends a composition also reaches the program"):
        type_text("ab\nc d\n")
        wait_for(lambda: len(received()) >= 7, message="Enter was lost")
        assert received() == "ab\nc d\n", received()
    earlier = received()

    with scenario("a composed command runs whole in a new tab"):
        with created_tab():
            type_text("touch x\b whole\n")
        expect_file("whole", "The command did not run")

    def select_first():
        fixture.rpc("focus", pane=first)
        wait_for(lambda: focused(first))

    def expect_discarded(name, rest=""):
        """Finish a line that lost its start, and check that none of it runs."""
        type_text(rest)
        type_text(f"touch {name}2\n")
        expect_file(f"{name}2", f"{name}: Input stayed blocked")
        names = [path.name for path in fixture.home.iterdir() if name in path.name]
        assert names == [f"{name}2"], f"{name}: Part of a command ran: {names}"

    with scenario("a line that lost composed text is discarded whole"):
        for name, start, rest in (
                ("before", "t!", "rue; touch before1\n"),  # Before the tab appears
                ("more", "t!r", "ue; touch more1\n"),  # Before more is typed
                ("enter", "touch enter1; touch x@\n", ""),  # While Enter is handled
                ("space", "touch space1x@ \n", ""),  # While Space is handled
                ("shorter", "touch shorter1z\b@\n", "")):  # After Backspace changed it
            select_first()
            with created_tab():
                for char in start:
                    type_text(char)
                    time.sleep(.05 if char == "!" else 0)
            expect_discarded(name, rest)

    with scenario("a line is discarded whole if something happens while the input method handles its key"):
        # The tab appears meanwhile.
        for name, start, rest in (("letter", "touch letter1~v", "e\n"), ("return", "touch return1~\n", "")):
            select_first()
            with created_tab():
                type_text(start)
            time.sleep(1)
            expect_discarded(name, rest)
        # Later keys arrive meanwhile.
        select_first()
        with created_tab():
            type_text("touch three1~\ntouch three3\n")
            time.sleep(1.2)
        expect_discarded("three")
        # The focus moves to an earlier pane meanwhile, from the tab that is active now.
        with created_tab(shown=False):
            type_text("~7")
            time.sleep(.2)
            select_first()
            time.sleep(1)
        select_first()
        with created_tab(shown=False):
            type_text("~\n")
            time.sleep(.2)
            fixture.rpc("action", name="search-tabs")
            time.sleep(1)
        # The input method does not get keys with Ctrl.
        select_first()
        with created_tab():
            type_text("touch control1xyw")
            native.key(CONTROL, True)
            type_text("j")
            native.key(CONTROL, False)
            type_text("q\n")
        expect_discarded("control")
        # The terminal passes a line on once it ends.
        select_first()
        type_text("\n")
        wait_for(lambda: len(received()) > len(earlier))
        assert received() == earlier + "\n", f"The earlier pane received input for a new one: {received()!r}"
        earlier = received()

    with scenario("a key typed before New Tab stays in its pane"):
        select_first()
        with created_tab("~1"):
            type_text("touch early1\n")
            time.sleep(1)
        expect_file("early1", "The command did not run")
        select_first()
        type_text("\n")
        wait_for(lambda: len(received()) > len(earlier))
        assert received() == earlier + "1\n", received()
        earlier = received()

    with scenario("Enter stays behind its text if another tab closes while the input method handles it"):
        tab = next(t for t in fixture.rpc("list")["tabs"] if t["active_pane"] != first)
        with delayed_saves(fixture):
            type_text("xa~\n")
            time.sleep(.2)
            act_on("close-tab", f"{tab['reference']['daemon']}:{tab['reference']['id']}")
            time.sleep(1)
        wait_for(lambda: tab["active_pane"] not in panes())
        wait_for(lambda: len(received()) > len(earlier))
        assert received() == earlier + "xa\n", received()

    with scenario("the window can close while the input method handles a key"):
        with delayed_saves(fixture):
            new_tab()
            type_text("~\n")
            time.sleep(.2)
            fixture.rpc("action", name="close-window")
            assert app.wait(10) == 0, "Gmux crashed"
