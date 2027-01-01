# Background terminal sessions

`gmux` owns local PTYs, shells, terminal state, and tab/pane topology. Closing a
window or losing the frontend leaves those sessions running. Reopening Gmux
reconnects to the same processes. Closing a pane terminates its process. When a
pane's shell or program exits, the pane closes.

Quit Gmux and Ctrl+Shift+Q stop the local daemon when the app is connected to it,
including terminals used by other clients. Remote terminals keep running. A
remote-only app quits without stopping an unused local daemon. `gmux stop` stops
the addressed daemon and all of its terminals, whether or not GTK is open. It fails
if another pane is busy, unless you add `--force`.
SIGTERM and SIGINT detach a frontend or shut down the daemon, depending on which
process receives the signal.

## Running a program in a pane

```sh
gmux new --directory . -- npm run dev
gmux split -- tail -f 'my log.txt'
```

`new` and `split` run the program after `--` instead of the login shell. No shell
interprets it, so it receives its arguments exactly as given. For shell syntax, run a
shell yourself: `gmux split -- sh -c 'make 2>&1 | tee log'`.

The program starts where the pane's shell would: in the home directory for `new`, or
the workspace's directory in `gmux-gtk`, and in the target pane's directory for
`split`. If that directory no longer exists, the command fails. If the program cannot
start, the command fails and creates no pane.

The program runs on the daemon's machine with the daemon's environment, not that of
the shell that runs `gmux`. Startup files such as `~/.zshrc` do not run, so `PATH` can
lack directories that they add. Gmux adds its own directory to the end of `PATH`, sets
`GMUX_SOCKET`, `GMUX_DAEMON`, `GMUX_TAB`, and `GMUX_PANE`, and describes the terminal
in `TERM` and similar variables. To use your shell's `PATH`, or other variables, on
the same machine:

```sh
gmux split -- env PATH="$PATH" npm run dev
```

- The pane closes when the program ends, as it does when a shell exits. A
  [finished or failed report](program-status.md#lifetime-and-limits) keeps it open.
- [`gmux wait`](shell-integration.md#waiting-for-commands) returns the program's exit
  status, also after the pane closed.
- The pane is busy until the program ends, so closing it asks for confirmation and
  `gmux stop` needs `--force`. An interactive Bash, Zsh, Fish, Nushell, or tcsh is idle
  at its prompt.
- The pane's automatic title is the program's name, or the title that it sets.
- Gmux does not load its shell hooks into a shell started this way. Prompt navigation
  and `gmux output` need [manual setup](shell-integration.md#manual-and-nested-shells).
- After a daemon restart, the pane returns with a login shell in the same directory.
  The program does not run again.

## Multiple windows

Windows share tab order, names, split topology, workspace membership, unread
alerts, and PTY output. The daemon broadcasts execution revisions after mutations and process exits.
The GTK store shares workspace assignments across windows.
Windows ignore older execution revisions, including delayed replies.

Local and remote tabs share each window's sidebar, newest first by creation time.
Adding a connection merges its existing tabs by their original creation times.
The owning daemon records each tab's creation time and preserves it across restarts;
the client chooses the combined order. Notifications, output, and tab selection
do not change that order. Machines should have synchronized clocks for chronology
across connections. Workspaces belong to the GTK app.

GTK identifies each tab and pane by its daemon identity and daemon-local ID.
The GTK socket's `list` response includes numeric `id` fields and qualified
`reference` fields; layout leaves contain qualified pane references. Commands
accept numeric selectors with the connection that owns them.

Each window keeps its active tab and pane, workspace filter, sidebar search and
visibility, split proportions, zoom, Find query, selection, scroll position,
and window dimensions. One terminal engine serves all views of a pane. Input
from any view reaches the same PTY.

A program can query pane visibility with `CSI ? 998 n` or enable visibility
reports with `CSI ? 2033 h`. All panes in the active tab count as visible
while at least one local or remote window shows them. Changing focus alone
does not hide a pane. Minimized, suspended and unmapped windows do not count.

The most recently focused client viewing a pane controls its PTY size. Other
views remember their requested sizes and apply them when they become the owner.
When a program requests a grid size with `CSI 8 ; rows ; cols t`, the daemon
forwards the request to the size owner. GTK can apply it to an unsplit tab in a
freely resizable window. With no size owner, the daemon resizes the pane's PTY
and grid directly. A zero dimension keeps its current size.
DECCOLM clears the screen and resets the margins without changing the pane's width.
Presentation saves provide defaults for new windows without replacing shared
layout topology or other live windows' choices.

## Ownership and scheduling

The daemon owns PTYs and terminal engines in one nonblocking `ppoll` loop.
Each turn gives frontend commands, PTY work, and viewport publication separate
2 ms budgets. The stages also cap work at eight command connections, 32 PTYs,
and 64 pane views respectively. Ordered control requests have their own shared
2 ms, 32-item budget, including mutations waiting for a save. A command connection
decodes up to eight requests per visit. PTY reads yield after 500 microseconds or 512 KiB, checking
time between 16 KiB reads. Pending input remains limited to 8 MiB per pane.
Ready queues retain deferred work ahead of newly discovered readiness.
An idle detached daemon blocks in `ppoll`. Signals, sockets, disk-worker
completions, and the nearest active progress expiry deadline wake it. Each connection paces viewport batches
independently. GTK reports its display's refresh interval; other clients default
to 16 ms. Submillisecond deadlines retain their precision, and metadata is
refreshed once a second. Dirty viewport extraction, visible presentation changes,
incremental history-search batches, and changed progress reports restart the
connection's frame interval. Other metadata packets and passes without that
work do not postpone the next visible response. Hidden
panes keep parsing output without extracting viewports. Frame planning scans the
pane topology, then sorts and queues only panes with pending changes, initial
state, due prefetch, ongoing searches, notifications, errors, or subscribed Git
updates. Unchanged panes consume no publication items and create no continuation.
A frontend pass can continue across turns; only visited panes consume their dirty
flags. Its frame interval starts with the pass, and continuations do not wait for
another frame.
Changes to panes outside an in-progress pass remain pending for the next paced
frame. Queued IDs are checked against live sessions when visited; closure removes
their frontend state. Each pass contains at most one entry per pane and drains
before another plan replaces it. Disconnecting a frontend drops its entire pass;
there is no separate pending-work or deadline index to clean up.
Frontends rotate between turns, including background clients. Socket flushes
write at most 256 KiB per visit. When no publication is due, flushing has a
separate 1 ms, 16-connection budget.

The daemon shares [frontend resource budgets](resource-budgets.md#daemon-frontend-storage)
across local and remote streams. A stream with unsent records receives no new
frame until its socket accepts them; its next frame then carries the latest state.
Only ordered events, such as clipboard offers, can exhaust a slow consumer's
output allowance and disconnect it. Optional snapshot pressure releases delta
caches and sends a full viewport on the next update. Engine views retain their
scroll, selection, search, and synchronized-output state.

Output preserves cached scrollback rows and invalidates the previously mutable
screen rows. Pruning advances the history origin without discarding surviving
rows. Clears, reflow, screen switches, and palette or theme changes reset the
cache. A view scrolled into history can prefetch immutable rows during output. A
view that follows output, and rows of the live screen, wait for 100 ms of quiet.

GTK owns rendering, fonts, the clipboard, and accessible text. An `eventfd` wakes
the frontend when packets or requests arrive. All windows queue work through
one idle-priority dispatcher with a shared 2 ms, 64-item budget, allowing input
and frame-clock sources between batches. Connections rotate within a window;
each applies at most 16 FIFO packets per visit. Clipboard effects run at their
position in that stream, and viewport deltas apply in order. Windows coalesce
wakeups while queued and return to the queue's tail when more work arrives.

These are cooperative limits, not hard deadlines. A packet, native snapshot,
command handler, or GTK presentation update completes before yielding. Readiness
and deadline scans, frame planning, dirty-state fan-out, control mutations, and
persistence bookkeeping also run on the owner thread. Pending userspace work requests another turn explicitly;
blocked sockets wait for readiness. Read batches that yield before observing
WouldBlock request another turn even after their process exits. Drained queues
remove their continuation source, without an idle polling timer.

A disk worker writes daemon state outside the PTY owner thread. Explicit layout,
settings, and Stop mutations wait for earlier command saves; read-only requests,
terminal input, and PTY processing continue. Execution changes advance the live
revision before their save completes. Streams and reads can observe that state
while the originating command waits for a durable reply. Save failures return a
warning alongside the successful command result; live processes and topology
remain changed. Delivering a reply does not advance the revision.

Process exits remove panes and publish one revision per nonempty batch through
the same execution effects. Their automatic saves follow queued writes, and
adjacent automatic execution saves coalesce. A delayed command reply contains
the current live topology and revision, including any intervening exits. Clients
reject snapshots older than their last accepted revision.

Scrollback settings save before the owner publishes and applies the policy.
A failed save cannot prune history. During shutdown, exiting processes remain
in restart topology and do not advance its revision. Stop waits for its checkpoint
write and reports omissions and failures. A failed checkpoint directory or layout
commit gets one final attempt before exit. Signal shutdown waits for an outstanding
explicit save, then checkpoints. The worker drains queued writes before the daemon
releases its socket and state locks.

A separate client request worker persists workspace definitions and assignments
together in one atomic write. Slow client disk writes leave the UI free to read
the last committed state.

## Persistence and recovery

State lives under `$XDG_CONFIG_HOME/gmux/`, normally `~/.config/gmux/`:

- `clients/gtk/settings.json`: GTK preferences, including `local_daemon_enabled`, which
  defaults to false. It controls the Local Daemon toggle, starts or attaches on
  launch, and enables automatic recovery if the daemon stops while GTK is open.
- `daemon-id.json`: daemon identity and the highest reserved tab or pane ID.
- `daemon-settings.json`: daemon-owned per-terminal scrollback retention policy.
- `execution.json`: local tabs and their creation times, pane topology,
  directories, and checkpoint references.
- `clients/gtk/state.json`: frontend-owned workspace definitions, starting
  directories keyed by daemon identity, workspace ID allocation, tab assignments,
  qualified tab presentation, selection, split proportions, and window defaults.
  Layout leaves and pane selections contain both the daemon identity and pane ID.
- `connections.json`: client-owned local alias, remote names, addresses,
  authentication file paths, and pinned identities.
- `remote-access.json`: daemon-owned TCP listener settings.
- `scrollback/`: daemon-owned terminal checkpoints.
- `daemon.log`: startup and runtime errors.
- `.control-socket` records the control socket’s device and inode so clients can
  recognize aliases during startup.

Directories for panes and workspaces, along with authentication token file
paths, preserve the original Unix pathname bytes using the
[API directory encoding](daemon-api.md#directory-encoding).

Missing state files use defaults. Invalid or unreadable JSON produces an error
and remains untouched. Writers use a lock, a private temporary file, syncing,
and atomic rename so readers see a complete state file. If a JSON state file is a
symlink, saves keep the link and replace the file it leads to, leaving a hidden
`.lock` file beside it. `daemon-id.json` cannot be a symlink.

The daemon validates all saved tabs and pane IDs before starting any shells.
If the layout is invalid or a saved pane's shell cannot execute, the daemon exits
and leaves the saved layout and checkpoints intact. Fix the reported error and
start the daemon again.
Detached startup failures return a nonzero status and write details to `daemon.log`.
Execution restores only from `execution.json`. Desktop records cannot create
shells or alter pane topology. Presentation and workspace changes write desktop
state without rewriting execution or history references. The daemon never loads
or writes client profiles. Invalid client preferences or organization do not
prevent a headless daemon from running. GTK assigns a new tab to its workspace
as soon as the daemon reports it, without waiting for the daemon's save or for the
window that created it. If the assignment cannot be saved, the tab opens without a
workspace and the command reports a warning. A client
presentation save cannot make unsaved execution durable. Missing presentation
uses default split proportions and does not affect a tab's workspace.

Daemon identity survives restarts and address changes. A daemon never reuses
a tab or pane ID, even after deletion or a crash. It reserves blocks of IDs
before use and skips unused IDs on restart. If a command needs another block
and the daemon cannot save it, the command fails without starting a shell or
changing the layout. Removing `daemon-id.json` gives the daemon a new identity
on the next start.

Workspace IDs belong to the desktop catalog. Workspace assignments are stored
separately from saved layouts, so saving a window never changes them. A save drops
the layout and assignment of a tab only once its daemon confirms that the tab
closed. Records for disconnected daemons remain and cannot start local processes.

Build and install the frontend and daemon from the same revision.

## Scrollback checkpoints

Quit, `gmux stop`, and orderly signal shutdown save each pane's native terminal
state. A restart opens new login shells in the saved directories, with new PTYs
sized to the saved grids and pixel dimensions. Terminal size reports use the
saved cell dimensions. Each new process starts a fresh shell job table.

Both screen buffers and primary scrollback survive, including cell placement,
wide and wrapped text, rendition, hyperlinks, and program color overrides.
Configured theme defaults follow the current frontend theme. The fresh shell
starts on a clean line after the restored primary content. This may scroll one
row into history. DEC mode 47 switches to the saved alternate screen.

The handoff keeps display settings such as reverse video, custom tab stops,
cursor blinking, and the primary cursor's shape. The shell gets a visible cursor
and default text rendition. The new shell negotiates keyboard, paste, mouse, and
reporting modes itself. The handoff resets editing modes, margins, saved cursor
slots, and synchronized output. Terminal title and working-directory reports
come from the new process. Pending input and replies, incomplete escape
sequences and Kitty image transfers, clipboard transactions and paste grants,
progress and status reports, and frontend view state start fresh. Text already
written to the grid, including pasted text, is part of the snapshot. Glyph
Protocol registrations are outside the snapshot format.

Each checkpoint contains a Ghostty snapshot with Gmux's format version, exact
Ghostty source revision, pane ID, PTY and cell dimensions, and payload length.
`GHOSTTY_PREFIX` must point to a build matching the pin in
`scripts/bootstrap-ghostty.py`. Missing, incompatible, or damaged checkpoints
log a warning and that pane opens with an empty terminal. Other panes still
restore. A checkpoint that may become readable again is
[kept for a later start](#unreadable-checkpoints). Changes to the checkpoint
format or Ghostty pin invalidate earlier checkpoints. Export text with
`gmux read` before upgrading if you need to keep it.

Limits are 8 MiB per pane, 64 MiB per layout, and 128 panes. The decoder has a
64 MiB allocation budget per pane and applies the current
[runtime retention limits](scrollback.md) before loading older history pages.
Capture streams each pane into the remaining checkpoint budget. When completed
Kitty images push a capture over budget, Gmux retries without images. The current
retention limit can omit older pages during decoding or when the fresh shell
needs another row.
A pane that exceeds a checkpoint limit opens with an empty terminal. A crash
or power loss can lose output since the last orderly shutdown.

The worker retries failed pane writes once and syncs the checkpoint files and
their directory before publishing the layout that references them. Until
publication, the previous generation remains available. Cleanup removes
unreferenced checkpoints after a successful save. Removing `scrollback/` clears saved
terminal contents and state while keeping tabs and pane layout.

If a pane's new checkpoint cannot be written, the save reports the failure and
keeps the checkpoint that pane was restored from, so the next start restores that
older history. The pane opens empty instead if it has since discarded any of that
history, whether by clearing its scrollback, resetting, or reaching a
[retention limit](scrollback.md). Checkpoints of closed panes are removed.

Clearing a restored pane's history removes its checkpoint without waiting for a
layout change or shutdown, so a later crash cannot bring the text back. This applies
to `clear`, `reset`, Clear Screen, and any program that erases scrollback outside
the alternate screen. The daemon first saves the layout without the checkpoint, then
deletes the file. The pane has no checkpoint until the next orderly shutdown, so
clearing it again saves nothing. If the save fails, the daemon logs the error and the
next layout save or orderly shutdown drops the checkpoint. Reaching a retention limit
or running a full-screen program keeps the checkpoint for recovery after a crash.

### Unreadable checkpoints

If a temporary problem such as a permission or I/O error prevents reading a
checkpoint at startup, the pane opens empty and its checkpoint stays on disk. The
first start that can read it restores it. Until then, each pane still has at most
one saved checkpoint:

- If no line was submitted in the pane, its checkpoint is left as it is.
- Once a line was submitted, the next successful save replaces the checkpoint
  with the pane's new contents. If that save fails, the earlier checkpoint stays.

An orderly shutdown also discards the checkpoint of a pane that was cleared. A crash
does not, because the pane never showed that history. The checkpoint is otherwise
discarded if the pane is closed, if its new output reaches a retention limit, or if
either [retention limit](scrollback.md) is raised, because the earlier history cannot
be pruned to the previous limit first. Lowering a limit also discards it while a
full-screen program runs in the pane. New and refreshed checkpoints of other panes
take the layout's 64 MiB budget first, so it is also discarded if it no longer fits.

## Frontend transport

The control socket is `$GMUX_SOCKET`, normally `$XDG_RUNTIME_DIR/gmux.sock`.
Its `.stream` companion carries persistent execution client connections. The
frontend owns a separate `.ui` socket for organization, navigation, and GUI
requests. The GTK client CLI routes its commands there when the frontend is running.
The daemon CLI always addresses the daemon socket directly.
Execution commands remain available after a frontend crash. Sockets are owner-only.
Each daemon exclusively owns its socket and state directory until shutdown.
When the parent is writable, `$XDG_CONFIG_HOME/.gmux-owner` also reserves the directory name.
Stop the daemon before replacing the directory. A running daemon continues
saving to the directory it opened at startup.
To run independent daemons, give each a distinct `GMUX_SOCKET` and
`XDG_CONFIG_HOME`.
Protocol version checks reject mismatched binaries. Stream attachment also checks
the daemon identity returned by the control handshake, and the frontend rejects
state from a different daemon.

Viewport packets contain JSON metadata and styled cell runs. A new
subscription receives a complete viewport; later packets carry changed rows.
Each client owns its subscriptions, search, selection, paste assembly, and copy
replies. Stream packets are limited to 64 MiB; commands to 1 MiB. Pastes use
UTF-8 chunks with a 4 MiB total limit.

CLI execution operations such as `list`, `new`, `split`, `send`, `read`, and
`stop` work with the window closed. Specify a pane when multiple panes exist.
Workspace changes, navigation, GUI actions, and screenshots require a running
client and use its socket. The standalone daemon excludes workspace and GUI commands.
The `gmux-client` library provides execution connections and viewport handling.
Each frontend defines its own organization. See `gmux --help`
for terminal commands and `gmux-gtk --help` for GTK client commands.

`gmux-gtk quit`, `screenshot`, workspace commands, and workspace focus require a
running GTK app and do not accept `--connection`. Tab and pane focus can select
a connection. `focus` accepts one target at a time. CLI close and quit commands
act immediately; GUI actions ask for confirmation when affected panes are busy.

`list` and `status` include `daemon`, the persistent identity. Each listed
tab and pane has a `reference` containing that identity and its numeric `id`.
Each tab's `created_at` is measured in microseconds since the Unix epoch.
Layout command replies also include `daemon` alongside their numeric result IDs.
CLI tab and pane arguments remain numeric and refer to the addressed daemon.
With a window open, `list` includes its integrated local and remote tabs, each
with a connection name and status. `active_reference` identifies its
selected tab across connections. Requests that name no window go to the most
recently active one, even while another app has focus. Explicit numeric IDs on the
local socket address local execution; omitted tab and pane targets use the window's
active tab or pane.
New tabs use the window's default connection, regardless of the active tab. Choose a
connection from the New Tab dropdown or with the CLI's `--connection` option. The
workspace filter assigns new tabs on any connection to that workspace. Omitted
directories use the workspace setting for the destination connection, or that
connection's home directory.
For `gmux-gtk new --directory`, local relative paths resolve from the CLI's
working directory. Remote paths remain on the destination, including when the
window selects the remote by default; they must be absolute or start with `~/`.
An implicit `gmux-gtk notify` uses the calling shell's pane or the active pane,
including an active remote pane. Without a GUI, terminal commands use the local
daemon or an explicit `--connection` and do not apply workspace organization.
`focus` accepts a connection's name as `connection`, and `filter` accepts
either `workspace` or `value` of `all`.

An optional TCP listener exposes local execution without desktop workspaces or
presentation. The client library opens remote control requests and viewport streams
directly. See [remote daemons](remote-daemons.md) for authentication and setup.

## Notifications

Use `gmux notify --title Build 'Tests passed'` or print
`printf '\033]777;notify;Build;Tests passed\007'` in a pane. The desktop
summary shows the tab name followed by the application title, with the
message below. A single field, such as `gmux notify 'Tests passed'` or an
OSC 9 message, appears below the tab name.

The daemon tracks unread alerts with sequence numbers so a delayed acknowledgement
cannot clear a newer alert. The frontend sends desktop notifications and
suppresses them for the focused pane while its window is active. Returning to a
window clears its active pane's alerts once the terminal has keyboard focus, not
while a dialog or search field has it.

The sidebar uses a corner dot on its activity icon for unread alerts, or a dot
alone when there is no activity. Reading an alert removes the dot and leaves
reported program state intact.

While detached, the daemon queues the latest 64 alerts per pane within a
512 KiB budget shared by titles and bodies. Queued alerts arrive on reconnect.
Unread state and queued messages stay in memory and do not survive daemon
restarts.

## Progress reports

The daemon retains each execution's latest OSC 9;4 state across frontend detach
and reconnect. Identical reports refresh a 15-second deadline without another
progress broadcast. Reset, exit, removal, and expiry clear it. Progress is
independent of busy checks and unread alerts. See [terminal progress](progress.md)
for script usage, status fields, and the tab selection rule.

Program status reports are also execution-owned. The daemon retains a bounded
record set across screen switches and client reconnects, sends a representative
through live metadata, and exposes complete details on request. Done/error
records keep an exited pane available until acknowledged. Fresh shells do not
inherit reports. See [program status](program-status.md) for UI and lifecycle rules.
