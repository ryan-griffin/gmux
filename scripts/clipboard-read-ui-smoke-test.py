#!/usr/bin/env python3
"""Actual GTK consent, lazy clipboard reads and paste grants on native Wayland."""
import base64
import subprocess
from functools import partial
from pathlib import Path
import time
import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib
from cargo_test_support import cargo_binary
from clipboard_test_support import ReadProbe, kitty_write
from test_support import AccessibilityFixture, AppFixture, DelayedViewport, create_tab_when_connected, descendants, scenario, wait_accessible, wait_for as shared_wait_for
from wayland_test_support import REMOTE, WaylandInput, ensure_wayland_session

ensure_wayland_session()
wait_for = partial(shared_wait_for, context=GLib.MainContext.default())
artifacts = Path(__file__).resolve().parent.parent / "artifacts"
artifacts.mkdir(exist_ok=True)
with (artifacts / "clipboard-read-ui-smoke.log").open("w") as log, AccessibilityFixture(), \
        AppFixture(env=dict(GTK_A11Y="atspi")) as desktop, AppFixture() as server, WaylandInput() as native, \
        DelayedViewport(desktop.env["GMUX_SOCKET"], desktop.path / "clipboard-frontend") as proxy:
    result = subprocess.run([str(cargo_binary("clipboard-banner-check", example=True))],
                            env=dict(desktop.env, GTK_A11Y="test"), capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
    print(result.stdout, end="", flush=True)
    server.rpc("connection-edit", connection="local", remote_access=dict(enabled=True,
                listen_address="127.0.0.1:0", authentication=dict(mode="none")))
    server.start(cargo_binary("gmux"), "serve", stdout=log, stderr=log)
    address = wait_for(lambda: server.rpc("status")["bound_address"])
    desktop.rpc("connection-add", name="server", address=address, authentication=dict(mode="none"))
    desktop.start(cargo_binary("gmux"), "serve", stdout=log, stderr=log)
    wait_for(lambda: desktop.rpc("status"))
    app = subprocess.Popen([str(cargo_binary("gmux-gtk"))],
                           env=dict(desktop.env, GMUX_SOCKET=proxy.proxy_path), stdout=log, stderr=log)
    desktop.processes.append(app)
    wait_for(lambda: desktop.rpc("status")["local_clients"])
    wait_for(lambda: desktop.rpc("renderer-info")["gtk"])

    def objects():
        return [obj for obj in descendants(Atspi.get_desktop(0)) if obj.get_process_id() == app.pid
                and obj.get_state_set().contains(Atspi.StateType.SHOWING)]
    def find(name):
        return next((obj for obj in objects() if obj.get_name() == name and obj.get_role_name() == "button"), None)
    def click(name):
        button = wait_accessible(lambda: find(name))
        assert Atspi.Action.do_action(button.get_action_iface(), 0)

    for connection, owner in [("local", desktop), ("server", server)]:
        created = create_tab_when_connected(desktop.env["GMUX_SOCKET"], connection=connection,
                                            name="Clipboard " + connection)
        pane = created["pane"]
        probe = ReadProbe(owner, pane)
        native.set_clipboard_text("secret " + connection + " 界🙂")
        transfers = []
        subscription = native.bus.signal_subscribe(REMOTE, REMOTE + ".Session", "SelectionTransfer", native.remote, None, 0,
                                                    lambda *args: transfers.append(args[-1]))
        try:
            with scenario(f"{connection} reads no content until the user approves in its pane"):
                probe.write("\x1b]52;c;?\x07")
                wait_accessible(lambda: find("Allow Once"))
                assert not probe.bytes() and not transfers
                assert not any(find(name).get_state_set().contains(Atspi.StateType.FOCUSED)
                               for name in ("Deny", "Allow Once"))
                assert not any(obj.get_role_name() == "dialog" for obj in objects())
                if connection == "server": assert any("on server?" in obj.get_name() for obj in objects())
                click("Allow Once")
                expected = b"\x1b]52;c;" + base64.b64encode(("secret " + connection + " 界🙂").encode()) + b"\x07"
                wait_for(lambda: probe.bytes() == expected)
                assert transfers
                wait_accessible(lambda: not find("Allow Once"))

            with scenario(f"{connection} MIME reads preserve binary HTML without rendering it"):
                html = b"<b>raw</b>\0tail"
                probe.write(kitty_write([("text/html", html)]) + "\x1b]2;HTML_OFFER\x07")
                wait_for(lambda: owner.rpc("_metadata", pane=pane)["meta"]["title"] == "HTML_OFFER")
                probe.write("\x1b]5522;type=read;dGV4dC9odG1s\x1b\\")
                click("Allow Once")
                wait_for(lambda: base64.b64encode(html) in probe.bytes())

            with scenario(f"{connection} a genuine paste authorizes one follow-up without another prompt"):
                probe.write("\x1b[?5522h\x1b]2;PASTE_MODE\x07")
                wait_for(lambda: owner.rpc("_metadata", pane=pane)["meta"]["title"] == "PASTE_MODE")
                native.set_clipboard_text("PASTEGRANT")
                desktop.rpc("action", name="paste")
                event = wait_for(lambda: probe.bytes() if b":pw=" in probe.bytes() else None)
                password = event.split(b":pw=", 1)[1].split(b"\x1b", 1)[0].decode()
                probe.write("\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw=" + password + ";dGV4dC9wbGFpbg==\x1b\\")
                wait_for(lambda: base64.b64encode(b"PASTEGRANT") in probe.bytes())
                wait_accessible(lambda: not find("Allow Once"))

            with scenario(f"{connection} ordinary paste streams a full bounded text value"):
                probe.write("\x1b[?5522l\x1b]2;TEXT_MODE\x07")
                wait_for(lambda: owner.rpc("_metadata", pane=pane)["meta"]["title"] == "TEXT_MODE")
                text = "x" * (4 * 1024 * 1024)
                native.set_clipboard_text(text)
                before = len(probe.bytes())
                desktop.rpc("action", name="paste")
                wait_for(lambda: len(probe.bytes()) - before == len(text), timeout=10)
                assert probe.bytes()[before:] == text.encode()
                wait_accessible(lambda: not find("Allow Once"))

            with scenario(f"{connection} plain text stays available behind a long format list"):
                native.set_clipboard_text("LONGOFFER", leading_formats=[f"application/x-test-{i}" for i in range(20)])
                before = len(probe.bytes())
                desktop.rpc("action", name="paste")
                wait_for(lambda: probe.bytes()[before:] == b"LONGOFFER")
                before = len(probe.bytes())
                probe.write("\x1b]5522;type=read;Lg==\x1b\\")
                wait_for(lambda: b"status=DONE" in probe.bytes()[before:])
                listing = probe.bytes()[before:].split(b"status=DATA", 1)[1].split(b";", 1)[1].split(b"\x1b", 1)[0]
                assert {"text/plain", "text/plain;charset=utf-8"} < set(base64.b64decode(listing).decode().split()), listing

            with scenario(f"{connection} unsafe paste requires a fresh explicit decision"):
                before = len(probe.bytes())
                native.set_clipboard_text("first\nsecond")
                for key in (0xffe3, 0xffe1, ord("v")):
                    native.key(key, True)
                for key in (ord("v"), 0xffe1, 0xffe3):
                    native.key(key, False)
                wait_accessible(lambda: find("Paste Anyway"))
                assert any("Paste Multiple Lines?" in obj.get_name() for obj in objects())
                assert any("remote daemon already has" in obj.get_name()
                           for obj in objects()) == (connection == "server")
                assert len(probe.bytes()) == before
                native.key(0xff1b, True)
                native.key(0xff1b, False)
                wait_accessible(lambda: not find("Paste Anyway"))
                desktop.rpc("action", name="paste")
                wait_accessible(lambda: find("Paste Anyway"))
                native.set_clipboard_text("text\x1b[201~")
                wait_accessible(lambda: not find("Paste Anyway"))
                desktop.rpc("action", name="paste")
                wait_accessible(lambda: find("Paste Anyway"))
                assert any("Paste Text With Control Sequences?" in obj.get_name() for obj in objects())
                native.set_clipboard_text("replacement\r界")
                wait_accessible(lambda: not find("Paste Anyway"))
                assert len(probe.bytes()) == before
                desktop.rpc("action", name="paste")
                click("Paste Anyway")
                wait_for(lambda: probe.bytes()[before:] == "replacement\r界".encode())

            with scenario(f"{connection} denial completes with no clipboard data"):
                # The first three read requests used the burst allowance. Let one refill.
                GLib.usleep(1_100_000)
                before = len(probe.bytes())
                probe.write("\x1b]52;c;?\x07")
                click("Deny")
                wait_for(lambda: probe.bytes()[before:] == b"\x1b]52;c;\x07")
        finally:
            native.bus.signal_unsubscribe(subscription)
        desktop.rpc("close-tab", connection=connection, tab=created["tab"])

        with scenario(f"{connection} split-pane paste supersedes unanswered consent without reading its clipboard"):
            created = desktop.rpc("new", connection=connection, name="Split paste " + connection)
            other = desktop.rpc("split", connection=connection, pane=created["pane"])["pane"]
            a, b = ReadProbe(owner, created["pane"]), ReadProbe(owner, other)
            desktop.rpc("focus", connection=connection, pane=other)
            text = "SPLIT_PASTE " + connection + " 界🙂"
            native.set_clipboard_text(text)
            transfers = []
            subscription = native.bus.signal_subscribe(REMOTE, REMOTE + ".Session", "SelectionTransfer", native.remote, None, 0,
                                                        lambda *args: transfers.append(args[-1]))
            try:
                for rich in (False, True):
                    b.write(("\x1b[?5522h" if rich else "\x1b[?5522l") + f"\x1b]2;SPLIT_MODE_{rich}\x07")
                    wait_for(lambda: owner.rpc("_metadata", pane=other)["meta"]["title"] == f"SPLIT_MODE_{rich}")
                    transfers.clear()
                    before_a, before_b = len(a.bytes()), len(b.bytes())
                    a.write("\x1b]52;c;?\x07\x1b[5n")
                    wait_accessible(lambda: find("Allow Once"))
                    assert not transfers
                    desktop.rpc("action", name="paste")
                    wait_for(lambda: a.bytes()[before_a:] == b"\x1b]52;c;\x07\x1b[0n", timeout=3)
                    if rich:
                        event = wait_for(lambda: b.bytes()[before_b:] if b"status=DONE" in b.bytes()[before_b:] else None)
                        assert not transfers
                        password = event.split(b":pw=", 1)[1].split(b"\x1b", 1)[0].decode()
                        before_b = len(b.bytes())
                        b.write("\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw=" + password + ";dGV4dC9wbGFpbg==\x1b\\\x1b[5n")
                        wait_for(lambda: b.bytes()[before_b:].endswith(b"\x1b[0n"))
                        data = b"".join(base64.b64decode(packet.split(b";", 2)[2])
                                        for packet in b.bytes()[before_b:].split(b"\x1b\\") if b"status=DATA" in packet)
                        assert data == text.encode()
                    else:
                        wait_for(lambda: b.bytes()[before_b:] == text.encode(), timeout=3)
                    assert len(transfers) == 1
                    wait_accessible(lambda: not find("Allow Once"))
            finally:
                native.bus.signal_unsubscribe(subscription)
                desktop.rpc("close-tab", connection=connection, tab=created["tab"])

    with scenario("clipboard reads and desktop paste survive a blocked image stream"):
        created = desktop.rpc("new", connection="local", name="Paste during image")
        pane = created["pane"]
        probe = ReadProbe(desktop, pane)
        try:
            for operation in ("plain", "kitty", "read"):
                title = f"IMAGE_CLIPBOARD_{operation}"
                mode = "\x1b[?5522h" if operation == "kitty" else "\x1b[?5522l"
                probe.write(mode + f"\x1b]2;{title}\x07")
                wait_for(lambda: desktop.rpc("_metadata", pane=pane)["meta"]["title"] == title)
                text = "IMAGE_PASTE " + title
                native.set_clipboard_text(text)
                before, stream_bytes = len(probe.bytes()), proxy.reply_bytes
                proxy.delay = .065
                try:
                    pixel_bytes = probe.write_image()
                    wait_for(lambda: proxy.reply_bytes - stream_bytes >= 192 * 1024)
                    proxy.forwarding.clear()
                    if operation == "read":
                        probe.write("\x1b]52;c;?\x07")
                        expected = b"\x1b]52;c;" + base64.b64encode(text.encode()) + b"\x07"
                    else:
                        desktop.rpc("action", name="paste")
                        expected = text.encode()
                    if operation == "kitty":
                        event = wait_for(lambda: probe.bytes()[before:] if b":pw=" in probe.bytes()[before:] else None)
                        password = event.split(b":pw=", 1)[1].split(b"\x1b", 1)[0].decode()
                        before = len(probe.bytes())
                        probe.write("\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw=" + password + ";dGV4dC9wbGFpbg==\x1b\\")
                        expected = base64.b64encode(text.encode())
                    time.sleep(16 if operation == "read" else 6)
                    assert expected not in probe.bytes()[before:]
                    if operation == "read":
                        assert not probe.bytes()[before:]
                    proxy.forwarding.set()
                    if operation == "read":
                        click("Allow Once")
                    wait_for(lambda: expected in probe.bytes()[before:], timeout=4)
                    assert proxy.reply_bytes - stream_bytes < pixel_bytes
                    wait_accessible(lambda: not find("Allow Once"))
                finally:
                    proxy.delay = 0
                    proxy.forwarding.set()
                wait_for(lambda: proxy.reply_bytes - stream_bytes >= pixel_bytes)
        finally:
            desktop.rpc("close-tab", connection="local", tab=created["tab"])
print("PASS: native GTK consent, no prefetch, local/remote MIME reads, genuine paste grants and denial")
