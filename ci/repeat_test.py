#!/usr/bin/env python3
"""Check that repeated runs are counted honestly."""
import unittest

from repeat import describe_failure, report


def result(suite, run, failure=None):
    return dict(suite=suite, run=run, job=1, seconds=1, failure=failure)


class RepeatTest(unittest.TestCase):
    def test_missing_runs_are_not_passes(self):
        results = [result("smoke", 1), result("smoke", 2, "Took 5 ms (at smoke-test:4)"),
                   result("smoke", 3, "Took 7.5 ms (at smoke-test:4)"), result("smoke", 4, "Took 5 ms (at smoke-test:9)")]
        summary, missing = report(["smoke", "desktop"], 5, results)
        self.assertEqual(missing, 6)
        self.assertIn("| smoke | 4 | 3 | 75.0% | 1 |", summary)
        self.assertIn("| desktop | 0 | 0 | unknown | 5 |", summary)
        self.assertIn("**2×** `Took 5 ms (at smoke-test:4)`<br>Logs: repeat-1/smoke-2, repeat-1/smoke-3", summary)

    def test_failures_name_the_check_and_error(self):
        failed = '''FAIL smoke 3.0s (exit status 1)  artifacts/check/smoke.log
Running: opens
PASS: opens
Running: closes
FAIL: closes
Traceback (most recent call last):
  File "/gmux/scripts/smoke-test.py", line 40, in <module>
  File "/gmux/scripts/test_support.py", line 77, in wait_for
AssertionError: Still open
(gmux:1): Gtk-WARNING: late
Rerun smoke: python3 scripts/check.py
'''
        self.assertEqual(describe_failure("smoke", failed),
                         "closes: AssertionError: Still open (at smoke-test:40, test_support:77)")
        cleanup = failed.replace("AssertionError: Still open\n", '''StopIteration

During handling of the above exception, another exception occurred:

Traceback (most recent call last):
  File "/gmux/scripts/smoke-test.py", line 50, in <module>
AssertionError: Cleanup failed
''')
        self.assertEqual(describe_failure("smoke", cleanup),
                         "closes: StopIteration (at smoke-test:40, test_support:77), then "
                         "AssertionError: Cleanup failed (at smoke-test:50)")
        lost = failed.replace("Traceback", "The session's mutter process ended.\nTraceback")
        self.assertEqual(describe_failure("smoke", lost), "closes: The session's mutter process ended.")
        hung = "FAIL smoke 900.1s (timed out after 900 seconds)  smoke.log\nRunning: opens\nRerun smoke: x\n"
        self.assertEqual(describe_failure("smoke", hung), "timed out after 900 seconds: opens")
        crashed = "FAIL smoke 3.0s (exit status -11)  smoke.log\nRerun smoke: x\nRerun with: python3 y\n"
        self.assertEqual(describe_failure("smoke", crashed), "exit status -11")


if __name__ == "__main__":
    unittest.main()
