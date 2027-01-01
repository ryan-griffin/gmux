from base64 import b64encode
import shlex
import sys

from test_support import wait_for


def command(options, pixels=b""):
    return b"\x1b_G" + options.encode() + b";" + b64encode(pixels) + b"\x1b\\"


def graphics(peer, condition=lambda _: True):
    return peer.until(lambda h: "graphics" in h and condition(h["graphics"]))["graphics"]


def start_probe(fixture, pane, label):
    """Use a primary device attributes reply to delimit each PTY exchange."""
    probe = fixture.path / "probe.py"
    probe.write_text(r"""
import os, re, select, time, tty
from pathlib import Path

tty.setraw(0)
os.write(1, b"\x1b]2;PROBE_READY\x07")
number = 0
while True:
    request = Path(f"request-{number}")
    if not request.exists():
        time.sleep(.005)
        continue
    os.write(1, request.read_bytes())
    response = bytearray()
    while not re.search(rb"\x1b\[\?[0-9;]+c$", response):
        if not select.select([0], [], [], 3)[0]:
            raise TimeoutError(response)
        response.extend(os.read(0, 4096))
    temporary = Path("response.tmp")
    temporary.write_bytes(response)
    temporary.replace(f"response-{number}")
    number += 1
""")
    fixture.rpc("send", pane=pane, enter=True, text=shlex.join([sys.executable, str(probe)]))
    wait_for(lambda: fixture.rpc("metadata", pane=pane)["meta"]["title"] == "PROBE_READY")
    number = 0

    def exchange(data, reply=b"", *, mark=True):
        nonlocal number
        title = f"{label}_{number}"
        marker = f"\x1b]2;{title}\x07".encode() if mark else b""
        pending = fixture.path / "request.tmp"
        pending.write_bytes(data + marker + b"\x1b[c")
        pending.replace(fixture.path / f"request-{number}")
        response = fixture.path / f"response-{number}"
        wait_for(response.exists)
        actual = response.read_bytes()
        assert actual.startswith(reply + b"\x1b[?"), actual
        number += 1
        return title

    return exchange
