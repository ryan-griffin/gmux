# Performance measurements

Benchmarks write local reports under `artifacts/`, which Git ignores. Keep source
revisions and matching frontend/daemon binaries with reports when comparing
builds. Results depend on the compositor, driver, font, and machine.

## Event-loop scheduling

For headless scheduling comparisons, preserve the release `gmux` binary before
changing the scheduler. Run each build alone with the same workload:

```sh
python3 scripts/daemon-scheduling-benchmark.py --binary /path/to/release/gmux \
  --panes 128 --active 2 --clients 8 --shared-views \
  --batch-lines 1 --interval .02 --seconds 5 --samples 100 \
  --output artifacts/scheduling-sparse.json
python3 scripts/daemon-scheduling-benchmark.py --binary /path/to/release/gmux \
  --panes 8 --active 8 --clients 8 --interval 0 --seconds 5 --samples 100 \
  --output artifacts/scheduling-busy.json
```

Half the output readers use TCP and half Unix sockets. Separate Unix and TCP
probe views measure raw terminal echo; control probes use both transports.
Reports include owner-thread CPU, RSS, context switches, per-writer throughput,
reader progress, attached idle and detached idle. Context switches include
preemption and IPC; they are not exact wakeup counts. Latency includes Python,
socket handling, and view decoding, and excludes GTK and compositing. Writer
counters are sampled every 50 ms. The fixture uses disposable shells and state;
large topologies can exceed checkpoint admission during teardown.

Add `--profile` for owner-stage timings in a companion report. Without it, the
scheduling benchmark clears inherited `GMUX_OWNER_PROFILE` settings. For direct
daemon runs, set `GMUX_OWNER_PROFILE=/absolute/path/profile.json`. It writes
once at orderly shutdown, with calls, work units, total elapsed nanoseconds and
maximum call duration. Timings include preemption and nested scopes, so do not
sum them as CPU time. Readiness/deadline, PTY and compression units count topology
considered per turn; frame-plan units count session and frontend pane entries,
fan-out units count recipient/change pairs, and pane visits, snapshots and encodes
count operations. Next-update and input units count frontend entries. Use calls
and units to separate topology scans from active work. Profiling adds clock and
counter overhead, especially to short pane visits. Compare end-to-end release
runs with profiling disabled; the disabled hooks take no timestamps and allocate
no per-operation storage. No profiling fields enter the wire protocol or saved state.

Measure concurrent output and real input with a matching release frontend and
daemon. Use the same command against preserved baseline binaries, run one build
at a time, and interleave revisions when repeating the comparison:

```sh
python3 scripts/cargo_build.py --release gmux gmux-gtk
python3 scripts/performance-benchmark.py --binary target/release/gmux-gtk \
  --renderer gl --windows 4 --background-panes 9 \
  --batch-lines 100 --batch-interval .001 --seconds 3 --samples 200 \
  --output artifacts/scheduling.json
```

This creates twelve noisy PTYs and a raw-input probe, with four GTK windows and
four independent local stream connections on one GTK main thread. Each writer
sends colored Unicode rows until PTY backpressure slows it. Visible and hidden
scenarios move the probe between a four-pane tab and its own tab. Other windows
retain their local selections. The report includes input-to-composited-view
p95/p99, daemon Status and GTK renderer-info RPC p95, per-writer and aggregate
output throughput, process/main-thread CPU, RSS, and main-thread context switches.
Idle and detached samples check continuation cleanup. See the script's recorded
latency and resource methods for included costs.
On hybrid CPUs, `--daemon-cpu N --frontend-cpu M` pins those main threads to
separate chosen cores after writer creation. Existing writers and other threads
retain their normal affinity. Use the same choices for both builds.

The budgets are cooperative. Single packets, native snapshots, commands, GTK
presentation updates, readiness/deadline scans, frame planning and dirty-state
fan-out can exceed a slice. The RPC measurements are responsiveness proxies,
including worker and socket costs, rather than direct event-loop instrumentation.
PipeWire capture includes compositor/observer latency and excludes physical
display scanout. Three-second CPU/RSS samples include caches and allocator arenas.
The remote-window suite separately checks routing, stalls, reconnection and
independent window selections.

## Cell storage and transport

On x86-64, cells occupy 40 bytes before overflow text. Short text needs no
per-cell allocation, and unchanged overflow text reuses its allocation across
dirty-row rewrites. Retained packet size charges each cell's overflow allocation
even if other snapshots share it.
Native extraction and wire decoding handle empty and single-byte ASCII values
directly; other values pass through the UTF-8, NUL and byte-limit checks.
Cells travel as styled runs, so cost depends on how often the style changes.
Wide characters cost the most, because each alternates with a flagged spacer cell.

Measure both the daemon and the [scroll latency](#remote-scrolling) when changing
this representation. See [native grapheme limits](native-library.md#grapheme-storage)
and the [wire format](daemon-api.md) for admission bounds.

## Blinking text

Measure retained text phases separately from output and cursor changes:

```sh
cargo build --release --locked -p gmux-gtk --example renderer-benchmark
GTK_A11Y=none GSK_RENDERER=cairo target/release/examples/renderer-benchmark \
  --blink --frames 60 --cols 120 --rows 40 --output artifacts/text-blink-renderer
```

The renderer benchmark alternates visible and hidden phases over ASCII, Unicode,
fallback, ligatures and decorated cells, with no, one-cell, full-screen and
alternating-cell blink. Warmed phase changes assert zero rebuilt rows and zero
new glyph nodes. The shape cache remains unchanged. Rust allocation counters
measure scene preparation and exclude GTK/Pango/GSK allocations. Phase nodes
share glyphs and backgrounds instead of storing a second cell grid.

Visible blinking text wakes only the frontend. It sends no daemon snapshots or
rows, and hidden tabs and panes without blinking text run no blink timer.

## Keyboard input

Encoding a key makes no native key-object allocations, and looking up its layout
and lock state makes no Rust allocations. Consumed shortcuts bypass
layout translation, and Wayland translates base characters without allocating a
keymap entry list.

## Application clipboard writes

The whole payload travels as raw bytes. The source offer, reusable transport
buffer, and decoded offer each retain one payload copy.
GDK takes ownership of the decoded byte vectors without another payload copy;
actual plain text also needs a String provider.

The event queue retains one payload copy plus bounded MIME/vector metadata.
Size admission runs before UTF-8/NUL validation, so a full queue rejects a request
without scanning or copying its payload. Transport rejection leaves the queue
buffer's length and capacity unchanged. Clipboard delivery adds no polling timer.

The `clipboard` smoke suite records `artifacts/clipboard-stream-measurements.json`.
It sends 48 one-MiB rich writes at 5 ms intervals to a stopped reader, observes
the daemon detaching that recipient, and verifies a replacement receives no old
offers. It also reports input latency in another PTY during the flood, daemon RSS,
and idle CPU.

The native parser bounds Kitty MIME and alias counts separately from decoded
data. Repeated aliases update their targets in place, and the embedding callback
runs only at commit. See the [current clipboard limits](clipboard.md#application-writes).

## Program status

OSC 7501 callbacks update a session-owned set of at most 64 records directly.
There is no report queue. Unchanged reports update eviction order without string
allocation or metadata delivery. Changes to a record that leave the representative
unchanged also avoid allocating or publishing a summary. Live packets carry one
record. The complete set is serialized only for an explicit metadata request.
Status-only writes preserve viewport, search and compression activity tokens.

The full message remains in the sidebar tooltip and accessible description.
Persistent status rendering uses the sidebar icon and thin pane progress bar.
Sidebar icons are static. Working progress with no estimate uses the existing
mapped-only bar animation; blocked and failed markers never animate. Status and
progress updates refresh only affected tabs. Legacy progress changes masked by
retained OSC 7501 status skip sidebar updates. Sidebar aggregation borrows its
selected summary without cloning report strings. Protocol-specific CLI lists
clone only their selected record.

At the record cap, maximum valid text retains under 180,000 bytes, excluding
allocator bookkeeping. Transport queue accounting includes retained summary strings.

The sidebar icon and unread badge share a fixed 16-pixel slot and retain three
GTK widgets, with no additional report storage.

Measure visible, hidden and detached reporting alongside real input:

```sh
python3 scripts/cargo_build.py --release gmux gmux-gtk
python3 scripts/performance-benchmark.py --binary target/release/gmux-gtk \
  --workload program-status --seconds 2 --samples 15 \
  --output artifacts/program-status-performance.json
```

This workload retains 64 records in each of three reporting panes and sends
20 maximum-message reports per writer batch at up to 60 batches per second.
It starts with idle records and samples indeterminate working records separately.
Use `--workload program-status-mixed` to measure changing OSC 9;4 progress beneath
a retained OSC 7501 report, including the sidebar update suppression.

The headless program-status suite also records daemon CPU, retained bytes and
input round-trip time under rapid hidden reports. It asserts zero viewport
snapshots for both visible status-only changes and hidden reporting.

## Rectangular selection

The renderer resolves rectangle columns and wide-glyph edges once per visible
row. It retains the existing row caches and creates no selection object per
cell.

Measure changing selection boundaries on unchanged text with the release
renderer. The fixture runs in the private Wayland session and checks rectangle
pixels against independently recolored cells:

```sh
cargo build --locked --release -p gmux-gtk --example renderer-benchmark --example renderer-check
python3 scripts/renderer-smoke-test.py --selection \
  --binary target/release/examples/renderer-benchmark \
  --check-binary target/release/examples/renderer-check \
  --output artifacts/selection-rendering
```

Reports separate scene preparation from rendering and texture download. Rust
allocation counts cover preparation only, excluding GTK, Pango, GSK, and native
terminal allocations. Changing a rectangle can invalidate every visible row;
changing a linear endpoint usually invalidates one row. Wide glyphs can make
adjacent rectangle endpoints cover the same cells. The benchmark checks the
exact number of rebuilt rows in each frame, including those unchanged wide
glyph boundaries.

Accessible text reuses one character range per selected physical row, including
blank cells and complete wide/combining glyphs. Rectangle copy uses Ghostty's
formatter per physical row, then restores trailing unwritten cell padding.
Selection updates reuse the two tracked corners and do not scan history.

## Application

```sh
python3 scripts/cargo_build.py --release gmux gmux-gtk
python3 scripts/performance-benchmark.py \
  --binary target/release/gmux-gtk --output artifacts/performance.json
```

The benchmark starts the private Wayland fixture described in [testing](testing.md).
It measures frontend and daemon CPU, resident memory, and native input-to-frame
latency with visible, hidden, detached, and idle workloads. The selected frontend
must have its matching `gmux` alongside it.

CPU is expressed as a percentage of one core. RSS excludes GPU memory. Shells,
workload processes, the compositor, and the observer are outside the process
samples, though they can affect timing. Input latency ends when the changed cell
arrives in a composited PipeWire frame; it includes capture and readback overhead
and excludes physical display scanout.

Use `--renderer gl` or `--renderer cairo` to change the default Vulkan backend.
`--seconds` and `--samples` control sample sizes. Reports include binary hashes.

## Daemon input

```sh
python3 scripts/frontend-input-smoke-test.py --binary target/release/gmux \
  --measure --report artifacts/frontend-input.json
```

The headless probe measures socket input to the corresponding changed-cell
packet, including the child's PTY response. It compares idle input with input
immediately after visible or hidden pane metadata changes. It excludes GTK,
compositing, and display latency. The suite also checks viewport coalescing,
search pacing, request fairness, and large pastes. `--measure` reports timings
without applying input-latency thresholds.

## Semantic shell markers

The bridge's prompt index starts at 768 bytes on 64-bit systems, doubles
as needed up to 48 KiB, and is released when no prompt anchors remain. Shell
markers cause no render updates for inactive views. The `shell` suite checks
that tracked references stay bounded and are released.

Each pane has at most 2,048 prompt references, two reusable output targets, and a
reusable reference to the end of the latest output. A prompt keeps a second
reference, to the end of the output before it, unless that output ended where the
prompt starts. Text from a prompt hook or a missing final newline comes between.
Each output target uses two tracked cells to detect discarded locations, including
partial-page erasures that clamp references. Monotonic prompt IDs reject targets
whose command was replaced in the active area. Each frontend allocates another pair
only when a context-menu output target is captured.
Navigation searches the prompt index and reads only the target's row metadata.
Output selection also validates the owning prompt's row metadata. New primary
prompts check the prior prompt's active row for erasure, without visiting history.
Compression activity changes when a requested target needs decompression;
ordinary marker bookkeeping and command metadata reads do not keep history awake.

## Scrollback retention

```sh
python3 scripts/cargo_build.py --release gmux
python3 scripts/scrollback-limits-smoke-test.py --binary target/release/gmux \
  --measure --panes 4 --lines 20000 --samples 100 \
  --report artifacts/scrollback-limits-release.json
```

The Linux probe generates styled Unicode logs with hyperlinks and gives each
pane a 64 MiB byte allowance. It measures library page allocation and process
RSS before and after lowering all panes to 256 KiB and 200 physical lines.
The update duration includes ordered disk publication and native pruning.
It samples socket control and input-to-changed-cell latency before and after
pruning on one visible pane while the other panes remain detached. Input timing
includes the PTY worker and daemon frame pacing, excluding GTK and display
presentation. It repeats pruning after history compresses, then erases history
with byte zero and observes the idle main thread for 5.5 seconds without RPCs
after compression completes.

Page `virtual_bytes` describe reserved logical page allocation; `resident_bytes`
and `compressed_bytes` describe native page storage. Whole-process RSS also
includes allocator retention, engine bookkeeping, stacks, and caches. Neither
page statistic is an RSS cap. The report records binary and library hashes.
See [retention configuration](scrollback.md) for defaults and page granularity.

## Idle scrollback compression

The daemon starts compressing a pane after its libghostty compression activity
token stays unchanged for five seconds. It runs at most one incremental call
across all panes per ten milliseconds, serving the oldest deadline first.
Input, PTY output, search, and frame work run before compression on the same
thread.
Completion removes the deadline. Reading compressed history restores it and
starts another idle delay. Attached, hidden, and detached panes use this policy.

`gmux status` shows total terminal memory: resident pages plus images. Add `--json`
for `terminal_memory` entries for each pane. `memory` reports
page counts, reserved virtual bytes, resident page bytes, compressed pages and
bytes, image bytes, and platform support. These totals combine both screens.
Page figures exclude images, native bookkeeping, render caches, Rust buffers,
and frontend history caches. `prompt_anchors` separately counts retained primary
prompt references, and `prompt_anchor_bytes` reports their index's allocated bytes.
Statistics walk the page list on request without
decompressing it. They are not sampled in the background. `compression` reports
the number of incremental calls, cumulative wall time in `work_ns`, and the
longest call in `max_step_ns`. `scheduled` includes the idle delay and pending
continuations.

```sh
python3 scripts/cargo_build.py --release gmux
python3 scripts/compression-smoke-test.py --binary target/release/gmux \
  --baseline artifacts/gmux-baseline \
  --report artifacts/compression.json
```

Save the baseline executable before building the comparison revision, and use
the same pinned library for both. The baseline must use the same stream protocol
version. Omit `--baseline` for a single-build check.
The Linux probe generates colored Unicode logs with hyperlinks in four panes,
first detached, then with one visible pane and the remaining panes hidden. It
records library page storage, process RSS and CPU, incremental work duration,
and socket-input-to-changed-cell latency during and after compression. The
latency includes the worker's PTY response and daemon frame pacing. It excludes
GTK and presentation. The baseline build uses the same observation duration and
input sampling window as the candidate.

The default run keeps production retention, so old generated lines may already
have been pruned. To measure larger retained histories and the combined work
limit with many panes:

```sh
python3 scripts/compression-smoke-test.py --binary target/release/gmux \
  --baseline artifacts/gmux-baseline --history-mib 64 \
  --lines 20000 --panes 24 --samples 100 \
  --report artifacts/compression-large.json
```

`--history-mib` sets the saved scrollback byte limit before creating panes. Keep
these results separate from production-retention measurements.
Process CPU includes control sampling and input work; `work_ns` measures only
the elapsed time inside compression calls and may include preemption.

The probe observes the detached main thread through `/proc` without sending
requests for 5.5 seconds after completion and after removing all panes. Both
intervals must have zero voluntary context switches, catching continued timer
wakeups beyond the idle delay. Resident-byte reductions and RSS reductions are
separate observations.

## Rendering

`crates/gtk/examples/renderer-benchmark.rs` measures scene preparation, completed rendering,
and texture download for unchanged, single-row, scrolling, and full-screen
updates. It reports median and p95 durations, row rebuild counts, and cache sizes.
See [terminal rendering](renderer.md#benchmarks) for commands and timing limits.

## Remote scrolling

```sh
cargo run --locked --release -p gmux-client --example scroll-benchmark \
  > artifacts/scroll-latency.json
cargo run --locked --release -p gmux-client --example scroll-benchmark -- 0 \
  > artifacts/local-scroll-latency.json
python3 scripts/frontend-input-smoke-test.py --binary target/release/gmux \
  --frame-interval-us 6944 --report artifacts/frontend-input.json
GMUX_TEST_REFRESH_RATE=144 python3 scripts/check.py --native --only terminal-input
```

The client benchmark compares cached and uncached viewport updates with a
simulated reply delay, defaulting to 100 ms. Arguments select delay, transport
`unix` or `tcp`, and text `ascii` or `long`. For example, `-- 0 tcp long` uses
loopback TCP without an added delay and 260-byte cell text. TCP disables Nagle
on both ends. Reports include combined allocation/reallocation counts and
cumulative allocated bytes on the calling frontend thread during the 40 scroll
samples, excluding the simulated daemon and shared I/O executor. The timing vector
and assertion strings are allocated before counting; poll results, command
encoding, and first-use prediction storage are included.
Reports also include retained prediction-cache bytes after the initial
120-row prefetch; shared overflow text is charged per owning cell. Long text can
evict part of that window within the client's 2 MiB budget. The benchmark measures
the session snapshot, excluding GTK and display presentation. The frontend-input
suite measures wire bytes for 64 single-row scrolls and reports daemon RSS before
and after the trace. Its full-grid cell-byte count is a reference for sending one complete viewport per step. It
also checks that connections with different display intervals remain independent
and that output preserves unchanged history without repeatedly sending windows.

The native suite pauses viewport replies during touchpad reversals and verifies
that cached content follows the local scrollbar while live screen output continues.
It also checks GTK's display interval. Its report includes observed
input-to-snapshot timing, reply bytes, and retained history-cache bytes. This
timing includes test IPC and excludes compositor presentation.

## Clipboard copy

Plain copy streams one formatter pass into a bounded buffer. HTML is generated
only on request, with an independent 8 MiB writer budget and final-output limit.
It adds no work to viewport extraction and no copy cache to engines or views.
The desktop retains the current offer until it is replaced.

HTML normalization copies matching ASCII runs in batches and writes RGB colors
without general-purpose formatting. It reserves room for inline wrappers and
caps every output-buffer growth request at the HTML limit. A run that needs
whitespace reconciliation falls back once, avoiding repeated scans of a long
prefix before trimmed spaces.

Each copy configures one formatter and reuses it across styled fragments and
rectangular rows.

## Remote connections compared with SSH

```sh
cargo build --locked --release -p gmux -p gmux-daemon -p gmux-client \
  --example remote-benchmark --bins
python3 scripts/remote-comparison-benchmark.py --binary target/release/gmux \
  --client target/release/examples/remote-benchmark \
  --output artifacts/remote-comparison.json
```

This Linux benchmark runs gmux and the installed OpenSSH over identical emulated
links in private user and network namespaces. It needs `sshd`, `ssh`, `ip`, `tc`
with netem, and unprivileged user namespaces, and leaves system services and
configuration alone. `ssh` uses OpenSSH defaults. `ssh-fast` disables keystroke
timing obfuscation, a privacy feature that delays echoes and adds traffic.
`ssh-fast-C` also enables compression. The table compares gmux with the best of
the three for each measurement. Each value is the median of three runs of the
command, with 25 keystrokes in each run. Each pair is gmux, then best SSH:

| Measurement | LAN, 0.5 ms, 1 Gbit/s | 40 ms, 20 Mbit/s | 100 ms, 2 Mbit/s |
| --- | --- | --- | --- |
| Connect to prompt, ms | 9 / 102 | 168 / 567 | 415 / 1,317 |
| Keystroke echo, median ms | 1.1 / 0.7 | 40.8 / 40.4 | 101.4 / 101.1 |
| Received per keystroke, bytes | 107 / 116 | 104 / 112 | 107 / 105 |
| Sent per keystroke, bytes | 150 / 175 | 147 / 175 | 150 / 172 |
| Ctrl+C during a flood, ms | 12 / 6 | 45 / 249 | 109 / 2,440 |
| Print a long log, ms | 25 / 19 | 64 / 280 | 126 / 2,389 |
| Received for a full-screen program, KiB | 59 / 147 | 59 / 147 | 59 / 147 |
| Server CPU, full-screen program for 2 s, ms | 42 / 4 | 39 / 4 | 38 / 6 |
| Server CPU, flood for 2 s, ms | 1,335 / 1,426 | 1,390 / 139 | 1,579 / 71 |
| Server private memory, MiB | 11.7 / 4.4 | 11.7 / 5.4 | 11.7 / 5.7 |

Byte counts include TCP/IP headers and acknowledgements. Connecting to gmux
attaches to a running pane, while the SSH time includes starting its client and a
remote shell. Echo takes one round trip in either system. SSH forwards every byte
for the local terminal to interpret, while gmux emulates the terminal on the
server and sends its screen. That accounts for its higher server CPU and memory,
which also holds scrollback. A slow link holds back a flood over SSH, but gmux
keeps reading it. The benchmark's SSH client does not emulate or draw output, so
its client CPU excludes work that a real terminal performs. CPU times vary with
other load on the machine.

On a LAN, SSH echoes slightly sooner, and shows the prompt after Ctrl+C or a short
log several milliseconds sooner, because gmux emulates output and paces frames to
the display. Encryption is not comparable: gmux relies on a private network or
tunnel.

The table covers text. Image pixels share the same stream compression, whose cost
depends on their content. For 32 KiB image chunks on one core, flat interface
colors encode at about 1,100 MB/s to 1% of their size. Photo-like and random
pixels are mostly stored, at about 400 MB/s. Compressing the photo-like fixture
would save 30%, but at about 50 MB/s, below the rate of a 1 Gbit/s link.

Compare revisions with the same client example built for each protocol version.
Use `--profiles` and `--systems` to run a subset.
