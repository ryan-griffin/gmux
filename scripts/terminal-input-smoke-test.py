#!/usr/bin/env python3
"""Check native Wayland keys, pointer selection, accessibility, and clipboard.

Run python3 scripts/terminal-input-smoke-test.py. The script starts its own
headless Mutter compositor with XWayland disabled and a private PipeWire server.
"""
import json
import base64
from clipboard_test_support import check_html
from contextlib import contextmanager
from functools import partial
from test_support import AccessibilityFixture, AppFixture, DelayedViewport, assert_stays, create_tab_when_connected, descendants, stop_process, wait_for as shared_wait_for
import os
from pathlib import Path
from cargo_test_support import cargo_binary
import shlex
import subprocess
import time

import gi
gi.require_version("Atspi", "2.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Atspi, Gdk, GLib, Gtk

from wayland_test_support import ensure_wayland_session, WaylandInput, REMOTE

ensure_wayland_session()
root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)


wait_for = partial(shared_wait_for, exceptions=(OSError, GLib.Error))


with AppFixture(dict(use_system_font=False, font="Monospace", font_size=12, appearance="dark",
                     show_sidebar=False, desktop_notifications=False), prefix="gmux-terminal-input-",
                shell_script='#!/bin/sh\nexec /bin/bash --noprofile --rcfile "$(dirname "$0")/bashrc" -i\n',
                env=dict(GTK_A11Y="atspi", GTK_IM_MODULE="simple")) as fixture:
    temp, env, rpc = fixture.path, fixture.env, fixture.rpc
    (temp / "bashrc").write_text("PS1=$'\\e[48;2;30;90;180mGMUX_INPUT> \\e[0m'\nPROMPT_COMMAND=''\nstty -echo\n")
    # A private URI scheme records literal argv. No browser or shell handles targets.
    data_home = temp / "data"
    applications = data_home / "applications"
    applications.mkdir(parents=True)
    launches = temp / "uri-launches"
    handler = temp / "uri-handler"
    handler.write_text("#!/usr/bin/python3\nimport json, sys\nfrom pathlib import Path\np = Path(" + repr(str(launches)) + ")\nwith p.open('a') as f: f.write(json.dumps(sys.argv[1:]) + '\\n')\n")
    handler.chmod(0o700)
    (applications / "gmux-osc8-test.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Gmux OSC 8 test\nNoDisplay=true\n"
        f"Exec={handler} %u\nMimeType=x-scheme-handler/gmux-test-osc8;\n")
    (temp / "config/mimeapps.list").write_text(
        "[Default Applications]\nx-scheme-handler/gmux-test-osc8=gmux-osc8-test.desktop\n")
    compose = temp / "config/gtk-4.0/Compose"
    compose.parent.mkdir(parents=True)
    compose.write_text('<F12> <e> : "é" U00E9\n')
    (compose.parent / "settings.ini").write_text("[Settings]\ngtk-enable-animations=false\n")
    env["XDG_DATA_HOME"] = str(data_home)
    app = None
    pane = None
    observed_keys = None
    observed_layouts = None
    observed_search = None

    def observe_request(request):
        if observed_search is not None and request.get("method") in {"find", "find-advance"}:
            observed_search.append(request)
        if observed_layouts is not None and request.get("method") == "key":
            observed_layouts.append(request)
        if observed_keys is not None and request.get("method") == "key":
            observed_keys.append((request["name"], request["action"], request["unshifted"],
                                  request["mods"], request["text"]))

    with (artifacts / "terminal-input-smoke.log").open("w") as log, WaylandInput() as native, \
            DelayedViewport(env["GMUX_SOCKET"], temp / "frontend", observe_request=observe_request) as proxy, AccessibilityFixture():
        try:
            fixture.start(cargo_binary("gmux"), "serve", stdout=log, stderr=log)
            wait_for(lambda: rpc("status"))
            app = subprocess.Popen([str(cargo_binary("gmux-gtk"))],
                env=dict(env, GMUX_SOCKET=proxy.proxy_path), stdout=log, stderr=log)
            wait_for(lambda: rpc("status")["local_clients"])
            pane = create_tab_when_connected(env["GMUX_SOCKET"], name="Native Wayland input")["pane"]
            terminal = wait_for(lambda: next((obj for obj in descendants(Atspi.get_desktop(0))
                if obj.get_process_id() == app.pid and obj.get_role_name() == "terminal"), None))
            assert terminal.get_role_name() == "terminal"
            rpc("focus", pane=pane)
            wait_for(lambda: "GMUX_INPUT>" in rpc("read", pane=pane)["text"])
            native.click_color((30, 90, 180))
            wait_for(lambda: rpc("renderer-info", pane=pane)["window_active"])
            assert rpc("renderer-info")["display"] == "GdkWaylandDisplay"
            expected_interval = 1_000_000 / int(os.environ.get("GMUX_TEST_REFRESH_RATE", "60"))
            wait_for(lambda: abs(rpc("renderer-info")["frame_interval_us"] - expected_interval) < 500)
            rpc("screenshot", path=str(artifacts / "terminal-input-initial.png"))

            def grid_size():
                frame = rpc("renderer-info", pane=pane)["viewport"]
                return frame["cols"], frame["rows"]

            original_width, original_height = rpc("renderer-info")["window_size"]
            original_cols, original_rows = grid_size()
            cols, rows = original_cols - 10, original_rows - 5
            rpc("send", pane=pane, text=f"printf '\\033[8;{rows};{cols}t'", paste=True, enter=True)
            wait_for(lambda: grid_size() == (cols, rows))
            rpc("send", pane=pane, text=f"printf '\\033[8;0;{original_cols}t'", paste=True, enter=True)
            wait_for(lambda: grid_size() == (original_cols, rows))
            rpc("resize", width=original_width, height=original_height)
            wait_for(lambda: grid_size() == (original_cols, original_rows))

            # The probe consumes input without moving the terminal cursor. This
            # isolates GTK activity resets from cursor-motion-driven resets.
            appearance_probe = temp / "appearance.py"
            appearance_control = temp / "appearance-control"
            appearance_events = temp / "appearance-events"
            appearance_done = temp / "appearance-done"
            appearance_applied = temp / "appearance-applied"
            appearance_control.write_bytes(b'\x1b[1 q\x1b]22;default\x07')
            appearance_probe.write_text("""import os, select, sys, termios, tty
from pathlib import Path
control, events, done, applied = map(Path, sys.argv[1:])
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    previous = None
    os.write(1, b'\\x1b]2;APPEARANCE_READY\\x07')
    while True:
        command = control.read_bytes()
        if command == b'stop':
            break
        if command != previous:
            if command == b'password':
                mode = termios.tcgetattr(0)
                mode[3] |= termios.ICANON
                termios.tcsetattr(0, termios.TCSANOW, mode)
            elif command == b'raw':
                tty.setraw(0)
            else:
                os.write(1, command)
            applied.write_bytes(command)
            previous = command
        if select.select([0], [], [], .01)[0]:
            with events.open('ab') as output:
                output.write(os.read(0, 4096))
finally:
    os.write(1, b'\\x1b[0 q\\x1b[?25h\\x1b]22;\\x07')
    termios.tcsetattr(0, termios.TCSANOW, old)
done.touch()
""")
            rpc("send", pane=pane, text="python3 " + " ".join(map(shlex.quote,
                map(str, [appearance_probe, appearance_control, appearance_events, appearance_done, appearance_applied]))), paste=True, enter=True)
            def appearance(predicate=lambda state: True):
                state = rpc("renderer-info", pane=pane)["viewport"]
                return state if predicate(state) else None
            wait_for(lambda: appearance(lambda s: s["mouse_shape"] == 0
                and s["pointer_name"] == "default" and not s["cursor_password_input"]))
            for sequence, predicate in [
                (b'\x1b[2 q\x1b]22;crosshair\x07', lambda s: s["mouse_shape"] == 7 and s["pointer_name"] == "crosshair" and not s["cursor_blink_running"]),
                (b'\x1b]22;unknown-name\x07', lambda s: s["mouse_shape"] == 7 and s["pointer_name"] == "crosshair"),
                (b'\x1b]22;\x07', lambda s: s["mouse_shape"] == 8 and s["pointer_name"] == "text"),
                (b'\x1b[?2026h\x1b]22;zoom-in\x07', lambda s: s["mouse_shape"] == 32 and s["pointer_name"] == "zoom-in"),
                (b'\x1b[?2026l\x1b]22;\x07', lambda s: s["mouse_shape"] == 8 and s["pointer_name"] == "text"),
                (b'\x1b[1 q\x1b[?25l', lambda s: not s["cursor_blink_running"]),
                (b'\x1b[?25h', lambda s: s["cursor_blink_running"]),
                (b'password', lambda s: s["cursor_password_input"] and not s["cursor_blink_running"]),
                (b'raw', lambda s: not s["cursor_password_input"] and s["cursor_blink_running"]),
            ]:
                appearance_control.write_bytes(sequence)
                wait_for(lambda: appearance_applied.read_bytes() == sequence)
                wait_for(lambda: appearance(predicate))
            wait_for(lambda: appearance(lambda s: not s["cursor_phase_visible"]))
            native.key(Gdk.KEY_a, True)
            native.key(Gdk.KEY_a, False)
            wait_for(lambda: appearance_events.exists() and b'a' in appearance_events.read_bytes())
            assert appearance()["cursor_phase_visible"], "IME commit must restore cursor without movement"
            # Shell actions use the native key dispatch and GDK clipboard.
            shell_sequence = ("\x1b[2J\x1b[3J\x1b[H" + "".join(
                f"\x1b]133;A\x07$ \x1b]133;B\x07cmd{i}\r\n\x1b]133;C\x07"
                + ("\x1b[48;2;33;122;77m" if i == 98 else "")
                + f"native-output-{i}\x1b[0m\r\n\x1b]133;D;0\x07"
                for i in range(100)) + "\x1b]133;A\x07$ \x1b]133;B\x07").encode()
            appearance_control.write_bytes(shell_sequence)
            wait_for(lambda: appearance_applied.read_bytes() == shell_sequence)
            wait_for(lambda: "native-output-99" in Atspi.Text.get_text(terminal.get_text_iface(), 0, -1))
            rpc("action", name="select-output")
            wait_for(lambda: rpc("_copy", pane=pane)["text"] == "native-output-99")
            rpc("action", name="copy-output")
            wait_for(lambda: native.clipboard_text() == "native-output-99")
            check_html(dict(text="native-output-99", html=native.clipboard_text("text/html")))
            geometry = appearance()
            sx, sy, _, sb = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((33, 122, 77)))
            native.move(sx + geometry["cell_width"] * .5, (sy + sb) / 2)
            native.button(True, 273)
            native.button(False, 273)
            item = wait_for(lambda: next((obj for obj in descendants(Atspi.get_desktop(0))
                if obj.get_process_id() == app.pid and obj.get_name() == "Copy Command Output"), None))
            Atspi.Action.do_action(item.get_action_iface(), 0)
            wait_for(lambda: native.clipboard_text() == "native-output-98")
            html = native.clipboard_text("text/html")
            check_html(dict(text="native-output-98", html=html))
            assert "rgb(33, 122, 77)" in html, html
            before_prompt = appearance()["scrollback"]["offset"]
            native.key(Gdk.KEY_Control_L, True)
            native.key(Gdk.KEY_Shift_L, True)
            native.key(Gdk.KEY_Up, True)
            native.key(Gdk.KEY_Up, False)
            native.key(Gdk.KEY_Shift_L, False)
            native.key(Gdk.KEY_Control_L, False)
            wait_for(lambda: appearance(lambda s: not s["scroll_pending"] and s["scrollback"]["offset"] < before_prompt))
            rpc("action", name="next-prompt")
            wait_for(lambda: appearance(lambda s: not s["scroll_pending"] and s["scrollback"]["offset"] == before_prompt))
            rich_text = "<>&\"'界🙂e\u0301"
            sequence = ("\x1b[?5h\x1b]10;#123456\x07\x1b]11;#654321\x07"
                        + "\x1b[2J\x1b[3J\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07"
                        + "\x1b[1;3;4:3;9;38;2;17;34;51m" + rich_text
                        + "\x1b[0m\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07").encode()
            appearance_control.write_bytes(sequence)
            wait_for(lambda: appearance_applied.read_bytes() == sequence)
            rpc("action", name="copy-output")
            wait_for(lambda: native.clipboard_text() == rich_text)
            html = native.clipboard_text("text/html")
            check_html(dict(text=rich_text, html=html))
            assert "color:#654321;background-color:#123456" in html, html
            for fragment in ["&lt;&gt;&amp;&quot;&#39;", "font-weight: bold", "font-style: italic", "rgb(17, 34, 51)"]:
                assert fragment in html, html
            # Return to a neutral screen for the remaining input probes.
            neutral = b'\x1b[?5l\x1b]110\x07\x1b]111\x07\x1b[2J\x1b[3J\x1b[H'
            appearance_control.write_bytes(neutral)
            wait_for(lambda: appearance_applied.read_bytes() == neutral)
            # Terminal clipboard writes use the daemon stream and real GDK
            # offers. Primary selection must not overwrite the regular clipboard.
            def program_clipboard(text, destination):
                sequence = b'\x1b]52;' + destination.encode() + b';' + base64.b64encode(text.encode()) + b'\x1b\\'
                appearance_control.write_bytes(sequence)
                wait_for(lambda: appearance_applied.read_bytes() == sequence)
            clipboard_text = "OSC52 clipboard 界🙂e\u0301\n"
            program_clipboard(clipboard_text, "c")
            wait_for(lambda: native.clipboard_text() == clipboard_text)
            primary_text = "OSC52_PRIMARY_界🙂"
            program_clipboard(primary_text, "p")
            clipboard_text += "PRIMARY_APPLIED"
            program_clipboard(clipboard_text, "c")
            wait_for(lambda: native.clipboard_text() == clipboard_text)
            # Paste primary through the terminal's middle-button action while
            # the raw input probe records exactly what GTK delivers.
            native.button(True, 274)
            native.button(False, 274)
            wait_for(lambda: primary_text.encode() in appearance_events.read_bytes(), context=GLib.MainContext.default())
            assert native.clipboard_text() == clipboard_text
            def paste_control(name):
                return next((obj for obj in descendants(Atspi.get_desktop(0))
                             if obj.get_process_id() == app.pid and obj.get_name() == name
                             and obj.get_state_set().contains(Atspi.StateType.SHOWING)), None)

            program_clipboard("PRIMARY_UNSAFE\n", "p")
            program_clipboard("MENU_UNSAFE\n", "c")
            wait_for(lambda: native.clipboard_text() == "MENU_UNSAFE\n")
            for button in (274, 273):
                for pressed in (True, False):
                    native.button(pressed, button)
                if button == 273:
                    item = wait_for(lambda: paste_control("Paste"))
                    Atspi.Action.do_action(item.get_action_iface(), 0)
                wait_for(lambda: paste_control("Paste Anyway"))
                native.key(Gdk.KEY_Return, True)
                native.key(Gdk.KEY_Return, False)
                wait_for(lambda: not paste_control("Paste Anyway"))
            assert b"UNSAFE" not in appearance_events.read_bytes()
            wait_for(lambda: appearance(lambda s: not s["cursor_phase_visible"]))
            native.set_clipboard_text("PASTE_ACTIVITY")
            rpc("action", name="paste")
            wait_for(lambda: b'PASTE_ACTIVITY' in appearance_events.read_bytes(), context=GLib.MainContext.default())
            assert appearance()["cursor_phase_visible"], "Clipboard paste must restore cursor without movement"
            # All hyperlink hit tests use the last painted grid, including delayed replies.
            first_uri = "gmux-test-osc8://actual/first?literal=$(touch%20never);x=1"
            second_uri = "gmux-test-osc8://actual/second"
            def link_frame(uri, prefix=b''):
                return prefix + b'\x1b[H\x1b[2J\x1b[48;2;39;91;173m\x1b[58;2;240;77;151m\x1b]8;;' + uri.encode() + b'\x07label \xe7\x95\x8c wrapped\x1b]8;;\x07\x1b[0m'
            def apply_links(sequence):
                appearance_control.write_bytes(sequence)
                wait_for(lambda: appearance_applied.read_bytes() == sequence)
            def displayed_uri():
                targets = rpc("links", pane=pane)["hyperlinks"]["targets"]
                return targets[0] if targets else None
            def launched():
                return [json.loads(line)[0] for line in launches.read_text().splitlines()] if launches.exists() else []
            def link_click(*modifiers):
                for key in modifiers:
                    native.key(key, True)
                native.button(True)
                native.button(False)
                for key in reversed(modifiers):
                    native.key(key, False)
            apply_links(link_frame(first_uri, b'\x1b]22;crosshair\x07'))
            wait_for(lambda: displayed_uri() == first_uri)
            geometry = appearance()
            lx, ly, _, _ = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((39, 91, 173)))
            native.move(lx + 7.5 * geometry["cell_width"], ly + .5 * geometry["cell_height"])
            wait_for(lambda: appearance(lambda state: state["pointer_name"] == "pointer"))
            assert not launched(), "Hover must never launch"
            def underline(visible):
                return bool(native.frame(timeout=.1, fresh=False).color_bounds((240, 77, 151))) == visible
            wait_for(lambda: underline(False))
            # Modifier-only changes repaint underlines without pointer movement.
            native.key(Gdk.KEY_Control_L, True)
            wait_for(lambda: underline(True))
            for extra in [Gdk.KEY_Shift_L, Gdk.KEY_Alt_L]:
                native.key(extra, True)
                wait_for(lambda: underline(False))
                native.key(extra, False)
                wait_for(lambda: underline(True))
            native.key(Gdk.KEY_Control_R, True)
            native.key(Gdk.KEY_Control_L, False)
            wait_for(lambda: underline(True))
            native.key(Gdk.KEY_Control_R, False)
            wait_for(lambda: underline(False))
            # The window tracker also updates a hovered, unfocused terminal.
            # The search bar moves the grid, so reacquire its painted target
            # before testing modifier changes with the pointer stationary.
            rpc("action", name="find")
            wait_for(lambda: not appearance()["focused"])
            wait_for(lambda: appearance()["origin"][1] > geometry["origin"][1])
            lx, ly, _, _ = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((39, 91, 173)))
            native.move(lx + 7.5 * geometry["cell_width"], ly + .5 * geometry["cell_height"])
            wait_for(lambda: appearance()["pointer_name"] == "pointer")
            native.key(Gdk.KEY_Control_L, True)
            wait_for(lambda: underline(True))
            native.key(Gdk.KEY_Control_L, False)
            wait_for(lambda: underline(False))
            rpc("action", name="find")
            rpc("focus", pane=pane)
            wait_for(lambda: appearance()["origin"] == geometry["origin"])
            lx, ly, _, _ = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((39, 91, 173)))
            native.move(lx + 7.5 * geometry["cell_width"], ly + .5 * geometry["cell_height"])
            wait_for(lambda: appearance()["pointer_name"] == "pointer")
            # Ctrl may already be held when this window receives focus. Its
            # release, or a second modifier, must still clear stationary hover.
            Gtk.init()
            for extra in [None, Gdk.KEY_Shift_L]:
                native.key(Gdk.KEY_Control_L, True)
                wait_for(lambda: underline(True))
                probe_window = Gtk.Window(title="External modifier focus")
                probe_window.set_default_size(180, 100)
                probe_area = Gtk.DrawingArea()
                probe_area.set_draw_func(lambda _, cr, w, h: (cr.set_source_rgb(36/255, 161/255, 99/255), cr.paint()))
                probe_window.set_child(probe_area)
                try:
                    probe_window.present()
                    wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((36, 161, 99)), context=GLib.MainContext.default())
                    wait_for(lambda: not rpc("renderer-info", pane=pane)["window_active"], context=GLib.MainContext.default())
                    wait_for(lambda: underline(False))
                    native.click_color((36, 161, 99))
                    native.key(Gdk.KEY_Control_L, False)
                    native.key(Gdk.KEY_Control_L, True)
                    # Enter this terminal while the external window still owns
                    # keyboard focus, then return focus without moving again.
                    native.move(lx + 7.5 * geometry["cell_width"], ly + .5 * geometry["cell_height"])
                finally:
                    probe_window.destroy()
                wait_for(lambda: rpc("renderer-info", pane=pane)["window_active"], context=GLib.MainContext.default())
                wait_for(lambda: underline(True))
                if extra is not None:
                    native.key(extra, True)
                else:
                    native.key(Gdk.KEY_Control_L, False)
                wait_for(lambda: underline(False))
                if extra is not None:
                    native.key(extra, False)
                    native.key(Gdk.KEY_Control_L, False)
                    wait_for(lambda: underline(False))
            link_click()
            link_click(Gdk.KEY_Control_L, Gdk.KEY_Shift_L)
            link_click(Gdk.KEY_Control_L, Gdk.KEY_Alt_L)
            assert not launched(), "Only Ctrl alone opens a link"
            # The contextual copy uses the OSC target, including a wide continuation.
            native.key(Gdk.KEY_Control_L, True)
            wait_for(lambda: underline(True))
            native.button(True, 273)
            native.button(False, 273)
            item = wait_for(lambda: next((obj for obj in descendants(Atspi.get_desktop(0))
                if obj.get_process_id() == app.pid and obj.get_name() == "Copy Link Address"), None))
            wait_for(lambda: underline(False))
            Atspi.Action.do_action(item.get_action_iface(), 0)
            wait_for(lambda: native.clipboard_text() == first_uri)
            wait_for(lambda: underline(True))
            native.key(Gdk.KEY_Control_L, False)
            link_click(Gdk.KEY_Control_L)
            wait_for(lambda: launched() == [first_uri])
            # While replies are paused, a click must still open the displayed old target.
            proxy.pause()
            before = proxy.reply_bytes
            apply_links(link_frame(second_uri))
            wait_for(lambda: proxy.reply_bytes > before)
            assert displayed_uri() == first_uri
            link_click(Gdk.KEY_Control_L)
            wait_for(lambda: launched() == [first_uri, first_uri])
            proxy.resume()
            wait_for(lambda: displayed_uri() == second_uri)
            wait_for(lambda: appearance(lambda state: state["pointer_name"] == "pointer"))
            # A same-text target change inside a hold stays hidden until release.
            apply_links(link_frame(first_uri, b'\x1b[?2026h'))
            assert displayed_uri() == second_uri
            link_click(Gdk.KEY_Control_L)
            wait_for(lambda: launched()[-1] == second_uri)
            apply_links(b'\x1b[?2026l')
            wait_for(lambda: displayed_uri() == first_uri)
            # Mouse reporting keeps ordinary clicks; Ctrl remains an explicit link gesture.
            apply_links(b'\x1b[?1000h\x1b[?1006h')
            before = len(launched())
            link_click()
            wait_for(lambda: b'\x1b[<' in appearance_events.read_bytes())
            assert len(launched()) == before
            link_click(Gdk.KEY_Control_L)
            wait_for(lambda: len(launched()) == before + 1)
            # Removal updates a stationary hover and releases the displayed map.
            native.key(Gdk.KEY_Control_L, True)
            wait_for(lambda: underline(True))
            apply_links(b'\x1b[?1000l\x1b[?1006l\x1b[H\x1b[2Jlabel \xe7\x95\x8c wrapped')
            wait_for(lambda: displayed_uri() is None)
            wait_for(lambda: appearance(lambda state: state["pointer_name"] == "crosshair"))
            wait_for(lambda: underline(False))
            native.key(Gdk.KEY_Control_L, False)
            # Cached previews have no targets, even when their text and target
            # positions match the old authoritative grid. Keep the pointer still.
            linked_row = b'\x1b]8;;' + first_uri.encode() + b'\x07label \xe7\x95\x8c wrapped\x1b]8;;\x07\r\n'
            apply_links(b'\x1b[H\x1b[2J\x1b[3J\x1b[58;2;240;77;151m' + linked_row * (appearance()["rows"] * 3) + b'\x1b[0m')
            wait_for(lambda: displayed_uri() == first_uri)
            wait_for(lambda: appearance(lambda state: state["scroll_cache_bytes"] > 0 and state["pointer_name"] == "pointer"))
            old_offset = appearance()["scrollback"]["offset"]
            proxy.pause()
            native.key(Gdk.KEY_Shift_L, True)
            native.key(Gdk.KEY_Page_Up, True)
            native.key(Gdk.KEY_Page_Up, False)
            native.key(Gdk.KEY_Shift_L, False)
            wait_for(lambda: appearance(lambda state: state["scroll_pending"] and state["scrollback"]["offset"] < old_offset))
            wait_for(lambda: displayed_uri() is None)
            wait_for(lambda: appearance(lambda state: state["pointer_name"] == "crosshair"))
            before = len(launched())
            native.key(Gdk.KEY_Control_L, True)
            wait_for(lambda: underline(False))
            native.button(True)
            native.button(False)
            assert_stays(lambda: len(launched()) == before and underline(False), .2,
                         message="A cached preview must not underline or open an authoritative URI")
            proxy.resume()
            wait_for(lambda: appearance(lambda state: not state["scroll_pending"]))
            wait_for(lambda: displayed_uri() == first_uri)
            wait_for(lambda: appearance(lambda state: state["pointer_name"] == "pointer"))
            wait_for(lambda: underline(True))
            native.key(Gdk.KEY_Control_L, False)
            wait_for(lambda: underline(False))
            native.key(Gdk.KEY_Shift_L, True)
            native.key(Gdk.KEY_Page_Down, True)
            native.key(Gdk.KEY_Page_Down, False)
            native.key(Gdk.KEY_Shift_L, False)
            wait_for(lambda: appearance(lambda state: not state["scroll_pending"] and
                state["scrollback"]["offset"] == state["scrollback"]["total"] - state["scrollback"]["len"]))
            apply_links(b'\x1b[H\x1b[2J\x1b[3Jplain')
            wait_for(lambda: displayed_uri() is None)
            # Wait for each mode change to reach GTK before sending the next scroll.
            apply_links(b'\x1b[?1049h\x1b[?1l\x1b]22;zoom-in\x07')
            wait_for(lambda: appearance(lambda s: s["mouse_shape"] == 32))
            start = len(appearance_events.read_bytes())
            def wheel(direction, axis=0):
                native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxisDiscrete",
                            "(ui)", (axis, direction))
            wheel(1, axis=1)
            wheel(-1)
            wait_for(lambda: appearance_events.read_bytes()[start:] == b'\x1b[A')
            apply_links(b'\x1b[?1h\x1b]22;crosshair\x07')
            wait_for(lambda: appearance(lambda s: s["mouse_shape"] == 7))
            native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                        "(ddu)", (0.0, 2.25 * geometry["cell_height"], 4))
            wait_for(lambda: appearance_events.read_bytes()[start:] == b'\x1b[A\x1bOB\x1bOB')
            native.key(Gdk.KEY_Shift_L, True)
            wheel(-1)
            native.key(Gdk.KEY_Shift_L, False)
            # The next mode reports key releases. This step arrives after the one above.
            wheel(1)
            wait_for(lambda: appearance_events.read_bytes()[start:] == b'\x1b[A\x1bOB\x1bOB\x1bOB')
            apply_links(b'\x1b[>31u\x1b]22;zoom-in\x07')
            wait_for(lambda: appearance(lambda s: s["mouse_shape"] == 32))
            wheel(-1)
            wheel(1)
            expected = b'\x1b[A\x1bOB\x1bOB\x1bOB\x1b[1;1:1A\x1b[1;1:3A\x1b[1;1:1B\x1b[1;1:3B'
            wait_for(lambda: appearance_events.read_bytes()[start:] == expected)
            apply_links(b'\x1b[<u\x1b[?1000h\x1b[?1006h\x1b]22;crosshair\x07')
            wait_for(lambda: appearance(lambda s: s["mouse_shape"] == 7))
            wheel(1)
            wait_for(lambda: appearance_events.read_bytes()[start:].startswith(expected + b'\x1b[<65;'))
            apply_links(b'\x1b[?1000l\x1b[?1006l\x1b[?1l\x1b[?1049l')
            appearance_control.write_bytes(b'stop')
            wait_for(appearance_done.is_file)
            wait_for(lambda: appearance(lambda s: s["pointer_name"] == "text"))

            # Raw and paste requests must both submit Enter through GTK and the daemon.
            for client in (True, False):
                for paste in (False, True):
                    marker = temp / f"send-enter-{client}-{paste}"
                    rpc("send", pane=pane, text=f"touch {shlex.quote(str(marker))}",
                        paste=paste, enter=True, client=client)
                    wait_for(marker.is_file)

            # Record bytes from real GDK events, including compositor-driven
            # auto-repeat. Control files keep the probe alive through focus moves.
            keyboard_probe = temp / "keyboard.py"
            keyboard_probe.write_text("""import os, select, sys, termios, tty
from pathlib import Path
flags, output, stop, done, title = sys.argv[1:]
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, f'\\x1b[>{flags}u\\x1b]2;{title}\\x07'.encode())
    with open(output, 'ab', buffering=0) as result:
        while not Path(stop).exists():
            if select.select([0], [], [], .01)[0]:
                result.write(os.read(0, 4096))
finally:
    os.write(1, b'\\x1b[<u')
    termios.tcsetattr(0, termios.TCSANOW, old)
Path(done).touch()
""")

            @contextmanager
            def keyboard_capture(flags):
                # Unique titles and files prevent a previous probe's replies
                # from satisfying readiness or completion checks.
                output = temp / f"keyboard-{time.monotonic_ns()}"
                stop, done = Path(str(output) + ".stop"), Path(str(output) + ".done")
                title = output.name
                output.touch()
                rpc("send", pane=pane, text="python3 " + " ".join(map(shlex.quote,
                    map(str, [keyboard_probe, flags, output, stop, done, title]))), paste=True, enter=True)
                wait_for(lambda: any(p["id"] == pane and p["title"] == title
                                     for t in rpc("list")["tabs"] for p in t["panes"]))
                try:
                    yield output.read_bytes
                except BaseException:
                    print("Keyboard capture:", flags, repr(output.read_bytes()[-2048:]), flush=True)
                    raise
                finally:
                    stop.touch()
                    wait_for(done.exists)

            def tap(symbol):
                native.key(symbol, True)
                native.key(symbol, False)

            def held(read, code, press, repeat, release):
                start = len(read())
                native.keycode(code, True)
                try:
                    wait_for(lambda: read()[start:].count(repeat) >= 2)
                finally:
                    native.keycode(code, False)
                wait_for(lambda: read()[start:].endswith(release))
                actual = read()[start:]
                repeats = actual.count(repeat)
                assert actual == press + repeat * repeats + release, (actual, press, repeat, release)

            # Num Lock can change while another window owns keyboard focus.
            # The first key after focus entry must report that actual state.
            with keyboard_capture(27) as read_keys:
                probe_window = Gtk.Window(title="External Num Lock focus")
                probe_window.set_default_size(180, 100)
                released, keys = [], Gtk.EventControllerKey()
                keys.connect("key-released", lambda _keys, symbol, *_: released.append(symbol))
                probe_window.add_controller(keys)
                probe_window.present()
                wait_for(lambda: not rpc("renderer-info", pane=pane)["window_active"],
                         context=GLib.MainContext.default())
                tap(Gdk.KEY_Num_Lock)
                # Closing the window earlier would send the release to Gmux.
                wait_for(lambda: Gdk.KEY_Num_Lock in released, context=GLib.MainContext.default())
                probe_window.destroy()
                wait_for(lambda: rpc("renderer-info", pane=pane)["window_active"],
                         context=GLib.MainContext.default())
                tap(Gdk.KEY_a)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;129:3u"))
                assert read_keys() == b"\x1b[97;129;97u\x1b[97;129:3u", read_keys()
                held(read_keys, 79, b"\x1b[57400;129;49u", b"\x1b[57400;129:2;49u", b"\x1b[57400;129:3u")
                tap(Gdk.KEY_Num_Lock)
                wait_for(lambda: read_keys().endswith(b"\x1b[57360;1:3u"))
                start = len(read_keys())
                native.keycode(79, True)
                native.keycode(79, False)
                tap(Gdk.KEY_a)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[97;1:3u"))
                assert read_keys()[start:] == b"\x1b[57424u\x1b[57424;1:3u\x1b[97;;97u\x1b[97;1:3u", read_keys()[start:]

                start = len(read_keys())
                native.key(Gdk.KEY_Shift_L, True)
                tap(Gdk.KEY_Right)
                native.key(Gdk.KEY_Shift_L, False)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[57441;1:3u"))
                assert b"\x1b[1;2:1C\x1b[1;2:3C" in read_keys()[start:], read_keys()[start:]

            # GTK must provide the layout base of shifted punctuation and the
            # ISO key's physical identity, including synchronous IM commits.
            with keyboard_capture(31) as read_keys:
                observed_layouts = []
                native.key(Gdk.KEY_Shift_L, True)
                native.keycode(2, True)
                native.keycode(2, False)
                native.key(Gdk.KEY_Shift_L, False)
                native.keycode(86, True)
                native.keycode(86, False)
                # The probe's output comes last, after the proxy has seen every request.
                wait_for(lambda: read_keys().endswith(b"\x1b[60;1:3u"))
                punctuation = [r for r in observed_layouts if r["physical"] == 2]
                assert [(r["unshifted"], r["mods"], r["text"]) for r in punctuation] == [(49, 1, "!"), (49, 1, "")], punctuation
                assert punctuation[0]["consumed_mods"] & 1, punctuation
                assert b"\x1b[49:33;2;33u\x1b[49;2:3u" in read_keys(), read_keys()
                assert all(r["unshifted"] == 60 for r in observed_layouts if r["physical"] == 86), observed_layouts
                observed_layouts = None

            # Modifier releases must retain the other side's held state.
            with keyboard_capture(31) as read_keys:
                events = [(Gdk.KEY_Shift_L, True), (Gdk.KEY_Shift_R, True),
                          (Gdk.KEY_Shift_L, False), (Gdk.KEY_Shift_R, False),
                          (Gdk.KEY_Control_R, True), (Gdk.KEY_Control_L, True),
                          (Gdk.KEY_Control_R, False), (Gdk.KEY_Control_L, False),
                          (Gdk.KEY_Alt_L, True), (Gdk.KEY_Alt_L, False),
                          (Gdk.KEY_Caps_Lock, True), (Gdk.KEY_Caps_Lock, False),
                          (Gdk.KEY_Caps_Lock, True), (Gdk.KEY_Caps_Lock, False)]
                for symbol, pressed in events:
                    native.key(symbol, pressed)
                    time.sleep(.01)
                expected = (b"\x1b[57441;2u\x1b[57447;2u\x1b[57441;2:3u\x1b[57447;1:3u"
                            b"\x1b[57448;5u\x1b[57442;5u\x1b[57448;5:3u\x1b[57442;1:3u"
                            b"\x1b[57443;3u\x1b[57443;1:3u"
                            b"\x1b[57358;65u\x1b[57358;65:3u\x1b[57358u\x1b[57358;1:3u")
                wait_for(lambda: read_keys().endswith(b"\x1b[57358;1:3u"))
                assert read_keys() == expected, (read_keys(), expected)
                held(read_keys, 30, b"\x1b[97;;97u", b"\x1b[97;1:2;97u", b"\x1b[97;1:3u")
                held(read_keys, 103, b"\x1b[1;1:1A", b"\x1b[1;1:2A", b"\x1b[1;1:3A")
                # Native GDK dispatch, not a socket-injected key name. These
                # events are delivered by this private compositor; desktop
                # media-key grabs can keep them from reaching a real app.
                start = len(read_keys())
                expected = b""
                for symbol, code in [(Gdk.KEY_AudioPlay, 57430), (Gdk.KEY_AudioStop, 57432),
                                     (Gdk.KEY_AudioNext, 57435), (Gdk.KEY_AudioPrev, 57436),
                                     (Gdk.KEY_AudioLowerVolume, 57438), (Gdk.KEY_AudioRaiseVolume, 57439),
                                     (Gdk.KEY_AudioMute, 57440)]:
                    tap(symbol)
                    expected += f"\x1b[{code}u\x1b[{code};1:3u".encode()
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[57440;1:3u"))
                assert read_keys()[start:] == expected, read_keys()[start:]
                # Volume holds must preserve genuine compositor repeats.
                held(read_keys, 115, b"\x1b[57439u", b"\x1b[57439;1:2u", b"\x1b[57439;1:3u")
                start = len(read_keys())
                native.key(Gdk.KEY_Control_L, True)
                tap(Gdk.KEY_AudioNext)
                native.key(Gdk.KEY_Control_L, False)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[57442;1:3u"))
                assert read_keys()[start:] == (b"\x1b[57442;5u\x1b[57435;5u"
                                              b"\x1b[57435;5:3u\x1b[57442;1:3u")
                start = len(read_keys())
                observed_keys = []
                # This keymap exposes Reload, not Refresh, and has no browser
                # Stop. Engine tests cover those two names without native input.
                browser_keys = [Gdk.KEY_Back, Gdk.KEY_Forward, Gdk.KEY_Reload,
                                Gdk.KEY_Search, Gdk.KEY_Favorites, Gdk.KEY_HomePage]
                for symbol in browser_keys:
                    tap(symbol)
                # Keysym injection can synthesize Shift to reach AudioPause on
                # the toggle key. Use the dedicated KEY_PAUSECD hardware code.
                native.keycode(201, True)
                native.keycode(201, False)
                tap(Gdk.KEY_b)  # Ordered marker after unsupported press/release events.
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[98;1:3u"))
                assert read_keys()[start:] == b"\x1b[98;;98u\x1b[98;1:3u", read_keys()[start:]
                # Silence is only meaningful if GTK actually forwarded each
                # unsupported press/release with no text or Unicode fallback.
                assert observed_keys == [
                    (Gdk.keyval_name(symbol), action, 0, 0, "")
                    for symbol in browser_keys + [Gdk.KEY_AudioPause]
                    for action in ("press", "release")
                ] + [("b", "press", 98, 0, "b"), ("b", "release", 98, 0, "")], observed_keys
                observed_keys = None
                # Repeat classification follows hardware identity when Shift
                # changes the keyval and text while the same key stays down.
                native.keycode(30, True)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;;97u"))
                native.key(Gdk.KEY_Shift_R, True)
                try:
                    wait_for(lambda: b"\x1b[97:65;2:2;65u" in read_keys())
                finally:
                    native.keycode(30, False)
                    native.key(Gdk.KEY_Shift_R, False)
                wait_for(lambda: read_keys().endswith(b"\x1b[57447;1:3u"))

                # A shortcut owns its physical key until release, even if its
                # modifiers are released first and native repeat is still active.
                native.key(Gdk.KEY_Control_L, True)
                native.key(Gdk.KEY_Shift_L, True)
                native.keycode(46, True)  # Ctrl+Shift+C
                time.sleep(.04)
                native.key(Gdk.KEY_Shift_L, False)
                native.key(Gdk.KEY_Control_L, False)
                wait_for(lambda: read_keys().endswith(b"\x1b[57442;1:3u"))
                start = len(read_keys())
                time.sleep(.7)
                native.keycode(46, False)
                # The next tap's release is an ordered marker for all preceding
                # input, including the suppressed hold's release.
                tap(Gdk.KEY_c)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[99;1:3u"))
                assert read_keys()[start:] == b"\x1b[99;;99u\x1b[99;1:3u"

                # Compose commits once as text, without reusing a held action.
                start = len(read_keys())
                tap(Gdk.KEY_F12)
                tap(Gdk.KEY_e)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[101;1:3u"))
                assert read_keys()[start:].count("é".encode()) == 1, read_keys()[start:]
                assert b":2" not in read_keys()[start:], read_keys()[start:]

                # Releases delivered to a search entry, another pane, or an
                # external window cannot leave a held bit in this terminal.
                for destination in ("search", "pane", "menu", "window"):
                    print("Keyboard focus reset:", destination, flush=True)
                    native.keycode(30, True)
                    wait_for(lambda: read_keys().endswith(b"\x1b[97;;97u"))
                    if destination == "search":
                        rpc("action", name="find")
                        wait_for(lambda: not rpc("renderer-info", pane=pane)["viewport"]["focused"])
                    elif destination == "pane":
                        other_pane = rpc("split", pane=pane)["pane"]
                        wait_for(lambda: rpc("renderer-info", pane=other_pane)["viewport"]["focused"])
                    elif destination == "menu":
                        tap(Gdk.KEY_Menu)
                        wait_for(lambda: not rpc("renderer-info", pane=pane)["viewport"]["focused"])
                    else:
                        probe_window = Gtk.Window(title="Keyboard focus reset")
                        probe_window.set_default_size(180, 100)
                        probe_window.present()
                        wait_for(lambda: not rpc("renderer-info", pane=pane)["window_active"],
                                 context=GLib.MainContext.default())
                    native.keycode(30, False)
                    if destination == "search":
                        rpc("action", name="find")
                    elif destination == "pane":
                        rpc("close", pane=other_pane)
                    elif destination == "menu":
                        tap(Gdk.KEY_Escape)
                    else:
                        probe_window.destroy()
                        wait_for(lambda: rpc("renderer-info", pane=pane)["window_active"],
                                 context=GLib.MainContext.default())
                    rpc("focus", pane=pane)
                    wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["focused"])
                    # Popup keyboard grabs return after GTK restores widget
                    # focus. Wait for a fresh compositor frame before typing.
                    native.drain_frames()
                    native.frame()
                    start = len(read_keys())
                    # Reuse the held key's physical identity. Wait for its
                    # press before releasing across the restored popup grab.
                    native.keycode(30, True)
                    try:
                        wait_for(lambda: read_keys()[start:] == b"\x1b[97;;97u")
                    finally:
                        native.keycode(30, False)
                    wait_for(lambda: read_keys()[start:].endswith(b"\x1b[97;1:3u"))
                    assert read_keys()[start:] == b"\x1b[97;;97u\x1b[97;1:3u", (destination, read_keys()[start:])

                # Two frontend windows over the same session own separate key
                # histories. Closing one while a key is held also resets focus.
                first_window = rpc("windows")["windows"][0]["id"]
                native.keycode(30, True)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;;97u"))
                rpc("action", window=first_window, name="new-window")
                second_window = wait_for(lambda: next((w["id"] for w in rpc("windows")["windows"]
                    if w["id"] != first_window), None))
                wait_for(lambda: any(p["id"] == pane for t in rpc("list", window=second_window)["tabs"]
                                     for p in t["panes"]))
                rpc("focus", window=second_window, pane=pane)
                wait_for(lambda: rpc("renderer-info", window=second_window, pane=pane)["window_active"])
                native.keycode(30, False)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;1:3u"))
                start = len(read_keys())
                tap(Gdk.KEY_a)
                wait_for(lambda: read_keys()[start:].endswith(b"\x1b[97;1:3u"))
                assert read_keys()[start:] == b"\x1b[97;;97u\x1b[97;1:3u", read_keys()[start:]
                native.keycode(30, True)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;;97u"))
                rpc("detach", window=second_window)
                wait_for(lambda: rpc("status")["local_clients"] == 1)
                wait_for(lambda: rpc("renderer-info", window=first_window, pane=pane)["window_active"])
                native.keycode(30, False)
                wait_for(lambda: read_keys().endswith(b"\x1b[97;1:3u"))
                held(read_keys, 30, b"\x1b[97;;97u", b"\x1b[97;1:2;97u", b"\x1b[97;1:3u")

            # With no event reporting, real native holds retain legacy bytes.
            with keyboard_capture(0) as read_keys:
                for symbol in [Gdk.KEY_AudioPlay, Gdk.KEY_AudioNext, Gdk.KEY_AudioRaiseVolume,
                               Gdk.KEY_Back, Gdk.KEY_Reload]:
                    tap(symbol)
                native.keycode(30, True)
                try:
                    wait_for(lambda: len(read_keys()) >= 3)
                finally:
                    native.keycode(30, False)
                tap(Gdk.KEY_b)
                wait_for(lambda: read_keys().endswith(b"b"))
                actual = read_keys()
                assert actual == b"a" * (len(actual) - 1) + b"b", actual

            # ED 2 may move a partial prompt screen into history in 1.4.
            # Erase history afterwards so coordinate fixtures start at row 0.
            command = r"printf '\033[2J\033[3J\033[H\033[48;2;230;30;45mKEYBOARD_INPUT_OK\033[0m\n'"
            for char in command + "\n":
                symbol = Gdk.KEY_Return if char == "\n" else Gdk.unicode_to_keyval(ord(char))
                native.key(symbol, True)
                native.key(symbol, False)
                time.sleep(0.005)
            wait_for(lambda: "KEYBOARD_INPUT_OK" in rpc("read", pane=pane)["text"].splitlines())
            # Topology changes can replace the terminal widget and its
            # accessible object. Use the current object after the focus tests.
            terminal = wait_for(lambda: next((obj for obj in descendants(Atspi.get_desktop(0))
                if obj.get_process_id() == app.pid and obj.get_role_name() == "terminal"
                and obj.get_text_iface() is not None), None), context=GLib.MainContext.default())
            text_iface = terminal.get_text_iface()
            assert text_iface is not None, "Terminal must expose accessible text"
            wait_for(lambda: "KEYBOARD_INPUT_OK" in Atspi.Text.get_text(text_iface, 0, -1))
            assert Atspi.Text.get_caret_offset(text_iface) >= len("KEYBOARD_INPUT_OK")
            for offset, expected in [(0, "KEYBOARD"), (9, "INPUT"), (15, "OK"), (0, "KEYBOARD")]:
                word = Atspi.Text.get_string_at_offset(text_iface, offset, Atspi.TextGranularity.WORD)
                assert word.content == expected, word.content
            bounds = wait_for(lambda: native.frame(timeout=0.1, fresh=False).color_bounds((230, 30, 45)))
            left, top, right, bottom = bounds
            cw = (right - left) / len("KEYBOARD_INPUT_OK")
            assert cw >= 5 and bottom - top >= 10, bounds
            native.move(left + cw / 2, (top + bottom) / 2)
            native.button(True)
            time.sleep(0.05)
            native.move(left + cw * 16.5, (top + bottom) / 2)
            time.sleep(0.05)
            native.button(False)
            time.sleep(0.05)
            rpc("screenshot", path=str(artifacts / "terminal-input-drag.png"))
            keys = [Gdk.KEY_Control_L, Gdk.KEY_Shift_L, Gdk.KEY_c]
            for symbol in keys:
                native.key(symbol, True)
            for symbol in reversed(keys):
                native.key(symbol, False)
            wait_for(lambda: native.clipboard_text() == "KEYBOARD_INPUT_OK")
            wait_for(lambda: Atspi.Text.get_n_selections(text_iface) == 1)
            selected = Atspi.Text.get_selection(text_iface, 0)
            assert Atspi.Text.get_text(text_iface, selected.start_offset, selected.end_offset) == "KEYBOARD_INPUT_OK"
            rpc("screenshot", path=str(artifacts / "terminal-input-selection.png"))
            # Updating an existing accessible selection at the last column
            # must exclude the newline separating it from the following row.
            cols = rpc("renderer-info", pane=pane)["viewport"]["cols"]
            native.move(left + cw / 2, (top + bottom) / 2)
            native.button(True)
            native.move(left + cw * (cols - .5), (top + bottom) / 2)
            native.button(False)
            def full_row_selection():
                if Atspi.Text.get_n_selections(text_iface) != 1:
                    return None
                selected = Atspi.Text.get_selection(text_iface, 0)
                return selected if selected.end_offset >= cols else None
            selected = wait_for(full_row_selection)
            assert (selected.start_offset, selected.end_offset) == (0, cols), (selected.start_offset, selected.end_offset, cols)
            assert "\n" not in Atspi.Text.get_text(text_iface, selected.start_offset, selected.end_offset)

            ch = rpc("renderer-info", pane=pane)["viewport"]["cell_height"]

            def move_cell(col, row):
                native.move(left + cw * (col + .5), top + ch * (row + .5))

            def repeat_click(col, row, count, hold=False):
                # End the preceding GTK click sequence before starting another.
                time.sleep(.5)
                move_cell(col, row)
                for index in range(count):
                    native.button(True)
                    time.sleep(.025)
                    if hold and index == count - 1:
                        return
                    native.button(False)
                    time.sleep(.025)

            def copied(expected):
                # Text equality can match the preceding copy of the same rectangle.
                # Wait for a new compositor offer before reading either MIME type.
                context = GLib.MainContext.default()
                while context.pending():
                    context.iteration(False)
                native.clipboard_formats = None
                rpc("action", name="copy")
                wait_for(lambda: native.clipboard_formats is not None, context=context,
                         message="Copy must publish a new clipboard offer")
                assert "text/html" in native.clipboard_formats, native.clipboard_formats
                wait_for(lambda: native.clipboard_text() == expected,
                         message=f"Selection must copy {expected!r}")
                check_html(dict(text=expected, html=native.clipboard_text("text/html")), expected)

            def selection(start, end, shape="linear"):
                return dict(start=start, end=end, shape=shape)

            def resume_selection(expected):
                native.button(False)
                proxy.delay = .035
                proxy.resume()
                deadline = time.monotonic() + .3
                while time.monotonic() < deadline:
                    assert rpc("renderer-info", pane=pane)["viewport"]["selection"] == expected, "A stale selection reply replaced the current highlight"
                    time.sleep(.005)
                proxy.delay = 0

            # Logical accessible text and copy stay in reading order while a
            # drag targets the visual positions of the Arabic glyphs.
            rpc("send", pane=pane, text="printf '\\033[2J\\033[3J\\033[Hسلام X\\n'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("سلام X"))
            def character_x(offset):
                return Atspi.Text.get_character_extents(text_iface, offset, Atspi.CoordType.WINDOW).x
            wait_for(lambda: character_x(0) > character_x(3), message="RTL accessible extents must follow visual order")
            repeat_click(2, 0, 1, hold=True)
            move_cell(3, 0)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(0, 1))
            native.button(False)
            copied("سل")

            # No daemon reply is available while recognizing and reversing a drag.
            rpc("send", pane=pane, text="printf '\\033[2J\\033[3J\\033[Hone café_界é two\\n  line two\\n'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("one café_界é two"))
            proxy.pause()
            repeat_click(10, 0, 2, hold=True)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(4, 11),
                     message="Double-click must select the complete word")
            selected = wait_for(lambda: Atspi.Text.get_selection(text_iface, 0)
                                if Atspi.Text.get_n_selections(text_iface) else None)
            assert Atspi.Text.get_text(text_iface, selected.start_offset, selected.end_offset) == "café_界é"
            move_cell(14, 0)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(4, 15))
            move_cell(1, 0)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(0, 11))
            resume_selection(selection(0, 11))
            copied("one café_界é")

            # Output can change word bounds without moving the held pointer.
            repeat_click(10, 0, 2, hold=True)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(4, 11))
            rpc("send", pane=pane, text="printf '\\033[Hone alphabetlong two'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("one alphabetlong two"))
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(4, 15))
            native.button(False)
            copied("alphabetlong")

            wrapped_line = "wrapped_" + "x" * cols
            rpc("send", pane=pane, text=f"printf '\\033[2J\\033[3J\\033[H{wrapped_line}\\n  line two\\n'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("wrapped_"))
            proxy.pause()
            repeat_click(5, 1, 3, hold=True)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(0, 2 * cols - 1),
                     message="Triple-click must select the complete wrapped line")
            move_cell(3, 2)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(0, 3 * cols - 1))
            resume_selection(selection(0, 3 * cols - 1))
            copied(wrapped_line + "\n  line two")
            repeat_click(5, 1, 1)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] is None)

            # Empty rows must stay unselected in both the immediate preview and
            # delayed engine replies, including after reversing a line drag.
            proxy.pause()
            repeat_click(5, 5, 3, hold=True)
            assert rpc("renderer-info", pane=pane)["viewport"]["selection"] is None
            assert Atspi.Text.get_n_selections(text_iface) == 0
            move_cell(3, 2)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(2 * cols, 6 * cols - 1))
            move_cell(5, 5)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] is None)
            resume_selection(None)
            assert Atspi.Text.get_n_selections(text_iface) == 0

            # Rectangles preview immediately while the stream is paused. Each
            # accessible range is one row, with complete wide/combining glyphs.
            rpc("send", pane=pane, text="printf '\\033[2J\\033[3J\\033[Ha界éZ\\r\\n12界Q\\r\\n'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("a界éZ"))
            for start, end in [((2, 0), (3, 1)), ((3, 1), (2, 0)),
                               ((3, 0), (2, 1)), ((2, 1), (3, 0))]:
                native.key(Gdk.KEY_Control_L, True)
                proxy.pause()
                repeat_click(*start, 1, hold=True)
                move_cell(*end)
                expected = selection(2, cols + 3, "rectangle")
                wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == expected)
                wait_for(lambda: Atspi.Text.get_n_selections(text_iface) == 2)
                ranges = [Atspi.Text.get_selection(text_iface, i) for i in range(2)]
                assert [Atspi.Text.get_text(text_iface, r.start_offset, r.end_offset) for r in ranges] == ["界é", "界"]
                native.key(Gdk.KEY_Control_L, False)
                resume_selection(expected)
                copied("界é\n界")
            # Blank rows and unwritten trailing cells retain the selected width.
            native.key(Gdk.KEY_Control_L, True)
            repeat_click(6, 3, 1, hold=True)
            move_cell(8, 5)
            native.button(False)
            native.key(Gdk.KEY_Control_L, False)
            copied("   \n   \n   ")
            # Soft wraps remain separate physical rows in a block copy.
            wrapped = "A" * cols + "B" * cols
            rpc("send", pane=pane, text=f"printf '\\033[2J\\033[3J\\033[H{wrapped}'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("A" * cols))
            native.key(Gdk.KEY_Control_L, True)
            repeat_click(2, 0, 1, hold=True)
            move_cell(4, 1)
            native.button(False)
            native.key(Gdk.KEY_Control_L, False)
            copied("AAA\nBBB")
            repeat_click(2, 0, 1)
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] is None)

            # Mouse-reporting applications keep repeat clicks unless Shift is held.
            mouse_probe = temp / "mouse.py"
            mouse_result = temp / "mouse-events"
            mouse_probe.write_text("""import os, sys, termios, tty
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, b'\\x1b[2J\\x1b[3J\\x1b[Hone two\\r\\n\\x1b[?1000h\\x1b[?1006h\\x1b]2;SELECTION_MOUSE_READY\\x07')
    with open(sys.argv[1], 'wb', buffering=0) as events:
        while True:
            data = os.read(0, 128)
            if b'q' in data:
                break
            if data in (b'c', b'u'):  # capture or release Shift
                os.write(1, b'\\x1b[>1s\\x1b]2;SHIFT_c\\x07' if data == b'c' else b'\\x1b[>0s\\x1b]2;SHIFT_u\\x07')
                continue
            events.write(data)
finally:
    os.write(1, b'\\x1b[?1000l\\x1b[?1006l')
    termios.tcsetattr(0, termios.TCSANOW, old)
""")
            rpc("send", pane=pane,
                text=f"python3 {shlex.quote(str(mouse_probe))} {shlex.quote(str(mouse_result))}",
                paste=True, enter=True)
            wait_for(lambda: any(p["id"] == pane and p["title"] == "SELECTION_MOUSE_READY"
                                 for t in rpc("list")["tabs"] for p in t["panes"]))
            repeat_click(1, 0, 3)
            try:
                wait_for(lambda: mouse_result.read_bytes().count(b"\x1b[<0;") == 6)
            except AssertionError as error:
                raise AssertionError(("Expected three reported clicks", mouse_result.read_bytes(),
                                      rpc("renderer-info", pane=pane)["viewport"]["selection"])) from error
            assert rpc("renderer-info", pane=pane)["viewport"]["selection"] is None
            before = mouse_result.read_bytes()
            native.key(Gdk.KEY_Control_L, True)
            for button in (275, 276):  # BTN_SIDE, BTN_EXTRA
                for pressed in (True, False):
                    native.button(pressed, button)
            native.key(Gdk.KEY_Control_L, False)
            for axis in (1, 0):
                for step in (-1, 1):
                    native.call(REMOTE, native.remote, REMOTE + ".Session",
                                "NotifyPointerAxisDiscrete", "(ui)", (axis, step))
            for _ in range(2):
                native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                            "(ddu)", (-0.625 * cw, 0.25 * ch, 4))
            expected = (b"\x1b[<144;2;1M\x1b[<144;2;1m\x1b[<145;2;1M\x1b[<145;2;1m"
                        b"\x1b[<66;2;1M\x1b[<67;2;1M\x1b[<64;2;1M\x1b[<65;2;1M\x1b[<66;2;1M")
            native.key(Gdk.KEY_x, True)
            native.key(Gdk.KEY_x, False)
            wait_for(lambda: mouse_result.read_bytes().endswith(b"x"))
            reported = mouse_result.read_bytes()
            assert reported == before + expected + b"x", reported
            # Every press needs its release, including when the pointer moves
            # with a side button held or a second button joins the first.
            def events_until_x(message="The program did not receive x"):
                """Type x and return everything reported since the last check."""
                start = len(reported)
                native.key(Gdk.KEY_x, True)
                native.key(Gdk.KEY_x, False)
                wait_for(lambda: mouse_result.read_bytes()[start:].endswith(b"x"), message=message)
                return mouse_result.read_bytes()[start:]
            native.button(True, 275)
            move_cell(3, 0)
            native.button(False, 275)
            for button, pressed in ((272, True), (273, True), (273, False), (272, False)):
                native.button(pressed, button)
            events = events_until_x()
            reported += events
            assert events == (b"\x1b[<128;2;1M\x1b[<128;4;1m\x1b[<0;4;1M\x1b[<2;4;1M"
                              b"\x1b[<2;4;1m\x1b[<0;4;1mx"), events
            # A side button released outside the pane never reaches it.
            native.button(True, 275)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"M"))
            native.move(left + cw * 3.5, top - 100)  # header bar
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"),
                     message="Leaving the pane kept a side button held")
            native.button(False, 275)
            move_cell(3, 0)
            events = events_until_x()
            reported += events
            assert events == b"\x1b[<128;4;1M\x1b[<128;4;1mx", events
            # The context menu takes the physical release of a held button.
            native.button(True)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"M"))
            native.key(Gdk.KEY_Menu, True)
            native.key(Gdk.KEY_Menu, False)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"))
            native.button(False)
            native.key(Gdk.KEY_Escape, True)
            native.key(Gdk.KEY_Escape, False)
            time.sleep(.3)
            events = events_until_x()
            reported += events
            assert events == b"\x1b[<0;4;1M\x1b[<0;4;1mx", events
            # Outside the pane, a held button survives the release of another.
            # The main menu takes the pointer and its physical release.
            native.button(True)
            native.button(True, 273)
            for y in (top - 20, top - 100):  # header bar, outside the window
                native.move(left + cw * 3.5, y)
            native.button(False, 273)
            for y in (top - 20, top - 100):
                native.move(left + cw * 3.5, y)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"))
            time.sleep(.3)
            events = mouse_result.read_bytes()[len(reported):]
            assert events == b"\x1b[<0;4;1M\x1b[<2;4;1M\x1b[<2;4;1m", events
            move_cell(3, 0)
            native.key(Gdk.KEY_F10, True)
            native.key(Gdk.KEY_F10, False)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"),
                     message="Opening the main menu kept a primary button held")
            native.button(False)
            def main_menu():
                return any(obj.get_process_id() == app.pid and obj.get_role_name() == "menu"
                           and obj.get_state_set().contains(Atspi.StateType.SHOWING)
                           for obj in descendants(Atspi.get_desktop(0)))
            wait_for(main_menu)
            native.key(Gdk.KEY_Escape, True)
            native.key(Gdk.KEY_Escape, False)
            wait_for(lambda: not main_menu())
            rpc("action", name="sidebar")  # the menu revealed it
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["cols"] == cols)
            rpc("focus", pane=pane)
            time.sleep(.3)
            events = events_until_x()
            reported += events
            assert events == b"\x1b[<0;4;1M\x1b[<2;4;1M\x1b[<2;4;1m\x1b[<0;4;1mx", events
            # A touch makes the pointer leave, but the finger is still down.
            def touch(method, signature, arguments):
                native.call(REMOTE, native.remote, REMOTE + ".Session", method, signature, arguments)
            # GTK learns of the touchscreen from its first touch, outside the window.
            touch("NotifyTouchDown", "(sudd)", (native.stream, 0, left + cw * 3.5, top - 100))
            touch("NotifyTouchUp", "(u)", (0,))
            time.sleep(.3)
            move_cell(3, 0)
            touch("NotifyTouchDown", "(sudd)", (native.stream, 0, left + cw * 3.5, top + ch / 2))
            wait_for(lambda: b"M" in mouse_result.read_bytes()[len(reported):])
            time.sleep(.3)
            touch("NotifyTouchMotion", "(sudd)", (native.stream, 0, left + cw * 5.5, top + ch / 2))
            touch("NotifyTouchUp", "(u)", (0,))
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"))
            events = mouse_result.read_bytes()[len(reported):]
            reported += events
            assert events == b"\x1b[<0;4;1M\x1b[<0;6;1m", events
            # Another finger or the mouse neither moves nor repeats that press.
            def finger(slot, col, down):
                if down:
                    touch("NotifyTouchDown", "(sudd)", (native.stream, slot, left + cw * (col + .5), top + ch / 2))
                else:
                    touch("NotifyTouchUp", "(u)", (slot,))
                time.sleep(.1)
            def button(pressed):
                native.button(pressed)
                time.sleep(.1)
            for steps, expected in (
                ((lambda: finger(0, 3, True), lambda: finger(1, 6, True),
                  lambda: finger(0, 3, False), lambda: finger(1, 6, False)),
                 b"\x1b[<0;4;1M\x1b[<0;4;1m"),
                ((lambda: move_cell(2, 0), lambda: button(True), lambda: finger(0, 5, True),
                  lambda: finger(0, 5, False), lambda: move_cell(2, 0), lambda: button(False)),
                 b"\x1b[<0;3;1M\x1b[<0;3;1m"),
                ((lambda: finger(0, 3, True), lambda: move_cell(2, 0), lambda: button(True),
                  lambda: button(False), lambda: finger(0, 3, False)),
                 b"\x1b[<0;4;1M\x1b[<0;4;1m"),
                ((lambda: finger(0, 3, True), lambda: move_cell(4, 0),
                  lambda: native.key(Gdk.KEY_Shift_L, True), lambda: native.button(True, 273),
                  lambda: native.button(False, 273), lambda: native.key(Gdk.KEY_Shift_L, False),
                  lambda: finger(0, 3, False)),
                 b"\x1b[<0;4;1M\x1b[<0;4;1m"),
                # A release outside the pane keeps its modifiers.
                ((lambda: move_cell(3, 0), lambda: native.key(Gdk.KEY_Control_L, True), lambda: button(True),
                  lambda: native.move(left + cw * 3.5, top - 20), lambda: button(False),
                  lambda: native.key(Gdk.KEY_Control_L, False)),
                 b"\x1b[<16;4;1M\x1b[<16;4;1m"),
            ):
                for step in steps:
                    step()
                time.sleep(.2)
                events = mouse_result.read_bytes()[len(reported):]
                reported += events
                assert events == expected, (events, expected)
            move_cell(3, 0)
            # The menu cannot take the pointer from a button that is still held.
            native.button(True)
            native.key(Gdk.KEY_Shift_L, True)
            native.button(True, 273)
            native.button(False, 273)
            native.key(Gdk.KEY_Shift_L, False)
            native.button(False)
            events = events_until_x("Shift and secondary click with a held button blocked input")
            reported += events
            assert events == b"\x1b[<0;4;1M\x1b[<0;4;1mx", events
            native.key(Gdk.KEY_Shift_L, True)
            native.call(REMOTE, native.remote, REMOTE + ".Session",
                        "NotifyPointerAxisDiscrete", "(ui)", (1, 1))
            repeat_click(1, 0, 2)
            copied("one")
            native.key(Gdk.KEY_Shift_L, False)
            assert mouse_result.read_bytes() == reported
            native.key(Gdk.KEY_Control_L, True)
            repeat_click(1, 0, 1, hold=True)
            move_cell(5, 0)
            native.button(False)
            native.key(Gdk.KEY_Control_L, False)
            wait_for(lambda: mouse_result.read_bytes()[len(reported):].endswith(b"m"))
            assert rpc("renderer-info", pane=pane)["viewport"]["selection"] is not None  # preceding word remains
            reported = mouse_result.read_bytes()
            native.key(Gdk.KEY_Control_L, True)
            native.key(Gdk.KEY_Shift_L, True)
            repeat_click(1, 0, 1, hold=True)
            move_cell(5, 1)
            native.button(False)
            native.key(Gdk.KEY_Shift_L, False)
            native.key(Gdk.KEY_Control_L, False)
            copied("ne tw\n     ")
            assert mouse_result.read_bytes() == reported

            # A program can ask for Shift too, and give it back.
            def capture_shift(captured):
                key = "c" if captured else "u"
                rpc("send", pane=pane, text=key)
                wait_for(lambda: any(p["id"] == pane and p["title"] == f"SHIFT_{key}"
                                     for t in rpc("list")["tabs"] for p in t["panes"]))
            capture_shift(True)
            before = rpc("renderer-info", pane=pane)["viewport"]["selection"]
            native.key(Gdk.KEY_Shift_L, True)
            repeat_click(1, 0, 2)
            native.button(True, 273)
            native.button(False, 273)
            native.call(REMOTE, native.remote, REMOTE + ".Session",
                        "NotifyPointerAxisDiscrete", "(ui)", (0, 1))
            native.key(Gdk.KEY_Control_L, True)
            repeat_click(1, 0, 1, hold=True)
            move_cell(5, 1)
            native.button(False)
            native.key(Gdk.KEY_Control_L, False)
            native.key(Gdk.KEY_Shift_L, False)
            wait_for(lambda: mouse_result.read_bytes().endswith(b"\x1b[<20;6;2m"))
            assert before and rpc("renderer-info", pane=pane)["viewport"]["selection"] == before
            events = events_until_x("Shift with a secondary click opened a menu despite Shift capture")
            reported += events
            assert events == (b"\x1b[<4;2;1M\x1b[<4;2;1m" * 2 + b"\x1b[<6;2;1M\x1b[<6;2;1m\x1b[<69;2;1M"
                              b"\x1b[<20;2;1M\x1b[<20;6;2mx"), events
            capture_shift(False)
            native.key(Gdk.KEY_Shift_L, True)
            repeat_click(1, 0, 2)
            native.key(Gdk.KEY_Shift_L, False)
            copied("one")
            assert mouse_result.read_bytes() == reported
            rpc("send", pane=pane, text="q")
            wait_for(lambda: "GMUX_INPUT>" in Atspi.Text.get_text(text_iface, 0, -1))

            rpc("send", pane=pane, text="printf '\\033[2J\\033[3J\\033[H界éX\\n'", paste=True, enter=True)
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, -1).startswith("界éX"))
            for offset in (1, 2, 1):
                cluster = Atspi.Text.get_string_at_offset(text_iface, offset, Atspi.TextGranularity.CHAR)
                assert (cluster.start_offset, cluster.end_offset, cluster.content) == (1, 3, "é"), cluster.content
            wide = Atspi.Text.get_character_extents(text_iface, 0, Atspi.CoordType.WINDOW)
            narrow = Atspi.Text.get_character_extents(text_iface, 1, Atspi.CoordType.WINDOW)
            combining = Atspi.Text.get_character_extents(text_iface, 2, Atspi.CoordType.WINDOW)
            assert abs(wide.width - 2 * narrow.width) <= 1, (wide.width, narrow.width)
            assert (narrow.x, narrow.width) == (combining.x, combining.width)
            assert Atspi.Text.get_offset_at_point(text_iface, int(wide.x + wide.width * .75), int(wide.y + wide.height / 2), Atspi.CoordType.WINDOW) == 0
            row_chars = len(Atspi.Text.get_text(text_iface, 0, -1).split("\n", 1)[0])
            row_bounds = Atspi.Text.get_range_extents(text_iface, 0, row_chars, Atspi.CoordType.WINDOW)
            try:
                outside = Atspi.Text.get_offset_at_point(text_iface, row_bounds.x + row_bounds.width + 100, int(wide.y + wide.height / 2), Atspi.CoordType.WINDOW)
            except GLib.Error as error:
                assert "Could not determine offset" in str(error), error
            else:
                assert outside == -1, (outside, row_bounds.x, row_bounds.width)
            native.click_color((30, 90, 180))
            wait_for(lambda: Atspi.Text.get_n_selections(text_iface) == 0)

            # Keep a raw process alive so repainting a row does not also print
            # another shell prompt. Color-only output must preserve the text,
            # cached grapheme boundaries, geometry and notification behavior.
            accessibility_probe = temp / "accessibility.py"
            accessibility_probe.write_text("""import os, termios, tty
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, '\\x1b[2J\\x1b[3J\\x1b[H界éX\\r\\nUNCHANGED_ROW\\x1b[4;1H'.encode())
    while True:
        action = os.read(0, 1)
        if action == b'q':
            break
        if action in (b'c', b't', b'u'):
            glyphs = {'c': '界éX', 't': '界éZ', 'u': '🙂öQ'}[action.decode()]
            os.write(1, ('\\x1b7\\x1b[H\\x1b[48;2;50;130;210m' + glyphs + '\\x1b8').encode())
finally:
    termios.tcsetattr(0, termios.TCSANOW, old)
""")
            rpc("send", pane=pane, text=f"python3 {shlex.quote(str(accessibility_probe))}", paste=True, enter=True)
            initial_text = wait_for(lambda: (value if value.startswith("界éX") and
                value.splitlines()[1].startswith("UNCHANGED_ROW") else None)
                if (value := Atspi.Text.get_text(text_iface, 0, -1)) else None)
            initial_caret = Atspi.Text.get_caret_offset(text_iface)
            initial_geometry = Atspi.Text.get_character_extents(text_iface, 0, Atspi.CoordType.WINDOW)
            initial_cluster = Atspi.Text.get_string_at_offset(text_iface, 2, Atspi.TextGranularity.CHAR)
            assert initial_cluster.content == "é"
            text_events = []

            def text_changed(event, _data):
                if event.source.get_process_id() == app.pid and event.source.get_role_name() == "terminal":
                    text_events.append((event.type, event.detail1, event.detail2))

            listener = Atspi.EventListener.new(text_changed, None)
            assert listener.register("object:text-changed")
            try:
                rpc("send", pane=pane, text="c")
                wait_for(lambda: native.frame(timeout=0.1, fresh=False).color_bounds((50, 130, 210)))
                # Drain queued AT-SPI signals after observing the rendered row.
                deadline = time.monotonic() + .15
                while time.monotonic() < deadline:
                    while GLib.MainContext.default().pending():
                        GLib.MainContext.default().iteration(False)
                    time.sleep(.005)
                assert Atspi.Text.get_text(text_iface, 0, -1) == initial_text
                assert Atspi.Text.get_caret_offset(text_iface) == initial_caret
                assert not text_events, ("Color-only output replaced accessible text", text_events)
                cluster = Atspi.Text.get_string_at_offset(text_iface, 2, Atspi.TextGranularity.CHAR)
                assert (cluster.start_offset, cluster.end_offset, cluster.content) == (1, 3, "é")
                geometry = Atspi.Text.get_character_extents(text_iface, 0, Atspi.CoordType.WINDOW)
                assert (geometry.x, geometry.y, geometry.width, geometry.height) == (
                    initial_geometry.x, initial_geometry.y, initial_geometry.width, initial_geometry.height)
                for action, expected in [("t", "界éZ"), ("u", "🙂öQ"), ("t", "界éZ")]:
                    text_events.clear()
                    rpc("send", pane=pane, text=action)
                    updated = wait_for(lambda: (value if value.startswith(expected) else None)
                        if (value := Atspi.Text.get_text(text_iface, 0, -1)) else None)
                    wait_for(lambda: any(kind.endswith(":insert") for kind, _, _ in text_events),
                             context=GLib.MainContext.default())
                    assert any(kind.endswith(":delete") for kind, _, _ in text_events), text_events
                    assert updated.splitlines()[1:] == initial_text.splitlines()[1:]
                    assert Atspi.Text.get_caret_offset(text_iface) == initial_caret
                    cluster = Atspi.Text.get_string_at_offset(text_iface, 2, Atspi.TextGranularity.CHAR)
                    assert (cluster.start_offset, cluster.end_offset, cluster.content) == (1, 3, expected[1:3])
            finally:
                listener.deregister("object:text-changed")
                rpc("send", pane=pane, text="q")
            wait_for(lambda: "GMUX_INPUT>" in Atspi.Text.get_text(text_iface, 0, -1))
            native.click_color((30, 90, 180))
            rpc("send", pane=pane, text="printf '\\033[2J\\033[3J\\033[H\\033[48;2;230;30;45mHISTORY_START\\033[0m\\n'; seq 1 120; printf '\\033[48;2;30;200;80mHISTORY_END\\033[0m\\n'", paste=True, enter=True)
            wait_for(lambda: "HISTORY_END" in rpc("read", pane=pane)["text"])

            # Queue adjustment before Select All has a viewport reply.
            observed_keys = []
            proxy.pause()
            native.key(Gdk.KEY_Control_L, True)
            native.key(Gdk.KEY_Shift_L, True)
            tap(Gdk.KEY_a)
            tap(Gdk.KEY_Home)
            native.key(Gdk.KEY_Control_L, False)
            tap(Gdk.KEY_Right)
            native.key(Gdk.KEY_Shift_L, False)
            wait_for(lambda: any(event[:2] == ("Shift_L", "release") for event in observed_keys))
            assert all(event[0] in ("Control_L", "Shift_L") for event in observed_keys), observed_keys
            proxy.resume()
            wait_for(lambda: rpc("renderer-info", pane=pane)["viewport"]["selection"] == selection(0, 1))
            wait_for(lambda: Atspi.Text.get_text(text_iface, 0, 13) == "HISTORY_START")
            wait_for(lambda: Atspi.Text.get_n_selections(text_iface) == 1)
            selected = Atspi.Text.get_selection(text_iface, 0)
            assert (selected.start_offset, selected.end_offset) == (0, 2)
            copied("HI")
            native.click_color((230, 30, 45))
            observed_keys = None

            def page(symbol):
                native.key(Gdk.KEY_Shift_L, True)
                native.key(symbol, True)
                native.key(symbol, False)
                native.key(Gdk.KEY_Shift_L, False)
                time.sleep(.05)

            for _ in range(12):
                page(Gdk.KEY_Page_Up)
            wait_for(lambda: "HISTORY_START" in rpc("read", pane=pane)["text"])
            left, top, right, bottom = wait_for(lambda: native.frame(timeout=.1, fresh=False).color_bounds((230, 30, 45)))
            viewport_top = top
            state = rpc("renderer-info", pane=pane)["viewport"]
            viewport_bottom = viewport_top + state["height"]
            row_height = state["cell_height"]

            def viewport(predicate=lambda state: True):
                state = rpc("renderer-info", pane=pane)["viewport"]
                return state if not state["scroll_pending"] and predicate(state) else None

            def assert_stopped():
                offset = wait_for(viewport)["scrollback"]["offset"]
                time.sleep(.25)
                assert wait_for(viewport)["scrollback"]["offset"] == offset, "Selection scrolling must stop"

            # Hold viewport replies while native touchpad input repeatedly
            # reverses. The scrollbar must retain the latest local target until
            # the matching viewport arrives, including through older replies.
            native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
            assert 0 < state["scroll_cache_bytes"] <= 2 * 1024 * 1024, state
            # Keep changing the live screen while viewing immutable history.
            # Cache prediction must survive updates received before replies pause.
            live_stop = temp / "live-stop"
            live_ready = temp / "live-ready"
            live_probe = temp / "live-output.py"
            live_probe.write_text("import os, time\nfrom pathlib import Path\n"
                f"stop, ready = Path({str(live_stop)!r}), Path({str(live_ready)!r})\n"
                "deadline = time.monotonic() + 5\nready.touch()\n"
                "while not stop.exists() and time.monotonic() < deadline:\n"
                "    os.write(1, b'\\x1b7\\x1b[999;1Hlive output\\x1b8')\n"
                "    time.sleep(.01)\n")
            rpc("send", pane=pane, text=f"python3 {shlex.quote(str(live_probe))} &", paste=True, enter=True)
            wait_for(live_ready.exists)
            time.sleep(.2)
            proxy.pause()
            proxy.delay = .015
            reply_bytes = proxy.reply_bytes
            reply_cell_bytes = proxy.reply_cell_bytes
            native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                        "(ddu)", (0.0, 20 * row_height, 4))
            time.sleep(.1)
            local_scroll_ms = []
            for index in range(40):
                event_started = time.monotonic()
                native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                            "(ddu)", (0.0, (-1 if index % 2 == 0 else 1) * 3 * row_height, 4))
                observed = []
                def predicted():
                    state = rpc("renderer-info", pane=pane)["viewport"]
                    observed[:] = [state]
                    target = int(state["scrollbar"]["value"] / row_height + .5)
                    return state if state["scrollback"]["offset"] == target else None
                try:
                    wait_for(predicted, timeout=1)
                except AssertionError as error:
                    raise AssertionError(("Cached content must move while replies are held", observed)) from error
                local_scroll_ms.append((time.monotonic() - event_started) * 1000)
                time.sleep(.02)
            native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                        "(ddu)", (0.0, 0.0, 1))
            # GTK can finish kinetic motion after the final axis event. Let
            # that local motion settle while authoritative replies stay held.
            gesture = dict(value=None, since=time.monotonic())
            def gesture_stopped():
                state = rpc("renderer-info", pane=pane)["viewport"]
                value = state["scrollbar"]["value"]
                if value != gesture["value"]:
                    gesture.update(value=value, since=time.monotonic())
                return state if time.monotonic() - gesture["since"] >= .1 else None
            state = wait_for(gesture_stopped, timeout=3)
            target = int(state["scrollbar"]["value"] / row_height + .5)
            assert state["scroll_pending"] and 0 < target < state["scrollback"]["total"] - state["rows"], state
            started = time.monotonic()
            proxy.resume()

            def scroll_settled():
                state = rpc("renderer-info", pane=pane)["viewport"]
                assert int(state["scrollbar"]["value"] / row_height + .5) == target, ("A stale viewport reset the scrollbar", target, state)
                return state if not state["scroll_pending"] and state["scrollback"]["offset"] == target else None

            wait_for(scroll_settled)
            report = dict(settle_ms=(time.monotonic() - started) * 1000,
                          reply_bytes=proxy.reply_bytes - reply_bytes, target=target,
                          reply_cell_bytes=proxy.reply_cell_bytes - reply_cell_bytes,
                          local_scroll_p95_ms=sorted(local_scroll_ms)[37],
                          cache_bytes=state["scroll_cache_bytes"])
            # Output still delivers cache boundaries and metadata. Bound the
            # cell payload independently of how long live output continues.
            reply_budget = 2 * state["cols"] * state["rows"] * 75
            assert report["reply_cell_bytes"] <= reply_budget, ("Obsolete scroll targets queued viewport data", report, reply_budget)
            (artifacts / "scroll-sync.json").write_text(json.dumps(report, indent=2) + "\n")
            print("Rapid scroll reversals: " + json.dumps(report), flush=True)
            live_stop.touch()
            proxy.delay = 0
            for _ in range(12):
                page(Gdk.KEY_Page_Up)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] == 0))

            # Page shortcuts share the same pending target as pointer input.
            proxy.pause()
            native.key(Gdk.KEY_Shift_L, True)
            for index in range(21):
                symbol = Gdk.KEY_Page_Down if index % 2 == 0 else Gdk.KEY_Page_Up
                native.key(symbol, True)
                native.key(symbol, False)
                time.sleep(.02)
            native.key(Gdk.KEY_Shift_L, False)
            time.sleep(.05)
            state = rpc("renderer-info", pane=pane)["viewport"]
            target = min(state["rows"], state["scrollback"]["total"] - state["rows"])
            assert state["scroll_pending"] and int(state["scrollbar"]["value"] / row_height + .5) == target, state
            proxy.resume()
            wait_for(scroll_settled)
            for _ in range(12):
                page(Gdk.KEY_Page_Up)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] == 0))

            native.move(left + cw / 2, (top + bottom) / 2)
            native.button(True)
            time.sleep(.05)
            native.move(left + cw / 2, viewport_bottom - 1)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] >= 8),
                     message="Holding a selection at the bottom edge must scroll without more mouse motion")
            native.move(left + cw / 2, (viewport_top + viewport_bottom) / 2)
            assert_stopped()
            native.move(left + cw / 2, viewport_bottom + 2 * row_height)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] ==
                                     state["scrollback"]["total"] - state["scrollback"]["len"]))
            wait_for(lambda: "HISTORY_END" in rpc("read", pane=pane)["text"])
            end_row = rpc("read", pane=pane)["text"].splitlines().index("HISTORY_END")
            native.move(left + cw * (len("HISTORY_END") - .5), viewport_top + (end_row + .5) * row_height)
            time.sleep(.05)
            native.button(False)
            rpc("action", name="copy")
            expected = "HISTORY_START\n" + "\n".join(str(i) for i in range(1, 121)) + "\nHISTORY_END"
            wait_for(lambda: native.clipboard_text() == expected)

            # Reverse the drag and keep the pointer stationary above the viewport.
            native.button(True)
            native.move(left + cw / 2, viewport_top - 2 * row_height)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] == 0))
            native.move(left + cw * 1.5, viewport_top + row_height / 2)
            time.sleep(.05)
            native.button(False)
            rpc("action", name="copy")
            wait_for(lambda: native.clipboard_text() == expected[1:])
            assert_stopped()

            # Release in the edge zone before reaching the end of the history.
            native.button(True)
            native.move(left + cw / 2, viewport_bottom - 1)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] >= 8))
            native.button(False)
            assert_stopped()
            native.button(True)
            time.sleep(.15)
            native.button(False)
            assert_stopped()
            # Delayed daemon replies must not restore an older selection while
            # the pointer rapidly reverses outside the viewport.
            for _ in range(2):
                page(Gdk.KEY_Page_Down)
            wait_for(lambda: viewport(lambda state: 0 < state["scrollback"]["offset"] <
                                     state["scrollback"]["total"] - state["scrollback"]["len"]))
            for shape in ("linear", "rectangle"):
                native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
                if shape == "rectangle":
                    native.key(Gdk.KEY_Control_L, True)
                native.button(True)
                proxy.delay = .035
                checked = 0
                for index in range(120):
                    y = viewport_top - 2 * row_height if index % 2 else viewport_bottom + 2 * row_height
                    native.move(left + cw * 6.5, y)
                    for _ in range(2):
                        state = rpc("renderer-info", pane=pane)["viewport"]
                        drag = state["selection_drag"]
                        if drag is not None:
                            x, y = drag["position"]
                            col = min(state["cols"] - 1, max(0, int(x // state["cell_width"])))
                            row = min(state["rows"] - 1, max(0, int(y // state["cell_height"])))
                            end = (state["scrollback"]["offset"] + row) * state["cols"] + col
                            anchor = drag["anchor"]
                            columns = state["cols"]
                            expected_selection = (selection(
                                min(anchor // columns, end // columns) * columns + min(anchor % columns, end % columns),
                                max(anchor // columns, end // columns) * columns + max(anchor % columns, end % columns), "rectangle")
                                if shape == "rectangle" else selection(*sorted((anchor, end))))
                            assert state["selection"] == expected_selection, ("A stale selection reply caused flicker", state)
                            checked += 1
                        time.sleep(.002)
                assert checked >= 100, checked
                proxy.delay = 0
                native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
                time.sleep(.05)
                native.button(False)
                if shape == "rectangle":
                    native.key(Gdk.KEY_Control_L, False)
                assert_stopped()
            # After rapid motion around an edge, a stationary drag must move
            # the viewport only in that edge's direction, without bouncing back.
            for direction in (-1, 1):
                native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
                native.button(True)
                trace = []
                for index in range(60):
                    distance = (2, 6, 1, 5)[index % 4] * row_height
                    y = viewport_top - distance if direction < 0 else viewport_bottom + distance
                    native.move(left + cw * 6.5, y)
                    time.sleep(.003)
                previous = wait_for(viewport)["scrollback"]["offset"]
                for _ in range(150):
                    state = rpc("renderer-info", pane=pane)["viewport"]
                    offset = state["scrollback"]["offset"]
                    trace.append((offset, state["scrollbar"]["value"] / row_height))
                    assert direction * (offset - previous) >= 0, ("Viewport bounced after fast edge motion", direction, trace)
                    previous = offset
                    time.sleep(.005)
                native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
                time.sleep(.05)
                native.button(False)
                assert_stopped()
            # Prime GTK's overscroll spring at one end, then fling a new
            # selection toward the other while the spring is still running.
            for direction in (-1, 1):
                for _ in range(12):
                    page(Gdk.KEY_Page_Down if direction < 0 else Gdk.KEY_Page_Up)
                wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] ==
                                         (state["scrollback"]["total"] - state["scrollback"]["len"]
                                          if direction < 0 else 0)))
                native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
                for _ in range(6):
                    native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                                "(ddu)", (0.0, -direction * 40.0, 4))
                    time.sleep(.012)
                native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                            "(ddu)", (0.0, 0.0, 1))
                native.button(True)
                y = viewport_top - 4 * row_height if direction < 0 else viewport_bottom + 4 * row_height
                native.move(left + cw * 6.5, y)
                initial = previous = rpc("renderer-info", pane=pane)["viewport"]["scrollback"]["offset"]
                trace = []
                for _ in range(120):
                    state = rpc("renderer-info", pane=pane)["viewport"]
                    offset = state["scrollback"]["offset"]
                    trace.append((offset, state["scrollbar"]["value"] / row_height))
                    assert direction * (offset - previous) >= 0, ("Overscroll reversed the selection scroll", direction, trace)
                    previous = offset
                    time.sleep(.005)
                assert direction * (previous - initial) >= 8, ("Selection did not scroll after overscroll", direction, trace)
                native.button(False)
                assert_stopped()
            for _ in range(12):
                page(Gdk.KEY_Page_Down)
            wait_for(lambda: viewport(lambda state: state["scrollback"]["offset"] ==
                                     state["scrollback"]["total"] - state["scrollback"]["len"]))
            # GTK animates a fling toward a fixed position. Output that moves the bottom
            # as the fling settles there must not leave the view behind in history.
            printing = temp / "printing"
            printing.touch()
            rpc("send", pane=pane, text=f"while test -e {shlex.quote(str(printing))}; do echo fling; sleep .02; done",
                paste=True, enter=True)
            native.move(left + cw * 6.5, (viewport_top + viewport_bottom) / 2)
            def scroll_pixels(dy, finish=0):
                native.call(REMOTE, native.remote, REMOTE + ".Session", "NotifyPointerAxis",
                            "(ddu)", (0.0, dy, 1 if finish else 4))
            def from_bottom():
                state = rpc("renderer-info", pane=pane)["viewport"]
                bar = state["scrollbar"]
                return bar["upper"] - bar["page_size"] - bar["value"]
            def fling():
                for _ in range(6):
                    scroll_pixels(12.0)
                    time.sleep(.012)
                scroll_pixels(0.0, finish=True)
            page(Gdk.KEY_Page_Up)
            page(Gdk.KEY_Page_Up)
            time.sleep(.2)
            proxy.pause()
            time.sleep(.1)
            start = from_bottom()
            fling()
            time.sleep(1.5)
            distance = start - from_bottom()
            proxy.resume()
            settled = 0
            for _ in range(20):
                page(Gdk.KEY_Page_Up)
                time.sleep(.1)
                proxy.pause()
                time.sleep(.1)
                for _ in range(3):
                    # GTK moves 2.5 pixels for each touchpad unit.
                    scroll_pixels((from_bottom() - distance - row_height / 4) / 2.5)
                    time.sleep(.2)
                scroll_pixels(0.0, finish=True)
                time.sleep(.05)
                before = from_bottom()
                fling()
                deadline = time.monotonic() + 1
                while time.monotonic() < deadline and not (near := 0 < (left_over := from_bottom()) < row_height / 2):
                    time.sleep(.002)
                if not near:
                    # Flings differ slightly. Aim the next one by where this one stopped.
                    distance = before - left_over if left_over else distance + row_height / 3
                proxy.resume()
                time.sleep(.6)
                state = rpc("renderer-info", pane=pane)["viewport"]
                live = state["scrollback"]["offset"] == state["scrollback"]["total"] - state["scrollback"]["len"]
                settled += near
                assert live or not near, ("A fling to the bottom left live output", state)
                if settled == 2:
                    break
            assert settled == 2, "Flings did not settle at the bottom"
            printing.unlink()
            # Exercise the GTK clipboard reader and the real frontend writer.
            import hashlib
            payload = "界\tline\n" * 130_000
            encoded = payload.encode()
            code = ("import os,tty,hashlib; tty.setraw(0); "
                    "os.write(1,b'\\x1b[?2004hLARGE_PASTE_READY\\r\\n'); "
                    f"n={len(encoded)+12}; data=bytearray(); "
                    "exec('while len(data)<n:\\n data.extend(os.read(0,min(65536,n-len(data))))'); "
                    "os.write(1,b'\\x1b[?2004lLARGE_PASTE_RESULT:'+hashlib.sha256(data).hexdigest().encode()+b'\\r\\n')")
            rpc("send", pane=pane, text="python3 -c " + shlex.quote(code), paste=True, enter=True)
            wait_for(lambda: "LARGE_PASTE_READY" in rpc("read", pane=pane)["text"])
            native.set_clipboard_text(payload)
            # Keep the new clipboard offer and the paste shortcut ordered on
            # Wayland, rather than racing the offer with an IPC action.
            keys = [Gdk.KEY_Control_L, Gdk.KEY_Shift_L, Gdk.KEY_v]
            for symbol in keys:
                native.key(symbol, True)
            for symbol in reversed(keys):
                native.key(symbol, False)
            expected_hash = hashlib.sha256(b"\x1b[200~" + encoded + b"\x1b[201~").hexdigest()
            wait_for(lambda: expected_hash in rpc("read", pane=pane)["text"], context=GLib.MainContext.default())
            # A failed query retries only on explicit submission, even when the
            # text is unchanged. The query-size ceiling gives a cheap, stable
            # resource-limit outcome without filling the shared search pool.
            rpc("action", name="find")
            observed_search = []
            search_entry = wait_for(lambda: next((obj for obj in descendants(Atspi.get_desktop(0))
                if obj.get_process_id() == app.pid and obj.get_name() == "Find in terminal"
                and obj.get_state_set().contains(Atspi.StateType.SHOWING)
                and obj.get_editable_text_iface() is not None), None))
            query = "a" * 4097
            assert Atspi.EditableText.set_text_contents(search_entry.get_editable_text_iface(), query)
            wait_for(lambda: any(obj.get_process_id() == app.pid
                and obj.get_name() == "Search memory limit reached"
                and obj.get_state_set().contains(Atspi.StateType.SHOWING)
                for obj in descendants(Atspi.get_desktop(0))))
            assert_stays(lambda: len(observed_search) == 1, .2,
                         message="A failed search retried without user input")
            native.key(Gdk.KEY_Return, True)
            native.key(Gdk.KEY_Return, False)
            wait_for(lambda: len(observed_search) >= 2)
            assert [(request["method"], request.get("query")) for request in observed_search] == [
                ("find", query), ("find", query)], observed_search
            observed_search = None
            # Every pane keeps matches only for the query that Find shows.
            other = rpc("split", pane=pane)["pane"]
            wait_for(lambda: "GMUX_INPUT>" in rpc("read", pane=other)["text"])
            words = {}
            for target in (pane, other):
                rpc("send", pane=target, text=r"printf '\033[H\033[2J\033[3J\033[48;2;150;40;60m  \033[0mapple pear\n'",
                    enter=True)
                # Inactive panes are dimmed, so find each marker's exact color in the active one.
                rpc("focus", pane=target)
                previous = list(words.values())
                words[target] = wait_for(lambda: (bounds := native.frame(timeout=.1, fresh=False).color_bounds(
                    (150, 40, 60))) and bounds not in previous and bounds)

            def matches():
                """Return the pane and first letter of each word painted as the selected match."""
                frame = native.frame(timeout=.1, fresh=False)
                return {(target, letter) for target, (left, top, right, _) in words.items()
                        for column, letter in [(0, "a"), (6, "p")]
                        if min(frame.pixel(round(right + (column + .2) * (right - left) / 2), top + 1)) > 128}

            for focused, query, expected in [
                (pane, "apple", {(pane, "a")}),
                (other, "pear", {(other, "p")}),
                (pane, None, {(pane, "p"), (other, "p")}),
                (other, "", set()),
            ]:
                rpc("focus", pane=focused)
                if query is not None:
                    assert Atspi.EditableText.set_text_contents(search_entry.get_editable_text_iface(), query)
                wait_for(lambda: matches() == expected, message=f"Find {query!r} left other matches highlighted")
            rpc("action", name="find")
            assert rpc("status")["local_clients"] and app.poll() is None
            print("PASS: native Wayland keyboard input, Kitty press/repeat/release and focus resets, composition and shortcut holds, Kitty modifier presses/releases with both sides, Caps Lock and focus-entry Num Lock, active/inactive keypad input and shifted punctuation/ISO identity, "
                  "OSC 8 hover/copy/Ctrl-click through an isolated URI handler with held and delayed frames, "
                  "unchanged-query search retries after resource limits, split panes without matches for older queries, "
                  "accessible terminal text, caret and selection, RTL visual hit-testing and logical copy, composited output, "
                  "color-only text reuse without notifications and repeated Unicode row replacement notifications, "
                  "wide-glyph geometry, double/triple-click selection, rectangular Unicode/blank/soft-wrap copy with accessible row ranges, "
                  "line dragging, Ctrl+Shift rectangle override in mouse-reporting applications, "
                  "rapid touchpad and keyboard scroll reversals with delayed replies and a stable scrollbar target, "
                  "stationary selection autoscroll in both directions, rapid drag reversals without stale highlights, "
                  "fast edge drags during overscroll without viewport bouncing, "
                  "edge and release cancellation, "
                  "selection across scrollback, Ctrl+Shift+C, OSC 52 clipboard/primary writes, and large Unicode clipboard paste with XWayland disabled")
        except Exception:
            if app is not None and app.poll() is None and pane is not None:
                print("Last terminal output:", rpc("read", pane=pane)["text"], flush=True)
                rpc("screenshot", path=str(artifacts / "terminal-input-failed.png"))
            raise
        finally:
            stop_process(app)
