#!/usr/bin/env python3
"""Check that keys typed after New Tab, Split, Close or Quit reach only the pane or dialog they are for, or none."""
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import signal
import time

from gi.repository import Gio, GLib

from cargo_test_support import cargo_binary
from test_support import AppFixture, create_tab_when_connected, delayed_saves, scenario, wait_for
from wayland_test_support import WaylandInput, ensure_wayland_session

artifacts = Path(__file__).resolve().parent.parent / "artifacts"
# A US layout whose grave key is a dead acute accent
layouts = artifacts / "held-input-xkb"
(layouts / "symbols").mkdir(parents=True, exist_ok=True)
(layouts / "symbols/us").write_text("""default partial alphanumeric_keys xkb_symbols "basic" {
    include "%S/us(basic)"
    key <TLDE> { [ dead_acute, asciitilde ] };
};
""")
os.environ["XKB_CONFIG_EXTRA_PATH"] = str(layouts)
ensure_wayland_session()
RETURN, ESCAPE, TAB, RIGHT, CONTROL, SHIFT = 0xff0d, 0xff1b, 0xff09, 0xff53, 0xffe3, 0xffe1
DEAD_ACUTE = 0xfe51

with AppFixture(dict(desktop_notifications=False, show_pane_titles=True), prefix="gmux-held-",
                env={"GTK_A11Y": "none", "GTK_IM_MODULE": "gtk-im-context-simple"}) as fixture, \
        AppFixture(prefix="gmux-held-remote-") as remote, (artifacts / "held-input-smoke.log").open("w") as log, \
        WaylandInput() as native:
    remote_address = remote.start_server(cargo_binary("gmux"), stdout=log, stderr=log)
    app = fixture.start_app(cargo_binary("gmux-gtk"), stdout=log, stderr=log)
    create_tab_when_connected(fixture.env["GMUX_SOCKET"], name="First", directory=str(fixture.path))
    daemon = fixture.rpc("status")["pid"]

    def panes():
        return {p["id"] for t in fixture.rpc("list", client=False)["tabs"] for p in t["panes"]}

    def shown():
        return {p["id"] for t in fixture.rpc("list")["tabs"] for p in t["panes"]}

    def focused(pane):
        view, info = fixture.rpc("list"), fixture.rpc("renderer-info")
        tab = next((t for t in view["tabs"] if t["reference"] == view["active_reference"]), None)
        return tab and tab["active_pane"] == pane and info["window_active"] and info["viewport"]["focused"]

    def busy(pane):
        return fixture.rpc("metadata", client=False, pane=pane)["meta"]["busy"]

    def ready(pane):
        wait_for(lambda: focused(pane) and not busy(pane))
        return pane

    def new_tab(name):
        return ready(fixture.rpc("new", name=name, directory=str(fixture.home))["pane"])

    def split(pane):
        return ready(fixture.rpc("split", pane=pane)["pane"])

    class Reader:
        """A program that saves what its pane receives."""
        def __init__(self, pane, name):
            self.pane, self.file = pane, fixture.path / name
            fixture.rpc("send", client=False, pane=pane, text=f"cat > {self.file}", enter=True)
            wait_for(lambda: self.file.exists() and busy(pane))

        def text(self):
            return self.file.read_text()

        def expect(self, text, message):
            wait_for(lambda: len(self.text()) >= len(text), message=message)
            assert self.text() == text, f"{message}: {self.text()!r}"

    def shortcut(key):
        native.key(CONTROL, True)
        native.key(SHIFT, True)
        native.tap(key if isinstance(key, int) else ord(key))
        native.key(SHIFT, False)
        native.key(CONTROL, False)

    def type_text(text):
        for char in text:
            native.tap({"\n": RETURN, "´": DEAD_ACUTE}.get(char) or ord(char))

    def created_since(before, count=1):
        return sorted(wait_for(lambda: len(panes() - before) == count and panes() - before,
                               message="The panes were not created"))

    def expect_file(name, message):
        """A command that ran in part creates another file or leaves this one out."""
        wait_for(lambda: (fixture.home / name).exists(), message=message)

    def close(*targets):
        for pane in targets:
            fixture.rpc("close", client=False, pane=pane)
        wait_for(lambda: not (panes() | shown()) & set(targets))

    def select(pane):
        fixture.rpc("focus", pane=pane)
        wait_for(lambda: focused(pane))

    @contextmanager
    def stopped(pid):
        """Delay every reply, including the check for running programs."""
        os.kill(pid, signal.SIGSTOP)
        try:
            yield
        finally:
            os.kill(pid, signal.SIGCONT)

    def act_on(action, target):
        window = fixture.rpc("windows")["windows"][0]["id"]
        Gio.bus_get_sync(Gio.BusType.SESSION).call_sync(
            "dev.gmux.Gmux", f"/dev/gmux/Gmux/window/{window}", "org.gtk.Actions", "Activate",
            GLib.Variant("(sava{sv})", (action, [GLib.Variant("s", target)], {})), None,
            Gio.DBusCallFlags.NONE, 3000)

    def close_in_background(pane):
        reference = next(t["reference"] for t in fixture.rpc("list")["tabs"] if t["active_pane"] == pane)
        act_on("close-tab", f"{reference['daemon']}:{reference['id']}")

    native.set_clipboard_text("pasted")
    main = Reader(new_tab("Main"), "main")

    with scenario("a command typed after New Tab or Split runs whole in the new pane"):
        for key in "td":
            before = panes()
            with delayed_saves(fixture):
                shortcut(key)
                type_text("echo ")
                time.sleep(.2)
                assert focused(main.pane)
            pane, = created_since(before)
            wait_for(lambda: focused(pane))
            type_text(f"$GMUX_PANE > created{key}\n")
            expect_file(f"created{key}", "The command did not run")
            time.sleep(.1)
            assert (fixture.home / f"created{key}").read_text() == f"{pane}\n", "Another pane ran the command"
            assert main.text() == "", "The earlier pane received input for the new one"
            close(pane)
            select(main.pane)

    with scenario("the new pane also receives what is typed in a search field"):
        fixture.rpc("action", name="search-tabs")
        wait_for(lambda: not focused(main.pane))
        type_text("m")
        wait_for(lambda: fixture.rpc("list")["tab_search"] == "m")
        before = panes()
        with delayed_saves(fixture):
            shortcut("t")
            type_text("touch searched\n")
            time.sleep(.2)
        pane, = created_since(before)
        expect_file("searched", "The new tab did not get its input")
        wait_for(lambda: focused(pane))
        close(pane)
        select(main.pane)

    with scenario("another program's tab does not take the place of the user's"):
        for name, *command in (("shared", "gmux", "new", "--name", "Other"),
                               ("launched", "gmux-gtk", "--directory", str(fixture.path))):
            before = panes()
            with delayed_saves(fixture):
                shortcut("t")
                type_text("touch ")
                # This waits for the save as well, so leave its reply for later.
                fixture.start(cargo_binary(command[0]), *command[1:], stdout=log, stderr=log)
                time.sleep(.8)
                type_text(name[:3])
            created = created_since(before, 2)
            wait_for(lambda: created[1] in shown())
            type_text(name[3:] + "\n")
            expect_file(name, "The new tab received only part of its input")
            assert focused(created[0]), "Another program's tab took the focus"
            close(*created)
            select(main.pane)

    with scenario("early keys answer the confirmation instead of reaching the running program"):
        for start in (lambda: shortcut("w"), lambda: fixture.rpc("action", name="close-active-tab"),
                      lambda: shortcut("q")):
            for keys in ((RETURN,), (ESCAPE,), (ord("n"), TAB, RETURN)):
                with stopped(daemon):
                    start()
                    time.sleep(.2)
                    for key in keys:
                        native.tap(key)
                    time.sleep(.2)
                if TAB in keys:
                    # Keys after an early Tab could confirm unseen, so they are dropped.
                    wait_for(lambda: not focused(main.pane), message="No confirmation appeared")
                    time.sleep(.6)
                    native.tap(ESCAPE)
                time.sleep(.6)
                wait_for(lambda: focused(main.pane), message="An early key did not cancel the confirmation")
                assert main.pane in panes() and app.poll() is None
                assert main.text() == "", "An early key reached the running program"
        type_text("back\n")
        main.expect("back\n", "The pane did not regain its input")
        # A line that the confirmation received in part must not go on in the program.
        with stopped(daemon):
            shortcut("w")
            time.sleep(.2)
            type_text("\nsome")
            time.sleep(.2)
        wait_for(lambda: focused(main.pane))
        time.sleep(.3)
        type_text("thing\nnext\n")
        main.expect("back\nnext\n", "The program received part of a line")
        shortcut("w")
        wait_for(lambda: not focused(main.pane))
        time.sleep(.6)
        type_text("open dialog")  # Space activates Cancel
        wait_for(lambda: focused(main.pane))
        type_text(" more\nlast\n")
        main.expect("back\nnext\nlast\n", "The program received the rest of a line typed in the confirmation")
        # Neither must an accent that was typed before it.
        with stopped(daemon):
            shortcut("w")
            time.sleep(.2)
            type_text("´")
            time.sleep(.2)
        wait_for(lambda: not focused(main.pane))
        time.sleep(.6)
        native.tap(ESCAPE)
        wait_for(lambda: focused(main.pane))
        time.sleep(1.2)
        type_text("end\n")
        main.expect("back\nnext\nlast\nend\n", "A discarded accent changed later input")
        # One that was typed before the shortcut ends there, and its line goes on.
        type_text("x´")
        shortcut("w")
        wait_for(lambda: not focused(main.pane))
        time.sleep(.6)
        native.tap(ESCAPE)
        wait_for(lambda: focused(main.pane))
        type_text("e\n")
        main.expect("back\nnext\nlast\nend\nxe\n", "The line did not go on")

    with scenario("input typed while a pane closes reaches the pane that takes over once, in order"):
        for confirm in (False, True):
            closing = split(main.pane)
            program = Reader(closing, "confirmed") if confirm else None
            expected = main.text() + "first\nsecond\n"
            with delayed_saves(fixture):
                shortcut("w")
                if confirm:
                    wait_for(lambda: not focused(closing))
                    time.sleep(.6)
                    # Cancel has the focus. The other button is above it, or after it if the
                    # font is narrow, where the first Shift+Tab leaves both.
                    for _ in range(2):
                        native.key(SHIFT, True)
                        native.tap(TAB)
                        native.key(SHIFT, False)
                        native.tap(RETURN)
                        deadline = time.monotonic() + 2
                        while not (answered := focused(closing) or focused(main.pane)) and time.monotonic() < deadline:
                            time.sleep(.05)
                        if answered:
                            break
                    assert answered, "The dialog did not confirm closing"
                else:
                    shortcut("w")  # A repeated shortcut must not close the next pane
                type_text("first\nsec")
                time.sleep(.3)
                assert confirm or closing in panes()
            type_text("ond\n")
            main.expect(expected, "The next pane did not receive the input")
            assert closing not in panes() and focused(main.pane)
            assert program is None or program.text() == "", "The closing program received input"

    with scenario("closing from outside the terminal also keeps a line whole"):
        shell = new_tab("Shell")

        def close_from_row():
            fixture.rpc("action", name="search-tabs")
            wait_for(lambda: not focused(closing))
            time.sleep(.3)
            native.tap(TAB)
            time.sleep(.2)
            shortcut("w")

        def close_from_button():
            native.move(1175, 180)
            time.sleep(.2)
            native.button(True)
            native.button(False)

        for name, create, start in (("row", lambda: new_tab("Row"), close_from_row),
                                    ("button", lambda: split(shell), close_from_button)):
            closing = create()
            with delayed_saves(fixture):
                start()
                time.sleep(.1)
                type_text(f"touch {name}´e")
                time.sleep(.3)
                assert closing in panes()
            wait_for(lambda: closing not in shown(), message=f"{name}: The pane did not close")
            type_text("1\n")
            expect_file(f"{name}é1", f"{name}: The next pane received only part of a command")

        close(shell)
        select(main.pane)

    with scenario("an accent typed while its pane closes goes on in the next one"):
        shell = new_tab("Shell")
        for name, create in (("pane", lambda: split(shell)), ("tab", lambda: new_tab("Accent"))):
            closing = create()
            with delayed_saves(fixture):
                shortcut("w")
                type_text(f"touch {name}´")
                time.sleep(.3)
                assert closing in panes()
            wait_for(lambda: closing not in shown())
            type_text(f"e; touch {name}2\ntouch {name}-next\n")
            expect_file(f"{name}-next", f"{name}: Input stayed blocked")
            left = {p.name for p in fixture.home.glob(f"{name}*")}
            assert left == {f"{name}é", f"{name}2", f"{name}-next"}, f"{name}: A command lost its accent: {left}"
        # An accent typed just before New Tab stays out of the command for the new pane.
        before = panes()
        type_text("´")
        with delayed_saves(fixture):
            shortcut("t")
            type_text("touch new1; touch new2\n")
            time.sleep(.2)
        pane, = created_since(before)
        expect_file("new2", "The command did not run")
        assert (fixture.home / "new1").exists(), "Part of a command ran"
        close(pane)
        close(shell)
        select(main.pane)

    with scenario("slowly composed text still belongs to its discarded line"):
        shell = new_tab("Shell")
        # Accents half a second after other keys, and text that is composed for longer than a pause
        for name, keys, gap in (("slow", "x´e´e", .55), ("long", "´", 1.5)):
            closing = split(shell)
            with delayed_saves(fixture):
                shortcut("w")
                type_text("echo ´")
                time.sleep(.3)
                select(shell)  # Discards the line
            wait_for(lambda: closing not in shown())
            for key in keys:
                type_text(key)
                time.sleep(gap)
            type_text(f"e; touch {name}1\ntouch {name}-next\n")
            expect_file(f"{name}-next", f"{name}: Input stayed blocked")
            assert not (fixture.home / f"{name}1").exists(), f"{name}: Part of a command ran"
        close(shell)
        select(main.pane)

    with scenario("accents stay in their own line while another tab closes"):
        shell, left = new_tab("Shell"), new_tab("Left")
        type_text("´")
        time.sleep(.2)
        select(shell)
        type_text("touch a´")
        with delayed_saves(fixture):
            close_in_background(left)
            type_text("eb´")
            time.sleep(.2)
            assert left in panes()
        wait_for(lambda: left not in shown())
        time.sleep(.2)
        type_text("ec\n")
        expect_file("aébéc", "The line was discarded or lost an accent")
        close(shell)
        select(main.pane)

    with scenario("a line is discarded whole if its place becomes unclear"):
        @contextmanager
        def delayed_reply(fixture):
            """Hold the lock for the next save only, so that the window shows its change first."""
            with (fixture.config / ".execution.json.lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                yield

        def leave_and_return():
            fixture.rpc("action", name="find")
            wait_for(lambda: not focused(main.pane))
            time.sleep(.3)  # The field gets the focus once it is mapped
            native.tap(ESCAPE)
            wait_for(lambda: focused(main.pane))

        def enter_split():
            wait_for(lambda: shown() == panes() and len(panes()) == len(before) + 1)
            shortcut(RIGHT)
            wait_for(lambda: not focused(main.pane))

        def serve_clipboard():
            for _ in range(50):
                GLib.MainContext.default().iteration(False)
                time.sleep(.01)

        def open_alert():
            """Paste lines that ask for confirmation once their text arrives."""
            native.set_clipboard_text("one\ntwo\n")
            shortcut("v")
            shortcut("t")

        def answer_alert():
            serve_clipboard()
            type_text("x ")  # Space activates Cancel
            wait_for(lambda: focused(main.pane))

        background, closing = new_tab("Background"), split(main.pane)
        for name, origin, start, disturb, delay in (
                ("return", main.pane, lambda: close_in_background(background), leave_and_return, delayed_saves),
                ("neighbor", closing, lambda: shortcut("w"), lambda: shortcut(RIGHT), delayed_saves),
                ("paste", main.pane, lambda: shortcut("t"), lambda: shortcut("v"), delayed_saves),
                ("alert", main.pane, open_alert, answer_alert, delayed_saves),
                ("again", main.pane, lambda: shortcut("t"), lambda: shortcut("t"), delayed_saves),
                ("split", main.pane, lambda: shortcut("d"), enter_split, delayed_reply)):
            select(origin)
            before, expected = panes(), main.text()
            with delay(fixture):
                start()
                type_text(f"touch {name}1; ")
                time.sleep(.1)
                disturb()
                type_text(f"touch {name}2\n")
                time.sleep(.2)
            time.sleep(.5)
            assert main.text() == expected, f"{name}: A program received part of a line"
            assert not list(fixture.home.glob(f"{name}?")), f"{name}: Part of a command ran"
            # The next line is a new command.
            select(main.pane)
            type_text("next\n")
            main.expect(expected + "next\n", f"{name}: Input stayed blocked")
            close(*panes() - before)
        assert not {background, closing} & panes()

    with scenario("a failed action discards the line being typed and nothing after it"):
        fixture.rpc("connection-add", name="server", address=remote_address, authentication=dict(mode="none"))
        server = remote.rpc("list", client=False)["daemon"]
        remote.rpc("new", client=False, name="Connected", directory=str(remote.path))
        wait_for(lambda: any(t["connection"] == "server" and t["connected"] for t in fixture.rpc("list")["tabs"]))
        expected = main.text()
        with stopped(remote.processes[-1].pid):
            act_on("new-tab-machine", server)
            time.sleep(.2)
            type_text("echo ")
            fixture.rpc("connection-remove", connection="server")
            # Keep typing without a pause until the failure has long arrived.
            for _ in range(15):
                type_text("x")
                time.sleep(.1)
            type_text("\nnext\n")
            main.expect(expected + "next\n", "A failed action passed on part of a line, or kept input back")

    with scenario("a tab created as the last pane closes runs its command whole"):
        for tab in remote.rpc("list", client=False)["tabs"]:
            for pane in tab["panes"]:
                remote.rpc("close", client=False, pane=pane["id"])
        remote.rpc("new", client=False, name="Connected", directory=str(remote.path))
        fixture.rpc("connection-add", name="server", address=remote_address, authentication=dict(mode="none"))
        wait_for(lambda: any(t["connection"] == "server" and t["connected"] for t in fixture.rpc("list")["tabs"]))
        for tab in remote.rpc("list", client=False)["tabs"]:
            remote.rpc("close", client=False, pane=tab["panes"][0]["id"])
        close(*panes() - {main.pane})
        wait_for(lambda: len(fixture.rpc("list")["tabs"]) == 1)
        fixture.rpc("send", client=False, pane=main.pane, text="\x03")
        wait_for(lambda: not busy(main.pane))
        with stopped(remote.processes[-1].pid):
            act_on("new-tab-machine", server)
            time.sleep(.2)
            shortcut("w")
            type_text("touch whole\n")
            wait_for(lambda: not panes())
        wait_for(lambda: (remote.home / "whole").exists(), message="The new tab received only part of its input")

print("PASS: input typed while panes open and close reaches only what it is for")
