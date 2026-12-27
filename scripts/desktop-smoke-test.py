#!/usr/bin/env python3
"""Check that separate commands can drive the private desktop, and that it cleans up."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile

import desktop
from test_support import scenario, wait_for


def run(*arguments):
    return subprocess.run([sys.executable, desktop.__file__, *arguments], check=True, timeout=240,
                          stdout=subprocess.PIPE, text=True).stdout


def refused(*arguments):
    result = subprocess.run([sys.executable, desktop.__file__, *arguments], timeout=240, stderr=subprocess.PIPE, text=True)
    assert result.returncode == 1, result
    return result.stderr


def elements(role):
    return {item["name"]: item for item in json.loads(run("inspect", "--json"))["elements"] if item["role"] == role}


def supervisor():
    environment = json.loads(run("exec", sys.executable, "-c", "import json, os; print(json.dumps(dict(os.environ)))"))
    return int(environment[desktop.SUPERVISOR])


run("stop")
try:
    run("start", "--size", "900x700")
    with scenario("typed keys reach the terminal"):
        run("type", "echo $((6 * 7)) Typed")
        run("key", "enter")
        wait_for(lambda: "42 Typed" in run("exec", "gmux", "read"))
    with scenario("reported positions are where elements are drawn, including in popovers"):
        run("click", "--name", "Main Menu")
        assert "Preferences" in elements("menu item")
        # A real pointer click, so it only works at the right position.
        run("click", "--name", "Preferences")
        wait_for(lambda: "Preferences" in elements("dialog"))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "screenshot.png")
            run("screenshot", str(path))
            header = path.read_bytes()[:24]
        assert header.startswith(b"\x89PNG") and header[16:] == bytes((0, 0, 3, 132, 0, 0, 2, 188)), header
    with scenario("elements behind a dialog are not clicked by name"):
        assert "covered" in elements("terminal")["Terminal"]["states"]
        assert "covered" in refused("click", "--name", "Terminal")
    with scenario("separate clicks do not become a double click"):
        run("key", "escape")
        for _ in range(2):
            run("click", "420", "23")
        run("click", "--name", "Main Menu")  # Refused if a double click unmaximized the window.
        run("key", "escape")
    with scenario("killing its supervisor removes every process and file"):
        assert any(desktop.desktop_processes())
        os.kill(supervisor(), signal.SIGKILL)
        wait_for(lambda: not desktop.DIRECTORY.exists() and not any(desktop.desktop_processes()))
    with scenario("a directory it did not make is refused"), tempfile.TemporaryDirectory() as directory:
        desktop.DIRECTORY.symlink_to(directory)
        try:
            assert "Not using" in refused("exec", "true")
        finally:
            desktop.DIRECTORY.unlink()
finally:
    run("stop")
