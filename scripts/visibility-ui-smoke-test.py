#!/usr/bin/env python3
"""Check active tabs, animated scrollbar clicks and window suspension on native Wayland."""
import time

from cargo_test_support import cargo_binary
from clipboard_test_support import ReadProbe
from test_support import AppFixture, create_tab_when_connected, wait_for
from wayland_test_support import REMOTE, WaylandInput, ensure_wayland_session

ensure_wayland_session()
with AppFixture(env={"GTK_A11Y": "none"}) as desktop, AppFixture() as server, WaylandInput() as native:
    address = server.start_server(cargo_binary("gmux"))
    desktop.rpc("connection-add", name="server", address=address, authentication=dict(mode="none"))
    desktop.start_app(cargo_binary("gmux-gtk"))

    def enable(connection, owner):
        created = create_tab_when_connected(desktop.env["GMUX_SOCKET"], connection=connection)
        probe = ReadProbe(owner, created["pane"])
        probe.write("\x1b[?2033h")
        wait_for(lambda: probe.bytes() == visible)
        return probe

    visible, hidden = b"\x1b[?999;1n", b"\x1b[?999;2n"
    local = enable("local", desktop)
    remote = enable("server", server)
    wait_for(lambda: local.bytes() == visible + hidden)
    desktop.rpc("focus", connection="local", pane=local.pane)
    wait_for(lambda: remote.bytes() == visible + hidden and local.bytes() == visible + hidden + visible)

    # GTK animates a page click toward the bottom it had when clicked. Output that
    # moves the bottom meanwhile must not leave the view behind in history.
    pane = desktop.rpc("new", name="Paging")["pane"]
    def viewport():
        return desktop.rpc("renderer-info", pane=pane)["viewport"]
    def from_live():
        history = viewport()["scrollback"]
        return history["total"] - history["len"] - history["offset"]
    color = (30, 90, 180)
    wait_for(lambda: viewport()["focused"])
    desktop.rpc("send", pane=pane, text="printf '\\033[2J\\033[H\\033[48;2;30;90;180m  \\033[0m\\n'", enter=True)
    left, top, _, _ = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds(color))
    origin = viewport()["origin"]
    printing = desktop.path / "printing"
    printing.touch()
    desktop.rpc("send", pane=pane, text=f"seq 150; while sleep .05 && test -e {printing}; do echo output; done; seq 2000 2400", enter=True)
    wait_for(lambda: viewport()["scrollback"]["total"] > 150)
    for _ in range(3):
        native.move(left + 100, top + 100)
        for _ in range(4):
            native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxisDiscrete", "(ui)", (0, -1))
        wait_for(lambda: from_live() > 5)
        view = viewport()
        bar = view["scrollbar"]
        below = (bar["upper"] - bar["page_size"] - bar["value"]) / bar["upper"] * bar["height"]
        native.move(left - origin[0] + bar["origin"][0] + bar["width"] / 2,
                    top - origin[1] + bar["origin"][1] + bar["height"] - below / 2)
        time.sleep(.1)
        assert 0 < from_live() < view["rows"] - 1
        native.key(0xffe1, True)  # Shift_L pages instead of moving the slider
        native.button(True)
        native.button(False)
        native.key(0xffe1, False)
        time.sleep(.7)
        assert from_live() == 0, ("A page click to the bottom left live output", viewport())
    # Holding the slider at the bottom must not affect scrolling after a search.
    bar = viewport()["scrollbar"]
    x = left - origin[0] + bar["origin"][0] + bar["width"] / 2
    y = top - origin[1] + bar["origin"][1] + bar["height"] - 15
    native.move(x, y)
    time.sleep(.1)
    native.button(True)
    for step in range(1, 6):
        native.move(x, y + 2 * step)
        time.sleep(.02)
    native.button(False)
    printing.unlink()
    wait_for(lambda: viewport()["scrollback"]["total"] > 550 and from_live() == 0)
    desktop.rpc("action", name="find")
    time.sleep(.3)
    for char in "2300":
        native.key(ord(char), True)
        native.key(ord(char), False)
    def show_match():
        native.key(0xff0d, True)  # Return does nothing until the search is done
        native.key(0xff0d, False)
        time.sleep(.2)
        return from_live() > 40
    wait_for(show_match)
    found = from_live()
    native.move(left + 100, top + 100)
    native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxisDiscrete", "(ui)", (0, 1))
    wait_for(lambda: from_live() < found)
    time.sleep(.3)
    assert found - 10 < from_live(), "Scrolling down after a search jumped to live output"
    desktop.rpc("action", name="find")
    desktop.rpc("close", pane=pane)
    desktop.rpc("focus", connection="local", pane=local.pane)
    wait_for(lambda: local.bytes() == (visible + hidden) * 2 + visible)

    native.key(0xffeb, True)  # Super_L
    native.key(ord("h"), True)
    native.key(ord("h"), False)
    native.key(0xffeb, False)
    wait_for(lambda: local.bytes() == (visible + hidden) * 3)

    # A minimized window stops painting, but its links must match the text that read reports.
    local.write("\x1b[2J\x1b[H\x1b]8;;test:minimized\x07MINIMIZED\x1b]8;;\x07")
    wait_for(lambda: desktop.rpc("read", pane=local.pane)["text"].strip() == "MINIMIZED")
    assert desktop.rpc("links", pane=local.pane)["hyperlinks"]["targets"] == ["test:minimized"]
