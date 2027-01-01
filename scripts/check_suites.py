"""Smoke suites and the changed paths that select them."""
from fnmatch import fnmatchcase
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parent.parent

# The runner starts suites in this order. Keep long ones first so none is left running alone.
DESKTOP = ["remotes-ui", "local-execution", "remote-window", "terminal-input", "clipboard-read-ui",
           "terminal-feedback", "progress-ui", "multi-window", "held-input", "input-method", "closing", "renderer",
           "visibility-ui", "program-status-ui", "desktop", "smoke", "clipboard-ui", "notifications"]
HEADLESS = ["graphics", "clipboard-read", "hyperlinks", "scrollback", "shell", "wait", "pane-command", "multi-client",
            "scrollback-limits", "ownership", "remote", "directories", "graphics-local", "mutation", "text-blink", "glyphs", "grapheme",
            "remote-transport", "visibility", "serve", "daemon", "git", "frontend-input", "daemon-resource",
            "compression", "progress", "clipboard", "program-status"]
ALL = DESKTOP + HEADLESS
# These fail when CPU, memory, or latency exceeds tight limits, so other suites
# must not run beside them. Suites that only record timings can share the machine.
EXCLUSIVE = {"serve", "daemon", "git", "frontend-input", "daemon-resource", "compression", "progress",
             "clipboard", "program-status"}
# With --native, these headless suites also check the desktop app.
NATIVE_CHECKS = {*DESKTOP, "daemon"}

NONE = []
GTK = [*DESKTOP, "daemon"]
# The first matching rule applies to a changed path. A path that matches none selects every
# suite, including daemon code and shell integration, which every pane uses. List only paths
# that cannot affect other suites. "*" also matches "/".
RULES = [
    ("documentation", NONE, ["*.md", "docs/*", "LICENSE", "*/COPYING*"]),
    ("CI and install scripts, which no suite runs", NONE,
     [".github/*", "ci/*", ".gitignore", "scripts/install.sh", "scripts/run.sh"]),
    ("Rust tests, which cargo test runs", NONE,
     ["*/tests.rs", "*_tests.rs", "src/*/tests/*", "src/test_support.rs"]),
    ("renderer checks", ["renderer"], ["crates/gtk/examples/renderer-*.rs"]),
    ("desktop app", GTK, ["crates/gtk/src/*", "crates/gtk/examples/*", "crates/gtk/tests/*", "data/*.css",
                          "data/*.svg", "data/dev.gmux.*", "data/gmux.gresource.xml"]),
    ("Wayland sessions", GTK, ["scripts/wayland_test_support.py"]),
]
# These affect every suite, including through builds, whichever suites name them.
SHARED_SCRIPTS = ("check", "cargo_", "bootstrap-", "patches/")


def suite_file(name):
    return ROOT / "scripts" / ("smoke-test.py" if name == "smoke" else f"{name}-smoke-test.py")


def script_users(name):
    """Return suites that name a script or fixture, directly or through other scripts."""
    # The runner names scripts without using them.
    sources = {file.name: file.read_text() for file in (ROOT / "scripts").glob("*.py")
               if not file.name.startswith(SHARED_SCRIPTS)}
    users, pending = set(), [Path(name).name]
    while pending:
        current = pending.pop()
        stem, suffix = map(re.escape, os.path.splitext(current))
        # Suites import modules, and name C sources with or without the suffix.
        uses = {r"\.py": rf"^\s*(from|import) {stem}\b|\b{stem}\.py\b",
                r"\.c": rf"""["'/]{stem}(\.c)?["']"""}.get(suffix, rf"\b{stem}{suffix}\b")
        for file, source in sources.items():
            if file not in users and file != current and re.search(uses, source, re.MULTILINE):
                users.add(file)
                pending.append(file)
    return [suite for suite in ALL if suite_file(suite).name in users]


def suites_for(path):
    """Return the reason and suites for one changed path."""
    for suite in ALL:
        if path == f"scripts/{suite_file(suite).name}":
            return "changed suites", [suite]
    for reason, suites, patterns in RULES:
        if any(fnmatchcase(path, pattern) for pattern in patterns):
            return reason, suites
    folder, _, name = path.partition("/")
    if folder == "scripts" and not name.startswith(SHARED_SCRIPTS):
        if users := script_users(name):
            return f"used by suites: {name}", users
        if "-benchmark." in name:
            return "benchmarks, which no suite runs", NONE
    return "shared or unknown paths", ALL


def changed_paths(base):
    """Return the merge base and the committed, staged, unstaged, and untracked changes since it."""
    def git(*arguments):
        result = subprocess.run(["git", *arguments], cwd=ROOT, capture_output=True, text=True, errors="replace")
        if result.returncode:
            raise SystemExit(f"Cannot compare with {base}: {result.stderr.strip()}\n"
                             "Fetch it, or choose another base with --changed BASE.")
        return result.stdout

    start = git("merge-base", base, "HEAD").strip()
    diff = ["diff", "--name-only", "--no-renames", "-z", start]
    # A staged edit can be undone in the working tree, so compare both.
    listed = git(*diff, "--") + git(*diff, "--cached", "--") + git("ls-files", "--others", "--exclude-standard", "-z")
    return start, sorted(set(listed.split("\0")) - {""})


def group_changes(paths):
    """Return the suites and paths for each reason to run suites, or not to."""
    groups = {}
    for path in paths:
        reason, suites = suites_for(path)
        selected, members = groups.setdefault(reason, (set(), []))
        selected.update(suites)
        members.append(path)
    return groups


def select_changed(base):
    """Choose suites for the changes since a base, explaining each choice."""
    start, paths = changed_paths(base)
    print(f"Files changed since {base} ({start[:8]}): {len(paths)}")
    groups = group_changes(paths)
    for reason, (suites, members) in groups.items():
        chosen = "all suites" if suites == set(ALL) else ", ".join(sorted(suites)) or "no suites"
        more = f", and {len(members) - 5} more" if len(members) > 5 else ""
        print(f"  {reason}: {', '.join(members[:5])}{more}\n    -> {chosen}")
    selected = {suite for suites, _ in groups.values() for suite in suites}
    if not selected:
        print("These changes affect no smoke suites." if paths else "There are no changes to select smoke suites for.")
    return [suite for suite in ALL if suite in selected]
