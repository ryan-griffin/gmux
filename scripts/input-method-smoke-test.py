#!/usr/bin/env python3
"""Check that a key that ends composed text reaches the program after that text."""
from pathlib import Path
import shlex
import subprocess

from cargo_test_support import cargo_binary
from test_support import AppFixture, create_tab_when_connected, scenario, wait_for
from wayland_test_support import WaylandInput, ensure_wayland_session

ensure_wayland_session()
ROOT = Path(__file__).resolve().parent.parent
RETURN, TAB = 0xff0d, 0xff09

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

    def focused():
        info = fixture.rpc("renderer-info")
        return info["window_active"] and info["viewport"]["focused"]

    wait_for(focused)
    pane = fixture.rpc("list", client=False)["tabs"][0]["panes"][0]["id"]
    file = fixture.path / "received"
    fixture.rpc("send", client=False, pane=pane, text=f"cat > {file}", enter=True)
    wait_for(file.exists)

    with scenario("the key that ends composed text reaches the program once, after the text"):
        typed = "ab\nc d\te1\n\nf\n"
        for char in typed:
            native.tap({"\n": RETURN, "\t": TAB}.get(char) or ord(char))
        wait_for(lambda: len(file.read_text()) >= len(typed), message="A key was lost")
        assert file.read_text() == typed, file.read_text()
