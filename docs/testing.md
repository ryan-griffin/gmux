# Testing

Run commands from the repository root. The [README](../README.md#build-and-run)
lists build prerequisites. Bootstrap the pinned Ghostty library before the first
build, or set `GHOSTTY_PREFIX` to a build of the same source revision with the
[integration patches](native-library.md) applied.

The bootstrap uses the architecture's baseline CPU target so cached libraries
remain portable between machines. Ghostty's SIMD dispatch remains enabled.

```sh
./scripts/bootstrap-ghostty.sh
python3 scripts/check.py
```

The runner checks formatting, Rust tests, Clippy, builds, linkage, and headless
smoke suites. Add `--headless` to build and test the protocol, platform support,
daemon, client library, and CLI packages, without GTK, libadwaita, GLib, or `glib-compile-resources`.
Add `--native` to include desktop suites, each in its own private Wayland session.
`--headless` and `--native` cannot be combined.

Each step prints one line with its result, elapsed time, and log in
`artifacts/check/`. A failed step also prints its full output and the command to
rerun it. A failed Rust step ends the run. Smoke suites all run even when some
fail, and the summary repeats the failures. Add `--verbose` to show all output as
it is written. Steps that stay quiet for 30 seconds are listed as still running.

After making changes, check only what they affect:

```sh
python3 scripts/check.py --changed
python3 scripts/check.py --changed --native
```

Check execution and the client library without a toolkit:

```sh
cargo test --locked -p gmux-protocol -p gmux-platform -p gmux-daemon -p gmux-client --lib
cargo clippy --locked -p gmux-protocol -p gmux-platform -p gmux-daemon -p gmux-client --all-targets
```

Test the protocol and client without Ghostty or a C compiler:

```sh
cargo test --locked -p gmux-protocol -p gmux-platform -p gmux-client
```

Search matching, index, and storage-admission tests belong to the daemon:

```sh
cargo test --locked -p gmux-daemon search::
```

Protocol Find values and codec tests remain in `gmux-protocol`. See the
[dense-search storage benchmark](resource-budgets.md#retained-views-and-searches)
for retained-capacity measurements.

All workspace packages inherit the lint policy in the root `Cargo.toml`.
Compiler warnings fail normal checks, builds, and tests. Clippy warnings fail
when running `cargo clippy`; normal builds do not run Clippy.

## Run a development build

```sh
./scripts/run.sh --isolated
```

This runs the checkout's build beside an installed Gmux without touching its
daemon, windows, or saved state. Each checkout keeps its own settings and layout in
`artifacts/isolated/`, and starts with the local daemon enabled. The script prints
the environment for controlling the instance with `gmux` and `gmux-gtk`.
Running it again activates the same instance; add `--new-window` for another window.
After a rebuild, it waits for the older instance to exit. Once the
app exits, the script stops the daemon too. Programs in its panes inherit
the private `XDG_CONFIG_HOME`, so they do not read settings from `~/.config`.

`GMUX_APP_ID` overrides the application ID that keeps the two apps separate.

## Drive Gmux on a private desktop

`scripts/desktop.py` runs this checkout's Gmux in an invisible Wayland session and
controls it from separate shell commands. It needs the [native prerequisites](#native-prerequisites).

```sh
scripts/desktop.py start --size 900x700 --appearance dark
scripts/desktop.py inspect
scripts/desktop.py click --name "Main Menu"
scripts/desktop.py click --name Preferences
scripts/desktop.py screenshot artifacts/desktop/preferences.png
scripts/desktop.py key escape
scripts/desktop.py click 600 400
scripts/desktop.py type "echo hello"
scripts/desktop.py key enter
scripts/desktop.py exec gmux read
scripts/desktop.py stop
```

There are also `move`, `drag`, `scroll`, and `status`; add `--help` for options.
`start` builds first and opens one tab. Running it again keeps a desktop of the same
build, options, and graphics settings, and otherwise replaces it with a fresh one.
`exec` runs any command in the desktop's environment, where `gmux` and `gmux-gtk`
are this checkout's.

`inspect` lists the active window's accessible elements as role, name, `@x,y`, size,
and state. An element is `covered` when a click at its center would not reach it, and
clicking it by name is refused. The window fills the desktop, so these are also screenshot coordinates.
After it is resized or restored, positions are relative to the window and clicking by
name is refused until `super+up` maximizes it again. GTK's own accessible positions
omit padding, so the script preloads `scripts/desktop-bounds.c` into Gmux to correct them.

Each checkout has its own desktop, with a private compositor, D-Bus, clipboard,
settings, and home under `/tmp`. The caller's environment does not reach it, apart
from `PATH` and build and graphics-driver settings. Programs can still open files by
absolute path. The desktop ends with `stop`, when Gmux exits, or after an hour unused
(`--idle-minutes`), and removes its processes and files. The log is
`artifacts/desktop/desktop.log`.

## Select checks

```sh
python3 scripts/check.py --list
python3 scripts/check.py --only daemon scrollback
python3 scripts/check.py --headless --only progress
python3 scripts/check.py --native --only progress-ui
python3 scripts/check.py --native --skip-build --only renderer multi-window
python3 scripts/check.py --changed --list
python3 scripts/check.py --changed HEAD~2
```

`--only` selects suites by filename without `-smoke-test.py`; use `smoke` for
`smoke-test.py`. Desktop suites require `--native`.

`--changed` compares committed, staged, unstaged, and untracked files with the
merge base of `origin/main`, or of the base you name. It prints which suites it
chose and why. The rules are in `scripts/check_suites.py`: a changed suite selects
itself, a support script selects the suites that use it, and a path without a rule
selects every suite. Documentation selects none. Rust checks still run. Without
`--native`, the summary names the affected desktop checks and the command to run
them. Add `--list` to see the selection without running it. `--changed` works with
`--native`, `--headless`, and `--skip-build`, but not with `--only` or `--skip-smoke`.

`--skip-build` skips Rust checks and reuses executable paths recorded by the
previous runner build in `artifacts/cargo-build.jsonl`, or
`artifacts/cargo-build-headless.jsonl` for `--headless`. Use the same `--headless`
setting as that build. Rebuild after source or build-configuration changes.
Running a smoke script directly builds its executables through Cargo unless
given explicit binary paths.

Suites run in parallel, up to four at once depending on the CPU count and
available memory. Set `--jobs` to change that. Suites with tight memory, CPU, or
latency limits run alone afterward. Other suites may record timings while sharing
the machine; use `--jobs 1` to compare those.

`--skip-smoke` runs Rust, build, and linkage checks without smoke suites.

The `shell` suite requires Bash and Zsh. The Wayland fixture uses a US keymap, so
only engine tests cover other layouts, `Refresh`, and the browser `Stop` key.
Desktops with system key grabs may not deliver every key that the fixture does.

## Execution snapshot benchmark

Measure the daemon's snapshot projection and retained packet storage without PTYs
or GTK:

```sh
cargo run --locked --release -p gmux-daemon --example execution-benchmark
```

The benchmark clones 0, 1, 8, and 32 four-pane tabs, with and without saved
checkpoint references. It reports allocation calls, requested bytes, construction
and destruction latency, wire size, and retained source/decoded packet estimates.
Each case uses 10,000 iterations. Snapshot allocations depend only on topology.
The daemon stores checkpoint filenames in `execution.json` and ID reservations
in `daemon-id.json`.
Latency excludes serialization, transport I/O, and client reconciliation.

## Native prerequisites

The native suites need PyGObject and these installed components:

- A C compiler, `dbus-run-session`, Mutter with headless Wayland support, PipeWire, and
  WirePlumber 0.5+.
- GStreamer with `pipewiresrc` and `videoconvert`, and introspection data for
  GStreamer, GstVideo, GDK 4, and AT-SPI 2.
- The AT-SPI accessibility bus and registry service files.
- `gtk4-rendernode-tool` for rendering checks.
- A monospace font, and fonts with emoji, CJK, Arabic, and Powerline glyphs.
  Boxes drawn for missing glyphs fail pixel comparisons.

The fixture starts a 1280 × 960 headless Mutter monitor with XWayland disabled.
D-Bus, settings, sockets, shells, and capture services are private. Input stays
inside this session. The fixture uses Mutter's private RemoteDesktop and ScreenCast
interfaces, so a Mutter update may require fixture changes. It also preloads
`scripts/compositor-modifiers.c` into Mutter, which can otherwise send a click without
its held modifiers. Compositor and D-Bus
logs are in `artifacts/`, named after the suite's script with `-wayland.log` and
`-session.log` endings.

Use `GSK_RENDERER=vulkan`, `gl`, or `cairo` to select a rendering backend.
Set `GMUX_TEST_REFRESH_RATE=144` to exercise the native suites on a 144 Hz
virtual monitor; the default is 60 Hz.

The `desktop` suite covers `scripts/desktop.py` and replaces this checkout's running
private desktop.

## CI and failures

GitHub Actions uses the Fedora container pinned in `.github/workflows/check.yml`
and the development Rust toolchain from `rust-toolchain.toml`. These jobs run in
parallel:

- **Rust** checks the headless packages, then the full workspace, and verifies
  that both builds produce the same daemon artifact. It alone saves the caches.
- **Headless suites** build the headless binaries and run a share of the headless
  smoke suites each.
- **Native suites** build the desktop binaries and run a share of the desktop
  suites each, plus the `daemon` suite's desktop checks. Each suite gets its own
  compositor, and a failure does not stop the others. These render in software.

The **Headless** check, which `main` requires, passes only when all of these jobs
succeed, including the native ones. After a random failure, rerun the failed job.

`ci/suites.py` divides the suites in `scripts/check_suites.py` by their approximate
CI durations, so new suites are included automatically.

To run the same steps in a local Fedora container:

```sh
bash ci/install-deps.sh
bash ci/check.sh                 # Rust checks and every headless suite
bash ci/install-deps.sh --native
bash ci/check.sh native          # Every desktop suite
```

`ci/check.sh rust` and `ci/check.sh headless 1/2` run a single job's part. Each
job uploads its `artifacts/` directory, including the logs of every step.

Logs, screenshots, and renderer reports go under the Git-ignored `artifacts/`
directory. The default deadlines are 1200 seconds per Cargo step and 300 seconds
per smoke suite; change them with `--build-timeout` and `--smoke-timeout`.
Ctrl+C, SIGTERM, and SIGHUP stop running suites and their daemons.

### Measure how often desktop suites fail

The **Repeat native suites** workflow repeats desktop suites in the environment of
the native jobs. Start it from the Actions page, or with:

```sh
gh workflow run repeat-native.yml --ref my-branch                    # Every suite, 100 times
gh workflow run repeat-native.yml -f suites="multi-window smoke" -f runs=50
```

It accepts 1 to 200 runs, spread over at most ten jobs. Each job builds once, then
runs one suite at a time. A hundred runs of every suite take about two
hours. Requests run one at a time across all branches: a second one waits, and a third
replaces the waiting one.

The run's summary lists each suite's failures, failure rate, and distinct messages,
and names the artifact and directory with the logs of each failure. Messages from the
same place that differ only in numbers or temporary paths are counted together. If no
run fails out of 100, the failure rate is probably below 3%.

The workflow is a measurement, not a check, so suite failures leave it green. It turns
red when the request is invalid or when runs are missing because a job failed or ran
out of time. Missing runs never count as passes. Do not make it a required check.

## Synchronized-output cache benchmark

The native benchmark replays a 160 × 48 colored Unicode terminal with visible
and previously visited hidden views. It checks complete frames during holds and
updated frames after release. Build it with:

```sh
ghostty_prefix=${GHOSTTY_PREFIX:-"$PWD/.deps/ghostty"}
mkdir -p artifacts
cc -O2 -std=c11 -DGMUX_VERSION='"benchmark"' -I"$ghostty_prefix/include" \
  scripts/sync-output-benchmark.c src/ghostty_bridge.c \
  -L"$ghostty_prefix/lib" -Wl,-rpath,"$ghostty_prefix/lib" \
  -Wl,--wrap=ghostty_render_state_new -lghostty-vt -o artifacts/sync-output-benchmark
artifacts/sync-output-benchmark 2 24 2000 0
artifacts/sync-output-benchmark 2 24 2000 1
```

Arguments select visible views, hidden views, iterations, and allocation counting.
Use counting off for process CPU measurements with the production allocator.
Counting on substitutes a render-state allocator and reports allocation calls,
requested bytes, and live bytes after warmup. These counts exclude terminal,
Rust, transport, and GTK allocations. This benchmark measures the native engine;
it does not measure complete daemon or desktop frame latency.
