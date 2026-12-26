# Testing

Run commands from the repository root. The [README](../README.md#build-and-run)
lists build prerequisites. Bootstrap the pinned Ghostty library before the first
build, or set `GHOSTTY_PREFIX` to a build of the same source revision with the
bundled integration patches applied:

- The [media-key patch](../scripts/patches/ghostty-media-keys.patch) supplies Kitty media/audio encoding.
- The [clipboard-read patch](../scripts/patches/ghostty-clipboard-reads.patch) supplies the owned deferred-read APIs.
- The [snapshot-state patch](../scripts/patches/ghostty-snapshot-state.patch) omits unfinished parser input and image transfers, prepares restored state for a fresh shell, and filters decoded text cells.
- The [glyph patch](../scripts/patches/ghostty-glyphs.patch) exposes pane-local Glyph Protocol outlines.
- The [Kitty limits patch](../scripts/patches/ghostty-kitty-limits.patch) bounds transfers and storage.
- The [Kitty animation patch](../scripts/patches/ghostty-kitty-animation.patch) limits animation ticks to visible images.
- The [Kitty geometry patch](../scripts/patches/ghostty-kitty-geometry.patch) preserves clipped footprints and supports per-viewport placement.
- The [zero-width patch](../scripts/patches/ghostty-zero-width-dirty.patch) redraws rows whose cells gain combining marks.
- The [default-color patch](../scripts/patches/ghostty-default-colors-dirty.patch) redraws the viewport when default colors or reverse video change.
- The [column-mode patch](../scripts/patches/ghostty-column-mode.patch) keeps DECCOLM from changing the grid width.

The bootstrap uses the architecture's baseline CPU target so cached libraries
remain portable between machines. Ghostty's SIMD dispatch remains enabled.

```sh
./scripts/bootstrap-ghostty.sh
python3 scripts/check.py
```

The runner checks formatting, Rust tests, Clippy, builds, linkage, and headless
smoke suites. Add `--headless` to build and test the protocol, platform support,
daemon, client library, and CLI packages, without GTK, libadwaita, GLib, or `glib-compile-resources`.
Add `--native` to include desktop suites in a private Wayland session.
`--headless` and `--native` cannot be combined.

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

Client lifecycle unit tests cover silent readiness timeouts, failed child exits,
cancellation with all blocking workers occupied, dropped acquisition futures,
child reaping, and completed async stop with one handshake. Offline stop succeeds
only before connecting; failed and canceled replies remain errors. The `serve` suite
checks simultaneous explicit starts and GTK acquisition races through the CLI,
detachment, log permissions, immediate stop/restart, and daemon-owned socket cleanup.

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

## Select checks

```sh
python3 scripts/check.py --list
python3 scripts/check.py --only daemon scrollback
python3 scripts/check.py --headless --only progress
python3 scripts/check.py --native --only progress-ui
python3 scripts/check.py --native --skip-build --only renderer multi-window
```

`--only` selects suites by filename without `-smoke-test.py`; use `smoke` for
`smoke-test.py`. Desktop suites require `--native`.

`--skip-build` skips Rust checks and reuses executable paths recorded by the
previous runner build in `artifacts/cargo-build.jsonl`, or
`artifacts/cargo-build-headless.jsonl` for `--headless`. Use the same `--headless`
setting as that build. Rebuild after source or build-configuration changes.
Running a smoke script directly builds its executables through Cargo unless
given explicit binary paths.

Headless suites run in parallel, up to four at once depending on the CPU count.
Set `--jobs` to change that, or `--jobs 1` to run them in order with live output.
Suites with tight memory, CPU, or latency limits run alone afterward, as do desktop
suites, which share one compositor. Other suites may record timings while sharing
the machine; use `--jobs 1` to compare those.

`--skip-smoke` runs Rust, build, and linkage checks without smoke suites.

The `hyperlinks` headless suite checks OSC 8 maps through the daemon, including
target-only packets, independent viewports, holds, reconnect and clear. It also
compiles a native ownership check for hold release, timeout and host clear.
The native `terminal-input` suite checks rectangular drag preview with paused and
delayed replies, Unicode and blank block copy, physical soft wraps, accessible
row ranges, mouse-tracking overrides, cached-history scrolling,
compositor-generated keyboard repeats, Kitty media/volume bytes, unsupported browser keys,
event negotiation, legacy typing, modifiers, composition, shortcuts, and
key tracking across pane and window focus changes. It also installs a private
test URI handler and checks hover, contextual copy and modifier-click against
delayed and held frames. It never launches a browser. The renderer suite checks
shared hover/OSC 22 pointer ownership alongside fractional alignment, retained
rows and cursor scheduling.

Engine tests check exact media/audio codes, modifier parameters, and negotiated
press/repeat/release behavior. The `remote` suite checks media events and silent
browser events through local and remote socket streams. Those checks bypass GTK;
the native `terminal-input` cases exercise compositor input through GDK and GTK
to the terminal program. Unsupported-key checks also observe the frontend's
requests, so a swallowed event cannot pass as a correctly silent key.
Native browser checks use the keysyms present in the fixture's keymap; `Refresh`
and browser `Stop` have engine coverage only. The private compositor delivering
a key does not imply that a desktop with system key grabs will deliver it.

The `text-blink` headless suite calls libghostty's style API directly to check
SGR 5/6 and 25/0. It also checks mixed wide/combining text through Unix and TCP
streams, synchronized-output holds, cached history, scrolling, reconnect and
screen lifetime. Renderer fixtures check hidden/shown pixels and row retention,
colored decorations, hover, selections, search and block/bar/underline cursors.
Native lifecycle fixtures check reduced-animation preferences, focus-independent
text, inactive windows, hidden/unrooted widgets and source removal on teardown.

`terminal-input` also checks focus-entry Num Lock after an external toggle,
active/inactive keypad input, native repeat/release, shifted punctuation and the
ISO extra key. Engine tests separately check international layout data and exact
negotiated encoder output. The Wayland fixture uses its default US keymap;
non-US layout cases currently have direct encoder/model coverage.

The `mutation` headless suite blocks execution writes to check live revision
publication through reads and streams, ordered command replies, responsive PTYs,
process exits during pending saves, warnings without rollback, abandoned callers,
Stop topology preservation, and SIGTERM during a command save. Daemon unit tests
cover submission failures, checkpoint retry after a failed commit, and
successful commits with checkpoint warnings. Worker tests check
that automatic saves coalesce without crossing explicit writes. GTK connection
tests reject stale topology and metadata after newer stream snapshots.

The `scrollback-limits` headless suite checks saved policy and restart, complete
request validation before mutation, blocked and failed saves, successive partial
updates while saving, new and existing panes, and immediate local/remote cache updates with queued replies. Engine tests
cover Unicode/style history, linear and rectangular selections, Find restarts,
prompt/output anchors, independent viewports, alternate screens, pruning during
synchronized-output holds, and byte/line zero semantics. Client tests exercise cache predictions and rebasing
through delayed replies and pruning, and verify that wire-valid supplemental rows
can exceed local retention without exceeding its memory budget. Decoded-packet
session tests check that overlapping supplemental rows cannot replace the
authoritative viewport or break subsequent row shifts when retention is disabled.
Protocol tests check row and encoded-byte reservations before reading cells, and
fragmented
blocking/async reads with supplemental long graphemes and following packets.
The maximum-grapheme grid plus the wire-limit history window also passes client
queue admission. Daemon tests cover prefetch windows across supported dimensions
and engine extraction at the wire boundary.

Engine retention tests exercise scroll-clear cursor migration with zero and small
byte/line limits, bold RGB text, OSC 8, and both explicit and shell-prompt clears.
They also check one-row line-limit pruning after reflow and restoration of
link-heavy history within the original byte limit. Checkpoint tests cover
native state and colors across reflow, compact styled grids, parser isolation,
bounded capture, and rejection of damaged records. The `scrollback` suite
checks both screen buffers, preserved links and palette overrides, the fresh
PTY size and shell input, durable Stop and SIGTERM, and per-pane failure
isolation. Destructive-erasure shell fixtures put non-prompt text on the bottom row so ED 2 discards the active screen;
prompt-preserving clears separately verify that captured output survives. Native
coordinate fixtures erase history after ED 2 so its prompt-preserving behavior
cannot shift their absolute row-zero assertions. The shell suite runs
Bash/Zsh directory-reporting fixtures in new sessions without a controlling TTY.
It captures all output and checks backslashes, raw controls, hostnames, and Unicode
in both C and UTF-8 locales, alongside the existing startup and user-hook tests.

The `compression` headless suite checks attached and detached multi-pane
compression, input during incremental work, transparent history access, and
deadline removal after completion and pane teardown. It observes idle periods
longer than the five-second compression delay without sending daemon requests.
See [performance measurements](performance.md#idle-scrollback-compression) for
release-build comparisons and larger retained-history workloads.

The `clipboard` headless suite checks exact DA1, DA2, and DA3 replies on real PTYs.
It checks DA1 clipboard detection without a frontend and with visible and hidden
panes on local and remote streams. ENQ, title and checksum queries, and
unrecognized OSC/APC sequences must be silent. The suite also checks OSC 52,
iTerm2 Copy and atomic Kitty writes through both transports, recipient focus and
visibility, explicit copy ordering, decoded size limits, detach/reconnect without
replay, and bounded output when a frontend stops
reading. Binary cases preserve actual PNG bytes with NUL, HTML/plain alternatives,
empty values, clear, unsupported/oversized whole-request rejection and expanded
alias budgets. It also compiles the native normalized-request policy and reply check.
Rich-copy cases compare independently parsed HTML with plain text over both
transports, including colors, escapes, long graphemes, soft wraps, page boundaries,
rectangles, blank padding, and bounded styled expansion. A daemon queue test
checks rich-offer admission and rejection rollback without losing prior offers
or a following clear event. The `shell` suite also
checks rich command-output requests and the CLI.
The native `terminal-input` suite reads both MIME representations from actual
GTK clipboard offers, checks Unicode OSC 52 writes, and pastes primary selection
in the private Wayland session. `multi-window` verifies each window's selection.
These reads outlive the transient daemon packet and exercise provider ownership.
The `clipboard-ui` suite uses the same native Wayland fixture to read exact PNG,
HTML and plain bytes from local and remote GTK offers. It checks atomic rejection,
no invented text, empty versus clear, and command-output copy with RGB color and
bold text.

The `clipboard-read` headless suite exercises real PTYs over local and remote
frontend streams. It checks asynchronous ordering, 4 MiB binary results,
continued service to another pane, one-use paste grants, metadata exemptions,
destination and generation boundaries, detach, and partial-transfer deadlines.
Engine tests also check that partial requests, deferred response bytes, and paste
grants never enter history checkpoints. `scripts/clipboard-read-check.c` compares
native synchronous and stepped encoding at base64 and packet boundaries, checks
deferred request/reply ownership and stale IDs, and counts native allocations
through teardown. It also bounds storage for skewed MIME sizes and repeated
requested entries. The
`clipboard-read-ui` suite uses native Wayland and AT-SPI to approve and deny real
GTK requests. It observes clipboard transfer signals to verify no content is
requested before consent, checks binary HTML without rendering it, and exercises
local and remote genuine-paste authorization. Split-pane cases check that deliberate
ordinary and Kitty pastes supersede unanswered consent in another pane without
reading data for the cancelled request. Its `clipboard-banner-check`
compares banner measurement and placement against the installed `AdwBanner`
with one visible action, then checks the two-action adaptation, both text
directions, larger fonts, keyboard focus, and cleanup after hiding.

The `shell` headless suite requires Bash and Zsh. It checks real login startup,
existing prompt/preexec hooks, scalar and array `PROMPT_COMMAND`, disabled Bash
history, relative resource paths, repeated sourcing, multiline input, builtin busy
state, exit codes, frontend reconnect, fresh-shell restoration, independent prompt
navigation and output copy, partial
markers, alternate screens, reset, and foreground-process fallback. Engine tests
cover reflow, pruning, anchor limits, command identity across active-area reuse,
and metadata reads during idle compression.

The `program-status` headless suite covers OSC 7501 ownership, local/remote
metadata, reconnect, shared acknowledgement, process exit with background PTY
holders while detached, record bounds,
coalescing, hidden-pane extraction and input responsiveness. Engine tests exercise
the pinned native callback, detection reply, every report split including its OSC
introducer, replacement, inheritance, clearing,
eviction, reset/screen lifetime and fresh-shell restoration. The native
`program-status-ui` suite checks sidebar status and metadata attribution, both
protocols feeding one progress bar and icon, combined unread badges, independent
alert acknowledgement, plain accessible labels, unobstructed terminal text,
hidden tabs, reconnect and shared windows. Its widget fixtures check unknown progress values, mapped-only animation,
viewport allocation and stable sidebar title positions at normal/large fonts and
both text directions.

The native `terminal-feedback` suite exercises real daemon command failures,
plain-text toasts and their Details dialogs, duplicate suppression, expiry, and
unchanged terminal allocation. It also checks one connection banner across split
panes, tab switching, input during disconnection, Manage Connections, and recovery
with Find open. Find and the banner remain separate rows. Closing Find leaves
the banner visible, and recovery removes the banner without closing Find.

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

- `dbus-run-session`, Mutter with headless Wayland support, PipeWire, and
  WirePlumber 0.5+.
- GStreamer with `pipewiresrc` and `videoconvert`, and introspection data for
  GStreamer, GstVideo, GDK 4, and AT-SPI 2.
- The AT-SPI accessibility bus and registry service files.
- `gtk4-rendernode-tool` for rendering checks.

The fixture starts a 1280 × 960 headless Mutter monitor with XWayland disabled.
D-Bus, settings, sockets, shells, and capture services are private. Input stays
inside this session. It uses Mutter's private RemoteDesktop and ScreenCast
interfaces, so a Mutter update may require fixture changes.

Use `GSK_RENDERER=vulkan`, `gl`, or `cairo` to select a rendering backend.
Set `GMUX_TEST_REFRESH_RATE=144` to exercise the native suites on a 144 Hz
virtual monitor; the default is 60 Hz.

## CI and failures

GitHub Actions uses the Fedora container pinned in `.github/workflows/check.yml`
and the development Rust toolchain from `rust-toolchain.toml`. CI runs the
headless smoke suites once, then checks the full workspace and verifies that its
daemon artifact matches the headless build. It does not run native desktop suites.
`ci/install-deps.sh` and `ci/check.sh` provide the same steps for a container run.

Logs, screenshots, and renderer reports go under the Git-ignored `artifacts/`
directory. The runner stops at the first failure. Its default deadlines are
1200 seconds per Cargo command and 300 seconds per smoke suite; change them with
`--build-timeout` and `--smoke-timeout`.

## Synchronized-output cache benchmark

The native benchmark replays a 160 × 48 colored Unicode terminal with visible
and previously visited hidden views. It checks complete frames during holds and
updated frames after release. Build both revisions with the same compiler flags
and Ghostty library:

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

The `frontend-input` suite also keeps forty synchronized-output holds active to
check that deferred PTYs drain their ready queue and return to timed waits.
Scheduling unit checks cover fair deferred IDs and frontend passes, dirty changes
arriving during a pass, ordered viewport shifts and clipboard effects across
packet budgets, continuation wakeups, and a yielded process-exit drain with no
kernel readiness. GTK dispatcher checks share one budget across queued windows.

The headless `remote-transport` suite checks TCP operation while both Unix socket
paths are unavailable, pipelined Attach and compressed command ordering through half-close,
and shared Unix/TCP frontend admission and teardown. Network unit tests cover
setup deadlines, binary read-ahead, cancellation before command execution,
ordered control completions, and listener rollback.
