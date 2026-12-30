#!/usr/bin/env python3
"""Check terminal clipboard events through local and remote frontend streams."""
import base64
import json
from pathlib import Path
import socket
import time

from clipboard_test_support import PNG, ReadProbe, check_html, kitty_write
from cargo_test_support import cargo_binary
from progress_test_support import ProgressProbe
from stream_test_support import clipboard_value, Client
from test_support import AppFixture, native_check, scenario, wait_for

root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)
native_check("clipboard-check", '-DGMUX_VERSION="test"')


def osc(text, destination="c"):
    return f"\x1b]52;{destination};" + base64.b64encode(text.encode()).decode() + "\x1b\\"


with (artifacts / "clipboard-smoke.log").open("w") as log, AppFixture() as fixture:
    fixture.rpc("connection-edit", connection="local", remote_access=dict(
        enabled=True, listen_address="127.0.0.1:0", authentication=dict(mode="none")))
    process = fixture.start(cargo_binary("gmux"), "serve", stdout=log, stderr=log)
    address = wait_for(lambda: fixture.rpc("status")["bound_address"])

    with scenario("VT replies advertise OSC 52 only with an eligible clipboard recipient"):
        tab = fixture.rpc("new", directory=str(fixture.path))
        query_probe = ReadProbe(fixture, tab["pane"])

        def check_replies(clipboard=False):
            before = len(query_probe.bytes())
            query_probe.write("\x1b]2;QUERY_TITLE\x07\x05\x1b[21t"
                              "\x1b[HX\x1b[31#y\x1b[7;1;1;1;1;1*y"
                              "\x1b]7400;unknown-osc\x07\x1b_unknown-apc\x1b\\"
                              "\x1b[c\x1b[>c\x1b[=c\x1b[5n")

            def completed():
                data = query_probe.bytes()[before:]
                return data if data.endswith(b"\x1b[0n") else None

            actual = wait_for(completed, message="PTY did not receive the final status reply")
            primary = b"\x1b[?62;22;52c" if clipboard else b"\x1b[?62;22c"
            expected = primary + b"\x1b[>1;0;0c\x1bP!|00000000\x1b\\\x1b[0n"
            assert actual == expected, (actual, expected)

        check_replies()
        assert fixture.rpc("_metadata", pane=query_probe.pane)["meta"]["title"] == "QUERY_TITLE"
        for endpoint in (None, address):
            peer = Client(fixture, query_probe.pane, address=endpoint)
            try:
                peer.barrier(1)
                check_replies()
                peer.send("clipboard-writes", enabled=True)
                peer.barrier(2)
                check_replies(clipboard=True)
                query_probe.write(osc("default clipboard", destination=""))
                peer.until(lambda h: clipboard_value(h) == dict(
                    destination="clipboard", content=dict(text="default clipboard")))
                peer.send("subscribe", panes=[])
                peer.barrier(3)
                check_replies()
            finally:
                peer.close()
        fixture.rpc("close-tab", tab=tab["tab"])

    pane = fixture.rpc("new", directory=str(fixture.path))["pane"]
    probe = ProgressProbe(fixture, pane)
    clients = []
    received = {}
    serial = 0
    measurements = {}

    def client(*, remote=False, capable=True):
        peer = Client(fixture, pane, address=address if remote else None)
        clients.append(peer)
        received[peer] = []
        if capable:
            peer.send("clipboard-writes", enabled=True)
        barrier(peer)
        return peer

    def collect(peer, predicate):
        def inspect(header):
            if header.get("event_type") == "clipboard":
                assert "frame" not in header and "rows" not in header, header
                received[peer].append(clipboard_value(header))
            return predicate(header)
        return peer.until(inspect)

    def barrier(peer):
        marker = f"clipboard-barrier-{time.monotonic_ns()}"
        peer.send(marker)
        collect(peer, lambda h: marker in (h.get("error") or ""))

    def emit(data):
        global serial
        serial += 1
        title = f"CLIPBOARD_{serial}"
        probe.write(data + f"\x1b]2;{title}\x07")
        wait_for(lambda: fixture.rpc("_metadata", pane=pane)["meta"]["title"] == title)

    def take(peer):
        barrier(peer)
        writes, received[peer] = received[peer], []
        return writes

    def expect(peer, text, destination="clipboard"):
        collect(peer, lambda h: clipboard_value(h) == dict(destination=destination, content=None if text is None else dict(text=text)))
        assert take(peer) == [dict(destination=destination, content=None if text is None else dict(text=text))]

    try:
        with scenario("detached writes are discarded before a frontend attaches"):
            emit(osc("detached") + kitty_write([("image/png", PNG)]))
            observer = client(capable=False)
            first = client()
            second = client(remote=True)
            assert not take(first) and not take(second) and not take(observer)
        with scenario("one eligible recipient follows focus then connection order, including remote frontends"):
            observer.send("focused", active=True)
            barrier(observer)
            emit(osc("stable 界🙂e\u0301\n"))
            expect(first, "stable 界🙂e\u0301\n")
            assert not take(second) and not take(observer)
            second.send("focused", active=True)
            barrier(second)
            probe.burst(["\x1b]5", "2;p;", base64.b64encode("primary 界🙂".encode()).decode(), "\x1b", "\\"], .01)
            expect(second, "primary 界🙂", "primary")
            assert not take(first) and not take(observer)
            emit(osc("", "c"))
            expect(second, None)
            emit(osc("unsupported", "s") + "\x1b]52;c;/w==\x07\x1b]52;c;YQBi\x07")
            assert not take(first) and not take(second)
            # A focused window viewing a different pane is ineligible.
            second.send("subscribe", panes=[])
            barrier(second)
            emit(osc("visible owner"))
            expect(first, "visible owner")
            assert not take(second)
        with scenario("explicit copies and terminal writes retain request order"):
            emit("\x1b[H\x1b[2Jselection-text")
            first.output("selection-text")
            for end in [8, 2]:
                first.send("select", start=[0, 0], end=[end, 0], serial=end)
                first.send("copy")
            barrier(first)
            assert [w["content"]["text"] for w in received[first]] == ["selection", "sel"], received[first]
            received[first].clear()
            emit(osc("after copy"))
            expect(first, "after copy")
        with scenario("atomic PNG, HTML and plain alternatives preserve bytes on local and remote streams"):
            formats = [("image/png", PNG), ("text/html", b"<b>rich</b>\0"),
                       ("text/plain;charset=utf-8", "rich 界🙂".encode())]
            expected = dict(destination="clipboard", content={
                "image/png": PNG, "html": "<b>rich</b>\0", "text/plain;charset=utf-8": "rich 界🙂".encode()})
            for peer, other in [(first, second), (second, first)]:
                peer.send("subscribe", panes=[pane])
                peer.send("focused", active=True)
                barrier(peer)
                emit(kitty_write(formats, commit=False))
                assert not take(peer), "Uncommitted alternatives escaped"
                emit("\x1b]5522;type=wdata\x1b\\")
                collect(peer, lambda h: clipboard_value(h) == expected)
                assert take(peer) == [expected]
                assert not take(other) and not take(observer)
                emit(kitty_write([("text/plain", b"")], destination="primary"))
                expect(peer, "", "primary")
                emit(kitty_write([], destination="primary"))
                expect(peer, None, "primary")
                for rejected in [
                    [("text/plain", b"partial"), ("image/jpeg", PNG)],
                    [("image/png", PNG), ("text/plain", b"bad\0text")],
                    [("text/html", b"x" * (4 * 1024 * 1024)), ("text/plain", b"x")],
                ]:
                    emit(kitty_write(rejected))
                    assert not take(peer), "Rejected request partially delivered"
                # Aliases count toward admission after Ghostty expands them.
                emit(kitty_write([("text/html", b"x" * (3 * 1024 * 1024))],
                                aliases=[("text/html", ["text/plain"])]))
                assert not take(peer)
                emit("\x1b]1337;Copy=:aVRlcm0=\x1b\\")
                expect(peer, "iTerm")
            second.send("subscribe", panes=[])
            barrier(second)
        with scenario("rich local and remote copies retain per-view bounds, escapes, styles and physical padding"):
            second.send("subscribe", panes=[pane])
            for peer in [first, second]:
                peer.send("resize", cols=10, rows=400)
                barrier(peer)
            uri = "https://example.test/界?a=1&b=<x>\"'"
            link, close = f"\x1b]8;;{uri}\x07", "\x1b]8;;\x07"
            cases = [
                ("01界e\u0301XYZ\r\nabcdefgh\r\nq\r\n\r\nlast", [2, 0], [4, 1], "rectangle", "界e\u0301\ncde"),
                ("01界e\u0301XYZ\r\nabcdefgh", [3, 0], [3, 1], "rectangle", "界\nd"),
                ("q\r\n\r\nlast", [1, 0], [3, 2], "rectangle", "   \n   \nast"),
                ("abcdefghijklmnopqrst12", [1, 0], [3, 2], "rectangle", "bcd\nlmn\n2  "),
                ("abcdefghijklmnopqrst12", [1, 0], [1, 2], "cell", "bcdefghijklmnopqrst12"),
                ("<>&\"'界🙂e\u0301", [0, 0], [9, 1], "cell", "<>&\"'界🙂e\u0301"),
                ("\x1b[31mred   \x1b[0m\r\n\r\n\x1b[1;3;4:3;9;48;2;11;22;33mlast  \x1b[0m", [0, 0], [9, 2], "cell", "red\n\nlast"),
                ("123456789界Z", [9, 0], [9, 1], "rectangle", " \n "),
                ("123456789界Z", [0, 0], [9, 0], "cell", "123456789界"),
                ("e" + "\u0301" * 80 + "界", [0, 0], [2, 0], "cell", "e" + "\u0301" * 64 + "界"),
                ("\x1b[48;2;11;22;33mA\x1b[0m\x1b[5GB", [0, 0], [9, 0], "cell", "A   B"),
                (f"\x1b[31mx{link}A\x1b[32mB{close}y\x1b[0m", [0, 0], [3, 0], "cell", "xABy", "AB"),
                (f"{link}0123456789界e\u0301x{close}", [8, 0], [2, 1], "cell", "89界e\u0301", "89界e\u0301"),
                (f"{link}0123456789界e\u0301x{close}", [1, 0], [2, 1], "rectangle", "12\n界e\u0301", "12", "界e\u0301"),
                (f"{link}A{close}\x1b[5GB", [0, 0], [4, 0], "cell", "A   B", "A"),
                ("\x1b]8;;javascript:alert(1)\x07unsafe" + close, [0, 0], [5, 0], "cell", "unsafe"),
                # Cross many native pages while unwrapping, with styled spaces.
                (("\x1b[31mabcd  \x1b[0mXYZ " * 300), [0, 0], [9, 299], "cell", "abcd  XYZ " * 299 + "abcd  XYZ"),
            ]
            for data, start, end, mode, expected, *labels in cases:
                emit("\x1b[3J\x1b[2J\x1b[H\x1b[0m" + data)
                for peer in [first, second]:
                    peer.send("clear-selection", serial=1)
                    peer.send("select", start=start, end=end, mode=mode, serial=2)
                    peer.send("copy", formats="text-html")
                    collect(peer, lambda h: h.get("event_type") == "clipboard")
                    writes = take(peer)
                    assert len(writes) == 1, writes
                    parsed = check_html(writes[0]["content"], expected)
                    assert parsed.links == [(uri.replace("界", "%E7%95%8C"), label) for label in labels], parsed.links
                    if expected == "xABy":
                        colors = [styles[-1] for _, styles in parsed.runs]
                        assert colors[0] == colors[1] != colors[2] == colors[3], parsed.runs
                    if "48;2;11;22;33" in data:
                        assert "rgb(11, 22, 33)" in writes[0]["content"]["html"]
                    if expected == "A   B":
                        assert all("rgb(11, 22, 33)" not in "".join(styles) for text, styles in parsed.runs if "   " in text), parsed.runs
                assert not take(observer)
            # Each stream owns its tracked selection, even on the same pane.
            emit("\x1b[3J\x1b[2J\x1b[H\x1b[0m\x1b]10;#123456\x07\x1b]11;#654321\x07\x1b]4;1;#abcdef\x07\x1b[31m0123456789")
            for peer, start, end, expected in [(first, 0, 2, "012"), (second, 5, 8, "5678")]:
                peer.send("clear-selection", serial=3)
                peer.send("select", start=[start, 0], end=[end, 0], serial=4)
                peer.send("copy", formats="text-html")
                collect(peer, lambda h: h.get("event_type") == "clipboard")
                content = take(peer)[0]["content"]
                check_html(content, expected)
                assert "color: #abcdef" in content["html"] and "color:#123456" in content["html"]
                assert "background-color:#654321" in content["html"]
            # Rich selection data is transient and does not change OSC 52 policy.
            emit(osc("after rich copy"))
            expect(second, "after rich copy")
            assert not take(first)
        with scenario("styled expansion falls back to plain text on both transports"):
            for peer in [first, second]:
                peer.send("resize", cols=1000, rows=100)
                barrier(peer)
            emit("\x1b[3J\x1b[2J\x1b[H\x1b[0m" + "\x1b[1;3;4:3;9;38;2;11;22;33;48;2;44;55;66mx\x1b[38;2;77;88;99mx" * 50_000)
            for peer in [first, second]:
                peer.send("clear-selection", serial=5)
                peer.send("select", start=[0, 0], end=[999, 99], serial=6)
                peer.send("copy", formats="text-html")
                collect(peer, lambda h: h.get("event_type") == "clipboard")
                content = take(peer)[0]["content"]
                assert content == dict(text="x" * 100_000), (content.keys(), len(content["text"]))
            for peer in [first, second]:
                peer.send("resize", cols=80, rows=24)
                barrier(peer)
            second.send("subscribe", panes=[])
            barrier(second)
        with scenario("decoded payload limit accepts the boundary and rejects the whole oversized write"):
            text = "x" * (4 * 1024 * 1024)
            began = time.monotonic()
            emit(osc(text))
            expect(first, text)
            measurements["osc52_4mib_seconds_with_fixture_io"] = time.monotonic() - began
            print(f"4 MiB OSC 52 delivery: {measurements['osc52_4mib_seconds_with_fixture_io']:.3f}s including fixture I/O", flush=True)
            emit(osc(text + "x"))
            assert not take(first)
            emit(osc("recovered"))
            expect(first, "recovered")
        with scenario("disconnect, detach, and reconnect never replay old writes"):
            first.close()
            clients.remove(first)
            emit(kitty_write([("image/png", PNG)]))
            assert not take(second) and not take(observer)
            second.send("subscribe", panes=[pane])
            barrier(second)
            assert not take(second)
            emit(osc("remote reconnect"))
            expect(second, "remote reconnect")
            second.close()
            clients.remove(second)
            emit(kitty_write([("image/png", PNG)]))
            second = client(remote=True)
            assert not take(second)
            emit(osc("new remote write"))
            expect(second, "new remote write")
        with scenario("a frontend that stops reading cannot stall its PTY or retain an unbounded queue"):
            for peer in list(clients):
                peer.close()
            clients.clear()
            slow = client()
            slow.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
            responsive = fixture.rpc("new", directory=str(fixture.path))["pane"]
            def cpu_ticks():
                fields = Path(f"/proc/{process.pid}/stat").read_text().split()
                return int(fields[13]) + int(fields[14])
            idle = cpu_ticks()
            time.sleep(1.1)  # Observe idle without waking the daemon with requests.
            measurements["idle_cpu_ticks_over_1_1_seconds"] = cpu_ticks() - idle
            slow.send("clipboard-writes", enabled=False)
            barrier(slow)
            idle = cpu_ticks()
            time.sleep(1.1)
            measurements["idle_cpu_ticks_without_writes_over_1_1_seconds"] = cpu_ticks() - idle
            slow.send("clipboard-writes", enabled=True)
            barrier(slow)
            before = int(Path(f"/proc/{process.pid}/status").read_text().split("VmRSS:")[1].split()[0])
            chunk = kitty_write([("image/png", PNG + b"\0" * (1024 * 1024 - len(PNG)))])
            began = time.monotonic()
            probe.burst([chunk] * 80, .005, wait=False)
            input_began = time.monotonic()
            fixture.rpc("send", pane=responsive, text="printf '\\033]2;PTY_RESPONSIVE\\007'", enter=True)
            wait_for(lambda: fixture.rpc("_metadata", pane=responsive)["meta"]["title"] == "PTY_RESPONSIVE")
            measurements["other_pty_input_seconds_during_flood"] = time.monotonic() - input_began
            probe.wait_applied()
            wait_for(lambda: fixture.rpc("status")["local_clients"] == 0)
            after = int(Path(f"/proc/{process.pid}/status").read_text().split("VmRSS:")[1].split()[0])
            peak = int(Path(f"/proc/{process.pid}/status").read_text().split("VmHWM:")[1].split()[0])
            measurements.update(stopped_reader_80mib_seconds=time.monotonic() - began,
                                rss_before_kib=before, rss_after_kib=after, rss_peak_kib=peak)
            print(f"80 MiB rich writes to stopped reader: {measurements['stopped_reader_80mib_seconds']:.3f}s; RSS before={before} KiB, after={after} KiB, peak={peak} KiB; other PTY input={measurements['other_pty_input_seconds_during_flood']:.3f}s; idle ticks={measurements['idle_cpu_ticks_over_1_1_seconds']}", flush=True)
            assert peak - before < 160 * 1024, (before, after, peak)
            slow.close()
            clients.remove(slow)
            replacement = client()
            assert not take(replacement)
            emit(osc("after slow reader"))
            expect(replacement, "after slow reader")
    finally:
        for peer in clients:
            peer.close()
    (artifacts / "clipboard-stream-measurements.json").write_text(json.dumps(measurements, indent=2) + "\n")
print("PASS: local/remote OSC 52 routing, Unicode, clear, limits, ordered copy, transient disconnect and bounded backpressure")
