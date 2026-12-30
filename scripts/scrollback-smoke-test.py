#!/usr/bin/env python3
"""Check durable scrollback, cache recovery, and ordered checkpoint writes."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
from cargo_test_support import cargo_binary
from stream_test_support import Client
import runpy
import struct
import subprocess

from test_support import AppFixture, scenario, wait_for

root = Path(__file__).resolve().parent.parent
artifacts = root / "artifacts"
artifacts.mkdir(exist_ok=True)
ghostty_revision = runpy.run_path(str(root / "scripts/bootstrap-ghostty.py"))["REVISION"]
snapshot_header_bytes = 88
unicode_line = "你好 e\u0301 🦀 wrapped history " * 6
colored_output = ("\\033[31;44mINDEX\\033[38;5;201;48;5;22mEXTENDED\\033[0m\\n"
                  "\\033[1;3;4;9;38;2;12;34;56;48;2;78;90;123m" + unicode_line + "\\033[0m\\n"
                  "\\033[4:2;53;58;2;200;30;70mDOUBLE\\033[4:3mCURLY\\033[4:4mDOT\\033[4:5mDASH\\033[0m\\n"
                  "\\033[0mPLAIN_OUTPUT\\n")


class History(Client):
    def __init__(self, fixture, pane):
        super().__init__(fixture, pane, graphics=False)
        self.fixture = fixture

    def packet(self, predicate):
        return self.until(lambda header: header["event_type"] == "pane" and header["meta"]["id"] == self.pane
                          and predicate(header))

    def rendition(self):
        self.packet(lambda header: header["frame"] is not None)
        result = {}
        for serial, row in enumerate(range(0, self.frame["scrollback"]["total"], self.frame["rows"]), 1):
            self.send("scroll-to", row=row, serial=serial)
            self.packet(lambda header: header["scroll_serial"] == serial)
            for (y, x), cell in self.cell_values.items():
                if cell[0] and cell[3] & 64 == 0:
                    result[self.frame["scrollback"]["offset"] + y, x] = cell
        return [result[position] for position in sorted(result)]

    def text(self):
        frame = self.packet(lambda header: header["frame"] is not None)["frame"]
        self.send("select", start=[0, 0], end=[frame["cols"] - 1, frame["scrollback"]["total"] - 1])
        self.packet(lambda header: header["selection"] is not None)
        return self.fixture.rpc("_copy", pane=self.pane)["text"]


with AppFixture({"appearance": "dark"}, prefix="gmux-scrollback-") as fixture, (artifacts / "scrollback-smoke.log").open("w") as log:
    fixture.env.update(DISPLAY="", WAYLAND_DISPLAY="", GMUX_TEST_DIR=str(fixture.path))
    (fixture.path / "shell").write_text("#!/bin/sh\nexport PS1=''\nstty -echo\necho $$ > \"$GMUX_TEST_DIR/$GMUX_PANE.pid\"\nprintf 'SHELL_READY %s\\n' \"$$\"\nexec /bin/bash --noprofile --norc -i\n")

    def start():
        for marker in fixture.path.glob("*.pid"):
            marker.unlink()
        daemon = fixture.start(cargo_binary("gmux"), "serve", stdout=log, stderr=log)
        wait_for(lambda: fixture.rpc("status"))
        assert daemon.poll() is None
        return daemon

    def send(pane, text):
        return fixture.rpc("send", pane=pane, text=text, paste=True, enter=True)

    def stop(daemon):
        result = fixture.rpc("stop")
        assert result["ok"] and not result.get("warning"), result
        assert daemon.wait(timeout=8) == 0

    def history(pane):
        probe = History(fixture, pane)
        try:
            return probe.text()
        finally:
            probe.close()

    def ready(pane):
        pid = wait_for(lambda: (fixture.path / f"{pane}.pid").read_text().strip())
        wait_for(lambda: f"SHELL_READY {pid}" in fixture.rpc("read", pane=pane)["text"])

    def rendition(pane):
        probe = History(fixture, pane)
        try:
            return probe.rendition()
        finally:
            probe.close()

    def assert_colors(cells):
        text = [cell[0] for cell in cells]
        for marker, fg, bg, flags in [
            ("INDEX", bytes([192, 28, 40]), bytes([30, 120, 228]), 0),
            ("EXTENDED", bytes([255, 0, 255]), bytes([0, 95, 0]), 0),
            ("你好", bytes([12, 34, 56]), bytes([78, 90, 123]), 19),
            ("PLAIN_OUTPUT", bytes([255, 255, 255]), bytes([28, 28, 31]), 0),
            ("SHELL_READY", bytes([255, 255, 255]), bytes([28, 28, 31]), 0),
        ]:
            starts = [index for index in range(len(cells) - len(marker) + 1)
                      if text[index:index + len(marker)] == list(marker)]
            assert starts, marker
            for start in starts:
                assert all(cell[1:4] == (fg, bg, flags) for cell in cells[start:start + len(marker)]), marker

        for marker, style in [("DOUBLE", 2), ("CURLY", 3), ("DOT", 4), ("DASH", 5)]:
            start = next(index for index in range(len(cells)) if text[index:index + len(marker)] == list(marker))
            assert all(cell[4:] == (style | 8 | 16, bytes([200, 30, 70])) for cell in cells[start:start + len(marker)]), marker

    with scenario("Stop restores tabs and history into new shells"):
        daemon = start()
        created = fixture.rpc("new", directory=str(fixture.config))
        pane = created["pane"]
        ready(pane)
        first_pid = (fixture.path / f"{pane}.pid").read_text()
        send(pane, "printf 'SNAPSHOT_BEGIN\\n" + colored_output + "'; for i in $(seq 1 80); do printf 'history %s\\n' \"$i\"; done; printf 'CHECKPOINT_READY\\n\\033[38;2;111;112;113;48;2;21;22;23mUNRESET'")
        wait_for(lambda: "CHECKPOINT_READY" in fixture.rpc("read", pane=pane)["text"])
        before = rendition(pane)
        assert_colors(before)
        survivor = fixture.rpc("new", directory=str(fixture.path))["pane"]
        ready(survivor)
        send(survivor, "printf 'SURVIVING_HISTORY\\n'")
        wait_for(lambda: "SURVIVING_HISTORY" in fixture.rpc("read", pane=survivor)["text"])
        stop(daemon)
        saved = json.loads((fixture.config / "execution.json").read_text())
        snapshot_path = fixture.config / "scrollback" / saved["scrollback"][str(pane)]
        assert snapshot_path.read_bytes()[12:52] == ghostty_revision.encode(), "Snapshot must declare the actual build pin"
        assert snapshot_path.stat().st_mode & 0o777 == 0o600
        assert snapshot_path.parent.stat().st_mode & 0o777 == 0o700
        daemon = start()
        ready(pane)
        assert (fixture.path / f"{pane}.pid").read_text() != first_pid
        text = history(pane)
        assert "SNAPSHOT_BEGIN" in text and unicode_line.rstrip() in text and "history 80" in text, text
        after = rendition(pane)
        assert after[:len(before)] == before, "Restored cell rendition differs from captured history"
        assert_colors(after)
        for cell in after[len(before):]:
            assert cell[1:] == (bytes([255, 255, 255]), bytes([28, 28, 31]), 0, 0, bytes(3)), "Saved rendition bled into the fresh shell"
        send(pane, "printf 'NEW_PROCESS_INPUT\\n'")
        wait_for(lambda: "NEW_PROCESS_INPUT" in fixture.rpc("read", pane=pane)["text"])
        stop(daemon)

    with scenario("checkpoint disk locks leave PTY processing active"):
        daemon = start()
        ready(pane)
        send(pane, 'echo WAITING_FOR_CHECKPOINT; while [ ! -f "$GMUX_TEST_DIR/release" ]; do sleep .01; done; echo OUTPUT_DURING_CHECKPOINT')
        wait_for(lambda: "WAITING_FOR_CHECKPOINT" in fixture.rpc("read", pane=pane)["text"])
        lock = (fixture.config / ".execution.json.lock").open("a")
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            with ThreadPoolExecutor() as pool:
                pending = pool.submit(fixture.rpc, "stop")
                wait_for(lambda: fixture.rpc("_hello")["quitting"])
                (fixture.path / "release").touch()
                wait_for(lambda: "OUTPUT_DURING_CHECKPOINT" in fixture.rpc("read", pane=pane)["text"])
                assert not pending.done(), "Stop replied before the durable layout commit"
                fcntl.flock(lock, fcntl.LOCK_UN)
                result = pending.result(timeout=8)
                assert result["ok"] and not result.get("warning"), result
        finally:
            lock.close()
        assert daemon.wait(timeout=8) == 0

    session_path = fixture.config / "execution.json"
    baseline = session_path.read_bytes()
    saved = json.loads(baseline)
    snapshot_path = fixture.config / "scrollback" / saved["scrollback"][str(pane)]
    valid = snapshot_path.read_bytes()
    survivor_path = fixture.config / "scrollback" / saved["scrollback"][str(survivor)]
    survivor_bytes = survivor_path.read_bytes()

    def failed_restore(shell):
        layout = session_path.read_bytes()
        failed = subprocess.run([cargo_binary("gmux"), "serve"], env=dict(fixture.env, SHELL=shell),
                                capture_output=True, text=True, timeout=8)
        assert failed.returncode > 0, failed.stderr
        assert session_path.read_bytes() == layout
        assert snapshot_path.read_bytes() == valid
        assert survivor_path.read_bytes() == survivor_bytes
        return failed.stderr

    with scenario("all saved IDs are validated before starting the first shell"):
        for bad_id, reason in [(0, "Invalid saved tab ID"), (survivor, "Duplicate saved ID")]:
            damaged = json.loads(baseline)
            damaged["tabs"][1]["id"] = bad_id
            session_path.write_text(json.dumps(damaged))
            # Spawning the first tab would fail before reaching the invalid second tab.
            error = failed_restore(fixture.path / "missing-shell")
            assert "execution.json" in error and reason in error, error
        session_path.write_bytes(baseline)

    with scenario("a failed shell restore aborts startup and preserves both tabs for retry"):
        # Only the first tab in restore order has ./shell in its working directory.
        error = failed_restore("./shell")
        assert f"pane {pane}" in error and f"tab {created['tab']}" in error, error
        assert str(fixture.config) in error, error

    with scenario("a saved shell with a missing interpreter preserves the layout for retry"):
        broken = fixture.path / "broken-shell"
        broken.write_text("#!/no-such-interpreter\n")
        broken.chmod(0o700)
        error = failed_restore(broken)
        assert f"pane {survivor}" in error and str(broken) in error, error

    with scenario("a repaired layout restores both histories and prunes orphaned snapshots"):
        orphan = snapshot_path.parent / ("99-" + "f" * 32 + ".snapshot")
        orphan.write_bytes(b"interrupted publication")
        daemon = start()
        wait_for(lambda: not orphan.exists())
        assert session_path.read_bytes() == baseline
        ready(pane)
        assert "SNAPSHOT_BEGIN" in history(pane)
        ready(survivor)
        assert "SURVIVING_HISTORY" in history(survivor)
        with scenario("a new pane reports a shell that cannot execute"):
            shell = Path(fixture.env["SHELL"])
            working = shell.read_bytes()
            shell.write_bytes(broken.read_bytes())
            for method, params in [("new", {}), ("split", {"pane": pane})]:
                reply = fixture.rpc(method, check=False, **params)
                assert str(shell) in reply.get("error", ""), reply
            shell.write_bytes(working)
            assert [tab["id"] for tab in fixture.rpc("list")["tabs"]] == [tab["id"] for tab in saved["tabs"]]
        stop(daemon)

    def flip(offset):
        changed = bytearray(valid)
        changed[offset] ^= 0xff
        return changed

    def truncated_payload():
        changed = bytearray(valid[:-1])
        changed[60:68] = struct.pack("<Q", len(changed) - snapshot_header_bytes)
        return changed

    for name, damaged in [
        ("Gmux format version", flip(8)),
        ("Ghostty format version", flip(snapshot_header_bytes + 8)),
        ("Ghostty source revision", flip(12)),
        ("pane ownership", flip(52)),
        ("record CRC", flip(len(valid) // 2)),
        ("file truncation", valid[:-1]),
        ("missing FINISH", truncated_payload()),
        ("trailing bytes", valid + b"garbage"),
        ("oversized payload", valid[:60] + struct.pack("<Q", 8 * 1024 * 1024 + 1) + valid[68:]),
        ("missing snapshot", None),
    ]:
        with scenario(f"recover from incompatible or damaged {name}"):
            session_path.write_bytes(baseline)
            if damaged is None:
                snapshot_path.unlink(missing_ok=True)
            else:
                snapshot_path.write_bytes(damaged)
            survivor_path.write_bytes(survivor_bytes)
            daemon = start()
            ready(pane)
            assert "SNAPSHOT_BEGIN" not in history(pane)
            ready(survivor)
            assert "SURVIVING_HISTORY" in history(survivor), "One bad pane must not discard another pane's history"
            send(pane, "printf 'RECOVERY_INPUT\\n'")
            wait_for(lambda: "RECOVERY_INPUT" in fixture.rpc("read", pane=pane)["text"])
            stop(daemon)

    with scenario("SIGTERM saves history and deleted panes release their snapshots"):
        daemon = start()
        ready(pane)
        send(pane, "printf 'SIGTERM_HISTORY\\n" + colored_output + "\\033[38;2;111;112;113;48;2;21;22;23mUNRESET'")
        wait_for(lambda: "SIGTERM_HISTORY" in fixture.rpc("read", pane=pane)["text"])
        before = rendition(pane)
        assert_colors(before)
        daemon.terminate()
        assert daemon.wait(timeout=8) == 0
        daemon = start()
        ready(pane)
        assert "SIGTERM_HISTORY" in history(pane)
        after = rendition(pane)
        assert after[:len(before)] == before
        assert_colors(after)
        assert all(cell[1:] == (bytes([255, 255, 255]), bytes([28, 28, 31]), 0, 0, bytes(3)) for cell in after[len(before):])
        saved = json.loads(session_path.read_text())
        path = fixture.config / "scrollback" / saved["scrollback"][str(pane)]
        assert path.exists()
        fixture.rpc("close", pane=pane)
        wait_for(lambda: not path.exists())
        assert str(pane) not in json.loads(session_path.read_text()).get("scrollback", {})
        fixture.rpc("close", pane=survivor)
        stop(daemon)
        daemon = start()
        assert not fixture.rpc("list")["tabs"]
        new_pane = fixture.rpc("new", directory=str(root))["pane"]
        ready(new_pane)
        assert "SIGTERM_HISTORY" not in history(new_pane)
        stop(daemon)

    with scenario("restored grids, cursor appearance and links reach the fresh PTY and stream"):
        daemon = start()
        pane = fixture.rpc("new", directory=str(root))["pane"]
        ready(pane)
        probe = History(fixture, pane)
        probe.send("resize", cols=42, rows=12, cw=120_000_000, ch=400_000_000,
                   width=341, height=205)
        probe.packet(lambda header: header["frame"] is not None and header["frame"]["cols"] == 42)
        probe.close()
        send(pane, r"printf '\033[2J\033[H\033[?12l\033]4;1;rgb:0c/22/38\007"
                   r"\033[2;6H\033]8;;https://example.com/primary\007\033[31mPRIMARY_GRID"
                   r"\033]8;;\007\033[8;6HBELOW_CURSOR\033[2;1H"
                   r"\033[?1;1000;1004;1006h\033[?1049h\033[4;9H"
                   r"\033]8;;https://example.com/alternate\007ALT_GRID\033]8;;\007'"
                   r"; printf '\033[?2026h\033]52;c;Y2xpcGJvYXJk'")
        wait_for(lambda: "ALT_GRID" in fixture.rpc("read", pane=pane)["text"])
        stop(daemon)
        daemon = start()
        ready(pane)
        probe = History(fixture, pane)
        header = probe.packet(lambda header: header["frame"] is not None)
        frame = header["frame"]
        assert (frame["cols"], frame["rows"], frame["cursor_style"], frame["cursor_blink"]) == (42, 12, 1, 0), frame
        assert frame["cursor_visible"]
        assert header["meta"]["modes"] == [False, False, False, False]
        assert probe.cell_values[1, 5][0:2] == ("P", bytes([12, 34, 56]))
        assert probe.cell_values[7, 5][0] == "B"
        reply = fixture.rpc("links", pane=pane)
        assert reply["hyperlinks"]["targets"] == ["https://example.com/primary"], reply
        # Query both the new PTY and the terminal's in-band cell-size report.
        send(pane, "python3 -c 'import fcntl, os, struct, termios, tty; "
                   'size = struct.unpack("HHHH", fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(8))); '
                   'attrs = termios.tcgetattr(0); tty.setraw(0); os.write(1, b"\\x1b[16t"); '
                   'response = b"".join(iter(lambda: os.read(0, 1), b"t")); '
                   'termios.tcsetattr(0, termios.TCSANOW, attrs); '
                   'print(repr(response + b"t")); print("RESTART_INPUT", size)' + "'")
        def new_shell_output():
            text = fixture.rpc("read", pane=pane)["text"]
            return text if "RESTART_INPUT" in text else None
        text = wait_for(new_shell_output)
        assert "(12, 42, 341, 205)" in text and "clipboard" not in text and "ALT_GRID" not in text, text
        assert r"\x1b[6;400000000;120000000t" in text, text
        # The old shell's alternate-screen entry saved its red pen and row 2.
        send(pane, r"printf '\0338RESET_CURSOR'")
        probe.packet(lambda header: probe.cell_values.get((0, 0), ("",))[0] == "R")
        assert probe.cell_values[0, 0][1] == bytes([255, 255, 255])
        send(pane, r"printf '\033[?47h'")
        probe.packet(lambda header: probe.cell_values.get((3, 8), ("",))[0] == "A")
        assert fixture.rpc("links", pane=pane)["hyperlinks"]["targets"] == ["https://example.com/alternate"]
        send(pane, r"printf '\033[?47l'")
        probe.close()
        fixture.rpc("close", pane=pane)
        stop(daemon)

    with scenario("a clear durably drops its checkpoint, unlike eviction or a full-screen program"):
        daemon = start()
        cleared, screen, reset, evicted, editor, idle = panes = [
            fixture.rpc("new", directory=str(root))["pane"] for _ in range(6)]
        for target in panes:
            ready(target)
            send(target, "echo SECRET_$((40 + 2)); seq 200")
            wait_for(lambda: "\n200" in fixture.rpc("read", pane=target)["text"])
        stop(daemon)
        references = json.loads(session_path.read_text())["scrollback"]
        daemon = start()
        for target in panes:
            ready(target)
            assert "SECRET_42" in history(target)
        send(evicted, "seq 60000; echo EVICTED_$((40 + 2))")
        wait_for(lambda: "EVICTED_42" in fixture.rpc("read", pane=evicted)["text"], timeout=30)
        assert "SECRET_42" not in history(evicted)
        send(editor, r"printf '\033[?1049h\033[H\033[2J\033[3JEDITOR\n'")
        wait_for(lambda: "EDITOR" in fixture.rpc("read", pane=editor)["text"])
        kept = {name: value for name, value in references.items() if int(name) not in (cleared, screen, reset)}

        def dropped(*targets):
            saved = json.loads(session_path.read_text())["scrollback"]
            return not any(str(target) in saved for target in targets)

        send(cleared, r"printf '\033[H\033[2J\033[3J'")
        wait_for(lambda: dropped(cleared))
        probe = History(fixture, screen)
        probe.packet(lambda header: header["frame"] is not None)
        probe.send("clear-screen")
        wait_for(lambda: dropped(screen))
        probe.close()
        send(reset, r"printf '\033c'")
        wait_for(lambda: dropped(reset))
        assert json.loads(session_path.read_text())["scrollback"] == kept
        wait_for(lambda: {path.name for path in snapshot_path.parent.iterdir()} == set(kept.values()))
        # Every save replaces the file, so further clears must leave it alone.
        layout = session_path.stat()
        send(cleared, r"for i in $(seq 200); do printf '\033[H\033[2J\033[3J'; sleep .002; done; echo LOOPED_$((40 + 2))")
        wait_for(lambda: "LOOPED_42" in fixture.rpc("read", pane=cleared)["text"])
        assert session_path.stat().st_ino == layout.st_ino and session_path.stat().st_mtime_ns == layout.st_mtime_ns
        daemon.kill()
        daemon.wait(timeout=8)
        daemon = start()
        for target in panes:
            ready(target)
            assert ("SECRET_42" in history(target)) == (str(target) in kept), target
            fixture.rpc("close", pane=target)
        stop(daemon)

    # Root ignores these permissions. A Rust test covers both failures for any user.
    for name, mode in [("written", 0o500), ("listed", 0o300)] if os.geteuid() else []:
        with scenario(f"earlier checkpoints survive a snapshot directory that cannot be {name}"):
            cache = fixture.config / "scrollback"
            daemon = start()
            cleared = fixture.rpc("new", directory=str(root))["pane"]
            for target in (new_pane, cleared):
                ready(target)
                send(target, f"echo FIRST_SAVE_{mode:o}")
                wait_for(lambda: f"FIRST_SAVE_{mode:o}" in fixture.rpc("read", pane=target)["text"])
            stop(daemon)
            earlier = json.loads(session_path.read_text())["scrollback"][str(new_pane)]
            daemon = start()
            for target in (new_pane, cleared):
                ready(target)
                assert f"FIRST_SAVE_{mode:o}" in history(target)
            send(new_pane, "echo SECOND_SAVE")
            wait_for(lambda: "SECOND_SAVE" in fixture.rpc("read", pane=new_pane)["text"])
            # The output still fits on the screen, so this erases no history rows.
            send(cleared, r"printf '\033[H\033[2J\033[3JCLEARED\n'")
            wait_for(lambda: "CLEARED" in fixture.rpc("read", pane=cleared)["text"])
            cache.chmod(mode)
            try:
                result = fixture.rpc("stop")
                assert result["ok"] and "Permission denied" in result.get("warning", ""), result
                assert daemon.wait(timeout=8) == 0
            finally:
                cache.chmod(0o700)
            assert json.loads(session_path.read_text())["scrollback"] == {str(new_pane): earlier}
            daemon = start()
            for target in (new_pane, cleared):
                ready(target)
            assert f"FIRST_SAVE_{mode:o}" in history(new_pane)
            assert f"FIRST_SAVE_{mode:o}" not in history(cleared), "Erased output returned"
            wait_for(lambda: [path.name for path in cache.iterdir()] == [earlier])
            fixture.rpc("close", pane=cleared)
            stop(daemon)

    for unreadable in ("directory", "files") if os.geteuid() else []:
        with scenario(f"unreadable checkpoint {unreadable} at startup do not lose earlier history"):
            cache = fixture.config / "scrollback"
            daemon = start()
            idle, used, cleared, large = panes = [fixture.rpc("new", directory=str(root))["pane"] for _ in range(4)]
            fixture.rpc("scrollback", max_bytes="unlimited")
            for target in panes:
                ready(target)
                send(target, "echo UNREAD_$((40 + 2))")
                wait_for(lambda: "UNREAD_42" in fixture.rpc("read", pane=target)["text"])
            stop(daemon)
            references = json.loads(session_path.read_text())["scrollback"]
            blocked = [cache] if unreadable == "directory" else [cache / references[str(target)] for target in panes]
            modes = [path.stat().st_mode & 0o777 for path in blocked]
            for path in blocked:
                path.chmod(0)
            try:
                daemon = start()
                for target in panes:
                    ready(target)
                    assert "UNREAD_42" not in history(target)
                # Opening a window resizes the pane, which is not new history.
                probe = History(fixture, idle)
                probe.send("resize", cols=60, rows=12, cw=120_000_000, ch=400_000_000, width=480, height=240)
                probe.packet(lambda header: header["frame"] is not None and header["frame"]["cols"] == 60)
                probe.close()
                send(used, "echo INTERIM_$((40 + 2))")
                wait_for(lambda: "INTERIM_42" in fixture.rpc("read", pane=used)["text"])
                send(cleared, r"printf '\033[H\033[2J\033[3JCLEARED\n'")
                wait_for(lambda: "CLEARED" in fixture.rpc("read", pane=cleared)["text"])
                if unreadable == "files":
                    # Too large for a checkpoint, so nothing replaces the earlier one.
                    send(large, "seq 1500000; echo LARGE_$((40 + 2))")
                    wait_for(lambda: "LARGE_42" in fixture.rpc("read", pane=large)["text"], timeout=30)
                tab = next(tab["id"] for tab in fixture.rpc("list")["tabs"])
                fixture.rpc("rename", tab=tab, name=f"Unreadable {unreadable}")
                saved = json.loads(session_path.read_text())["scrollback"]
                assert all(saved[str(target)] == references[str(target)] for target in panes), saved
                result = fixture.rpc("stop")
                reason = "Permission denied" if unreadable == "directory" else "exceeds checkpoint byte budget"
                assert result["ok"] and reason in result.get("warning", ""), result
                assert daemon.wait(timeout=8) == 0
            finally:
                for path, mode in zip(blocked, modes):
                    if path.exists():
                        path.chmod(mode)
            daemon = start()
            for target in panes:
                ready(target)
            assert "UNREAD_42" in history(idle) and "UNREAD_42" in history(large)
            # A checkpoint saved after the pane was used replaces the earlier one.
            text = history(used)
            replaced = unreadable == "files"
            assert ("INTERIM_42" in text, "UNREAD_42" in text) == (replaced, not replaced), text
            assert "UNREAD_42" not in history(cleared), "Erased output returned"
            wait_for(lambda: {path.name for path in cache.iterdir()}
                     == set(json.loads(session_path.read_text())["scrollback"].values()))
            for target in panes:
                fixture.rpc("close", pane=target)
            fixture.rpc("scrollback", max_bytes="default")
            stop(daemon)

    with scenario("snapshot directory failure still saves the layout and quits"):
        cache = fixture.config / "scrollback"
        # The prior Stop left one referenced snapshot; replace the cache with
        # a file to simulate an unavailable snapshot destination.
        for path in cache.iterdir():
            path.unlink()
        cache.rmdir()
        cache.write_text("unavailable")
        daemon = start()
        ready(new_pane)
        result = fixture.rpc("stop")
        assert result["ok"] and result.get("warning"), result
        assert daemon.wait(timeout=8) == 0
        saved = json.loads(session_path.read_text())
        assert saved["tabs"] and not saved.get("scrollback")
        cache.unlink()
        daemon = start()
        ready(new_pane)
        stop(daemon)

print("PASS: durable Stop/SIGTERM colored history, native grids, links, cursor appearance, rendition without prompt bleed, new shell PIDs and input, Unicode wraps, snapshot permissions, disk backpressure, version/CRC/truncation/oversize recovery, startup recovery, and deleted-pane cleanup")
