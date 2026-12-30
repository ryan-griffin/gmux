# Terminal rendering

The GTK frontend draws terminal cells with GSK render nodes. Ghostty parses PTY
output in the daemon; fonts and render nodes stay in each frontend.

## Registered glyphs

Programs can register monochrome OpenType `glyf` outlines at U+100000–U+1003FF
using the [Glyph Protocol](https://github.com/raphamorim/rio/blob/main/specs/glyph-protocol.md).
The support reply advertises `glyf`. Coverage queries report registered glyphs
and return `unknown` when coverage depends on the frontend's fonts.

Registrations belong to one pane and follow it across clients and reconnects.
Replacement and clearing apply to existing cells, including scrollback. A full
terminal reset clears the glossary. Checkpoints retain the original codepoints.
Copy and search also use the original text.

The renderer clips each outline to its cell span and uses the cell's displayed
foreground. It reuses vector paths and rebuilds rows affected by glossary
changes. On Cairo it also caches up to 2 MiB of glyph textures per renderer.
A pane can hold 512 KiB of decoded outlines, with up to 64 KiB of points
per glyph. Registrations may be replaced or cleared to free space.

## Kitty graphics

The GTK terminal supports [Kitty graphics](https://sw.kovidgoyal.net/kitty/graphics-protocol/)
over direct PTY transfers, including chunked RGB, RGBA and PNG data, zlib
compression, animations, and Unicode and relative placements. Use
`kitten icat --transfer-mode=stream image.png` to display an image. GTK renders
the PNG samples from the daemon's Wuffs decoder as sRGB.

The daemon accepts inline data from local or remote shells. Start it with
`GMUX_KITTY_LOCAL_TRANSFERS=1 gmux serve --background` to also accept file,
temporary-file, and POSIX shared-memory transfers. libghostty accepts temporary
files marked `tty-graphics-protocol` under `TMPDIR`, `/tmp`, or `/dev/shm`.
With this setting, pane output can ask the daemon to read files and consume
temporary files and shared-memory objects on its host. The sending application
and daemon need access to the same transfer files or shared-memory objects.
Give each transfer its own name and leave it in place until the daemon has
processed the request. Temporary-file and shared-memory cleanup unlinks by name.
The daemon reads these inputs on two workers. Each read pauses output from its
own PTY until it finishes or times out after 30 seconds. If both workers are
occupied, the terminal returns an image transfer error. Viewers receive the
resulting images through their usual graphics stream.

The GTK frontend reports pane and cell sizes in device pixels. Native-size
placements use one device pixel per source pixel at any display scale.
Fractional cell metrics are used for clipping and SGR pixel mouse reports.

Images follow their placements when scrolling and switching screens. An explicit
row and column box fits the source aspect ratio. When margins clip an image,
the terminal keeps its column span and surviving rows across font changes
and restart. Each viewer projects the original image using its cell metrics
and clips it to the surviving rows. Animations advance while visible in a
subscribed viewport. During synchronized output, resizing an existing viewport
can expose more of its frozen frame. Placement sizing uses the captured cell
metrics until the hold ends. A new viewport waits for a complete frame when it
joins a hold with image placements.
Cached scroll previews show text until the daemon sends the requested viewport.
Text and viewport sizing can update while an image transfer is in flight.
New image placements become visible once their pixels arrive. When an application
repeatedly replaces an image at the same placement, slow viewers finish the
current frame and skip ahead to the latest one.
Each screen can retain 32 MiB of pixels, enough for a 3840×2160 RGBA frame,
along with up to 4,096 images, 4,096 placements, and
32,768 additional animation frames. When images exceed the pixel or image count
limit, unused images are evicted first. The daemon shares a 256 MiB retained
pixel budget across all screens and makes room within the requesting screen.
Each transfer can buffer or inflate up
to 34 MiB, and a chunked transfer fails once its chunks exceed the 32 MiB screen
limit. An image being replaced stays visible until its replacement finishes or
fails. Each viewport draws up to 4,096 regions, giving fixed and
relative placements priority over Unicode placeholder runs. A frontend receives
pixel data only when a visible image generation is absent from its previous
viewport. The GTK renderer reuses textures for retained generations and draws
placements at their protocol layer and z-index.

## Implementation

`crates/gtk/src/renderer.rs` retains row nodes and shapes text through Pango. Compatible
glyphs share text nodes across font fallback changes when their ink does not
overlap. Cell graphics flush pending text batches to preserve paint order.
Backgrounds, underlines, and overlines precede text; strikethrough follows text.
Decorations and cursors use cell geometry. Single, double, curly, dotted, and dashed
underlines preserve independent RGB or palette colors. Unset underline colors
follow displayed text, including selection and block cursor colors. Faint and
invisible rendition applies to decorations as well as glyphs. Row background scans
collect decoration presence so rows skip absent decoration passes. Opaque dotted
and dashed runs share a GSK repeat tile when their device-pixel phase repeats
exactly. Short runs, faint colors, negative origins, and other scales use snapped
rectangles to preserve coverage and blending.

Adjacent printable ASCII cells with matching text styles and foreground colors
shape together, enabling the selected font's default ligatures and contextual
substitutions. Whitespace, style and foreground color changes, text blink boundaries,
selection boundaries, block cursors, and row ends separate these runs. Background colors paint separately
and do not split shaping. Each shaped cluster starts at its terminal column, so
ligatures preserve cursor and selection geometry. Other left-to-right Unicode
cells retain independent shaping for combining characters, fallback fonts, and
wide glyphs.

The GTK frontend automatically applies Unicode bidirectional ordering within each
physical row, with a left-to-right base direction. Right-to-left runs shape as
joined text through Pango, so Arabic letters keep their joining forms even when
selection, cursor, or color changes cross the run. The daemon, Find, clipboard,
and accessible text retain logical order; painted cursor positions, hit
regions, and accessibility bounds use visual order. Selection ranges, including
rectangles, refer to logical cells. Rows that need reordering retain their
visual map across unchanged text layouts;
ordinary left-to-right rows allocate no map.

Output, selection, search highlights, and block cursors invalidate affected rows.
Cursor blinking uses GTK's blink cycle, enable preference, and inactivity timeout.
Input restores the visible phase and extends the desired deadline while retaining
a pending source. An early wake rearms without hiding the cursor. GTK timing
changes restart the local delay; only effective default enablement changes send
a daemon style update. Only mapped, focused panes in the active window
schedule a blink source, and program cursor visibility and blink modes stop it.
Block cursor transitions rebuild only the cursor row; bar and underline cursors
reuse all row nodes. During detected password entry, GTK draws a steady Adwaita lock
at the cursor when it is in view and sets the input method's purpose to password
with the private hint. OSC 22 pointer shapes apply to the terminal canvas through
GTK's native W3C cursor names. OSC 8 hover uses the
same pointer owner, so leaving a link restores the current OSC 22 request even
when the frame's pointer code is unchanged. Sparse hyperlink maps sit beside
the fixed cells. GTK captures the map and geometry after painting, and link
hover with Ctrl changes only affected row backgrounds and decorations, retaining
glyph nodes and shaped text. The active captured span uses Ghostty's single/double
underline rule with the program's underline color, opacity and concealment.
Link hit testing and styling add no socket requests and copy no URI strings.

SGR 5 and 6 both blink text and its decorations at GTK's cursor blink cycle;
libghostty exposes one boolean for both sequences. SGR 25 or 0 resets the attribute.
The bridge and wire protocol use cell flag bit 3. Visible snapshots, styled
history, scroll caches and restored history preserve this flag.

Text blinking retains shown and hidden row nodes, sharing unchanged glyphs and
backgrounds. Phase changes rebuild no rows, create no glyph nodes and do no
shaping. Blink boundaries separate shaping and glyph batches; compatible batches
can still span nonoverlapping ink. Underlines, hover underlines, overlines and
strikethrough blink with their cells. Cell and selection backgrounds and cursor
geometry follow their own state. Selection, explicit underline colors, faint text,
concealment and wide glyphs keep their normal rules.

Each pane with visible blinking ink uses one sleeping timeout for the next
half-cycle. Blank cells without decorations, concealed text and ink outside the
allocation do not keep it running. Text blinks in mapped panes of the active
window, independently of keyboard focus and cursor visibility. Unmapping,
unrooting, window deactivation, exit, removal of blinking content and teardown
stop the source and restore readable text. Disabling GTK's `gtk-enable-animations`
or `gtk-cursor-blink` also shows steady text. Changing `gtk-cursor-blink-time`
restarts the visible phase with the new timing. The cursor's inactivity timeout
applies only to the cursor. Text phase changes stay in the frontend and do not
alter accessible text, selection, search, copy output or daemon state.

Font, Pango context, cell metrics, theme, and pixel alignment changes invalidate
the relevant caches. Scrolling reuses rows after comparing overlapping content.
The shape cache holds at most 4096 entries per pane, with a 1 MiB budget for keys,
glyph arrays, and entry payloads. Larger shapes render without entering the cache.
Shared Pango fonts and spare hash-table capacity are outside that payload budget.

Borders, blocks, decorations, and cursor edges snap to device pixels, including
fractional scales and pane positions. All Unicode Box Drawing characters
(U+2500–U+257F) use cell geometry rather than the font. Mixed-weight and rounded
joins share their stroke placement with the straight lines. Double borders keep
both rails aligned to the cell edges. Block cursors span both cells of a wide
glyph. Faint text uses node opacity so color emoji dim with other text.

`TerminalCanvas` implements `GtkScrollable` inside a `GtkScrolledWindow`.
Its vertical adjustment maps logical pixels to Ghostty history rows. GTK handles
scrollbars, wheel and touchpad scrolling, and momentum. Mouse-tracking programs
receive vertical and horizontal wheel presses and side-button presses and
releases. Hold Shift to scroll history or select text locally, unless the program
[captures Shift](ui.md#menus-and-focus) too.

The canvas also implements `GtkAccessibleText`. It exposes Unicode viewport
text, character offsets, caret, selection, text boundaries, and cell extents.
Color-only updates reuse text mappings. Text or layout changes rebuild the
viewport text, with retained buffers capped after shrinking. Wide glyphs expose
two-cell bounds, and combining characters share their glyph's bounds.
Rectangular selections expose a separate accessible range per selected physical
row, excluding other columns and row separators. GTK character ranges cannot
represent half of a wide glyph, so those ranges include the complete glyph.

## Validation

```sh
python3 scripts/check.py --native --only text-blink renderer terminal-input
GSK_RENDERER=gl python3 scripts/check.py --native --skip-build --only renderer
```

`renderer-check` compares text nodes against independent Pango layout drawing
and checks cell graphics, styles, selection, cursors, fractional alignment,
and retained rows. Box drawing checks cover the entire block, including mixed
and double joins, dash counts, diagonal corners, and faint coverage at integer
and fractional scales on Cairo and the selected backend. Cache comparisons use
exact pixels from a Cairo renderer.
Blink checks compare both phases, decorated blanks, concealment, colored emoji,
wide/combining glyphs, selection, search, hover and all cursor shapes. An independent
concealment transformation checks hidden-phase pixels with the independent Pango
oracle's per-cell tolerance for synthetic italic edge clipping. Cache comparisons
remain exact. Blink fixtures also check scroll reuse, shaping boundaries, desktop
preferences, source reuse, focus independence, unmapping, unrooting and teardown.
The renderer suite also drives allocated cursor test widgets through native
Wayland input, checking pointer initialization, focus, unmapping, window
activation, activity deadlines, timing preferences, default notifications, input
burst source reuse, and blink timeout teardown. Independent rectangle scenes
check dotted/dashed phase, clipping, colors and faint opacity at fractional scales
on Cairo and the selected GPU backend.
The renderer also checks Arabic glyph forms against independent Pango shaping
and verifies that cursive strokes cross cell boundaries. The native input suite
checks visual drag selection and logical clipboard output in the real frontend.
An included synthetic OpenType font checks multi-cell ligatures, contextual
substitutions, and boundaries without relying on installed programming fonts.
The selected GTK backend still handles the glyph and geometry checks.
Ligature checks compare each operator against independent Pango drawing on that
backend as well as exact pixels from the cache reference.
Vulkan texture rendering can produce transient pixel differences between
identical scenes, so it is unsuitable as the default cache reference.

To compare caches on the selected backend explicitly:

```sh
GSK_RENDERER=vulkan target/debug/examples/renderer-check \
  --cache-renderer selected --output artifacts/renderer-gpu-cache
```

A mismatch saves actual and expected PNGs, serialized nodes, and a JSON report
with changed-pixel counts and bounds. Outputs go under `artifacts/`.
Saved nodes use the scene's surface position for pixel snapping. When inspecting
pixels with `gtk4-rendernode-tool render`, use `--dont-move` and `--bounds` with
the original viewport. Autosizing to glyph ink bounds can add a fractional
translation after snapping.
The native input suite checks keyboard input, pointer selection, accessible text,
scrolling, and the Wayland clipboard. See [testing](testing.md) for prerequisites.

## Benchmarks

```sh
cargo build --release --locked --example renderer-benchmark
GTK_A11Y=none GSK_RENDERER=vulkan dbus-run-session -- \
  target/release/examples/renderer-benchmark --frames 60 --cols 120 --rows 40 \
  --output artifacts/renderer-benchmark
```

Use `--font 'JetBrains Mono 12'` to measure an installed ligature font. The code
fixture includes common programming operators alongside the other workloads.
The TUI fixture includes a rounded box border. The RTL fixture measures joined
Arabic runs and reuse of their visual cell maps. The unique-text fixture changes
identifiers on every update to measure shaping when the text is absent from the
cache. The decoration fixture draws all five
underline styles with independent colors and overlines. The cursor-blink workload
alternates block cursor visibility without changing terminal cells.
Use `--blink` for no-blink, one-cell, full-screen and alternating-cell text
phases. These workloads assert that warmed phase changes rebuild no rows or
glyph nodes. Allocation counters cover Rust scene preparation; GTK/Pango/GSK
allocations are outside those counters.

The benchmark records scene preparation separately from rendering and texture
readback, plus row rebuilds, shape-cache entries, and cache payload bytes.
Readback forces completion; these timings include texture allocation and CPU
readback, and exclude PTY parsing, transport, and window composition. They do not
measure application FPS.
See [performance](performance.md) for process and input-latency measurements.
