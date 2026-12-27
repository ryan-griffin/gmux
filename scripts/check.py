#!/usr/bin/env python3
"""Run Rust checks and smoke suites, printing one line for each that passes."""
import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time

from cargo_build import compiler_artifacts
from cargo_test_support import ARTIFACT_ENV, cargo_binary
from check_steps import LOGS, ROOT, Runner, Step, signals_stop_steps
from check_suites import ALL, DESKTOP, EXCLUSIVE, HEADLESS, NATIVE_CHECKS, select_changed, suite_file

CHECK = "python3 scripts/check.py"
# Desktop suites peak near 400 MiB with their compositor, app, and daemons. Leave room for growth.
SUITE_MEMORY_KIB = 1024 * 1024


def default_jobs():
    memory = dict(line.split(":", 1) for line in Path("/proc/meminfo").read_text().splitlines())
    available = int(memory["MemAvailable"].split()[0])
    return max(1, min(4, (os.cpu_count() or 1) // 4, available // SUITE_MEMORY_KIB))


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native", action="store_true",
                        help="Include desktop suites, each in a private Wayland session")
    parser.add_argument("--headless", action="store_true", help="Check the GTK-free daemon and CLI build")
    parser.add_argument("--skip-build", action="store_true", help="Skip Rust checks and reuse the previous build")
    parser.add_argument("--skip-smoke", action="store_true",
                        help="Run Rust, build, and linkage checks without smoke suites")
    parser.add_argument("--only", nargs="+", metavar="SUITE", help="Run these suites; see --list")
    parser.add_argument("--changed", nargs="?", const="origin/main", metavar="BASE",
                        help="Run suites affected by changes since the merge base with BASE (default: origin/main)")
    parser.add_argument("--list", action="store_true",
                        help="List suites, or those --changed selects, without running anything")
    parser.add_argument("--verbose", action="store_true", help="Show the output of every step as it runs")
    parser.add_argument("--build-timeout", type=int, default=1200,
                        help="Deadline in seconds for each Cargo step (default: 1200)")
    parser.add_argument("--smoke-timeout", type=int, default=300,
                        help="Deadline in seconds for each smoke suite (default: 300)")
    parser.add_argument("--jobs", type=int, default=default_jobs(),
                        help="Smoke suites to run at once (default: %(default)s with this machine's CPUs and free memory)")
    args = parser.parse_args()
    if args.build_timeout <= 0 or args.smoke_timeout <= 0:
        parser.error("Timeouts must be positive numbers of seconds.")
    if args.jobs <= 0:
        parser.error("--jobs must be a positive number.")
    if args.headless and args.native:
        parser.error("--headless excludes the GTK frontend and cannot be combined with --native.")
    if args.skip_smoke and (args.only or args.changed or args.native or args.skip_build):
        parser.error("--skip-smoke cannot be combined with --only, --changed, --native, or --skip-build.")
    if args.only and args.changed:
        parser.error("--only and --changed both choose suites; use one of them.")
    if unknown := [name for name in args.only or [] if name not in ALL]:
        parser.error("Unknown smoke tests: " + ", ".join(unknown) + ". Use --list for available tests.")
    if not args.native and any(name in DESKTOP for name in args.only or []):
        parser.error("Desktop smoke tests require --native.")
    if args.skip_build and not args.list and not build_log(args).is_file():
        parser.error("--skip-build needs a previous scripts/check.py build with the same --headless setting.")
    return args


def build_log(args):
    return ROOT / "artifacts" / ("cargo-build-headless.jsonl" if args.headless else "cargo-build.jsonl")


def suite_step(args, name):
    file = str(suite_file(name))
    command = [sys.executable, file]
    if args.native and name in ("smoke", "daemon"):
        # Other desktop suites start their own session.
        command = [sys.executable, str(ROOT / "scripts/wayland_test_support.py"), file, "--native"]
    if args.headless and name == "daemon":
        command.append("--headless")
    return Step(name, command, args.smoke_timeout, rerun_command(args, [name]))


def fail(message):
    # Keep the reason with the rest of the output, which callers often pipe.
    print(message, flush=True)
    sys.exit(1)


def rerun_command(args, names):
    options = [option for option, enabled in (("--native", args.native), ("--headless", args.headless)) if enabled]
    if args.smoke_timeout != 300:
        options += ["--smoke-timeout", str(args.smoke_timeout)]
    return " ".join([CHECK, *options, "--skip-build", "--only", *names])


def check_dependencies(args, headless_packages):
    def check(packages, forbidden):
        result = subprocess.run(["cargo", "tree", "--locked", *packages, "--edges", "normal,build", "--prefix", "none"],
                                cwd=ROOT, text=True, timeout=args.build_timeout, capture_output=True)
        if result.returncode:
            fail(f"FAIL cargo tree\n{result.stderr}")
        included = {line.split()[0] for line in result.stdout.splitlines() if line.strip()} & forbidden
        if included:
            fail(f"FAIL dependencies: {' '.join(packages)} includes {', '.join(sorted(included))}")

    execution_and_gui = {"gmux-daemon", "gtk4", "libadwaita", "portable-pty", "bindgen", "cc", "glib"}
    check(["-p", "gmux-client"], execution_and_gui)
    check(["-p", "gmux-platform"], execution_and_gui | {"gmux-client"})
    check(["-p", "gmux-protocol"], execution_and_gui | {"gmux-client", "gmux-platform", "libc", "directories"})
    check(["-p", "gmux-daemon"], {"gmux-client", "tokio", "tokio-util", "gtk4", "libadwaita", "glib"})
    if args.headless:
        check(headless_packages, {"gtk4", "gtk4-sys", "libadwaita", "libadwaita-sys", "glib", "glib-sys",
                                  "gobject-sys", "gio-sys"})


def check_rust(args, runner):
    """Check the runner, then check and build the workspace, stopping at the first failure."""
    packages = ["-p", "gmux-protocol", "-p", "gmux-platform", "-p", "gmux-daemon", "-p", "gmux-client", "-p", "gmux"]
    options = packages if args.headless else ["--workspace"]

    def run(name, command):
        if runner.run([Step(name, command, args.build_timeout, shlex.join(command))]):
            fail("Rust checks failed; later checks and smoke suites did not run.")

    run("check-test", ["python3", "scripts/check_test.py"])
    run("cargo-fmt", ["cargo", "fmt", "--all", "--check"])
    check_dependencies(args, packages)
    run("cargo-test", ["cargo", "test", "--locked", *options])
    run("cargo-clippy", ["cargo", "clippy", "--locked", "--all-targets", *options])
    run("cargo-build", ["python3", "scripts/cargo_build.py", "--examples", *(["--headless"] if args.headless else []),
                        "--log", str(build_log(args).relative_to(ROOT))])


def check_binaries(args):
    """The daemon must exclude GTK, and the desktop app must exclude the terminal engine."""
    linkage = subprocess.check_output(["ldd", str(cargo_binary("gmux"))], text=True)
    assert "not found" not in linkage, linkage
    assert not any(library in linkage for library in ("libgtk", "libadwaita", "libglib", "libgobject", "libgio")), linkage
    if not args.headless:
        client_linkage = subprocess.check_output(["ldd", str(cargo_binary("gmux-gtk"))], text=True)
        assert "libghostty" not in client_linkage, client_linkage
    help_text = subprocess.check_output([str(cargo_binary("gmux")), "--help"], text=True)
    assert all(command not in help_text for command in ("workspace", "screenshot", "focus", "move")), help_text


def check_suites(args, runner, names):
    """Run every suite and return the names of those that failed."""
    shared = [suite_step(args, name) for name in names if name not in EXCLUSIVE]
    alone = [suite_step(args, name) for name in names if name in EXCLUSIVE]
    return [step.name for step in runner.run(shared, args.jobs) + runner.run(alone)]


def describe_unselected(args, names):
    """Name desktop checks that this run leaves out."""
    if args.headless:
        print("The desktop app, including its Rust tests, was not checked; omit --headless to include it.")
    if args.native or args.only or args.skip_smoke:
        return
    if args.changed:
        if left_out := [name for name in names if name in NATIVE_CHECKS]:
            print("Desktop checks affected by these changes did not run. Run them with:\n"
                  f"  {CHECK} --native --only {' '.join(left_out)}")
    else:
        print("Native desktop suites were not selected; use --native to run them.")


def main():
    args = parse_arguments()
    # Never import an artifact selection or desktop session from a previous invocation.
    os.environ.pop(ARTIFACT_ENV, None)
    os.environ.pop("GMUX_WAYLAND_TEST", None)
    if args.list and not args.changed:
        for name in HEADLESS + DESKTOP:
            print(f"{name} ({'desktop' if name in DESKTOP else 'headless'})")
        return
    if args.changed:
        selected = select_changed(args.changed)
    else:
        selected = [] if args.skip_smoke else [name for name in ALL if name in (args.only or ALL)]
    names = [name for name in selected if args.native or name not in DESKTOP]
    if args.changed:
        print(f"Selected {len(names)} {'' if args.native else 'headless '}suites: {', '.join(names) or 'none'}")
    if args.list:
        describe_unselected(args, selected)
        return
    if any(name in NATIVE_CHECKS for name in names) and args.native:
        from wayland_test_support import require_session_commands
        require_session_commands()

    started = time.monotonic()
    runner = Runner(args.verbose)
    with signals_stop_steps():
        if not args.skip_build:
            check_rust(args, runner)
        os.environ[ARTIFACT_ENV] = json.dumps(compiler_artifacts(build_log(args).read_text()))
        check_binaries(args)
        failed = check_suites(args, runner, names)

    suites = f"{len(names) - len(failed)} of {len(names)} smoke suites passed" if names else "No smoke suites ran"
    print(f"\n{suites}, "
          f"{'Rust checks skipped' if args.skip_build else 'Rust checks passed'}, "
          f"in {time.monotonic() - started:.0f}s. Logs: {LOGS.relative_to(ROOT)}/")
    describe_unselected(args, selected)
    if failed:
        fail(f"Failed: {', '.join(failed)}\nRerun with: {rerun_command(args, failed)}")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        raise SystemExit("Interrupted.") from None
    except BrokenPipeError:
        # The reader, such as head, has gone. Skip the flush at exit, which would fail too.
        os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
        sys.exit(1)
