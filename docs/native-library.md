# Native terminal library

Gmux builds [libghostty-vt 1.1.0](https://lib.ghostty.org/vt/1.1.0/) from its
official source and dependency tarballs. The release corresponds to commit
`58deb5fb92503433c9da25047f9e7932b0ef1a2c`, the peeled `vt-1.1.0` tag.
Both archives come from `https://release.files.ghostty.org/libghostty-vt/1.1.0/`:

| Archive | SHA-256 |
| --- | --- |
| `libghostty-vt-1.1.0.tar.gz` | `e6bc7f1299b57c74c61fbf8d8a05cc102974d0a848731dae568bb7a362eee570` |
| `libghostty-vt-1.1.0-deps.tar.gz` | `a4165a3ad16193a0740eb77d1b1379d43cfd90f42d42a89bf74ce21794eb5ac8` |

The bootstrap pins Zig 0.17.0 and its Linux x86-64 and AArch64 archive checksums.

```sh
./scripts/bootstrap-ghostty.sh
```

Bootstrap builds only the VT library, with SIMD enabled, `ReleaseFast`
optimization, and the architecture's baseline CPU target. After downloading the
archives and compiler, the build resolves all Zig packages offline through
`--system` and the release dependency bundle. The downloaded archives and the
compiler's cache stay under this checkout's `.deps/`. Bootstrap does not install
Zig or Ghostty globally. Run and install scripts refresh the library when its
build ID changes.

Finished builds are shared between checkouts and worktrees in
`~/.cache/gmux/libghostty/`, or `$XDG_CACHE_HOME/gmux/libghostty/`. The build ID
covers the bootstrap script, patch contents, and architecture, so checkouts with
different patches never share a library. Each checkout gets its own copy in
`.deps/ghostty`, and only builds from freshly extracted and patched sources enter
the cache. Entries are about 40 MB each and are not pruned; delete the directory
when no bootstrap is running to reclaim space.

| Option | Effect |
| --- | --- |
| `--rebuild` | Builds again and replaces the installed and cached copies. |
| `--no-cache` | Neither reads nor writes the shared cache. CI uses this and caches `.deps/` itself. |
| `--source` | Extracts the patched source in `.deps/` for reading or patch work, without building. Edits there do not affect bootstrap builds; add them to a patch. |

The [media-key patch](../scripts/patches/ghostty-media-keys.patch) adds seven Kitty
functional codes still absent in the release. It changes no public headers or
ABI. The [clipboard-read patch](../scripts/patches/ghostty-clipboard-reads.patch)
adds owned deferred requests for asynchronous desktop access. The
[snapshot-state patch](../scripts/patches/ghostty-snapshot-state.patch) adds
streaming checkpoint encoding without parser or image transfer continuation,
a fresh-shell handoff, and filtering of control characters in decoded text cells. The
[glyph patch](../scripts/patches/ghostty-glyphs.patch) exposes pane-local outlines
and updates Glyph Protocol placement and responses. The
[Kitty limits patch](../scripts/patches/ghostty-kitty-limits.patch) bounds
transfer and storage resources. The
[Kitty budget patch](../scripts/patches/ghostty-kitty-budget.patch) and the
[Kitty media patch](../scripts/patches/ghostty-kitty-media.patch) let the daemon
share one image budget between panes and read image files off its main thread. The
[Kitty animation patch](../scripts/patches/ghostty-kitty-animation.patch) ticks
visible images and reports changed frames. The
[Kitty geometry patch](../scripts/patches/ghostty-kitty-geometry.patch) preserves
clipped placement footprints and projects them for each viewport. The
[visibility patch](../scripts/patches/ghostty-visibility.patch) lets the daemon
set the pane visibility used by Ghostty's DEC 2033 reports. The [zero-width
patch](../scripts/patches/ghostty-zero-width-dirty.patch) redraws a row when a
combining mark joins a cell that was already displayed. The [default-color
patch](../scripts/patches/ghostty-default-colors-dirty.patch) redraws every row
when the default colors or reverse video change. The [column-mode
patch](../scripts/patches/ghostty-column-mode.patch) keeps the pane's width when
a program sets DECCOLM, since the size owner controls the grid. The [erase-above
patch](../scripts/patches/ghostty-erase-above.patch) lets Clear Screen keep the rows
that hold unfinished input. The [command-clear
patch](../scripts/patches/ghostty-command-clear.patch) moves the screen into
scrollback when a command clears it before printing, so the command's output can
still be found from its prompt. An external
`GHOSTTY_PREFIX` must provide this exact revision with the integration patches.
Ghostty implementation types stay inside the C bridge; Rust and frontend clients
use Gmux's declarations.

Gmux registers its Wuffs PNG decoder through the public `libghostty-vt` system
interface and caps decoded images at 32 MiB. Bootstrap copies the pinned Wuffs
source and license from the release dependency bundle into `include/gmux/` under
the build prefix. External `GHOSTTY_PREFIX` builds need `wuffs-v0.4.c` and
installations also need `wuffs-LICENSE-MIT` in that directory.

The installed daemon loads `libghostty-vt.so.1` from its private `lib/gmux`
directory. Upstream's stable 1.x C ABI does not cover Gmux's added patch functions,
so an unpatched system library cannot replace this build. The library has its
own release cycle, independent of the Ghostty desktop app.

[Saved checkpoints](terminal-sessions.md#scrollback-checkpoints) require the exact
source revision. Upstream versions snapshot bytes separately from its C ABI and
may change them in any release. Checkpoints from another pin are rejected with
a warning. Export needed text with `gmux read` before replacing the old daemon.

The decoder restores both native screen buffers directly. Gmux accepts only
empty parser continuations, applies current retention limits before prepending
older pages, and compresses history as it loads. For buffered pages, Gmux
sizes hyperlink storage from the entries and cell references present
in the snapshot. A pane is installed only after the decoder validates the final
record and consumes the entire payload. The allocator is bounded during decoding
and remains valid for the restored terminal's lifetime. The bridge installs
fresh host callbacks and Rust sizes the viewport from the validated grid.

## Optional VT replies

The daemon sends replies to the querying pane's PTY. Local and remote frontends
follow the same rules.

| Request | Behavior |
| --- | --- |
| DA1 (`CSI c`) | `CSI ? 62 ; 22 c` reports VT220 with ANSI color. With an eligible clipboard recipient, `CSI ? 62 ; 22 ; 52 c` lets applications such as Neovim detect OSC 52 writes. Clipboard reads have their own permission policy. [Recipient rules](clipboard.md#application-writes) · [Feature 52](https://github.com/contour-terminal/vt-extensions/blob/master/clipboard-extension.md) · [Neovim](https://github.com/neovim/neovim/pull/34860) |
| DA2 (`CSI > c`) | `CSI > 1 ; 0 ; 0 c` gives the VT220 model with zero firmware and ROM fields. DEC-aware applications use the model to select terminal behavior. XTVERSION (`CSI > q`) identifies Gmux and its version. [Terminal identification example](https://github.com/D-Modem/bbs/wiki/Terminal-Identification) |
| DA3 (`CSI = c`) | `DCS ! \| 00000000 ST` gives a zero unit ID. The query serves hardware inventory on DEC terminals, so the reply contains no host or pane identifier. [DEC VT520 manual](https://vt100.net/dec/ek-vt520-rm.pdf) |
| ENQ (`0x05`) | Silent, matching xterm's default empty answerback. Legacy hosts use answerback for terminal identification. [DEC VT101 guide](https://vt100.net/dec/ek-vt101-ug-002.pdf) · [xterm manual](https://invisible-island.net/xterm/manpage/xterm.html) |
| Visibility (DEC 2033) | `CSI ? 998 n` queries once. Each `CSI ? 2033 h` reports immediately and enables changes until `CSI ? 2033 l` or reset. Replies are `CSI ? 999 ; 1 n` when any local or remote window shows the pane and `CSI ? 999 ; 2 n` otherwise. Inactive tabs, minimized or suspended windows and headless observers do not count. |
| Window title (`CSI 21 t`) | Silent. VTTEST uses this query to verify xterm title reporting. Reporting it would send program-controlled text back as PTY input. [VTTEST window reports](https://github.com/ThomasDickey/vttest-snapshots/blob/master/xterm.c#L513-L609) |
| DECRQCRA and XTCHECKSUM | Reporting is off because checksums can reveal screen contents. VTTEST uses rectangular checksums to verify rendered cells. With reporting off, XTCHECKSUM is ignored and the checksum extension stays at the library default of zero. [VTTEST checksums](https://invisible-island.net/vttest/vttest-checksums.html) |
| Unrecognized OSC and APC | Discarded. The hook is for specific extensions, such as handling APC commands in a Kermit client. Gmux leaves the callback unset and the capture limit at zero. [Libghostty hook](https://lib.ghostty.org/vt/guide-custom-sequences.html) · [Kermit APC](https://www.kermitproject.org/ck10commandref.html) |

## Grapheme storage

The pinned engine retains one base codepoint and at most 64 suffix codepoints
per cell. Gmux preserves that complete value, up to 260 UTF-8 bytes, in live
frames, history, search, copies, and saved scrollback. Additional suffixes follow
Ghostty's own retention behavior. Column width and wide spacers always come
from the engine.

Rust cells hold up to 15 text bytes inline and share longer text through an
`Arc<str>`. Ordinary cells allocate no text storage. The C bridge lends each
changed cell synchronously using a single bounded stack buffer; native pointers
never enter retained Rust cells or the wire format. Unchanged rows keep their
owned text, including while synchronized output freezes a view.

The stream uses explicit byte lengths and a 64 MiB record cap. Each daemon output
buffer and client input queue has a 64 MiB ceiling within its process-wide
[resource budgets](resource-budgets.md). These limits accommodate a
maximum-sized grid of maximum-length native clusters plus history prefetch.
The client history cache retains at most 2 MiB including overflow text and row
storage, evicting complete rows when needed. Shared text is charged separately
for every owning cell to keep admission conservative. Long-heavy history can
therefore offer less local scroll prediction; daemon-provided views remain
complete. Existing copy and checkpoint limits still apply to total output;
remote control JSON replies retain their independent 16 MiB limit.

## Release security fixes

The library includes the terminal fixes from the
[Ghostty 1.4.0 release](https://ghostty.org/docs/install/release-notes/1-4-0).
The vendored Bash and Zsh integration also comes from that release. Applicability
of the [upstream advisories](https://github.com/ghostty-org/ghostty/security/advisories)
follows Gmux's daemon-owned terminal and separate GTK/GSK frontend.

| Advisory | Gmux applicability |
| --- | --- |
| [w9q4-5jvv-mcv4](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-w9q4-5jvv-mcv4), cursor-page corruption during clear | Applies to native terminal output with small scrollback limits. The release migrates cursor style and hyperlink ownership before pruning. |
| [qjfx-r533-6vx3](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-qjfx-r533-6vx3), one-row line-limit use-after-free | Applies because Gmux supports line limits and one-row terminals. The release rebuilds cursor state after pruning. |
| [2r63-vmw6-3m3c](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-2r63-vmw6-3m3c), shell directory escape injection | Applies to the vendored Bash/Zsh scripts. Release scripts strip control characters from directory and hostname reports; Zsh prints backslashes literally. |
| [jqr7-69mm-v35h](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-jqr7-69mm-v35h), narrowing very wide pages | The native decoder and resize fix is included. Gmux already bounds live grids to 1,000 cells per axis and validates decoded dimensions before installing the terminal. |
| [3r5j-c6rj-xq2v](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-3r5j-c6rj-xq2v), Kitty clipboard alias growth | Relevant when Gmux enables its clipboard-write callback for attached clients. Native Kitty transactions now have bounded alias storage; Gmux separately bounds its supported text, HTML, PNG, and clear offers. |
| [mhff-mv4q-fp63](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-mhff-mv4q-fp63), Kitty graphics validation | Native parsing fixes are included. The daemon defaults to direct-data loading and can opt into [local transfers](renderer.md#kitty-graphics). GTK draws the decoded images from viewport updates. |
| [4hwh-wx3w-3fqg](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-4hwh-wx3w-3fqg), carriage-return paste checks | Interactive text pastes use the native mode-aware check and require confirmation on rejection. Scripted input permits multiline text. |
| [hp9c-qp4q-cpw3](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-hp9c-qp4q-cpw3), [hcr9-7hcr-mjm8](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-hcr9-7hcr-mjm8), tmux control mode | Gmux does not use Ghostty's tmux control-mode client. Ordinary tmux output is parsed as terminal data. |
| [v8cw-fg4j-jcc4](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-v8cw-fg4j-jcc4), [mxqx-236q-wrv7](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-mxqx-236q-wrv7), [mfw9-xcr3-7gfp](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-mfw9-xcr3-7gfp), [cw69-wm67-5pv8](https://github.com/ghostty-org/ghostty/security/advisories/GHSA-cw69-wm67-5pv8), macOS paste/file/URL handling | Gmux is Linux-only and does not use Ghostty's desktop drag/drop, file execution, URL opener, or renderer. These desktop fixes do not change Gmux's GTK behavior. |
