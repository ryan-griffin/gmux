#!/usr/bin/env bash
# Run CI checks in the Fedora container prepared by ci/install-deps.sh.
#   ci/check.sh                    Rust checks, then every headless smoke suite
#   ci/check.sh rust               Runner, Rust, dependency, linkage, and daemon artifact checks
#   ci/check.sh headless [1/2]     Headless smoke suites, or one shard of them
#   ci/check.sh native [1/3]       Desktop smoke suites, or one shard of them;
#                                  needs ci/install-deps.sh --native
#   ci/check.sh repeat 1/10        One job's share of the runs that ci/repeat.py describes
set -euo pipefail
cd "$(dirname "$0")/.."
mode="${1:-all}" shard="${2:-1/1}"
case "$mode" in
    all | rust | headless | native | repeat) ;;
    *) echo "Unknown check: $mode. Use rust, headless, native, or repeat." >&2; exit 2 ;;
esac
mkdir -p artifacts
exec > >(tee artifacts/ci.log) 2>&1
export CARGO_HOME="${CARGO_HOME:-$PWD/.ci-cache/cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$PWD/.ci-cache/rustup}"
export PATH="$CARGO_HOME/bin:$PATH"
# Fedora packages the installer; it creates Cargo's proxies without a curl pipe.
if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
    rustup-init -y --no-modify-path --default-toolchain none
fi

# Use the checked-in development toolchain unless explicitly overridden.
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-$(python3 -c 'import tomllib; print(tomllib.load(open("rust-toolchain.toml", "rb"))["toolchain"]["channel"])')}"
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rustfmt --component clippy
rustc --version
cargo --version
# CI always validates this checkout's newly bootstrapped library.
export GHOSTTY_PREFIX="$PWD/.deps/ghostty"
export LD_LIBRARY_PATH="$GHOSTTY_PREFIX/lib"
python3 - <<'PY'
import runpy
pins = runpy.run_path("scripts/bootstrap-ghostty.py")
print(f"libghostty-vt {pins['VERSION']} ({pins['REVISION']}); Zig {pins['ZIG_VERSION']}")
PY
./scripts/bootstrap-ghostty.sh --no-cache

check_rust() {
    python3 ci/repeat_test.py
    python3 scripts/check.py --headless --skip-smoke
    python3 - <<'PY'
import hashlib
from pathlib import Path
import sys
sys.path.insert(0, "scripts")
from cargo_build import compiler_artifacts
artifacts = compiler_artifacts(Path("artifacts/cargo-build-headless.jsonl").read_text())
daemon = Path(artifacts["debug/bin/gmux"])
Path("artifacts/daemon-headless.sha256").write_text(hashlib.sha256(daemon.read_bytes()).hexdigest())
PY
    # The smoke suites run the headless daemon. Check that the full workspace, with
    # its GTK linkage, builds the same one.
    python3 scripts/check.py --skip-smoke
    python3 - <<'PY'
from pathlib import Path
import hashlib
import json
import os
import subprocess
import sys
sys.path.insert(0, "scripts")
from cargo_build import compiler_artifacts
from cargo_test_support import ARTIFACT_ENV, cargo_binary
os.environ[ARTIFACT_ENV] = json.dumps(compiler_artifacts(Path("artifacts/cargo-build.jsonl").read_text()))
for name in ("gmux-gtk", "gmux"):
    binary = cargo_binary(name)
    print(f"Built binary: {binary}", flush=True)
    linkage = subprocess.check_output(["ldd", str(binary)], text=True)
    print(linkage)
    ghostty = [line for line in linkage.splitlines() if "libghostty-vt.so" in line]
    # Terminal parsing lives in the daemon; the frontend may not link Ghostty.
    if name == "gmux":
        assert len(ghostty) == 1, "The daemon must link the bootstrapped Ghostty library"
        assert hashlib.sha256(binary.read_bytes()).hexdigest() == Path("artifacts/daemon-headless.sha256").read_text(), \
            "Headless and desktop builds must ship the same daemon artifact"
    else:
        assert not ghostty, "GTK must run without the native execution library"
    for library in ghostty:
        assert str(Path(".deps/ghostty/lib").resolve()) + "/" in library, library
PY
}

# Run a share of the suites after building what they use, without the Rust checks.
check_headless() {
    python3 scripts/cargo_build.py --headless --examples --log artifacts/cargo-build-headless.jsonl
    # shellcheck disable=SC2046 # Suite names are separate arguments.
    python3 scripts/check.py --headless --skip-build --only $(python3 ci/suites.py headless "$shard")
}

build_native() {
    python3 scripts/cargo_build.py --examples --log artifacts/cargo-build.jsonl
}

# Software rendering makes the longest suites slower than the default deadline allows.
native_suites=(python3 scripts/check.py --native --skip-build --smoke-timeout 900 --only)

check_native() {
    build_native
    # shellcheck disable=SC2046
    "${native_suites[@]}" $(python3 ci/suites.py native "$shard")
}

check_repeat() {
    build_native
    python3 ci/repeat.py run "$shard" "${native_suites[@]}"
}

case "$mode" in
    all) check_rust; check_headless ;;
    *) "check_$mode" ;;
esac
