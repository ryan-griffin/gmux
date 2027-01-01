# Shell integration

Gmux automatically loads its packaged hooks in new Bash and Zsh login shells.
It preserves startup files and existing prompt/preexec hooks. The hooks report
OSC 133 prompt, input, command-start, and command-end markers. Gmux also accepts
markers from other shell integrations, including shells with native OSC 133
support. Unsupported shells start normally and use foreground-process detection.

## Bash prompt hooks

Existing `PROMPT_COMMAND` hooks run before Gmux's and see the original `$?` and
`PIPESTATUS`. Gmux wraps a string value together with its own hook, and adds a
separate entry to an array.

Text that these hooks print is not part of the preceding command's output. To
report the end of a command before they run, Gmux adds a substitution to a string
value. Before Bash 5.3, or when `PROMPT_COMMAND` is exported, this forks a subshell for
each prompt, which takes about 1 ms and also runs a `CHLD` trap. An array in Bash 5.1 or
later, and bash-preexec's `precmd_functions`, get a first entry instead, without a fork.
Text from a hook that is added in front of Gmux's afterwards is still included. A
`DEBUG` trap also runs for Gmux's own hooks, so a trap that starts a timer starts it at
the prompt.

Gmux writes its markers to the terminal, so they stay out of files that `exec`
redirects standard output to. Bash writes the prompt itself to standard error,
so redirecting that also redirects the markers inside the prompt and the one
that reports a command starting.

Command tracking works with and without the `promptvars` option. While it is
off, and always before Bash 5.3, `PS1` keeps Gmux's markers when a command runs,
and a new value assigned later is not marked.

`PS2` always keeps its markers. Bash can run the first commands of a paste and then
ask for the rest at `PS2`, and Clear Screen needs the markers to keep that input. The
last command output then covers all commands of the paste, with the continuation prompt
and the text typed there. Selecting output at a cell stops at that prompt. The markers
are control characters that only act in a prompt, so they have no effect when `read` or
a command prints `PS2`.

Bash 4.4 and 5.0 run prompt hooks after each command of a paste when bracketed paste is
turned on, which is off by default there. The output of the pasted commands may then not
be available, and Clear Screen can hide unfinished input.

## Zsh prompt hooks

Gmux also leaves text printed by `precmd` hooks out of the preceding command's
output, together with Zsh's mark for a missing final newline. While a command
runs, `PROMPT_EOL_MARK` holds an extra marker that Zsh prints before it runs any
hook. This needs the `prompt_sp` and `prompt_cr` options, which are set by
default, and a `PROMPT_EOL_MARK` that is not read-only. Otherwise the text is
included. It is also included for a command that sets `PROMPT_EOL_MARK` itself,
such as sourcing `~/.zshrc`.

Zsh prompts have no markers of their own when the `prompt_percent` option is off,
or when a theme's `precmd` hook always moves itself last and sets `PS1`. Gmux then
adds them when the line editor starts. If a line starts with text there, such as
after `print -z`, `push-line`, or `!!` with `HIST_VERIFY`, the output of that command
may not be available, and the command state can be unknown until it finishes.

## Cursor style

Bash and Zsh use a bar cursor at the prompt and restore the terminal's default
cursor style before running a command. The default is a block, so applications
such as plain Vim inherit a block even though the prompt uses a bar. Zsh's vi
command mode uses a block at the prompt.

Default Cursor Style in Preferences changes the style inherited by commands.
Applications can override it with their own cursor requests, including changes
for editing modes. Existing profiles retain their saved default; choose Block
to use a block in applications that do not request a shape.

## Navigation and output

Use Ctrl+Shift+Up and Ctrl+Shift+Down to go to the previous and next prompt.
The Terminal Actions menu and command palette also offer these actions, plus
Select Last Command Output and Copy Last Command Output. Right-click an output
cell to select or copy the command output containing that cell. Output selection
excludes the prompt, input, and text printed after the shell reports the end of
the command. It copies wrapped text as logical lines. A command that clears the
screen itself, such as `clear; make`, has no last command output, but its output can
still be selected at a cell.

Navigation and selection belong to the requesting window. They do not move
another window's viewport. Command state belongs to the shared terminal session
and survives frontend reconnects.

Gmux retains at most 2,048 primary prompt anchors per pane. History pruning
releases discarded anchors. Right, continuation, and secondary prompts do not
create navigation stops. A repeated marker on the same tracked row updates that
prompt's anchor. OSC 133 supplies no command identity, so Gmux cannot distinguish
every possible custom prompt rewrite from a new prompt. Navigation and command
output actions are unavailable in alternate screens and during synchronized
output holds.

## CLI and socket API

```sh
gmux info --pane 2 --json
gmux output --pane 2
gmux output --pane 2 --column 0 --row 12
```

`info --json` returns `meta.command` with `phase`, `at_prompt`, `command`,
`command_truncated`, and `last_exit_code`. Phases are `unknown`, `prompt`,
`input`, `running`, and `complete`. The command text is present only when the
shell sends it, with a 4 KiB UTF-8 bound. The packaged hooks currently omit it.
The last exit code is `null` until reported and after a command finishes without
a status. A prompt following an unfinished command clears its unknown exit
status. Empty input and prompt redraws in the packaged hooks preserve the last
reported status.

`meta.busy` tells whether closing the pane would interrupt something:

- The hooks report a running command, or another process group is in the foreground.
- The shell has a background or suspended job. Processes that ignore the hangup, such
  as those of `nohup`, do not count. Disowned jobs and Zsh's long-lived process
  substitutions do, because Gmux cannot tell them from other jobs.
- Another program replaced the shell with `exec`. Bash, Zsh, Fish, Nushell, and tcsh
  are idle again once they show their prompt. Other shells, scripts, and commands stay
  busy.

After `exec`, a script or startup file can look like a prompt if it asks for input with
the shell's line editor (such as `read -e`, `vared`, Zsh's `select`, or Fish's `read`)
or sets the terminal to raw mode. The same goes for a Zsh script started from Nushell
while it runs a full-screen program. Without the hooks, Gmux does not notice builtins
that wait in the shell itself, or `exec` of a set-user-ID program such as `sudo`.

`gmux list` shows whether each pane is running or idle. Add `--json` for its command state.
`output` prints output without changing another frontend's selection.
Without coordinates, it uses the last completed command's output, or current
output when no completed output is available. This also works when invoked
inside the target pane. Coordinates
refer to the retained screen grid, starting at row zero in scrollback. Output
can still be selected at a cell when an integration omits the command-start
event, provided libghostty can identify its semantic boundaries. Missing or
discarded output produces an error.

The control socket accepts `metadata` with `pane`, and `command-output` with
`pane` and an optional `point: [column, row]`. The frontend stream accepts
`prompt` with `previous` and a scroll `serial`, and `select-output` with an
optional `point`, a selection `serial`, and `copy: null`, `"text"`, or
`"text-html"`. A missing or null `copy` only selects. A format value copies
through the frontend clipboard channel using that stream's view. GTK requests
`"text-html"`. `command-output` also accepts `formats: "text-html"` to return
plain text and optional HTML. `gmux output --json --html` prints this JSON.
Use `formats: "ansi"` or `gmux output --ansi` for [styled terminal
text](daemon-api.md#terminal-export).

Context menus send `anchor-output` with `point`
when opened, then `select-output` with `anchored: true` when chosen. This keeps
the target attached to its command across output and reflow. Discarded or replaced
commands fail instead of selecting text that reuses their cells. Targets older
than the prompt index remain usable until a prompt rewrite makes their identity
ambiguous. Navigation is a frontend stream operation because
the control socket has no requesting viewport.

Full terminal reset clears command metadata and anchors. Clearing the screen
removes all anchors except the open prompt's, and keeps execution metadata. Daemon
restoration starts a fresh shell and restores text history without old command state
or prompt anchors.

## Waiting for commands

```sh
gmux send 'cargo test' --wait --pane 2
gmux wait --pane 2 --timeout 60
```

`send --wait` runs the text as a command, waits for it, and exits with its status.
`wait` does the same for the command that is running, or for a line that was just
submitted. When the pane is idle, it returns the last command's status at once. Both
need an explicit `--pane` and refuse the pane they run in. They print nothing on
success; use `gmux output` for the command's output.

In a pane [created to run a program](terminal-sessions.md#running-a-program-in-a-pane),
`wait` waits for that program to end, whatever markers appear inside it. A signal counts
as 128 plus its number. The daemon remembers the status of the last 256 programs that
ended and closed their panes, until it stops, so `wait` also works after a quick one.
`send --wait` fails with `unsupported` there and sends nothing.

| Exit status | Meaning |
|---|---|
| 0–255 | The command's own status. Values outside this range become 255. |
| 124 | `--timeout` passed. |
| 125 | Any other failure to wait, with the reason on standard error. |

A command can also exit with 124 or 125. `--json` tells them apart, and prints its
object on failure too, unless the request is invalid, such as one without `--pane`:

```json
{"pane":2,"outcome":"finished","exit_code":101,"sent":true}
```

| `outcome` | Meaning |
|---|---|
| `finished` | `exit_code` has the command's status. It is `null` otherwise. |
| `timeout` | `--timeout` passed. |
| `busy` | The pane is running a command or has an unfinished line. Nothing was sent. |
| `not-started` | The line started no command, such as a syntax error or an open quote. |
| `no-status` | The command ended without a status, or no command has run. |
| `unsupported` | The shell reports no markers, or cannot take several lines as one paste. For `send --wait`, also a pane that runs a program instead of a shell. |
| `closed` | The pane closed or its shell exited. |
| `daemon-stopped` | The daemon stopped. |
| `disconnected` | The connection to the daemon was lost. |
| `error` | The wait could not begin. |

`error` describes every outcome except `finished`. `sent` tells whether the text
reached the pane. It is missing for `wait`, and when a timeout or lost connection
leaves that unknown.

Stopping a wait, with Ctrl+C or a timeout, leaves the command running. Text is held for
up to five seconds while the shell starts or draws its prompt, and is not sent if the
caller leaves first. A line that starts nothing is reported a second after the next
prompt, because Zsh themes can redraw the prompt before a command starts.

- Several lines count as one command and return the last status. Text that is already
  typed at the prompt becomes part of the command, as with `send --enter`.
- A suspended job ends the wait with the shell's status, such as 148. A background job
  ends it at once.
- A nested or SSH shell without markers keeps the wait going until it exits. One with
  markers ends it with `no-status` at its first prompt, and later waits apply to
  commands inside it.
- Input typed ahead while a command runs is not tracked. A wait ends with the running
  command.

## Manual and nested shells

For Bash, source this in `~/.bashrc`, after any `PROMPT_COMMAND` assignments:

```bash
if [[ -n ${GMUX_RESOURCES_DIR-} ]]; then
    source "$GMUX_RESOURCES_DIR/shell-integration/bash/ghostty.bash"
fi
```

For Zsh, add this to `~/.zshrc`:

```zsh
if [[ -n ${GMUX_RESOURCES_DIR-} ]]; then
    source "$GMUX_RESOURCES_DIR/shell-integration/zsh/ghostty-integration"
fi
```

In automatically integrated Bash shells, Gmux repairs its hook if startup files
change `PROMPT_COMMAND` after sourcing the script. Elsewhere, a later change can
remove the hook or make it report the wrong status. Source the script again to
repair it. Gmux does not rearrange a value that also contains bash-preexec's
commands, so add hooks before sourcing either script.

Repeated sourcing is harmless. Manual sourcing also covers nested shells and
systems whose global Zsh startup overrides `ZDOTDIR`. Bash requires version 4.4
or later, and Zsh 5.4 or later. Older versions of both shells start normally
without the hooks. For an SSH shell, install or copy
`share/gmux/shell-integration` on the remote machine and source the appropriate
script there. Alternatively, use an existing remote OSC 133 integration. Gmux
does not modify remote startup files.

Set `GMUX_SHELL_INTEGRATION=0` in the daemon's environment to disable automatic
hook injection. Existing OSC 133 markers remain supported. `GMUX_RESOURCES_DIR`
can override the resource directory. Installed builds look beside the executable
under `../share/gmux`; development builds also find the repository's `data`.
Relative overrides resolve in the daemon's working directory before shell launch.

Gmux uses the startup mechanisms described in the official
[Ghostty shell integration documentation](https://ghostty.org/docs/features/shell-integration)
and the pinned resource instructions. The native VT library parses markers;
Gmux installs the shell scripts separately. Resource origins, changes, and
licenses are recorded in [the resource notices](../data/shell-integration/README.md).
