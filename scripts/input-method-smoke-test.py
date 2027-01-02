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
RETURN, TAB, CONTROL, SHIFT = 0xff0d, 0xff09, 0xffe3, 0xffe1

with AppFixture(dict(desktop_notifications=False), prefix="gmux-im-") as fixture, \
        (ROOT / "artifacts/input-method-smoke.log").open("w") as log, WaylandInput() as native:
    modules = fixture.path / "gtk/4.0.0/immodules"
    modules.mkdir(parents=True)
    flags = shlex.split(subprocess.check_output(["pkg-config", "--cflags", "--libs", "gtk4"], text=True))
    subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-Wall", "-Werror", ROOT / "scripts/input-method.c",
                    "-o", modules / "libim-gmux-test.so", *flags], check=True)
    fixture.env.update(GTK_A11Y="none", GTK_IM_MODULE="gmux-test", GTK_PATH=str(fixture.path / "gtk"))
    fixture.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
    create_tab_when_connected(fixture.env["GMUX_SOCKET"], name="First", directory=str(fixture.home))

    def panes():
        return {p["id"] for t in fixture.rpc("list", client=False)["tabs"] for p in t["panes"]}

    def focused(pane):
        view, info = fixture.rpc("list"), fixture.rpc("renderer-info")
        tab = next((t for t in view["tabs"] if t["reference"] == view["active_reference"]), None)
        return tab and tab["active_pane"] == pane and info["window_active"] and info["viewport"]["focused"]

    def type_text(text):
        for char in text:
            native.tap({"\n": RETURN, "\t": TAB}.get(char) or ord(char))

    def shortcut(letter):
        native.key(CONTROL, True)
        native.key(SHIFT, True)
        native.tap(ord(letter))
        native.key(SHIFT, False)
        native.key(CONTROL, False)

    def expect_file(name, message):
        wait_for(lambda: (fixture.home / name).exists(), message=message)

    @contextmanager
    def created(letter):
        """Type while a shortcut's new pane is being created, then wait for it."""
        before = panes()
        with delayed_saves(fixture):
            shortcut(letter)
            yield
            time.sleep(.2)
        pane, = wait_for(lambda: panes() - before)
        wait_for(lambda: focused(pane))

    def select(pane):
        """Return to the first pane and close the others."""
        fixture.rpc("focus", pane=pane)
        for other in panes() - {pane}:
            fixture.rpc("close", client=False, pane=other)
        wait_for(lambda: panes() == {pane})
        wait_for(lambda: focused(pane))

    pane, = panes()
    wait_for(lambda: focused(pane))
    file = fixture.path / "received"
    fixture.rpc("send", client=False, pane=pane, text=f"cat > {file}", enter=True)
    wait_for(file.exists)

    with scenario("the key that ends composed text reaches the program once, after the text"):
        typed = "ab\nc d\te1\n\nf\n"
        type_text(typed)
        wait_for(lambda: len(file.read_text()) >= len(typed), message="A key was lost")
        assert file.read_text() == typed, file.read_text()
    received = typed

    with scenario("a command composed for a new pane runs whole there"):
        for name, letter in (("tab", "t"), ("split", "d")):
            select(pane)
            with created(letter):
                type_text(f"touch {name}1\n")
            expect_file(f"{name}1", "A command typed before the pane appeared did not run")
            select(pane)
            with created(letter):
                type_text(f"touch {name}2whi")
            type_text("le\n")
            expect_file(f"{name}2while", "A command still being composed as the pane appeared did not run")

    with scenario("text composed before New Tab stays in its pane"):
        select(pane)
        type_text("xy")
        with created("t"):
            type_text("touch later\n")
        expect_file("later", "The command did not run")
        select(pane)
        type_text("\n")
        received += "xy\n"
        wait_for(lambda: len(file.read_text()) >= len(received), message="The text was lost")
        assert file.read_text() == received, file.read_text()

    with scenario("text composed for a pane that closes meanwhile goes on in the next one"):
        select(pane)
        with created("d"):
            pass
        before = panes()
        with delayed_saves(fixture):
            shortcut("w")
            type_text("ab")
            time.sleep(.2)
            assert panes() == before
        wait_for(lambda: focused(pane))
        type_text("c\n")
        received += "abc\n"
        wait_for(lambda: len(file.read_text()) >= len(received), message="The text was lost")
        assert file.read_text() == received, file.read_text()

    with scenario("moving the focus discards a line being composed for a new pane"):
        before = panes()
        select(pane)
        with delayed_saves(fixture):
            shortcut("t")
            type_text("touch moved")
            time.sleep(.2)
            fixture.rpc("action", name="search-tabs")
            time.sleep(.2)
        wait_for(lambda: panes() - before)
        select(pane)
        time.sleep(1.2)  # A later line
        type_text("z\n")
        received += "z\n"
        wait_for(lambda: len(file.read_text()) >= len(received), message="Input stayed blocked")
        assert file.read_text() == received, file.read_text()

    with scenario("a line that began before another tab closed is discarded whole"):
        select(pane)
        with created("t"):
            pass
        other = next(t["reference"] for t in fixture.rpc("list")["tabs"] if t["active_pane"] != pane)
        fixture.rpc("focus", pane=pane)
        wait_for(lambda: focused(pane))
        type_text("a")
        with delayed_saves(fixture):
            window = fixture.rpc("windows")["windows"][0]["id"]
            Gio.bus_get_sync(Gio.BusType.SESSION).call_sync(
                "dev.gmux.Gmux", f"/dev/gmux/Gmux/window/{window}", "org.gtk.Actions", "Activate",
                GLib.Variant("(sava{sv})", ("close-tab", [GLib.Variant("s", f"{other['daemon']}:{other['id']}")], {})),
                None, Gio.DBusCallFlags.NONE, 3000)
            type_text("bcd")
            time.sleep(.2)
            fixture.rpc("action", name="search-tabs")
            time.sleep(.2)
            assert len(panes()) == 2
        select(pane)
        time.sleep(1.2)  # A later line
        type_text("z\n")
        received += "z\n"
        wait_for(lambda: len(file.read_text()) >= len(received), message="Input stayed blocked")
        assert file.read_text() == received, file.read_text()

    with scenario("the input method knows which pane reads a password"):
        select(pane)  # Its echo is off, as in every shell here
        with created("d"):
            type_text("touch q1\n")
        expect_file("Q1", "The prompt in the earlier pane counted for the new one")
        plain, = panes() - {pane}
        echoed = fixture.path / "echoed"
        fixture.rpc("send", client=False, pane=plain, text=f"stty echo; cat > {echoed}", enter=True)
        wait_for(echoed.exists)
        time.sleep(.5)
        for expected in ("Q\n", "Q\nQ\n"):
            type_text("q\n")
            wait_for(lambda: len(echoed.read_text()) >= len(expected))
            assert echoed.read_text() == expected, "An ordinary pane did not compose"
            fixture.rpc("focus", pane=pane)
            wait_for(lambda: focused(pane))
            type_text("q\n")
            received += "q\n"
            wait_for(lambda: len(file.read_text()) >= len(received))
            assert file.read_text() == received, "A password was composed"
            fixture.rpc("focus", pane=plain)
            wait_for(lambda: focused(plain))
        # A prompt that appears before the new pane does not count for that pane either.
        before = panes()
        fixture.rpc("send", client=False, pane=plain, text="\x04", enter=False)
        fixture.rpc("send", client=False, pane=plain, text="sleep 1; stty -echo; sleep 3", enter=True)
        with delayed_saves(fixture):
            shortcut("t")
            time.sleep(1.5)
            type_text("touch q2\n")
            time.sleep(.2)
            assert panes() == before
        expect_file("Q2", "A prompt in the earlier pane counted for the new one")
        # Moving to a prompt meanwhile counts.
        fixture.rpc("focus", pane=plain)
        wait_for(lambda: focused(plain))
        before = panes()
        with delayed_saves(fixture):
            shortcut("t")
            time.sleep(.2)
            native.move(600, 400)  # The left pane
            native.button(True)
            native.button(False)
            wait_for(lambda: focused(pane))
            type_text("q\n")
            time.sleep(.2)
        wait_for(lambda: panes() - before)
        received += "q\n"
        wait_for(lambda: len(file.read_text()) >= len(received))
        assert file.read_text() == received, "A password was composed"

    with scenario("the input method knows where the cursor of the focused pane is"):
        select(pane)
        with created("d"):
            pass
        right, = panes() - {pane}

        def reported():
            lines = (ROOT / "artifacts/input-method-smoke.log").read_text().splitlines()
            return [int(line.split()[2]) for line in lines if line.startswith("Cursor at ")][-1]

        edge = wait_for(reported)
        fixture.rpc("send", client=False, pane=right, text="stty echo; printf '\\033[?25l'; sleep 60", enter=True)
        time.sleep(.5)
        fixture.rpc("focus", pane=pane)
        wait_for(lambda: reported() < edge - 200, message="The position did not follow the focus")
        fixture.rpc("focus", pane=right)
        wait_for(lambda: reported() > edge - 200, message="The position stayed in the earlier pane")
