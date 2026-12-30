#!/usr/bin/env python3
"""Check opt-in Kitty file and shared-memory transfers."""
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import tempfile
import time

from cargo_test_support import cargo_binary
from clipboard_test_support import ReadProbe
from graphics_test_support import command, graphics
from stream_test_support import Client
from test_support import AppFixture, assert_stays, scenario, wait_for


with scenario("An opted-in daemon loads Kitty files and shared memory for local and remote viewers"):
    with AppFixture(prefix="gmux-graphics-local-", env={"GMUX_KITTY_LOCAL_TRANSFERS": "1"}) as fixture, ExitStack() as stack:
        temp_dir = fixture.path / "payloads"
        temp_dir.mkdir()
        fixture.env["TMPDIR"] = str(temp_dir)
        fixture.rpc("connection-edit", connection="local", remote_access=dict(
            enabled=True, listen_address="127.0.0.1:0", authentication=dict(mode="none")))
        subprocess.run([cargo_binary("gmux"), "serve", "--background"], env=fixture.env, check=True, timeout=12)
        address = wait_for(lambda: fixture.rpc("status")["bound_address"])
        probe = ReadProbe(fixture)
        peers = [Client(fixture, probe.pane), Client(fixture, probe.pane, address=address)]
        for peer in peers:
            stack.callback(peer.close)
            peer.send("resize", cols=12, rows=4, cw=8, ch=16)
            peer.until(lambda h: h.get("frame") and h["frame"]["cols"] == 12)

        with tempfile.NamedTemporaryFile(dir="/dev/shm", prefix="gmux-kitty-", delete=False) as shared:
            shm = Path(shared.name)
            stack.callback(shm.unlink, missing_ok=True)
        for medium, path, name, pixel in (
            ("f", fixture.path / "frame.rgba", None, b"\xff\0\0\xff"),
            ("t", temp_dir / "tty-graphics-protocol-frame.rgba", None, b"\0\xff\0\xff"),
            ("s", shm, "/" + shm.name, b"\0\0\xff\xff"),
        ):
            path.write_bytes(b"header" + pixel + b"tail")
            upload = command(f"a=T,i=41,f=32,s=1,v=1,c=1,r=1,C=1,t={medium},O=6,S=4",
                             os.fsencode(name or path))
            probe.write((b"\x1b[H" + upload).decode())
            for peer in peers:
                image, = graphics(peer, lambda g: bool(g["images"]))["images"]
                assert image["pixels"] == pixel, image
            assert path.exists() == (medium == "f"), path

        unmarked = temp_dir / "unmarked.rgba"
        unmarked.write_bytes(b"\xff\0\0\xff")
        probe.write(command("a=T,i=42,f=32,s=1,v=1,t=t", os.fsencode(unmarked)).decode())
        wait_for(lambda: b"\x1b_Gi=42;EINVAL: temporary file not named correctly\x1b\\" in probe.bytes())
        assert unmarked.exists()

        peers[0].send("focused", active=True)
        peers[0].send("resize", cols=80, rows=4, cw=13, ch=17, width=1000, height=69,
                      cell_subpixels=[819_200, 1_130_496])
        peers[0].until(lambda h: h.get("frame") and h["frame"]["cols"] == 80)
        fixture.stop()
        subprocess.run([cargo_binary("gmux"), "serve", "--background"], env=fixture.env, check=True, timeout=12)
        restored = ReadProbe(fixture, pane=probe.pane)
        restored.write("\x1b[14t")
        wait_for(lambda: b"\x1b[4;69;1000t" in restored.bytes())
        path = fixture.path / "frame.rgba"
        restored.write(command("a=q,i=43,f=32,s=1,v=1,t=f,O=6,S=4", os.fsencode(path)).decode())
        wait_for(lambda: b"\x1b_Gi=43;OK\x1b\\" in restored.bytes())


with scenario("Stalled Kitty file reads preserve PTY order and leave other panes responsive"):
    with AppFixture(prefix="gmux-graphics-io-", env={"GMUX_KITTY_LOCAL_TRANSFERS": "1"}) as fixture, ExitStack() as stack:
        source = Path(__file__).with_name("graphics-file-gate.c")
        library = fixture.path / "gate.so"
        subprocess.run(["cc", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", str(source),
                        "-o", str(library), "-ldl"], check=True)
        fixture.env.update(LD_PRELOAD=str(library), GMUX_TEST_IMAGE_GATE=str(fixture.path),
                           TMPDIR=str(fixture.path))
        subprocess.run([cargo_binary("gmux"), "serve", "--background"], env=fixture.env, check=True, timeout=12)
        first, second, other = [ReadProbe(fixture) for _ in range(3)]
        viewer = Client(fixture, first.pane)
        stack.callback(viewer.close)
        viewer.until(lambda h: h.get("frame"))

        def upload(kind, image, path):
            return command(f"a=q,i={image},f=32,s=1,v=1,t={kind}", os.fsencode(path))

        for number, probe in enumerate((first, second), 1):
            stack.callback((fixture.path / f"release-{number}").touch)
            path = fixture.path / f"tty-graphics-protocol-gate-{number}.rgba"
            path.write_bytes(b"\xff\0\0\xff")
            probe.write((upload("t", number, path) + b"\x1b]2;AFTER_MEDIA\x07\x1b[c").decode())
            wait_for((fixture.path / f"started-{number}").exists, timeout=3)
        assert fixture.rpc("_metadata", pane=first.pane)["meta"]["title"] == "READ_PROBE_READY"
        assert first.bytes() == b""
        viewer.send("resize", cols=33, rows=6, cw=8, ch=16)
        viewer.until(lambda h: h.get("frame") and h["frame"]["cols"] == 33)

        ordinary = fixture.path / "ordinary.rgba"
        ordinary.write_bytes(b"\xff\0\0\xff")
        started = time.monotonic()
        other.write((b"\x1b[c" + upload("f", 3, ordinary)).decode())
        wait_for(lambda: b"\x1b_Gi=3;EBUSY: image media workers busy\x1b\\" in other.bytes(), timeout=3)
        assert other.bytes().startswith(b"\x1b[?")
        print(f"Unrelated PTY replied in {time.monotonic() - started:.3f}s with both media workers stalled",
              flush=True)

        fixture.rpc("close", pane=second.pane)
        (fixture.path / "release-2").touch()
        (fixture.path / "release-1").touch()
        wait_for((fixture.path / "returned-2").exists, timeout=3)
        wait_for(lambda: b"\x1b_Gi=1;OK\x1b\\\x1b[?" in first.bytes(), timeout=3)
        wait_for(lambda: fixture.rpc("_metadata", pane=first.pane)["meta"]["title"] == "AFTER_MEDIA")
        assert not (fixture.path / "tty-graphics-protocol-gate-1.rgba").exists()
        assert (fixture.path / "tty-graphics-protocol-gate-2.rgba").exists()
        assert_stays(lambda: not (fixture.path / "repeated-2").exists(), 0.1,
                     message="A cancelled Kitty job issued another filesystem read")

        replacement = fixture.path / "tty-graphics-protocol-gate-3.rgba"
        original = fixture.path / "original.rgba"
        release = fixture.path / "release-3"
        stack.callback(release.touch)
        replacement.write_bytes(b"\xff\0\0\xff")
        first.write(upload("t", 4, replacement).decode())
        wait_for((fixture.path / "started-3").exists, timeout=3)
        replacement.rename(original)
        replacement.write_bytes(b"\0\xff\0\xff")
        release.touch()
        wait_for(lambda: b"\x1b_Gi=4;OK\x1b\\" in first.bytes(), timeout=3)
        assert replacement.read_bytes() == b"\0\xff\0\xff"

        with tempfile.NamedTemporaryFile(dir="/dev/shm", prefix="tty-graphics-protocol-gate-4.",
                                         delete=False) as shared:
            shared.write(b"\xff\0\0\xff")
            replacement = Path(shared.name)
            stack.callback(replacement.unlink, missing_ok=True)
        release = fixture.path / "release-4"
        stack.callback(release.touch)
        first.write(upload("s", 5, "/" + replacement.name).decode())
        wait_for((fixture.path / "started-4").exists, timeout=3)
        replacement.unlink()
        replacement.write_bytes(b"\0\xff\0\xff")
        release.touch()
        wait_for(lambda: b"\x1b_Gi=5;OK\x1b\\" in first.bytes(), timeout=3)
        assert replacement.read_bytes() == b"\0\xff\0\xff"

        path = fixture.path / "tty-graphics-protocol-gate-5.rgba"
        path.write_bytes(b"\xff\0\0\xff")
        release = fixture.path / "release-5"
        stack.callback(release.touch)
        first.write((b"\x1b[H\x1b[2JBEFORE_CLEAR\r\n" + upload("t", 6, path)).decode())
        wait_for((fixture.path / "started-5").exists, timeout=3)
        viewer.output("BEFORE_CLEAR")
        viewer.send("clear-screen")
        viewer.until(lambda h: h.get("frame") and "BEFORE_CLEAR" not in viewer.text())
        wait_for(lambda: b"\x1b_Gi=6;ECANCELED: image media read cancelled\x1b\\" in first.bytes(),
                 timeout=3)
        release.touch()
        assert path.exists()
