#!/usr/bin/env python3
"""Check that text composed with an input method reaches its program whole, along with the key that ends it."""
from contextlib import contextmanager
from pathlib import Path
import shlex
import subprocess
import time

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
            native.tap({"\n": RETURN, "\b": BACKSPACE}.get(char) or ord(char))

    def new_tab():
        native.key(CONTROL, True)
        native.key(SHIFT, True)
        native.tap(ord("t"))
        native.key(SHIFT, False)
        native.key(CONTROL, False)

    def received():
        return file.read_text()

    def expect_file(name, message):
        wait_for(lambda: (fixture.home / name).exists(), message=message)

    @contextmanager
    def created_tab():
        """Type while a new tab is being created, then wait for it. Yields a list that gets its pane."""
        before, created = panes(), []
        with delayed_saves(fixture):
            new_tab()
            yield created
            time.sleep(.2)
        created.extend(wait_for(lambda: panes() - before))
        wait_for(lambda: focused(created[0]))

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

    with scenario("Enter follows its line if the tab appears while the input method handles it"):
        fixture.rpc("focus", pane=first)
        wait_for(lambda: focused(first))
        with created_tab():
            type_text("touch moved1~\n")
        expect_file("moved1", "Enter did not reach the new tab")

    with scenario("keys typed while the input method is busy do not overtake an earlier one"):
        fixture.rpc("focus", pane=first)
        wait_for(lambda: focused(first))
        with created_tab():
            type_text("touch three1~\ntouch four1\n")
        time.sleep(1)
        type_text("touch five1\n")
        expect_file("five1", "Input stayed blocked")
        names = {path.name for path in fixture.home.iterdir()}
        assert not {name for name in names if "three" in name or "four" in name}, names

    with scenario("a line that lost composed text is discarded whole"):
        # The text goes away before the tab appears, before more is typed, or during Enter.
        for name, start, held, rest in (
                ("before", "t!", "", "rue; touch before1\n"), ("after", "t!", "r", "ue; touch after1\n"),
                ("during", "touch during1; touch x@\n", "", "")):
            fixture.rpc("focus", pane=first)
            wait_for(lambda: focused(first))
            with created_tab():
                type_text(start)
                time.sleep(.1)
                type_text(held)
            type_text(rest)
            time.sleep(.2)
            type_text(f"touch {name}2\n")
            expect_file(f"{name}2", "Input stayed blocked")
            assert not (fixture.home / f"{name}1").exists(), "Part of a command ran"

    type_text("\n")
    assert received() == earlier, "The earlier pane received input for a new one"
