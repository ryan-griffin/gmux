#!/usr/bin/env python3
"""Measure what idle waits cost the daemon in memory, descriptors, threads, and wakeups."""
import json
from pathlib import Path
import shutil
import socket
import subprocess
import time

from cargo_test_support import cargo_binary
from stream_test_support import PROTOCOL_VERSION
from test_support import AppFixture, wait_for

WAITS = 64
SECONDS = 5
root = Path(__file__).resolve().parent.parent
binary = cargo_binary("gmux", profile="release")


def sample(process):
    """Return usage now, with context switches of all threads and CPU over the next seconds."""
    proc = Path(f"/proc/{process.pid}")

    def counters():
        switches = 0
        for task in (proc / "task").iterdir():
            for line in (task / "status").read_text().splitlines():
                if "ctxt_switches" in line:
                    switches += int(line.split()[1])
        cpu = sum(int(part) for part in (proc / "stat").read_text().rsplit(")", 1)[1].split()[11:13])
        return switches, cpu

    before = counters()
    time.sleep(SECONDS)
    after = counters()
    rollup = dict(line.split()[:2] for line in (proc / "smaps_rollup").read_text().splitlines()[1:])
    return dict(private_kib=int(rollup["Private_Dirty:"]), threads=len(list((proc / "task").iterdir())),
                descriptors=len(list((proc / "fd").iterdir())),
                wakeups_per_second=(after[0] - before[0]) / SECONDS, cpu_ticks=after[1] - before[1])


def connect(fixture, address, pane):
    if address:
        host, port = address.rsplit(":", 1)
        connection = socket.create_connection((host, int(port)))
        connection.sendall(json.dumps(dict(version=PROTOCOL_VERSION, channel="control")).encode() + b"\n")
        assert b"error" not in connection.recv(65536)
    else:
        connection = socket.socket(socket.AF_UNIX)
        connection.connect(fixture.env["GMUX_SOCKET"])
    connection.sendall(json.dumps(dict(method="wait", pane=pane)).encode() + b"\n")
    return connection


results = {}
for transport in ("local", "remote"):
    with AppFixture(prefix="gmux-wait-benchmark-") as f:
        f.env.update(SHELL=shutil.which("bash"), GMUX_RESOURCES_DIR=str(root / "data"))
        address = f.start_server(binary, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        phase = lambda: f.rpc("metadata", pane=pane)["meta"]["command"]["phase"]
        pane = f.rpc("new")["pane"]
        wait_for(lambda: phase() == "input")
        f.rpc("send", pane=pane, text="sleep 1000", enter=True)
        wait_for(lambda: phase() == "running")
        time.sleep(2)
        idle = sample(f.processes[0])
        connections = [connect(f, address if transport == "remote" else None, pane) for _ in range(WAITS)]
        wait_for(lambda: f.rpc("status")["waits"] == WAITS)
        time.sleep(2)
        waiting = sample(f.processes[0])
        for connection in connections:
            connection.close()
        results[transport] = dict(idle=idle, waiting=waiting)
print(json.dumps(dict(waits=WAITS, results=results), indent=2))
