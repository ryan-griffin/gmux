#!/usr/bin/env python3
"""Run Rust checks and smoke tests. Add --native for the isolated Wayland suite."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

HEADLESS = ["serve", "daemon", "directories", "mutation", "ownership", "remote", "remote-transport", "git", "multi-client", "visibility", "frontend-input", "daemon-resource", "scrollback", "scrollback-limits", "compression", "progress", "hyperlinks", "clipboard", "clipboard-read", "shell", "program-status", "text-blink", "grapheme", "glyphs", "graphics", "graphics-local"]
DESKTOP = ["local-execution", "smoke", "multi-window", "visibility-ui", "remote-window", "remotes-ui", "terminal-input", "terminal-feedback", "notifications", "renderer", "progress-ui", "program-status-ui", "clipboard-ui", "clipboard-read-ui"]
# These fail when CPU, memory, or latency exceeds tight limits, so other suites
# must not run beside them. Suites that only record timings can share the machine.
EXCLUSIVE = ["serve", "daemon", "git", "frontend-input", "daemon-resource", "compression", "progress",
             "clipboard", "program-status"]

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--native", action="store_true")
parser.add_argument("--headless", action="store_true", help="Check the GTK-free daemon and CLI build")
parser.add_argument("--skip-build", action="store_true")
parser.add_argument("--skip-smoke", action="store_true", help="Run Rust, build, and linkage checks without smoke suites")
parser.add_argument("--only", nargs="+", help="Smoke-test names without the -smoke-test.py suffix")
parser.add_argument("--list", action="store_true", help="List smoke tests without building or starting a compositor")
parser.add_argument("--build-timeout", type=int, default=1200,
                    help="Deadline in seconds for each Cargo command (default: 1200)")
parser.add_argument("--smoke-timeout", type=int, default=300,
                    help="Deadline in seconds for each smoke suite (default: 300)")
parser.add_argument("--jobs", type=int, default=max(1, min(4, (os.cpu_count() or 1) // 4)),
                    help="Headless smoke suites to run at once (default: %(default)s on this machine)")
args = parser.parse_args()
if args.build_timeout <= 0 or args.smoke_timeout <= 0:
    parser.error("Timeouts must be positive numbers of seconds.")
if args.jobs <= 0:
    parser.error("--jobs must be a positive number.")
if args.headless and args.native:
    parser.error("--headless excludes the GTK frontend and cannot be combined with --native.")
if args.skip_smoke and (args.only or args.native or args.skip_build):
    parser.error("--skip-smoke cannot be combined with --only, --native, or --skip-build.")
root = Path(__file__).resolve().parent.parent

if args.list:
    for category, names in (("headless", HEADLESS), ("desktop", DESKTOP)):
        for name in names:
            print(f"{name} ({category})")
    sys.exit(0)

names = [] if args.skip_smoke else list(dict.fromkeys(args.only or (HEADLESS + DESKTOP if args.native else HEADLESS)))
unknown = [name for name in names if name not in HEADLESS + DESKTOP]
if unknown:
    parser.error("Unknown smoke tests: " + ", ".join(unknown) + ". Use --list for available tests.")
if not args.native and any(name in DESKTOP for name in names):
    parser.error("Desktop smoke tests require --native for the isolated Wayland fixture.")
files = [root / "scripts" / ("smoke-test.py" if name == "smoke" else f"{name}-smoke-test.py")
         for name in names]
missing = [str(file) for file in files if not file.is_file()]
if missing:
    parser.error("Missing smoke tests: " + ", ".join(missing))


def run(command, timeout):
    print("Running " + " ".join(command), flush=True)
    subprocess.run(command, cwd=root, timeout=timeout, check=True)


def smoke_command(name, file):
    command = [sys.executable, str(file)]
    if args.native and name in ("smoke", "daemon"):
        command.append("--native")
    if args.headless and name == "daemon":
        command.append("--headless")
    return command


def run_parallel(suites):
    """Run suites side by side, printing each one's output when it finishes."""
    interrupted = threading.Event()
    failed = threading.Event()

    def finish(process):
        if process.poll() is None:
            # Interrupt first so the suite's fixtures stop their detached daemons.
            process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                pass
        # Then end whatever remains in the suite's session, however it exited.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()

    def run_suite(command):
        if interrupted.is_set() or failed.is_set():
            return None
        started = time.monotonic()
        failure = None
        # A file, unlike a pipe, cannot block on a daemon that outlives its suite.
        with tempfile.TemporaryFile("w+", errors="replace") as output:
            # Its own session keeps Ctrl+C from reaching the suite a second time during cleanup.
            process = subprocess.Popen(command, cwd=root, stdout=output, stderr=subprocess.STDOUT,
                                       start_new_session=True)
            while failure is None:
                try:
                    if status := process.wait(timeout=0.2):
                        failure = f"exit status {status}"
                    break
                except subprocess.TimeoutExpired:
                    if interrupted.is_set():
                        failure = "interrupted"
                    elif time.monotonic() - started > args.smoke_timeout:
                        failure = f"timed out after {args.smoke_timeout} seconds"
            if failure:
                # Let running suites finish, but start no more.
                failed.set()
            finish(process)
            output.seek(0)
            return failure, output.read(), time.monotonic() - started

    # Suites in their own sessions outlive a terminated runner unless it stops them.
    # Signals the caller ignored, as nohup does, stay ignored here. A handler does
    # that for SIGINT so suites, which would inherit the setting, can still clean up.
    previous = {number: signal.getsignal(number) for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    if previous[signal.SIGINT] is signal.SIG_IGN:
        signal.signal(signal.SIGINT, lambda *_: None)
    for number in (signal.SIGTERM, signal.SIGHUP):
        if previous[number] is not signal.SIG_IGN:
            signal.signal(number, lambda number, _: sys.exit(128 + number))
    failures = []
    try:
        with ThreadPoolExecutor(args.jobs) as executor:
            try:
                pending = {executor.submit(run_suite, smoke_command(name, file)): name for name, file in suites}
                for future in as_completed(pending):
                    if (result := future.result()) is None:
                        continue
                    failure, output, elapsed = result
                    name = pending[future]
                    print(f"== {name} ({elapsed:.1f}s) ==\n{output}", end="", flush=True)
                    if failure:
                        failures.append(f"{name} ({failure})")
            except BaseException:
                interrupted.set()
                raise
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)
    if failures:
        raise SystemExit("Failed smoke suites: " + ", ".join(failures))


from cargo_build import build_artifacts, compiler_artifacts
from cargo_test_support import ARTIFACT_ENV
# Never import an artifact selection from a previous invocation.
os.environ.pop(ARTIFACT_ENV, None)


if args.native:
    from wayland_test_support import ensure_wayland_session
    ensure_wayland_session()

artifact_log = root / "artifacts" / ("cargo-build-headless.jsonl" if args.headless else "cargo-build.jsonl")

if not args.skip_build:
    cargo_options = ["-p", "gmux-protocol", "-p", "gmux-platform", "-p", "gmux-daemon", "-p", "gmux-client", "-p", "gmux"] if args.headless else ["--workspace"]
    run(["cargo", "fmt", "--all", "--check"], args.build_timeout)

    def check_dependencies(package, forbidden):
        dependencies = subprocess.check_output(
            ["cargo", "tree", "--locked", "-p", package, "--edges", "normal,build", "--prefix", "none"],
            cwd=root, text=True, timeout=args.build_timeout)
        included = {line.split()[0] for line in dependencies.splitlines() if line.strip()}
        assert not included & forbidden, f"{package} includes forbidden dependencies: " + str(included & forbidden)

    execution_and_gui = {"gmux-daemon", "gtk4", "libadwaita", "portable-pty", "bindgen", "cc", "glib"}
    check_dependencies("gmux-client", execution_and_gui)
    check_dependencies("gmux-platform", execution_and_gui | {"gmux-client"})
    check_dependencies("gmux-protocol", execution_and_gui | {"gmux-client", "gmux-platform", "libc", "directories"})
    check_dependencies("gmux-daemon", {"gmux-client", "tokio", "tokio-util", "gtk4", "libadwaita", "glib"})
    if args.headless:
        dependencies = subprocess.check_output(
            ["cargo", "tree", "--locked", *cargo_options, "--edges", "normal,build", "--prefix", "none"],
            cwd=root, text=True, timeout=args.build_timeout)
        forbidden = {"gtk4", "gtk4-sys", "libadwaita", "libadwaita-sys", "glib", "glib-sys", "gobject-sys", "gio-sys"}
        included = {line.split()[0] for line in dependencies.splitlines() if line.strip()}
        assert not included & forbidden, "Headless build includes frontend dependencies: " + str(included & forbidden)
    run(["cargo", "test", "--locked", *cargo_options], args.build_timeout)
    run(["cargo", "clippy", "--locked", "--all-targets", *cargo_options], args.build_timeout)
    artifacts = build_artifacts(examples=True, headless=args.headless, timeout=args.build_timeout,
                                log_path=artifact_log)
    os.environ[ARTIFACT_ENV] = json.dumps(artifacts)
else:
    if not artifact_log.is_file():
        parser.error("--skip-build needs a previous scripts/check.py build with the same --headless setting.")
    os.environ[ARTIFACT_ENV] = json.dumps(compiler_artifacts(artifact_log.read_text()))
from cargo_test_support import cargo_binary
linkage = subprocess.check_output(["ldd", str(cargo_binary("gmux"))], text=True,
                                   timeout=args.build_timeout)
assert "not found" not in linkage, linkage
assert not any(library in linkage for library in ("libgtk", "libadwaita", "libglib", "libgobject", "libgio")), linkage
if not args.headless:
    client_linkage = subprocess.check_output(["ldd", str(cargo_binary("gmux-gtk"))], text=True,
                                            timeout=args.build_timeout)
    assert "libghostty" not in client_linkage, client_linkage
help_text = subprocess.check_output([str(cargo_binary("gmux")), "--help"], text=True)
assert all(command not in help_text for command in ("workspace", "screenshot", "focus", "move")), help_text
print("The standalone daemon and its management CLI exclude GTK and client organization commands.", flush=True)
suites = list(zip(names, files))
# Desktop suites share one compositor, whose focus and input belong to one suite at a time.
parallel = [(name, file) for name, file in suites if args.jobs > 1 and name in HEADLESS
            and name not in EXCLUSIVE]
if parallel:
    run_parallel(parallel)
for name, file in suites:
    if (name, file) not in parallel:
        run(smoke_command(name, file), args.smoke_timeout)
print("Passed smoke suites: " + ", ".join(names) + "." if names else "Smoke suites skipped (--skip-smoke).")
print("Rust checks skipped (--skip-build)." if args.skip_build else "Rust checks passed.")
if not args.skip_smoke and not any(name in DESKTOP or (args.native and name == "daemon") for name in names):
    print("Native desktop suites were not selected; use --native to run them.")
