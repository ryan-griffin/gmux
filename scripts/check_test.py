#!/usr/bin/env python3
"""Check that the runner reports every failure, cleans up, and does not skip affected suites."""
import contextlib
import io
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

import check_steps
from check_steps import Runner, Step
from check_suites import ALL, EXCLUSIVE, RULES, group_changes, suite_file, suites_for

# Like a suite whose detached daemon stops only when its fixture does.
SUITE = """
import pathlib, subprocess, sys, time
daemon = subprocess.Popen(["sleep", "60"], start_new_session=True)
try:
    pathlib.Path(sys.argv[1], "daemon").write_text(str(daemon.pid))
    time.sleep(60)
finally:
    daemon.terminate()
    daemon.wait()
"""
RUNNER = """
import pathlib, signal, sys
import check_steps
# The caller may ignore these, as nohup does.
signal.signal(signal.SIGINT, signal.default_int_handler)
signal.signal(signal.SIGTERM, signal.SIG_DFL)
signal.signal(signal.SIGHUP, signal.SIG_DFL)
check_steps.LOGS = pathlib.Path(sys.argv[1])
command = [sys.executable, "-c", sys.argv[2], sys.argv[1]]
with check_steps.signals_stop_steps():
    check_steps.Runner().run([check_steps.Step(name, command, 60, "") for name in ("first", "queued")])
"""


class RunnerTest(unittest.TestCase):
    def setUp(self):
        (check_steps.ROOT / "artifacts").mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=check_steps.ROOT / "artifacts")
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def test_failures_do_not_hide_later_steps(self):
        self.addCleanup(setattr, check_steps, "LOGS", check_steps.LOGS)
        check_steps.LOGS = self.directory
        steps = [Step("fails", ["sh", "-c", "echo broken; exit 3"], 60, "rerun fails"),
                 Step("hangs", ["sleep", "60"], 0, "rerun hangs"),
                 Step("passes", ["echo", "quiet"], 60, "")]
        for jobs in (1, 3):
            with contextlib.redirect_stdout(io.StringIO()) as output:
                failed = Runner().run(steps, jobs)
            self.assertEqual({step.name for step in failed}, {"fails", "hangs"})
            for expected in ("broken\nRerun fails: rerun fails", "timed out after 0 seconds", "PASS passes"):
                self.assertIn(expected, output.getvalue())
            self.assertNotIn("quiet", output.getvalue())

    def test_signals_stop_detached_daemons(self):
        for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            daemon = self.directory / "daemon"
            daemon.unlink(missing_ok=True)
            runner = subprocess.Popen([sys.executable, "-c", RUNNER, self.directory, SUITE],
                                      cwd=Path(__file__).parent, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            deadline = time.monotonic() + 10
            while not (daemon.exists() and daemon.read_text()) and time.monotonic() < deadline:
                time.sleep(0.02)
            runner.send_signal(number)
            self.assertNotEqual(runner.wait(timeout=30), 0)
            self.assertFalse(Path("/proc", daemon.read_text()).exists(), f"{number.name} left a daemon running")
            self.assertFalse((self.directory / "queued.log").exists(), f"{number.name} started another step")


class SelectionTest(unittest.TestCase):
    def test_suite_names_exist(self):
        scripts = {file.name for file in (check_steps.ROOT / "scripts").glob("*smoke-test.py")}
        self.assertEqual({suite_file(name).name for name in ALL}, scripts)
        self.assertLessEqual({name for _, suites, _ in RULES for name in suites} | EXCLUSIVE, set(ALL))

    def test_shared_and_unknown_paths_select_every_suite(self):
        for path in ("Cargo.lock", "crates/protocol/src/lib.rs", "src/engine.rs", "src/program_status.rs",
                     "data/shell-integration/bash/ghostty.bash", "scripts/check.py",
                     "scripts/cargo_build.py", "scripts/bootstrap-ghostty.py", "scripts/patches/ghostty-glyphs.patch",
                     "scripts/unlisted-smoke-test.py", "scripts/extra.py", "new/file"):
            self.assertEqual(suites_for(path)[1], ALL, path)

    def test_known_paths_select_their_suites(self):
        for path, suites in (("scripts/shell-smoke-test.py", ["shell"]), ("scripts/clipboard-check.c", ["clipboard"]),
                             ("docs/testing.md", []), ("scripts/performance-benchmark.py", []),
                             # Only a benchmark that a suite runs selects it.
                             ("scripts/daemon-resource-benchmark.py", ["daemon-resource"])):
            self.assertEqual(suites_for(path)[1], suites, path)

    def test_every_changed_suite_is_selected(self):
        groups = group_changes([f"scripts/{suite_file(name).name}" for name in ALL])
        self.assertEqual(set().union(*(suites for suites, _ in groups.values())), set(ALL))


if __name__ == "__main__":
    unittest.main()
