# Daemon API

`gmux` is a standalone terminal service. Clients manage execution through
its control API and attach terminal views through its stream API. GTK is one
client; workspaces, window selection, and presentation belong to that client.

The `gmux-client` Rust library exposes control types, stream commands, packet
codecs, and authenticated TCP helpers without GTK. Clients in other languages
can implement the wire protocol below. This project is pre-alpha; protocol
changes may require client updates. Protocol version checks reject incompatible
clients before attachment.

## Rust clients

The Linux client library separates execution from saved connection configuration.
`ipc::Endpoint::remote` selects a saved connection. `ipc::Endpoint::tcp` accepts
`network::Credentials` directly, so another client can use its own secret store
without writing a token file. Both Unix and TCP endpoints provide the same typed
`state`, `command`, and `execute` operations. `command` changes tabs or panes and
returns the result with an execution snapshot. `execute` and `call`, which takes and
returns JSON, return only the result unless the request sets
[`snapshot`](#execution-requests):

```rust
use gmux_client::{control::ExecutionRequest, ipc::Endpoint, network::Credentials};

let endpoint = Endpoint::tcp(address, Credentials::token(token)?, None);
let reply = endpoint.command(ExecutionRequest::New {
    directory: Some("/srv/project".into()),
    name: Some("Build".into()),
    command: vec!["make".into(), "all".into()],
}, None)?;
let daemon = reply.daemon;
```

Create a `connection::Connection` with the daemon identity, endpoint, and an
`ipc::Wake`, then call `connect`. Setup runs outside the caller's event loop.
When the wake descriptor becomes readable, drain it and call `poll`. Updates
contain connection status changes, execution state, and pane changes. The
connected session manager provides terminal handles with borrowed `Frame` and
`Cell` snapshots, plus input, resize, scroll, selection, and search operations.
Rendering, workspaces, and window state belong to the client.

Connection cancellation interrupts DNS waits, TCP setup, and handshakes. DNS
lookups use a bounded worker pool because the system resolver cannot be canceled.
Connecting and reading client configuration never start a local daemon.
Explicit local lifecycle helpers live in `local`; endpoint `stop` waits for
shutdown before returning.

## Local connections

The control socket is `$GMUX_SOCKET`, normally `$XDG_RUNTIME_DIR/gmux.sock`.
Send one UTF-8 JSON object followed by a newline. Read one JSON reply followed
by a newline. Errors contain an `error` string. The daemon socket always
addresses that daemon's execution, even when a GUI is running.

```json
{"method":"new","directory":"/srv/project","name":"Build"}
```

Requests for a pane or tab accept an optional `daemon` field on the local socket.
The daemon refuses the request unless the field matches its own identity. Both CLIs
send `GMUX_DAEMON` in it when the target comes from `GMUX_PANE` or `GMUX_TAB`. GTK's
`.ui` socket checks it against the connection the request selects. TCP control
requests reject the field, because the handshake already carries the identity. For
`wait`, the client compares the two instead.

Replies to layout changes contain their result IDs and the daemon identity:

```json
{"tab":1,"pane":2,"daemon":"..."}
```

Local requests carry a start deadline. A request that is still queued when its
deadline passes, or when its caller disconnects, never runs. Work that has
started is not canceled. Timeout and disconnect errors include an `outcome`:

- `not_started`: the request did not run and is safe to retry.
- `started`: the request began, but its reply is late. Creations also include
  their `daemon`, `tab`, and `pane` once the shell or program has executed. Without
  those IDs, the pane may still appear or its process may fail to start. Check state
  before retrying.
- `unknown`: the request may have run. Check state before retrying.

GTK forwards the caller's deadline to the daemon. Once GTK has sent a request to
the daemon, disconnecting the caller no longer cancels it. Direct TCP requests
do not carry deadlines, and the only outcome they report is `started`.

`new` and `split` wait for the shell or program to execute and return an error if it
cannot. They reply after the daemon saves its layout. Once it has executed, the
Rust client receives a receipt with the live `daemon`, `tab`, and `pane`, so a
timeout or disconnect during the save reports `started` with those IDs. `Endpoint::create_async` runs
client work as soon as the receipt arrives.

Use `status` to discover the daemon identity and protocol version. IDs are
scoped to a persistent daemon identity and are never reused by that daemon.
Restarting preserves the daemon identity and skips unused IDs from the
previous reservation. A new installation at the same address may have a
different identity.

The `.stream` companion socket carries a persistent terminal connection. Send
`attach` with the discovered version and identity before other commands.
The frontend's `.ui` socket is a separate, optional client API for workspaces
and window actions. It is not part of the daemon API.

## Direct TCP connections

Rust client address arguments accept a hostname or IP address with an optional
port. Omitting the port uses `network::DEFAULT_PORT`, which is `7331`. Use
`server:8400` or `[::1]:8400` to override it.

TCP listening is opt-in. The connection begins with one newline-terminated JSON
handshake. The request limit is 4 KiB and the reply limit is 32 KiB, including
the newline. The current protocol version is 63.

```json
{"version":63,"channel":"control","token":"shared-token","daemon":"expected-identity"}
```

Choose `control` or `stream` for `channel`. Omit `token` for a listener configured
with no authentication. Omit `daemon` for initial discovery; subsequent
connections should supply the identity the client selected. The reply contains
`version`, `daemon`, `hostname`, `home_directory`, and `machine_kind`, or an
`error`. A mismatch in version, authentication, or expected identity fails the
handshake.

A control connection accepts multiple newline-terminated JSON requests, each
with one newline-terminated JSON reply. Set `receipts` to `true` in the handshake
to receive `{"receipt":{"daemon":"...","tab":1,"pane":2}}` on its own line as soon
as a `new` or `split` is live, before the reply that follows its save. Direct
TCP clients do not need a local daemon. TCP provides no encryption; use an
encrypted private network.

A stream connection continues with an `attach` request, described in
[terminal streams](#terminal-streams). Clients can send it together with the
handshake to save a round trip. Both request lines and the handshake reply are
plain JSON. Everything after them is compressed: each direction is one raw
DEFLATE stream (RFC 1951) that lasts as long as the connection. Senders flush
after each batch of commands or records, so receivers can always decode complete
messages. Control connections and local sockets are not compressed.
`gmux_protocol::compression` provides both sides of the codec.

The Rust helper `network::call(address, credentials, expected, request)`
opens an authenticated control connection and returns the execution response.
Connection setup and the reply share a ten-second deadline, with five-second
limits on each phase. `network::connect_stream` returns an authenticated TCP
stream and its connection metadata. It leaves attachment, compression, and
subscriptions to the caller.

## Execution requests

Local and TCP control connections support these methods:

- `status` reports identity, version, process ID, `hostname`, `home_directory`,
  `bound_address`, Unix and TCP stream counts in `local_clients` and
  `remote_clients`, execution statistics, and `frontend_resources` with admitted
  stream count, retained output capacity, optional screen-cache bytes, and
  their daemon limits.
  Connection display names are client-owned aliases; `hostname`
  always identifies the daemon's host.
- `scrollback` inspects or updates the daemon's saved per-terminal byte and
  physical-line limits. Optional `max_bytes` and `max_lines` fields accept an
  unsigned integer, `"default"`, or `"unlimited"`. Omission leaves a dimension
  unchanged. Updates save before pruning existing history. See
  [scrollback retention](scrollback.md) for zero semantics, responses, and failures.
- `list` returns this daemon's tabs, topology, and pane metadata. Tab and pane
  references contain `daemon` and `id`.
- `new` creates a tab. Optional `directory` and `name` fields choose its working
  directory and shared name. Omitted directories use the daemon's home directory.
- `split` creates a pane beside `pane`. Set `down` to true for a vertical split.
- `new` and `split` accept `command`, an array with a program and its arguments, to
  [run it instead of the login shell](terminal-sessions.md#running-a-program-in-a-pane).
  An omitted or empty array starts the shell. Elements use the [directory
  encoding](#directory-encoding), so arguments need not be UTF-8.
- `close` terminates `pane`; `close-tab` terminates every pane in `tab`. Set
  `if_idle` to true to keep them all if any is busy when the daemon performs the
  request. The reply then has `ok` set to false.
- `rename` sets `tab`'s shared `name`; `reset-name` restores its automatic name.
- `send` writes `text` to `pane`. Set `paste` for terminal paste handling and
  `enter` to append a carriage return and submit the text as a command.
  `enter` works with both raw input and paste handling.
- `key` presses `keys`, an array of [key names](#key-names), in `pane` in order.
  Keys from one request stay together in the pane's input.
- `wait` replies when the command in `pane` finishes, or the program that the pane was
  created to run. With `text`, it first sends that as
  a command line, if the pane is at a prompt. See [waits](#waits).
- `read` returns a pane's visible terminal contents in `text`. Optional `start`,
  `end`, and `ansi` fields control [terminal export](#terminal-export).
- `links` returns `frame` and `hyperlinks` for the daemon's default viewport.
  `gmux links --pane ID` lists each target with its zero-based viewport row and column. This inspection does not select
  a frontend's scrolled view; use its stream snapshot or `gmux-gtk links` for that.
- `notify` delivers `message` with an optional `title` to clients viewing `pane`
  and records an unread alert.
- `stop` checkpoints history, stops the addressed daemon, and terminates all of
  its terminal processes. Set `if_idle` to true to keep the daemon running if any of
  its panes is busy. The reply then has `ok` set to false. `quit` belongs to the GTK
  app API.
- `_hello` identifies the daemon and reports whether it is `quitting`. Clients use it
  to set up local connections. The TCP handshake replaces it.

Both transports also expose `state`, `busy`, `metadata`, and `copy` for execution
clients. `state` returns the execution snapshot in `execution`, together with
the daemon's identity, `hostname`, revision, and pane metadata. `new`, `split`,
`close`, `close-tab`, `rename`, and `reset-name` return the same snapshot, with the
operation's output in `result`, if the request sets `snapshot` to true. Other methods
reject that field. `execution` is an `ExecutionSnapshot` with a single `tabs` array.
Each tab contains `id`, `created_at`, `name`, `custom_name`, `layout`, and
`directories`. The daemon keeps checkpoint filenames and ID reservations
private. Stream state packets use the same reply shape.
GTK's separate client API does not accept `snapshot`. Its `window-state` method returns
the window's assembled view in `session`, and requires a running app.

The `rpc` subcommand in both binaries always prints the complete JSON reply. Other
subcommands print readable text, whether or not output goes to a terminal, and
print the reply as JSON with `--json`. On a terminal, wide tables shorten long
text to fit. `read` and `output` print terminal text directly. Commands
that change something print the IDs they create, a short confirmation, or
nothing. Warnings and errors go to standard error, except that `--json` keeps
warnings in the reply. Text output removes or escapes control and invisible
characters in titles, paths, and other metadata. The text layout can change, so
scripts should use `--json`.

Some subcommands are named differently from the methods they call: `info` is
`metadata`, `output` is `command-output`, `history-limit` is `scrollback`,
`close --tab` is `close-tab`, and `rename --reset` is `reset-name`.

An execution request with a field that its method does not accept fails without
running.

A request runs on the daemon that receives it, so execution requests reject
`connection` and `window` fields. Select a saved connection with
`gmux --connection NAME rpc`. Only `connection-edit`, `connection-remove`, and
`_connection-call`, which the client library handles, take a `connection` field.

`gmux-gtk rpc` also accepts `connection`, a saved connection's name or `local`,
and `window`, an ID returned by `windows`. Omitting `connection` selects the
default destination; any other value that is not a string fails. With a window
open, tab commands, tab or pane focus, `read`, and `links` accept `connection`;
other pane requests do not.
A request with `window` fails if GTK is not running. Without `window`, execution
requests go to the local daemon or the named connection.

Pane targets must be explicit over TCP. Destination directories must be absolute
or begin with `~/`, which the destination daemon expands. For the local daemon,
both CLIs resolve a relative `directory` against the caller's working directory,
including in `rpc` requests. A client that writes to the control socket must
resolve it too, because the daemon rejects relative paths. The daemon CLI never
uses a local shell's `GMUX_PANE` to select a remote pane.

### Waits

```json
{"method":"wait","pane":2,"text":"cargo test"}
```

The reply has the fields described in [waiting for
commands](shell-integration.md#waiting-for-commands). Once `text` is in the pane's
input, `{"sent":true}` precedes the reply on its own line. A request that is refused
before the wait begins, such as one for a missing pane, gets an ordinary `error` reply.
Without `text`, a pane that closed because its program ended still gives that program's
status.

The reply has no deadline. Closing the connection cancels the wait, and text that is
still held is not sent. A local client can close its sending side and keep waiting. A
TCP client must keep both sides open, and the daemon closes the connection after the
reply. A daemon holds up to 64 waits, reported as `waits` in `status`. They do not count
toward the limits on TCP connections and concurrent requests. An idle wait uses one
descriptor and no thread or timer.

`wait::wait` in the Rust client adds a timeout and reports connection failures as
outcomes. `Endpoint::call` and `execute` have fixed reply deadlines. `gmux-gtk` asks a
running app only which daemon is its default, then waits on that daemon directly.

### Directory encoding

`directory`, `home_directory`, and values in `directories` use JSON strings
for UTF-8 paths. Other Unix paths use a single `unix_base64` field containing
the complete pathname bytes in standard padded Base64. For example, this
request opens `/tmp/a-` followed by byte `0xff`.

```json
{"method":"new","directory":{"unix_base64":"L3RtcC9hLf8="}}
```

Both forms reject NUL bytes. The object form rejects valid UTF-8 paths,
duplicate keys and extra fields.
Arguments in `command`, control replies, handshakes, stream events, saved directories, and
authentication token file paths use the same encoding. Titles and labels may
show replacement characters for invalid bytes.

### Key names

```sh
gmux key ctrl+c
gmux key --pane 2 escape : w q enter
gmux rpc '{"method":"key","pane":2,"keys":["ctrl+shift+up"]}'
```

A key is a single character or one of these names, in any case: `enter`, `escape`,
`tab`, `backspace`, `insert`, `delete`, `up`, `down`, `left`, `right`, `home`, `end`,
`page-up`, `page-down`, `space`, and `f1` to `f25`. Join `ctrl`, `alt`, `shift`, or
`super` before it with `+`. Press `+` itself with `+`, or `ctrl++` with a modifier.

A letter on its own keeps its case. After a modifier its case is ignored, so `Ctrl+C`
is `ctrl+c`; add `shift` for a capital. If any key is unknown, the request fails and
sends nothing.

The daemon encodes keys for the modes the program has set, like keys pressed in a
window. Characters use the positions of a US keyboard, so `:` is Shift and the
semicolon key. Each press is followed by a release, which only programs that asked for
release events receive. Modifiers are not reported as separate key events. As on a
keyboard, a combination can send nothing, or only its character, if the program's
modes cannot express it.

### Terminal export

```sh
gmux read --pane 2 --ansi
gmux --connection server read --pane 2 --start 0 --end 49 --ansi > rows.ansi
gmux rpc '{"method":"read","pane":2,"start":0,"end":49,"ansi":true}'
gmux rpc '{"method":"command-output","pane":2,"formats":"ansi"}'
```

Without bounds, `read` uses the visible rows. With either bound, rows are
zero-based and inclusive from the oldest retained row through the active screen.
An omitted start or end means the first or last retained row respectively.
Invalid ranges fail. Row numbers can change as history is pruned or reflowed.
Reading preserves physical line breaks without moving the viewport.
`gmux output --ansi` joins soft wraps like ordinary command output.

ANSI exports contain UTF-8 text, line feeds, and SGR styling with a final reset.
Links retain their labels only. Cursor movement, clipboard commands, and other
terminal operations are excluded. Plain text is the default. Each range or ANSI
export is limited to 4,194,304 cells and 4 MiB of formatter and returned data.
Request smaller ranges if a limit is exceeded. During synchronized screen
updates, retry after the terminal publishes the new frame.

### Remote access configuration

Remote access configuration uses `remote-access-get` and `remote-access-set` on
the local control socket. The `remote_access` object contains `enabled`,
`listen_address`, and `authentication`. `remote-access-set` accepts any subset of
these fields. The daemon merges them with its current settings, checks the merged
result, and returns it as `remote_access`; omitted fields keep their values. If
two clients set the same field, the last one applies.

A client that shows these settings before turning on access can add `expected`
to `remote_access`, holding the complete settings it showed. When the merged result
would enable access, nothing is saved if the saved address or authentication
differs from `expected`, or if access was turned on elsewhere and the request
does not enable it itself. The daemon's reply then
holds the saved settings in `conflict` instead of `remote_access`. `connection-edit`
and the client library report an error describing them. A request with only
`expected` makes this check without changing anything.

A listener that cannot bind fails the request and leaves the settings and
current listener unchanged. These are saved settings that can be edited while
the daemon is running or stopped. `bound_address` reports the actual listener
address, or null when no listener is running; `remote_access_error` reports a
listener startup failure. The configured `listen_address` accepts an IP address
with an optional port, defaulting to `7331`. An explicit port zero requests an
available port on each start. Saved settings retain zero; `bound_address`
reports the assigned port.

Saved outgoing connections belong to the client library and use no daemon API.
Incoming TCP connections address only the serving daemon, including its shutdown
operation. They cannot manage remote access or client state. Client lifecycle
helpers `local-daemon-start` and `local-daemon-stop` start or attach to the local
daemon and wait for its shutdown, respectively. They are handled by the client
library and cannot be sent directly to a daemon. `local-daemon-stop` also succeeds
when no daemon is running, so local execution can be disabled after a failed start.
With `if_idle`, it replies `ok: false` and leaves the daemon running if a pane is busy.

## Terminal streams

Send this after the TCP stream handshake, or alongside it:

```json
{"method":"attach","version":63,"daemon":"returned-identity"}
{"method":"subscribe","panes":[2]}
{"method":"resize","pane":2,"cols":80,"rows":24}
```

The same commands work on the local `.stream` socket after local identity
and version discovery. Attachment is required once per connection. The daemon's
first record is the current execution state, so clients need no separate `state`
request. Each view owns its subscriptions, scroll position, selection, search,
and paste assembly. The daemon shares terminal output and processes across
views. The most recently focused view controls a pane's PTY size. That view
receives `WindowResize` when a program requests a new grid size. If it can
resize its window, it reports the resulting allocation with `resize`.

A graphical client sends `"window_visible":true` with `subscribe` while its
window is mapped and neither minimized nor suspended. Resend the subscription
when that state changes. Omit the field for headless observers. A pane is
potentially visible if any such window subscribes to it, regardless of focus.

Use `input` with a byte array to write terminal input, or `key`, `mouse`, and
`paste` for terminal-aware input. `focused` declares the connection's focus.
`focus-report` tells a pane's program that the pane gained or lost keyboard focus,
as `{"method":"focus-report","pane":2,"focused":true}`. The daemon forwards it only
if the program requested focus reports.
Each `key` requires `action`: `"press"`, `"repeat"`, or `"release"`, alongside
optional `name`, `physical`, `unshifted`, `consumed_mods`, `mods`, and `text`.
`physical` is a Linux evdev keycode, independent of the layout. `unshifted` is
the Unicode scalar at the active layout's base level. Zero means unavailable
for either field. `text` is the produced UTF-8 string. For example, Shift+1 on US:

```json
{"method":"key","pane":2,"name":"exclam","physical":2,"unshifted":49,"consumed_mods":1,"mods":1,"action":"repeat","text":"!"}
```

Modifier bits are Shift `1`, Control `2`, Alt `4`, Super `8`, Caps Lock `16`,
and Num Lock `32`. `consumed_mods` uses the same bits for modifiers used to
produce text. Lock bits describe the active state, including on subsequent keys.
Callers without a native event should omit physical/layout information they
cannot supply. Set `modifier` to `true` for a key that only changes modifier or
lock state, so that pressing it does not
[acknowledge a program's result](program-status.md#lifetime-and-limits). It defaults
to `false`. A text-only commit uses `name: ""`, zero modifiers and layout
fields, and `action: "press"`. Gmux does not guess a US physical key or lowercase
produced text. See [keyboard input](keyboard.md) for platform limits.

The originating frontend classifies hardware key events independently of other
windows and connections. The daemon encodes each action using the terminal's
negotiated keyboard mode. Kitty repeat and release event types require the
[event reporting flag](https://sw.kovidgoyal.net/kitty/keyboard-protocol/#event-types).
Legacy modes encode repeats as ordinary key presses and omit releases.

`frame-interval` sets this connection's viewport, search, progress, and program status pacing with a
`micros` integer from 1,000 to 1,000,000. It defaults to 16,000. GTK updates it
from the display frame clock; one client's interval does not pace another client.

`find` takes a `query` and an optional increasing `serial`. Search replies
repeat the latest `serial`, so a client can ignore matches for an earlier query.
They also include `resource_limited`. When true, the scan stopped without
complete results: `pending` is false, counts are zero, and highlights are empty.
Highlight ranges are visual decorations and can merge adjacent or overlapping
matches; use `total` and `current` for result counts and navigation.
Do not interpret a resource limit as a successful search with no matches.
Editing or resubmitting the query retries admission. Queries are limited to 4 KiB of UTF-8.
The [view and search allowances](resource-budgets.md#retained-views-and-searches)
apply across all streams and windows. A refused view or required native snapshot
disconnects the affected stream; PTYs continue running.

`scroll`, `scroll-to`, `find`, `find-advance`, `select`, `select-all`,
`adjust-selection`, `clear-selection`,
`copy`, and `mark-read` operate on an explicit `pane`. `git-subscribe` chooses
panes whose Git metadata the client needs. The Rust `transport::StreamCommand`
and `StreamRequest` types define the complete command schema;
`transport::command` bounds its size and writes a newline-terminated command.

`select` takes inclusive `[column, physical_row]` endpoints in retained terminal
history. `mode` is `"cell"` (the default), `"word"`, `"line"`, or `"rectangle"`.
For example, this stream command selects columns 4 through 8 on physical rows
10 through 12:

```json
{"method":"select","pane":1,"start":[4,10],"end":[8,12],"mode":"rectangle","serial":7}
```

`select-all` takes a selection `serial` and selects the active screen’s text
including retained history. `adjust-selection` takes a selection `serial`,
a `scroll_serial` from the same sequence as `scroll-to`, and an `adjustment`.
Use `left`, `right`, `up`, `down`, `page-up`, `page-down`, `beginning-of-line`,
`end-of-line`, `home`, or `end`. The last two target the buffer boundaries.
The view reveals the moving endpoint and acknowledges both serials even
when there is no selection to move.

A viewport header's `selection` is null or an object such as
`{"start":804,"end":968,"shape":"rectangle"}` for an 80-column grid.
Indices are inclusive cell offsets in physical history rows, with rectangle
corners normalized to top-left and bottom-right. `shape` is `"linear"` or
`"rectangle"`. `selection_origin` retains the tracked drag anchor, and
`selection_serial` acknowledges the latest selection or clear command.
Clients should preview drags locally and ignore older acknowledgements.
The toolkit-independent `selection::Selection` supplies viewport clipping and
row geometry without allocating a cell mask.

Each stream owns its selection, including its shape. `copy` on that stream
copies that view's current selection. Rectangles keep physical row breaks,
selected blank cells and trailing spaces; a wide glyph intersecting an edge
is copied whole. The current tracked corners define the rectangle after reflow.
Pruned references invalidate both highlight and copy. A selection is available
only on the screen where it was made. These rules also apply to the control
API's `copy` request, which chooses the focused frontend view, then the newest
frontend as a fallback. `gmux rpc '{"method":"copy","pane":1}'` returns its
text; it does not write the desktop clipboard. Control and stream `copy`
requests accept `formats: "text"` (the default) or `"text-html"`. The latter
returns plain `text` and optional `html` from the same selection. Only requested
representations are generated. `command-output` also accepts `"ansi"` for
[terminal export](#terminal-export).
For stream `select-output`, `copy` is null to select only, `"text"` to copy
plain text, or `"text-html"` to copy both representations.

A frontend that handles terminal clipboard writes advertises
`{"method":"clipboard-writes","enabled":true}`. The default is disabled, so
headless observers do not become clipboard recipients. An eligible connection
must also subscribe to the pane. The last focused eligible connection wins,
with connection order as the fallback. Detached writes are dropped immediately.

Replies are binary records. Each starts with five little-endian `u32` values:
remaining record length, JSON header length, event kind, JSON decode allowance,
and cell count. The remaining length includes the last four prefix fields. The
prefix is followed by UTF-8 JSON and binary cell, image, or clipboard bytes.

| Kind | Rust payload | JSON header | Binary payload |
| --- | --- | --- | --- |
| `1` pane update | `PaneUpdate` | `PaneHeader` with `meta`, optional `frame`, changed `rows`, notifications, Find state, selection, errors, cache information, and graphics | Changed viewport cells, then supplemental cache cells |
| `2` execution | `CommandReply` | Execution reply directly, including `revision`, `execution`, and `metadata` | None |
| `3` clipboard write/clear | `clipboard::Write` | `destination` and `content` descriptors | Representation bytes in descriptor order |
| `4` Git metadata | `GitMetadata` | `id`, `directory`, and `branch` | None |
| `5` clipboard read | `ClipboardRead` | `pane` and `event` | None |
| `6` window resize | `WindowResize` | `pane`, `cols`, and `rows` | None |
| `7` image start | `ImageStart` | `pane` and image descriptors | None |
| `8` image chunk | `ImageChunk` | None | Up to 32 KiB of pixels |
| `9` image offer | `ImageOffer` | `id` and decode allowance in `bytes` | None |
| `10` pane notifications | `PaneNotifications` | `pane` and `messages` | None |
| `11` discard staged images | `ImageDiscard` | Image offer `id` | None |
| `12` pane error | `PaneError` | `pane` and `error` | None |

A pane update carries the latest error for its pane, after the effects of earlier
commands. If several occur before that update, the others arrive first as pane
error records. If the pane closes first, they all do. Identical errors that the
daemon itself repeats are merged.

Pane updates (`notifications`) and standalone alerts (`messages`) carry arrays
of objects such as `{"title":"Build","body":"Tests passed"}`. Missing text is
an empty string. Each array holds at most 64 alerts and 512 KiB of combined
UTF-8 text. Treat both fields as untrusted plain text.

`transport::Packet` is an enum of these payloads. Readers select the concrete JSON
schema from the record kind before decoding. Unknown kinds, fields from another
kind, duplicate fields, and binary payloads on metadata-only kinds are invalid.
There is no optional-field dispatch order. The allowance bounds JSON input,
parsing scratch, and storage expansion; readers validate it before typed parsing.
See [resource budgets](resource-budgets.md) for admission limits and the schema audit.

A full viewport arrives on subscription; later packets contain changed
rows. Before applying changed rows, shift the previous viewport by `row_shift`
rows, positive toward smaller viewport indices. Newly exposed rows are always
included in `rows`. Apply the same shift to soft-wrap flags. Metadata-only
packets have no cell data.

Clipboard packets are dedicated transient events. Their JSON header contains `destination` (`"clipboard"` or `"primary"`) and `content`.
A null `content` clears that destination. Otherwise `content` is a nonempty list
of descriptors, for example `[{"mime":"image/png","len":70},
{"mime":"text/plain","len":5}]`. The bytes for each representation follow the
JSON header in descriptor order, without separators or padding. The record
contains exactly the sum of these lengths and no cell data. A descriptor with
`len: 0` offers an empty value; an empty descriptor list is invalid. Apply each
event in wire order across all panes. These events contain no viewport or
selection metadata. Both explicit `copy` replies and unsolicited writes use
these packets. `SessionManager::poll_with_clipboard` delivers them in order.
They are neither coalesced into pane updates nor saved or replayed on reconnect.
Supported exact MIME names are `image/png`, `text/html`, `text/plain`, and
`text/plain;charset=utf-8`. Plain text must be NUL-free UTF-8; other formats
preserve arbitrary bytes. Both plain aliases must agree when supplied together.
Names are unique, and a packet carries at most four representations. Plain
text is limited to 4 MiB per representation and HTML/PNG to 8 MiB each, with
12 MiB total data and 16 KiB of clipboard metadata within the 64 MiB stream packet limit.
Application admission has a stricter 4 MiB total limit, including aliases.
Explicit user copy still omits HTML if generation or normalization fails or its
control-JSON budget would be exceeded. Clipboard stream data is always binary.
See [clipboard behavior](clipboard.md) for formatter limitations.
A stalled frontend's output has a 64 MiB capacity ceiling within the daemon's
128 MiB aggregate output allowance. Exhaustion can disconnect slow streams.
See [daemon frontend storage](resource-budgets.md#daemon-frontend-storage).
The client reader separately bounds retained storage to
64 MiB and 64 packets, including representation capacities.

Clipboard reads use a separate capability,
`{"method":"clipboard-reads","enabled":true}`. A desktop frontend advertises it
only if it can mediate consent and serve asynchronous reads. After attachment it
reports each destination's monotonically increasing clipboard `epoch` using
`clipboard-changed` with `destination` and `epoch`. Equal epochs are idempotent;
older epochs are invalid. Capabilities and epochs belong to this stream
connection and must be advertised again after reconnect.

Read events use kind `5` with a header `{"pane":2,"event":{...}}`.
The `event` contains one of these objects:

- `{"kind":"request","request":{"id":42,"destination":"clipboard","mimes":["text/plain"],"list":false,"name":"","granted":false,"epoch":null}}`.
- `{"kind":"cancel","id":42}`.
- `{"kind":"paste_text","serial":1,"destination":"primary","epoch":3}`.
- `{"kind":"paste_result","serial":1,"confirm":true}`.

An event accepts only the fields for its selected kind. Extra fields are invalid
even when their value is null.

Request IDs identify a transient native request, independently of the program's
Kitty `id`. A granted request carries `paste_serial` and `epoch`. The frontend
must match either paste event to a recent local gesture with the same serial,
pane, connection, destination, and clipboard epoch, and consume that gesture once. A server
flag or program-supplied name cannot authorize reading the desktop. Targets-only requests do not read
content and do not consume the one-use paste authorization. All other data reads
require explicit consent. `SessionManager::poll_with_clipboard_events` delivers
reads, cancellation, and writes in their shared wire order.

The frontend answers with `clipboard-read-result`, containing a `result` object
with `id`, `status`, `epoch`, `available` MIME names, and `contents` descriptors
such as `[{"mime":"text/plain","len":5}]`. Status is `success`, `denied`,
`unsupported`, `busy`, or `io_error`. Failures have no contents or targets.
Success can contain no matching representations. Metadata is limited to 16 KiB,
requested contents to four representations and 4 MiB total, and available targets
to 16 names and 4096 joined bytes. Names are at most 256 bytes. Read MIME data is
independent of the write-format allowlist.

For each payload chunk, send a newline-terminated JSON command
`{"method":"clipboard-read-data","pane":7,"id":42,"size":5}` followed
immediately by exactly `size` raw bytes. Chunks contain at most 16 KiB. The next
JSON command starts after those raw bytes, regardless of embedded NUL or newline.
Bytes follow descriptor order and must total exactly the declared lengths.
Finish with `clipboard-read-end` and the same pane and ID. This is the only raw
binary extension to the frontend command stream; attach, authentication,
heartbeats, and other commands retain their existing framing. Partial binary
chunks and result assembly have five-second deadlines. Invalid transfers can
detach the frontend. Late or foreign request IDs never complete another read.
The daemon allows 15 seconds for the initial result and adds 30 seconds when
an image offer or transfer is pending.

A genuine desktop paste uses `user-paste` with a new connection-wide `serial`,
`destination`, `epoch`, and bounded `mimes`. It supersedes unanswered reads routed
to this frontend, including a read in another pane. If native mode 5522 is active, the
daemon emits a native paste event and records a short-lived authorization for
one data read. Otherwise it returns `paste_text`. The frontend asynchronously
reads bounded text and returns `user-paste-text` with `serial`, `epoch`, and
`text`. The Rust client streams larger text using `user-paste-begin` with `size`,
then ordinary `paste-data` chunks and `paste-end`. The daemon returns `paste_result`.
When `confirm` is false, no reply is needed. When true, the daemon holds the
rejected text and accepts one `user-paste-decision` with the same pane and
`serial` and a boolean `approve`. The decision cannot supply replacement text.
The daemon keeps at most one confirmation per frontend until a decision
or cancellation. A new paste, clipboard generation change or loss of the
pane revokes it. Approval requires the same paste mode.

Scripted `paste` always inserts
text and cannot create clipboard grants. A client claiming desktop capability
is a trusted clipboard broker within the existing socket/authentication boundary;
a JSON field cannot prove a physical gesture.

The frontend matches a paste event to a local gesture for up to 30 seconds.
The daemon allows 30 seconds for the ordinary text reply and up to five seconds
to finish a chunked reply once it begins. A Kitty program has five seconds to
use its native paste grant to initiate a clipboard read.

`generation` identifies cached history for this pane and view. Clears, reflow,
screen switches, and resolved palette or appearance changes advance it. Discard
old cached rows when a nonzero generation changes, including on metadata-only
packets. Zero means the packet does not report cache state.

Within a generation, `cache_origin` counts rows pruned from the front. Identify
cached rows by `cache_origin + row` so surviving rows retain their identity.
Discard identities below the new origin and adjust pending local scroll targets
by its advance. `cache_valid_before`, when present, invalidates previously cached
rows at or beyond that screen row. Apply it before inserting the packet's viewport
and supplemental rows. Ordinary output invalidates the previously mutable screen
rows while preserving older history, even if the displayed viewport is unchanged.

An optional `cache` object supplies a starting history row and `row_flags`, one
flag per extra row. These cells follow the changed viewport cells in the packet. Cache
rows preserve the viewport's resolved colors, decorations, graphemes, and wide
cells. Each packet admits at most 512 supplemental rows and reserves at most
16 MiB for their encoded cell data, excluding JSON metadata. Each row reserves
`cols * (16 + 260)` bytes, including the maximum text length in every cell, even
when the actual text is shorter. Thus a 1,000-column packet admits at most 60
supplemental rows. Readers check this limit before allocating or decoding cells.
These wire limits are independent of client retention and Rust cell layout.

The daemon chooses up to five screens and 49,152 cells within the wire limit. It
skips prefetch when that window cannot cover a viewport, and sends only missing
parts as the window moves. Clients that keep history should also store each
viewport they receive, because the daemon repeats its rows as history only when
missing rows surround it. The daemon assumes that a client's cache holds at
least as many rows as that window, and that a new row replaces only rows at
least that far from it. A view scrolled into history can prefetch immutable rows
during output. A view that follows output, and rows of the live screen, wait for
100 ms without output. Synchronized-output holds suspend prefetching.

Viewport updates describe the latest state. While earlier output waits for the
socket, the daemon builds no new frame for that stream. Once the socket accepts
it, one frame carries all accumulated changes, and intermediate frames are never
sent. Notifications, clipboard events, errors, and replies are not skipped.

A frame can carry a replacement `hyperlinks` object with `targets`, an array of
OSC 8 URI strings, and `spans`, sorted disjoint `[start, end, target_index]`
ranges. Start is inclusive and end is exclusive, in row-major displayed cell
indices. Wide continuations are included. Adjacent ranges with one target may
cross a wrapped row. The target comes from Ghostty's grid-reference API, not
from the printed text. For example, `{"targets":["https://example.org/"],"spans":[[0,5,0]]}`
links the first five displayed cells.

Apply the replacement atomically with the packet's frame and row deltas.
An absent map keeps the displayed map; an empty map clears it. Reset maps on a
new connection or grid size unless the packet supplies a replacement. A map
requires a frame, but a target-only change can arrive with no changed rows.
Targets are captured with each client's viewport, including synchronized-output
holds. Hover and activation can resolve locally through
`ScreenSnapshot::hyperlinks.target_at(cell)`, without socket requests. Consumers
should retain the map and geometry they actually display before accepting link
actions, and refresh stationary hover when that displayed snapshot changes.
Locally predicted scroll snapshots expose an empty map until an authoritative
viewport is displayed. Their opaque hyperlink revision differs from the
authoritative snapshot, including when a late reply leaves prediction active.
Supplemental cached rows carry no targets. Hyperlink spans always index the
frame's viewport, not appended cached rows; apply a replacement after the
packet's row shift and row deltas without shifting the map separately.

Maps allow at most 16,384 spans and targets, 16 KiB per URI and 256 KiB of total
URI bytes. Invalid UTF-8, control characters, lookup failures or exceeded native
capture limits produce an empty map for the entire viewport. The decoder rejects
malformed map indices, overlapping or out-of-grid ranges and oversized maps.
Reusable Rust maps bound retained URI capacity to 256 KiB; target and span
vectors have the same count limits. Empty transitions release map allocations.

`scroll-to` takes an absolute history `row` and an increasing `serial`. Viewport
replies acknowledge the last applied serial as `scroll_serial`. The Rust client
draws cached history immediately. With a page of cached rows available on
either side, it sends the final target after 100 ms without input. A refill already
in flight also coalesces further cached targets. Returning to the live bottom
skips this debounce so the daemon's current cursor state can arrive promptly.
It sends `18446744073709551615` as the `row`, because output can move the bottom
past any specific row before the daemon applies it.
Near cache edges it requests a refill; cache misses pipeline at the connection's
frame interval while replies are outstanding, without waiting for a network round
trip. Commands that depend on the viewport flush the queued target first.
Apply row deltas from older replies too, since later packets depend on them.
Keep the latest local scroll target while reconciling older viewport replies.

The Rust client history cache retains at most 512 rows and 2 MiB per visible
pane, usually five screens. Row storage and overflow text count toward that budget. Clients
may evict or ignore supplemental rows without affecting authoritative viewport
deltas. Hidden panes release their cache. Unknown rows and search
highlights require an authoritative viewport reply.

Send the connection command `{"method":"ping"}` to check that the daemon's
event loop is responding. It replies with a zero-length record, four zero bytes,
without changing pane state or an in-progress paste. The Rust session client sends
a ping every ten seconds and closes streams that deliver no replies or output for
thirty seconds. Heartbeat replies do not wake the UI. `Packet::read_message`
returns None for these records; `Packet::read` skips them.

The `modes` array reports mouse tracking, focus reporting, whether the alternate
screen is active with mode 1007 enabled, and whether the program asked for mouse
input with Shift held (XTSHIFTESCAPE), in that order. Mouse tracking takes
precedence over alternate scrolling. Shift capture applies only while mouse
tracking is on.

Pane metadata includes required `progress` with named `state` and a validated
integer `percentage` from 0 through 100. States are `inactive`, `determinate`,
`error`, `indeterminate`, and `paused`; inactive requires zero. The stream
sends progress changes without a frame or rows. State snapshots and `metadata`
include the retained latest progress, including for hidden panes. `list` also
includes each pane's progress and each tab's selected source pane and progress.
See [terminal progress](progress.md) for transitions, expiry, and selection.

Pane metadata also includes nullable `program_status`, containing one representative
`record` and its pane-wide `count`. Tab lists add the selected source `pane`.
An explicit `metadata` reply adds `program_status_records`, an ID-sorted array of
all retained records with their original app values. Ordinary metadata carries
only the representative, with app inheritance resolved. Status-only changes use
metadata packets without cell rows and share connection frame pacing.
See [program status](program-status.md) for selection, limits and acknowledgement.

Pane metadata uses `unread_sequence` for the newest unread alert's sequence
number, or zero after acknowledgement. Send that sequence as `through` in
`mark-read` to acknowledge alerts without clearing newer ones. Listings use
the boolean `unread` field to indicate whether alerts remain.

For each row listed in the header, there are `frame.cols` cells in column order.
Cells are encoded as runs that share one style and can continue across rows.
Integers are little-endian. Each run has these parts in order:

| Part | Present | Contents |
| --- | --- | --- |
| Tag, 1 byte | Always | Bits 0–1: run kind. Bit 2: colors follow. Bit 3: flags follow. Bits 4–7: cell count from 1 to 15, or zero for a separate count |
| Count, `u16` | Tag count is zero | Number of cells |
| Colors, 10 bytes | Bit 2 | Foreground RGB, background RGB, decoration byte, underline RGB |
| Flags, 1 byte | Bit 3 | Cell flags |
| Text | Always | Depends on the run kind |

Colors and flags persist until a later run in the record replaces them. They
start as zeros in each record.

| Kind | Text |
| --- | --- |
| 0, ASCII | One byte from 1 to 127 per cell |
| 1, repeated | One length byte, then up to 15 bytes of UTF-8 text shared by every cell |
| 2, text | A `u16` length and that much UTF-8 text for each cell |

Length zero represents an empty cell. Lengths above 260, malformed UTF-8,
embedded NUL, unknown kinds, empty runs, and runs beyond the record's cell count
are rejected, as are truncated and trailing cell data. This is stream protocol
version 63. Clients must match the daemon's version.

Flag bits 0-5 mean bold, italic, faint, blink, strike, and invisible.
Bits 6 and 7 mark wide-character spacer tails and heads. These native layout
flags determine occupied columns, independently of the text's byte or codepoint
count. Decoration bits 0-2 encode no underline, single, double, curly,
dotted, or dashed as 0-5. Bit 3 enables overline. Bit 4 selects the independent
underline color. The underline uses the displayed text color by default.
Bit 5 marks an explicit cell background.

A viewport header may carry a `glyphs` update for the pane. A `replace` array
sets the complete glossary on attachment. A `patch` object supplies `defined`
glyphs and `removed` codepoints. Omission keeps the previous glossary. Each
glyph contains its codepoint, placement parameters, and a base64 outline. An outline
point contains signed little-endian 32-bit X and Y coordinates and one flag byte.
Bit 0 marks on-curve points and bit 1 marks the last point in a contour.
Cached rows use the same glossary as the viewport.

A `graphics` update replaces the viewport's image placements. Its `cell_pixels`
contains the owner's nominal cell width and height. Each placement is an array
`[image, layer, [column, row], [dx, dy], [width, height], [x, y, w, h], source_subpixels, fit_rows, sizing]`.
Clients can provide `cell_subpixels` with `resize` to report the viewport's
physical cell size in 16.16 pixels for clipping and text-area size reports.
`cw` and `ch` provide the integer cell metrics and serve as the fallback for
clients that omit `cell_subpixels`.
The optional `graphics.cell_subpixels` gives the owner's exact 16.16 cell size.
Use it to project non-Unicode `dx` and `dy` from physical pixels into the
viewer’s cell geometry. For a cell-sized axis, recover its cell span by adding
the offset capped at the nominal cell size minus one to the nominal extent
and dividing by the nominal cell size. Fit within that span minus the projected offset.
The image is a generation key. The `[x, y, w, h]` array is the source rectangle.
Unicode placements supply a fractional source rectangle in 16.16 pixels in
`source_subpixels`. Other placements set this field to `null`.
Unicode crops use logical columns. Relative placements use visual columns.
An optional `unicode_cell_pixels` pair gives the geometry basis for Unicode
crops when it differs from `cell_pixels`. Unicode placement offsets and sizes
use the same units as this basis, including 16.16 pixels for fractional cells.
When `frozen_cell_pixels` is present, lay out the placement using those cell
metrics in device pixels, including fractional values, then scale the result to
the current viewport's cells.
For a sizing box or a vertically clipped image, `fit_rows` gives the
`[top trim, row limit]`. Size the image, subtract the top trim in cell
heights from its drawing origin, and clip to that many rows starting at the
placement's cell. Other placements set this field to `null`.
`sizing` is `columns` or `rows` when only one axis is specified, and `native`
for unscaled pixels. Two-axis boxes and Unicode crops set it to `null`.
Placements are listed in paint order and may begin outside the viewport.
The `images` list describes new payloads as `[image, width, height, format]`.
Request graphics with `"graphics": true` in `attach`. A kind 9 offer announces
the decode allowance before the transfer. Continue reading regular records
while reserving that allowance, then send `{"method":"images-ready","id":1}`
with the offer's ID. IDs count from one on each stream. Kind 7 starts the
accepted transfer and declares the pane and image descriptors. Kind 8 records
carry the pixels in descriptor order, with packed
rows and no padding. Their JSON header length, decode allowance, and cell count
are zero. Count image chunks from one on each stream and send
`{"method":"images-received","through":12}` after reading their payloads. At most
eight image chunks can be outstanding. A kind 1 viewport update can use any
subset of the completed transfer's descriptors. Apply the referenced pixels
with that update and release the entire transfer. A kind 11 record discards
the most recent image offer or batch by its offer ID. It may follow any
complete record in that transfer. The stream stages
one transfer at a time. Regular records, including text and resize updates
for the pane receiving images, can interleave with the chunks.
An update containing only graphics uses the pane's last received frame.
The daemon allows up to 30 seconds of inactivity while waiting for admission.
Keep sending heartbeats while waiting for decode capacity. Accepted payloads
have 30 seconds plus time at 128 KiB/s for the image and any interleaved
regular records before the daemon closes a stalled stream.
After a write half-close, the daemon drains accepted transfers within the
connection deadline. Pending offers without acceptance are dropped. A pane
notification can arrive in its own record during a transfer or before the pane
closes.
Unless `replace` is true, a placement can reuse pixels from the previous
viewport. An empty placement list clears displayed images. Omitting
`graphics` keeps the preceding placement list.

Frames include `cursor_blink`, the effective Ghostty blink state, and `mouse_shape`,
the pinned Ghostty W3C pointer-shape enum. Shape 8 is text and shape 0 is the
ordinary pointer. OSC 22 with an empty name restores text; unknown names leave
the previous shape intact. Pointer changes remain live during synchronized-output
holds. The `style` stream command takes `style` and `blink`
to configure per-view cursor defaults. Explicit program changes take precedence
until a program reset selects these defaults again.

The optional boolean `cursor_password_input` reports password entry and defaults
to false when absent. A pane's PTY is treated as a password prompt while canonical
input is enabled and echo is disabled. This flag can change in a frame with no
changed rows, including during synchronized output. It also applies when the
cursor is outside the viewport.

The Rust `transport::Packet::read` and async reader share the same validation.
`PaneHeader` dimensions, row indices, shifts, and cache boundaries are checked
before allocating cells. Clipboard descriptor lengths must equal the framed
binary byte count before allocating representation buffers.

Handshakes are limited to 4 KiB; control and stream commands to 1 MiB; replies
and viewport packets to 64 MiB. Pastes use UTF-8 chunks with a 4 MiB total limit.
See [remote daemons](remote-daemons.md) for authentication, connection budgets,
and saved destinations, and [background sessions](terminal-sessions.md) for
persistence and scheduling.
