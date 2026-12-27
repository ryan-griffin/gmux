#!/usr/bin/env python3
"""Repeat the desktop smoke suites on several CI machines and report how often each one fails.

REPEAT_SUITES (names, or empty for every suite of the native jobs) and REPEAT_RUNS
choose what to measure. Each job repeats its share of the runs and records every
result as it finishes, so runs that a lost job leaves out count as missing."""
import argparse
from collections import defaultdict
import contextlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from check_suites import ALL, NATIVE_CHECKS, ROOT

# Leave most of the account's 20 concurrent runners to pull requests.
MAX_JOBS = 10
# About four hours in each job with every suite. GitHub stops jobs after six.
MAX_RUNS = 200
OUTPUT = ROOT / "artifacts" / "repeat"
RESULTS = "results.jsonl"


def read_request():
    """Return the chosen suites, in the order that the runner uses, and the run count."""
    chosen = os.environ.get("REPEAT_SUITES", "").replace(",", " ").split()
    if unknown := sorted(set(chosen) - NATIVE_CHECKS):
        sys.exit(f"Unknown desktop suites: {', '.join(unknown)}.\nChoose from: {', '.join(sorted(NATIVE_CHECKS))}.")
    count = os.environ.get("REPEAT_RUNS", "")
    if not re.fullmatch("[0-9]{1,9}", count) or not 1 <= int(count) <= MAX_RUNS:
        sys.exit(f"The number of runs must be a whole number from 1 to {MAX_RUNS}, not {count!r}.")
    return [name for name in ALL if name in (chosen or NATIVE_CHECKS)], int(count)


TRACEBACK = re.compile(r"^Traceback \(most recent call last\):\n((?: .*\n)+)(\S.*)", re.MULTILINE)
CHAINED = ("During handling of the above exception, another exception occurred:",
           "The above exception was the direct cause of the following exception:")


def describe_failure(suite, output):
    """Return the failed check, its error, and where it was raised, without the surrounding log."""
    parts = []
    ended = re.search(rf"^FAIL {re.escape(suite)} .*?\((.*?)\)", output, re.MULTILINE)
    if ended and ended[1].startswith("timed out"):
        parts.append(ended[1])
    checks = re.findall(r"^(Running|PASS|FAIL): (.*)", output, re.MULTILINE)
    # Enclosing checks fail after the one inside them. An interrupted check reports no failure.
    failed = [name for status, name in checks if status == "FAIL"] or [
        name for status, name in checks[-1:] if status == "Running"]
    parts += failed[:1]
    # A lost service interrupts the suite wherever it happens to be, so the place says nothing.
    if lost := re.search(r"^The session's \S+ process ended.*", output, re.MULTILINE):
        return ": ".join([*parts, lost[0]])
    # The last error ended the suite. Include those it was raised from or while handling.
    errors = []
    for traceback in TRACEBACK.finditer(output):
        if not output[:traceback.start()].rstrip().endswith(CHAINED):
            errors.clear()
        frames = re.findall(r'File ".*/scripts/([\w-]+)\.py", line (\d+)', traceback[1])
        errors.append(traceback[2][:400] + (f" (at {', '.join(map(':'.join, frames))})" if frames else ""))
    if errors:
        parts.append(", then ".join(errors))
    elif not (ended and ended[1] in parts):
        parts.append(ended[1] if ended else (output.strip().splitlines() or ["No output"])[-1][:400])
    return ": ".join(parts)


def run(share, command):
    """Repeat the suites for one job. A failure is a result, so it does not stop or fail the job."""
    suites, count = read_request()
    job, jobs = map(int, share.split("/"))
    OUTPUT.mkdir(parents=True)
    for number in range(job, count + 1, jobs):
        for suite in suites:
            started = time.time()
            process = subprocess.run([*command, suite], cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                     text=True, errors="replace")
            result = dict(suite=suite, run=number, job=job, seconds=round(time.time() - started, 1), failure=None)
            if process.returncode:
                result["failure"] = describe_failure(suite, process.stdout)
                keep_logs(OUTPUT / f"{suite}-{number}", process.stdout, started)
            with (OUTPUT / RESULTS).open("a") as results:
                results.write(json.dumps(result) + "\n")
            print(f"{'FAIL' if result['failure'] else 'PASS'} {suite} run {number} {result['seconds']}s"
                  + (f"  {result['failure']}" if result["failure"] else ""), flush=True)


def keep_logs(directory, output, started):
    """Save the failure's output and whatever the suite wrote, before the next run overwrites it."""
    directory.mkdir()
    (directory / "output.log").write_text(output)
    artifacts = ROOT / "artifacts"
    for file in artifacts.rglob("*"):
        if (file.is_file() and not file.is_relative_to(OUTPUT) and file.name != "ci.log"
                and file.stat().st_mtime >= started):
            target = directory / file.relative_to(artifacts)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, target)


def report(suites, count, results):
    """Return the summary as Markdown, and the number of runs without a result."""
    recorded = {(result["suite"], result["run"]): result for result in results}
    table = ["| Suite | Runs | Failures | Failure rate | Missing runs |", "| --- | ---: | ---: | ---: | ---: |"]
    details, total_missing = [], 0
    for suite in suites:
        finished = [recorded[suite, number] for number in range(1, count + 1) if (suite, number) in recorded]
        failed = [result for result in finished if result["failure"]]
        missing = count - len(finished)
        total_missing += missing
        rate = f"{len(failed) / len(finished):.1%}" if finished else "unknown"
        table.append(f"| {suite} | {len(finished)} | {len(failed)} | {rate} | {missing or ''} |")
        # Messages that differ only in measured numbers or temporary paths are one failure.
        messages = defaultdict(list)
        for result in failed:
            messages[re.sub(r"(exit status -?\d+| \(at [^()]*\))|/tmp/[^\s'\"]+|\d+(?:\.\d+)?", lambda match: match[1] or "#",
                            result["failure"])].append(result)
        if failed:
            details.append(f"\n### {suite}\n")
        for group in sorted(messages.values(), key=len, reverse=True):
            message = group[0]["failure"].replace("`", "'")
            logs = ", ".join(f"repeat-{result['job']}/{suite}-{result['run']}" for result in group)
            details.append(f"- **{len(group)}×** `{message}`<br>Logs: {logs}")
    lines = [f"## Failure rates over {count} runs\n"]
    if total_missing:
        lines.append(f"**Incomplete: {total_missing} of {count * len(suites)} runs have no result**, because their job "
                     "failed, was cancelled, or ran out of time. Rates cover finished runs only.\n")
    lines += table
    if details:
        lines += [*details, "\nEach log location is an artifact of this workflow run and a directory in it."]
    return "\n".join(lines) + "\n", total_missing


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("plan", help="Check the request and print the job numbers as JSON")
    run_parser = commands.add_parser("run", help="Repeat one job's share of the runs")
    run_parser.add_argument("share", help="Job number and count, such as 2/10")
    run_parser.add_argument("command", nargs=argparse.REMAINDER, help="Command that runs the suite named after it")
    report_parser = commands.add_parser("report", help="Print the summary; fail if any run is missing")
    report_parser.add_argument("directory", type=Path, help="Downloaded artifacts of every job")
    args = parser.parse_args()
    if args.action == "run":
        run(args.share, args.command)
        return
    suites, count = read_request()
    if args.action == "plan":
        print(json.dumps(list(range(1, min(MAX_JOBS, count) + 1))))
        return
    results = []
    for file in args.directory.rglob(RESULTS):
        for line in file.read_text().splitlines():
            # A job that was stopped while writing leaves part of a line. That run counts as missing.
            with contextlib.suppress(json.JSONDecodeError):
                results.append(json.loads(line))
    summary, missing = report(suites, count, results)
    print(summary)
    if missing:
        sys.exit(f"{missing} runs have no result.")


if __name__ == "__main__":
    main()
