# Code organization

Gmux has a GTK frontend and a headless daemon. The daemon owns terminal processes
and shared layouts. Each window owns its presentation and terminal views.
The Cargo workspace separates shared protocol, client behavior, and execution:

- `gmux-protocol`, in `crates/protocol`, defines shared terminal values, execution
  requests and snapshots, network handshakes, and codecs. It uses ordinary Rust
  serialization dependencies and has no platform I/O or native build dependencies.
  Wire cache limits reserve encoded bytes without depending on Rust cell layout.
- `gmux-client`, in `crates/client`, owns outgoing connections, local daemon
  acquisition and shutdown, retries, terminal caches, and bounded queues. It
  assembles image records into complete viewport snapshots and correlates paste
  requests with local user intents.
  Its `unix` module contains client platform adapters.
- `gmux-platform`, in `crates/platform`, provides shared platform services.
  `paths` formats paths against an explicit home directory, and `tcp` applies
  deadlines through standard-library sockets. `unix` contains the current Linux
  integration: control sockets, fd wakeups, cancellation, file locking, atomic
  writes, background workers, machine detection, and identity generation.
- `gmux-daemon`, at the repository root, owns PTYs, Ghostty and its native bridge,
  server listeners, execution, history prefetch policy, and daemon persistence.
  It exposes the daemon entry points and has no runtime dependency on the client
  library.
- `gmux`, in `crates/cli`, contains the `serve` command and management CLI.
- `gmux-gtk`, in `crates/gtk`, builds the GTK client and its resources.

Linux is currently the supported platform. The protocol crate is independent of
that choice; client integration still uses Linux implementations for socket
setup, fd notifications, configuration watches, and process watching. Local Unix
socket transport and local daemon management are separate responsibilities.
Additional client platforms require implementations of these adapters.

The daemon has no GUI dependencies. Build and install scripts compile it
independently in both modes so GTK dependency features cannot change the shipped
artifact. `scripts/check.py` enforces the package dependency boundaries.

Stream replies use `transport::Packet`, whose variants carry pane updates,
image chunks, execution snapshots, Git metadata, and clipboard events.
`PaneHeader` holds fields that can change together in a pane update, including
Find state and selection. `transport/record.rs` selects the payload from framing
before deserialization and audits JSON allocation bounds.
`transport/cell_runs.rs` encodes and incrementally decodes cells. `transport/memory.rs`
charges retained capacities for each variant. The client reserves decode credit
before parsing and keeps it with worker closures through cancellation. Daemon
output admission encodes these same variants within the existing queue limits.

## Frontend

`crates/gtk/src/main.rs` handles CLI entry and application startup. `crates/gtk/src/app.rs` owns the
application and window registry. Socket launches and GApplication activation share
the same connection selection and queued directory handling. Its submodules handle:

- `window.rs`: window construction and daemon updates.
- `tabs.rs`, `split.rs`, `workspaces.rs`: tabs, pane layouts, workspace controls,
  and sidebar search.
- `actions.rs`, `dialogs.rs`, `preferences.rs`: actions, dialogs, command palette,
  and settings.
- `backend.rs`: the window controller adapter, asynchronous effects, widget updates,
  presentation saves, and GUI socket commands.
- `management.rs`: management lists and temporary editor dialogs.
- `connections_dialog.rs`: local connection name and remote access editor, remote connection list and forms,
  authentication file selection, reconnect, and removal dialogs.
- `connection_menu.rs`: shared connection choices, stable daemon targets, and live availability.
- `machine.rs`: machine icons, labels, and connection captions.
- `branches.rs`: Git subscriptions and labels for metadata collected by the owning daemon.

`crates/gtk/examples/` contains the renderer benchmark and the programs that the
desktop suites use to check widgets.
`crates/gtk/src/settings.rs` owns GTK preferences. The client library contains no frontend
appearance settings or GNOME icon names.

`crates/gtk/src/terminal.rs` builds pane widgets. `terminal/input.rs` handles keyboard,
pointer, clipboard, and scroll input. `crates/client/src/remote.rs` queues terminal
commands and dispatches daemon packets. Its private `remote/viewport.rs` module
reconciles each pane.

See [UI behavior](ui.md) for interaction details.

## Terminal engine and rendering

`src/session.rs` owns PTYs and child processes. `src/engine.rs` wraps Ghostty's
terminal engine. `src/ghostty_bridge.h` defines the C/Rust boundary, and
`src/ghostty_bridge.c` keeps Ghostty implementation types private. `build.rs`
generates Rust bindings with bindgen and checks struct layouts at compile time.
Edit the shared header when changing the boundary.

`Engine` owns terminal-wide input, modes, geometry, retention, checkpoints, and
the shared snapshot buffers. Each `EngineView` owns a frontend's scroll anchor,
selection, search, appearance, and held-frame metadata. `Engine::with_view` and
the session adapter lend an `ActiveView` to a closure. It exposes presentation
operations and read-only snapshot data, with no mutable access to `Engine`.
The scope borrows both owners, so neither can be changed or destroyed during
the call, and borrowed cells and hyperlinks cannot escape it.

Entry rejects failed captures and views belonging to another or destroyed
engine. The native bridge checks ownership before entering and rejects nested
entry. An internal guard restores search and synchronized-output state and
leaves the native view on return, error, or Rust unwinding. The caller cannot
retain or forget that guard. Views can outlive their terminal for teardown;
their detached native owner prevents reuse with a new engine.

Normal snapshots reuse the engine's cells in place. Held snapshots use one
shared scratch buffer across frontend views and restore the normal cells,
frame, row flags, and hyperlinks when the scope ends. The native view retains
its own frozen render cache under the shared resource budget. CLI reads, links,
and command-output copies use the terminal's default view; frontend copies use
the selected frontend's `ActiveView`. View state stays in memory; terminal
checkpoints store shared history. GTK consumes viewport packets through the
client library and has no engine dependency.

`src/search.rs` and its private `search/index.rs` own history matching, retained
match indexes, storage admission, and per-view and aggregate search limits.
`EngineView` retains each search, and `ViewResources` shares its admission pool
across frontend views. The protocol keeps `FindState`, `FindStatus`, and the query
size limit. Clients and GTK consume these shared values without depending on
the search implementation.

`src/ghostty_shell.h` keeps tracked primary prompts and command-output selection
inside the C boundary. The semantic callback reports bounded command metadata
to `engine.rs`. `src/shell.rs` configures startup using the packaged Bash and
Zsh resources in `data/shell-integration`. Session command state is shared;
prompt navigation, captured context targets, and selection belong to each view.

`crates/gtk/src/renderer.rs` builds GSK scenes and caches rows and glyphs. `crates/gtk/src/render.rs`
handles Pango shaping and cell graphics. `crates/gtk/src/terminal_canvas.rs` implements the
scrollable widget and accessible text interface; `crates/gtk/src/accessible_terminal.rs`
maps cells to Unicode text and geometry.

See [terminal rendering](renderer.md) for cache behavior and diagnostics.

## Daemon and persistence

`src/session/pty.rs` opens PTYs and starts their processes. A launch finishes
only once the program executes or fails to, so exec errors reach the caller.
Restoring saved panes waits for each launch. New panes launch on a short-lived
thread and join the layout when their process executes, so slow storage does not
block the daemon.

`src/daemon.rs` owns live sessions and execution state. Its submodules handle:

- `event_loop.rs`: PTYs, sockets, signals, disk-worker completions, and fair ready queues.
- `frontend.rs`: stream input, paste assembly, subscriptions, and viewport output for pending pane work.
- `profile.rs`: opt-in owner-stage timing and work counts, reported at shutdown.
- `commands.rs`: layout and control handlers, ordered command replies, and save warnings.
- `waits.rs`: replies held until a command finishes, using the shell markers that
  `src/commands.rs` tracks per terminal, or the exit of a pane's own program.
- `mutation.rs`: typed mutation outcomes, live execution revision publication,
  save-before-apply scrollback settings, process-exit topology changes, and shutdown checkpoints.

Each daemon `Frontend` owns one pane map of `PaneViewState`. A pane keeps its
metadata baseline, requested size, Git subscription, pending error, and dirty
flags with that owner. A resumable pane pass retains unvisited work across turns
and advances frame pacing only after completion. Presentation state is allocated only when used and owns
the native engine view, selection/search baselines, and scroll/selection serials.
The optional sent-screen cache has a separate lifetime. Hiding releases that
cache while retaining view state; budget eviction releases regenerable storage
but keeps generation identity for the next full resend. Closing removes the
pane owner, and disconnecting drops the whole frontend. Socket framing, output
reservations, paste assembly, clipboard capabilities/generations, and connection
focus remain on the connection.

`crates/protocol/src/model.rs` and `model/state.rs` define daemon identities, qualified references,
`ExecutionSnapshot`, and pane topology. A snapshot contains only live tabs;
`ExecutionTab` and `PaneTree` also describe the saved topology.
`src/persistence/execution.rs` owns `SavedExecution`, the daemon runtime and
`execution.json` record with checkpoint filenames.
It constructs client snapshots by cloning only the shared tabs.
`src/persistence/ids.rs` stores the daemon identity and the highest reserved
tab or pane ID together in `daemon-id.json`. Its worker reserves more IDs
independently of layout saves.
`crates/platform/src/unix/storage.rs` loads JSON and writes files atomically.
`src/persistence.rs` runs the worker for layout, settings, and checkpoint writes.

Handlers return `Mutation<T>` with a result and an `Effects` variant. Execution
changes are already live when returned. Starting their effects advances the
revision and submits an execution snapshot to the worker. Persistence failure
adds a warning to the command result without undoing processes or topology.
Reply serialization and delivery do not change revisions. Process-exit batches
use the same execution effects with automatic saves, which can coalesce.

Scrollback settings use a different effect. The worker saves the candidate
policy before the owner applies it to terminal engines. Failure leaves the
running policy and history unchanged; partial application after a successful
save reports per-pane failures without rolling back irreversible pruning.
Shutdown effects preserve restart topology and track checkpoint completion.

The detached launcher only starts a process and waits for its control handshake;
the daemon validates and restores its own saved execution.
`src/scrollback.rs` handles history checkpoints.
`crates/platform/src/unix/machine.rs` detects and caches the hostname and hardware type.
`unix/identity.rs` generates daemon identities from the operating system.
`unix/paths.rs` discovers the local home directory and expands local home paths;
formatting with a supplied home directory lives in the portable `paths` module.
`branch/service.rs` shares requested Git metadata across clients, and
`branch/watches.rs` tracks repository changes on the owning machine.

`crates/protocol/src/control.rs` defines each daemon operation once, in
`ExecutionRequest`. Its pane type tracks how far a target is resolved: `Option<u64>` on
the wire, `u64` once the daemon has resolved it, and `PaneRef` in GTK until a daemon is
selected. `Request` adds the choice between a short result and an execution snapshot.
In GTK, `client/control.rs` adds workspace commands, window requests, and the extra
fields of `new`. `crates/client/src/ipc.rs` handles execution endpoints and request
workers. Sync and async execution APIs return `ExecutionReply`; workers and GTK
carry these values through consumption. Layout replies reuse `CommandReply`,
including execution revisions and persistence warnings, when a request asks for a
snapshot, and `CommandOutcome` otherwise. Socket readers decode the
concrete reply selected by the request and reject error envelopes before returning
payloads. CLI and RPC handlers serialize replies at their JSON boundaries. Status
instrumentation and client configuration payloads retain their dynamic JSON contract.
`crates/platform/src/unix/ipc.rs` supplies local control sockets and cancellation.
`crates/protocol/src/transport.rs` and `transport/requests.rs` encode viewport
packets and stream commands. `crates/protocol/src/network.rs` defines handshakes
and bounded JSON framing. `crates/client/src/network.rs` authenticates outgoing
TCP connections. The client uses async socket I/O and deadlines; the daemon uses
`gmux-platform::tcp` for deadline-aware blocking handshakes.
`src/daemon/network.rs` admits up to 32 TCP connections across setup, control,
and stream channels. Short-lived workers authenticate and validate Attach with
absolute deadlines. A bounded, wakeable dispatch queue transfers the socket,
typed Attach, and any read-ahead bytes to the existing frontend owner loop.
`src/daemon/connection.rs` provides Unix/TCP socket I/O, including TCP stream
compression from `crates/protocol/src/compression.rs`, for the same frontend
parser, output budget, viewport encoder, and fair work queues.

`src/daemon/network/control.rs` runs one nonblocking control reactor per enabled
listener. It deserializes public execution requests and submits them directly to
`PendingControl`, the same command and persistence path as Unix control requests.
Each connection waits for its previous completion and reply write before admitting
the next command. Remote requests and Unix handlers share the platform's 64-slot
control admission allowance. Completion notifications wake the reactor; the PTY owner never
waits for socket I/O or storage. The accept thread and control reactor remain
separate so pausing/rebinding a listener can retain clients during rollback.

`src/daemon/remote_access.rs` owns listener configuration and lifecycle. A shared
connection owns its descriptor and admission slot through setup, handoff, and
service. The listener registry holds weak references. Revocation shuts down the
socket, marks queued commands cancelled, and wakes both loops. Setup workers are
cancelled and joined on listener teardown. There is no Unix self-proxy or outgoing
connection registry in the daemon.

See [background sessions](terminal-sessions.md) for lifecycle and protocol limits.

## Client library

`gmux-client`, in `crates/client`, is shared by the built-in CLI and GTK app.
It has no GTK, PTY, libghostty, or native bridge build dependencies. Shared
protocol types come directly from `gmux-protocol`, without client re-exports.
Viewport values are ordinary Rust types; the daemon's generated ABI assertions
check their layout against the C bridge.

`connections.rs` owns saved destinations, identity pins, and client configuration
commands. `connection.rs` owns one daemon's asynchronous setup, retries, status,
and typed state updates. `remote.rs` owns stream I/O, bounded input/output queues,
packet dispatch, and manager maintenance. `RemoteSession` adapts frontend calls to
its private `Viewport` in `remote/viewport.rs`. The viewport owns pane metadata,
canonical cells and row flags, Find and selection acknowledgements, hyperlinks,
and scroll targets and predictions. Ordered pane updates and local scrolling
return presentation changes and an optional scroll command. The manager coalesces
presentation changes within each poll, after applying every delta in order.
Canonical cells update in place even while a prediction is displayed. Snapshots
borrow the displayed cells;
display, text, and hyperlink revisions remain independent.

The viewport also handles local scroll targets, read acknowledgements, accepted
selection and prompt commands, and cache invalidation after accepted appearance,
clear, or geometry changes. Scroll effects contain only a row and serial. The
adapter reports enqueue acceptance or rejection before the next event. Acceptance
commits the sent serial and timestamp; rejection preserves the coalesced target
and suppresses its timer until manager maintenance retries. Writer progress wakes
the manager. Deferred targets release at the display cadence without waiting for
an entire round trip; fully cached scrolling can wait for the cache settle period.
Viewport-dependent commands force the latest target ahead of themselves and stop
on enqueue failure. Selection and prompt serials commit only after their own
commands enter the queue. The viewport neither owns sockets nor sends wakeups.
Incoming decode reservations stay with manager dispatch through reconciliation;
outgoing reservations stay with queued and in-flight writes. Connection errors
and clipboard, execution, and Git dispatch remain in `remote.rs`.

`scroll_cache.rs` owns prediction-row storage, retention,
overflow-text accounting, and eviction. The daemon chooses supplemental rows in
`src/daemon/prefetch.rs`; the engine bounds extraction by the protocol limits.
Process-wide [resource budgets](resource-budgets.md) cover incoming packets,
outgoing input, and prediction storage across windows and connections.
Incoming queue admission tests live with the client; codecs and value tests live
with the protocol.

`runtime.rs` provides one shared Tokio I/O thread per client process. Connection
setup, terminal streams, heartbeats, control requests, and inotify watches run as
tasks. Each stream owns one task with concurrent read and write futures over
native borrowed socket halves. Queued writes retain their byte reservations
until completion, failure, or cancellation. Closing the manager aborts the task
even when cached views retain their handles. Ordered request
queues own tasks and retain their command ordering and update coalescing.
`Wake` bridges completed work to the GTK main loop through an eventfd. GTK keeps
its existing retry and scroll deadlines, and never waits for socket I/O.

Blocking application work uses at most four pooled workers. System DNS uses at
most two workers and 32 waiting lookups; active lookups keep their permits until
the system resolver returns, even if the caller cancels. Configuration changes,
process creation, log setup, and durable organization saves run outside the I/O
thread. Lifecycle waits and execution requests use async I/O directly. Shutdown
cancels execution while ordered organization updates and saves finish.

The protocol's optional `async` feature adds a runtime-independent reader using
`futures-lite` I/O traits. Blocking and async readers share their validation and
decode incrementally into final packet storage, without a full-record buffer.
`unix/watch.rs` watches saved connections using inotify on the shared executor. Direct TCP endpoints
accept in-memory credentials; saved connections load credentials from token files.
`local.rs` owns explicit daemon acquisition and completed shutdown, separate from
control and viewport connections. GTK starts the sibling `gmux` executable;
`gmux serve --background` starts its own executable. Both launch `serve` in a
detached session with errors appended to `daemon.log`, and wait up to eight
seconds for a compatible, non-quitting control handshake. Explicit starts reject
competitors. GTK acquisition waits for a launcher on the same socket and fails
if another socket owns the state directory.
The shared duplicate-start error and process exit status live in
`gmux-protocol::control`, so the daemon does not depend on client code.

Launched children are reaped by tasks on the shared runtime. Canceling queued
acquisition returns without waiting for a blocking worker. If process creation
has already started, its child guard leaves shared execution alive and reaps it
after exit, even if the caller has gone away. Other startup errors kill and reap
only the process that caller launched. Local stop uses one async Hello handshake
and watches the daemon with a pidfd
before requesting shutdown, then waits asynchronously for process exit and lock
release. Remote stop returns the remote control reply without a local process
watch. The daemon owns its socket and state locks, listener creation, stale socket
replacement, socket cleanup, checkpoint formats, and restoration. GTK organization
and saved connections stay with their owners.

## GTK organization

`crates/gtk/src/client/` owns workspaces, assignments, split proportions, filters,
and window defaults. Its store shares immutable snapshots between GTK windows
and saves organization atomically. Its connection adapter combines execution
snapshots with GTK organization and chooses tab order. Qualified references
identify the same object in every window without a handle registry. It uses the client library for connections and execution.
Workspace operations never cross the execution protocol. For each daemon, GTK
retains the greatest ID observed in accepted topology. An absent tab at or below
that ID can be pruned from saved organization, including when the highest live
tab closes or the connection restarts. Assignments ahead of observed topology
remain saved until execution catches up. A tab created and closed before this
client observes it can leave an assignment until the client sees a later ID.

`client/request.rs` defines typed execution, organization, and configuration
operations. GTK carries `PaneRef` and `TabRef` through layouts, terminal views, selections,
callbacks, and organization. Socket and CLI boundaries qualify numeric selectors
with the selected daemon and validate the object kind. Routing selects one daemon,
rejects requests that mix connections, and converts qualified targets to daemon-local
IDs for transport. Remote targets retain their pinned daemon identity. The backend selects ordered queues
from those variants; workers carry the request types through dispatch and encode
execution requests only when writing to a socket. JSON forwarding envelopes belong
to CLI/RPC boundaries. Configuration replies and status diagnostics remain dynamic.

`client/window.rs` owns window command coordination without GTK dependencies. Its
event methods accept routed commands, projected replies, shared snapshots, navigation,
pane exits, selection restoration, and closure. It returns completed presentation
updates. Pending commands retain their qualified creation destination and focus
serial, without copying the window's tabs. A reply may change the selected tab, the
sidebar, or keyboard focus only while `unmoved_since` holds for the serial of its
request. Choosing another tab, pane, search field, or dialog advances the serial, as
do dismissing a dialog and newer creations. Another program's creation does not, nor
does it reveal its pane, while the user waits for their own. Reactivating the window,
and focus returning from a menu or dialog, do not. An alert, which may belong to a
pending command, holds replies back only while it is open. Per-daemon creation counts
defer stream-announced rows until the command finishes; observed exits cover every
outstanding reply, including panes not yet attached.

`app/held_input.rs` holds keys while a creation or close decides where they go. A
window has one queue, bound to the focus serial it began with. Terminals offer keys
after input methods have run. The callback that settles the last such action delivers
the whole queue in one call, so GTK cannot handle a later key in between. Anything
that makes the destination unclear discards the queue instead of splitting it.
IBus runs other events while it handles a key and can drop composed text at any time.
A key that it leaves unused therefore goes wherever the focus is afterwards, and a line
that lost composed text or whose keys overtook each other is discarded too.

`Connections` remains the execution and organization authority. It rejects stale
per-daemon execution and metadata before projecting replies. The controller checks
projected presentation revisions and merges each update with the window's current
selection. If the active tab is gone or the view is empty, it chooses a tab that
matches the filter. Only a sidebar search can keep a view with matching tabs empty,
until the filter changes or a tab joins the view. The controller has no execution
cache or saved organization. GTK supplies active targets when dispatching commands
and captures selection for projected replies and snapshots. It applies widget
changes, retains private split proportions, and selects a neighbor as soon as a
pane exits, before the daemon's snapshot arrives.
Viewport updates do not build or clone controller state. Reconciliation and event
interleaving tests run without constructing widgets.

Request workers return daemon execution replies or GTK organization results.
The GTK adapter projects each reply through `Connections`, passes it to the
controller, and applies the resulting update. A creation carries its workspace to
the worker, which assigns the tab when its receipt arrives and returns one result.
Native actions and CLI/socket layout commands enter the same controller.
Configuration and diagnostic callbacks remain in the adapter; callbacks and
controller pending state are discarded on closure. Remote connection edits use
the selected daemon's queue and carry its pinned identity; removal uses the
configuration queue so it can cancel a stalled edit.
Closing a window cancels execution requests and leaves its pending organization
saves with the application. A creation already sent to a daemon waits up to
`network::TIMEOUT` for its receipt, so the tab or pane is still created and a new
tab still joins its workspace.
Finished workers are reclaimed without blocking GTK; application exit waits for
remaining saves.

A burst of stream snapshots produces one combined GTK view per poll. Cached
execution survives disconnection until a new snapshot confirms what changed.
