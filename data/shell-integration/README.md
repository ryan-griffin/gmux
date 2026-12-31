# Shell integration resources

The Bash and Zsh scripts come from Ghostty 1.4.0 revision
`83fb95624b0439ee660c2679b43b38c8b63769cd`:

- `bash/ghostty.bash`, `zsh/.zshenv`, and `zsh/ghostty-integration` are
  GPL-3.0-or-later. Their original license notices remain in each file.
  See `COPYING.GPL-3`.

Gmux changes the Bash script to preserve an explicitly empty `ENV` and to
skip initialization when `__ghostty_precmd` already exists. This makes manual
sourcing and startup-file reentrancy harmless. It emits command-start markers
without reading Bash history, so they also work when it is disabled. Its prompt
hook leaves existing `PROMPT_COMMAND` hooks and the statuses they see unchanged,
and is restored if startup files replace `PROMPT_COMMAND`. Its markers go to the
terminal even when stdout is redirected, and command tracking does not depend on
the `promptvars` option. It reports the end of a command before existing prompt
hooks run. `PS2` keeps its markers while commands run, since Bash can ask for more
input after running the first commands of a paste. It requires Bash 4.4,
so Ghostty's bundled bash-preexec for older versions is left out.
The Zsh integration omits idle command-end markers when its preexec hook did
not run. Empty input and prompt redraws then preserve the last reported status.
It reports the end of a command through `PROMPT_EOL_MARK`, before Zsh prints that
mark or runs `precmd` hooks.
When a theme replaces the marked prompt, continuation lines and lines that start
with text are marked as part of a prompt instead of as new ones. Prompts
of `vared` and `select` are not marked, as they belong to a running command.
It requires Zsh 5.4, the first version that can autoload a function by absolute
path. The startup loader and the integration script both check for it and
silently do nothing in older versions.

Both scripts omit Ghostty's `path`, `sudo`, `ssh-env`, `ssh-terminfo`, and
`title` features. `GHOSTTY_SHELL_FEATURES` only controls `cursor`, which Gmux
enables in its panes.

These scripts have their own licenses, separate from the Gmux application.
The installer ships the scripts, source notices, and license texts together.
For usage, see [shell integration](../../docs/shell-integration.md).
