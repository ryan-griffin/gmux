# Parts of this script are based on Kitty's bash integration. Kitty is
# distributed under GPLv3, so this file is also distributed under GPLv3.
# The license header is reproduced below:
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU General Public License as published by
# the Free Software Foundation, either version 3 of the License, or
# (at your option) any later version.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU General Public License for more details.
#
# You should have received a copy of the GNU General Public License
# along with this program.  If not, see <http://www.gnu.org/licenses/>.

# We need to be in interactive mode to proceed.
if [[ "$-" != *i* ]]; then builtin return; fi

# When automatic shell integration is active, we were started in POSIX
# mode and need to manually recreate the bash startup sequence.
if [ -n "${GHOSTTY_BASH_INJECT-}" ]; then
  # Store a temporary copy of our startup flags and unset these global
  # environment variables so we can safely handle reentrancy.
  builtin declare __ghostty_bash_flags="$GHOSTTY_BASH_INJECT"
  builtin unset ENV GHOSTTY_BASH_INJECT

  # Restore an existing ENV that was replaced by the shell integration code.
  if [[ -n "${GHOSTTY_BASH_ENV+x}" ]]; then
    builtin export ENV=$GHOSTTY_BASH_ENV
    builtin unset GHOSTTY_BASH_ENV
  fi

  # Restore bash's default 'posix' behavior. Also reset 'inherit_errexit',
  # which doesn't happen as part of the 'posix' reset.
  builtin set +o posix
  builtin shopt -u inherit_errexit 2>/dev/null

  # Unexport HISTFILE if it was set by the shell integration code.
  if [[ -n "${GHOSTTY_BASH_UNEXPORT_HISTFILE-}" ]]; then
    builtin export -n HISTFILE
    builtin unset GHOSTTY_BASH_UNEXPORT_HISTFILE
  fi

  # Manually source the startup files. See INVOCATION in bash(1) and
  # run_startup_files() in shell.c in the Bash source code.
  if builtin shopt -q login_shell; then
    if [[ $__ghostty_bash_flags != *"--noprofile"* ]]; then
      [ -r /etc/profile ] && builtin source "/etc/profile"
      for __ghostty_rcfile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
        [ -r "$__ghostty_rcfile" ] && {
          builtin source "$__ghostty_rcfile"
          break
        }
      done
    fi
  else
    if [[ $__ghostty_bash_flags != *"--norc"* ]]; then
      # The location of the system bashrc is determined at bash build
      # time via -DSYS_BASHRC and can therefore vary across distros:
      #  Arch, Debian, Ubuntu use /etc/bash.bashrc
      #  Fedora uses /etc/bashrc sourced from ~/.bashrc instead of SYS_BASHRC
      #  Void Linux uses /etc/bash/bashrc
      #  Nixos uses /etc/bashrc
      for __ghostty_rcfile in /etc/bash.bashrc /etc/bash/bashrc /etc/bashrc; do
        [ -r "$__ghostty_rcfile" ] && {
          builtin source "$__ghostty_rcfile"
          break
        }
      done
      if [[ -z "${GHOSTTY_BASH_RCFILE-}" ]]; then GHOSTTY_BASH_RCFILE="$HOME/.bashrc"; fi
      [ -r "$GHOSTTY_BASH_RCFILE" ] && builtin source "$GHOSTTY_BASH_RCFILE"
    fi
  fi

  builtin unset __ghostty_rcfile
  builtin unset __ghostty_bash_flags
  builtin unset GHOSTTY_BASH_RCFILE
fi

# Gmux: older versions have no PS0 to report the start of a command.
if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
  builtin return 0
fi

# Gmux: repeated manual sourcing and startup-file reentrancy are harmless.
# Also keep an integration already installed by the user's startup files, but
# put its prompt hook back if they assigned PROMPT_COMMAND after sourcing it.
if builtin declare -F __ghostty_precmd >/dev/null; then
  if builtin declare -F __ghostty_install_prompt_hook >/dev/null; then
    __ghostty_install_prompt_hook
  fi
  builtin return 0
fi

# This is set to 1 when we're executing a command so that we don't
# send prompt marks multiple times.
_ghostty_executing=""
_ghostty_last_reported_cwd=""

# Gmux: write to the terminal even when stdout is redirected. Opening it for each
# write leaves no descriptor for child processes to inherit, since Bash cannot
# mark one close-on-exec. Without a controlling terminal, stdout may still be one.
__ghostty_print() {
  if ! builtin printf '%s' "$1" >/dev/tty; then
    if [[ -t 1 ]]; then builtin printf '%s' "$1"; fi
  fi
}

# Gmux: report the end of a command before the existing prompt hooks run, so that
# the text they print is not taken for its output. __ghostty_precmd repeats it,
# in case this did not run or a hook added before it changed the status. A
# substitution in the shell itself passes $_ and gets both back.
_ghostty_command_end=__ghostty_command_end  # unset in a shell without the function
__ghostty_command_end() {
  builtin local ret="${1:-$?}"
  if [[ "$_ghostty_executing" != "" ]]; then
    __ghostty_print $'\e]133;D;'"$ret;aid=$$"$'\a'
  fi
  if (( $# > 1 )); then
    : "$2"
    builtin return "$1"
  fi
}

function __ghostty_precmd() {
  local ret="${1:-$?}" marks=""
  if test "$_ghostty_executing" != "0"; then
    : "${PS2=}"  # may be unset under set -u
    _GHOSTTY_SAVE_PS1="$PS1"
    _GHOSTTY_SAVE_PS2="${PS2/"${_GHOSTTY_MARKED_PS2-}"/"${_GHOSTTY_SAVE_PS2-}"}"
    PS2="$_GHOSTTY_SAVE_PS2"

    # Use 133;P (not 133;A) inside PS1 to avoid fresh-line behavior on
    # readline redraws (e.g., vi mode switches, Ctrl-L). The initial
    # 133;A with fresh-line is emitted once via printf below.
    PS1='\[\e]133;P;k=i\a\]'$PS1'\[\e]133;B\a\]'
    # Gmux: `read` and other programs show PS2 without expanding it, where markers
    # must neither show up as text nor act. So each starts as an empty OSC 133, which
    # terminals ignore. A prompt expands the \a that ends it and the \e that starts the
    # real marker. Otherwise, both are part of one longer sequence that is ignored too.
    PS2=$'\001\e]133;\\a\\e]133;P;k=s\a\002'$PS2$'\001\e]133;\\a\\e]133;B\a\002'

    # Bash doesn't redraw the leading lines in a multiline prompt so we mark
    # the start of each line (after each newline) as a secondary prompt. This
    # correctly handles multiline prompts by setting the first to primary and
    # the subsequent lines to secondary.
    #
    # We only replace the \n prompt escape, not literal newlines ($'\n'),
    # because literal newlines may appear inside $(...) command substitutions
    # where inserting escape sequences would break shell syntax.
    if [[ "$PS1" == *"\n"* ]]; then
      PS1="${PS1//\\n/\\n$'\\[\\e]133;P;k=s\\a\\]'}"
    fi

    # Cursor
    if [[ "${GHOSTTY_SHELL_FEATURES-}" == *"cursor"* ]]; then
      builtin local cursor=5  # blinking bar
      [[ "${GHOSTTY_SHELL_FEATURES-}" == *"cursor:steady"* ]] && cursor=6  # steady bar

      [[ "$PS1" != *"\[\e[${cursor} q\]"* ]] && PS1=$PS1"\[\e[${cursor} q\]"
      [[ "${PS0-}" != *'\[\e[0 q\]'* ]] && PS0+='\[\e[0 q\]' # reset
    fi
    _GHOSTTY_MARKED_PS1="$PS1"
    _GHOSTTY_MARKED_PS2="$PS2"
  fi

  if test "$_ghostty_executing" != ""; then
    # End of current command. Report its status.
    marks=$'\e]133;D;'"$ret;aid=$BASHPID"$'\a'
  fi

  # Fresh line and start of prompt. When ble.sh is active, emit 133;P instead
  # of 133;A because ble.sh maintains its own cursor position tracking. 133;A's
  # cursor movement (CR+LF when not at column 0) is invisible to ble.sh and
  # desyncs its position state, causing display artifacts like duplicate
  # prompts. See: https://github.com/akinomyoga/ble.sh/issues/684
  if [[ -n "${BLE_VERSION-}" ]]; then
    marks+=$'\e]133;P;k=i\a'
  else
    marks+=$'\e]133;A;redraw=last;cl=line;aid='"$BASHPID"$'\a'
  fi

  # unfortunately bash provides no hooks to detect cwd changes
  # in particular this means cwd reporting will not happen for a
  # command like cd /test && cat. PS0 is evaluated before cd is run.
  if [[ "$_ghostty_last_reported_cwd" != "$PWD" ]]; then
    _ghostty_last_reported_cwd="$PWD"
    # Remove control bytes from the hostname and directory before sending
    # them. A directory name that contains a raw ESC or BEL byte could
    # otherwise end our OSC 7 early and start a sequence of its own, such
    # as an OSC 52 clipboard write. Backslashes are safe here because
    # printf only expands escapes in the format string, not in %s values.
    marks+=$'\e]7;kitty-shell-cwd://'"${HOSTNAME//[[:cntrl:]]/}${PWD//[[:cntrl:]]/}"$'\a'
  fi

  __ghostty_print "$marks"
  _ghostty_executing=0
}

# Gmux: PS2 stays marked. Bash can run the first commands of a paste and then
# read the rest of the input at PS2, without another primary prompt.
__ghostty_preexec_hook() {
  PS1="$_GHOSTTY_SAVE_PS1"
  _ghostty_executing=1
  REPLY=""
}

# bash-preexec runs its own hooks before the prompt commands that it wrapped.
__ghostty_install_bash_preexec_hook() {
  if [[ -z "${bash_preexec_imported-}${__bp_imported-}" ||
        "${precmd_functions[0]-}" == __ghostty_command_end ]]; then builtin return; fi
  builtin local hook
  builtin local -a hooks
  hooks=(__ghostty_command_end)
  for hook in "${precmd_functions[@]}"; do
    if [[ "$hook" != __ghostty_command_end ]]; then hooks+=("$hook"); fi
  done
  precmd_functions=("${hooks[@]}")
}

__ghostty_hook() {
  __ghostty_precmd "${1:-$?}"
  __ghostty_install_bash_preexec_hook

  # End of input, start of output. Bash writes PS0 to stderr, like the prompt.
  # Prompt escapes work even when the user has disabled promptvars.
  if [[ "${PS0-}" != *'\e]133;C;\a'* ]]; then PS0+='\e]133;C;\a'; fi

  # Only function substitution, from 5.3 on, can change the shell's variables.
  # Without promptvars, Bash would print it instead of running it. This form does
  # not capture stdout, which costs time and fails when stdout is closed.
  if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 3) )); then
    # shellcheck disable=SC2016
    builtin local preexec='${|__ghostty_preexec_hook; }'
    if ! builtin shopt -q promptvars; then
      PS0="${PS0//"$preexec"}"
    elif [[ "${PS0-}" != *"$preexec"* ]]; then
      # Keep prompts that were changed while the hook was left out, without the
      # markers of a prompt they were built from.
      _GHOSTTY_SAVE_PS1="${PS1/"$_GHOSTTY_MARKED_PS1"/"$_GHOSTTY_SAVE_PS1"}"
      _GHOSTTY_SAVE_PS2="${PS2/"$_GHOSTTY_MARKED_PS2"/"$_GHOSTTY_SAVE_PS2"}"
      PS0+="$preexec"
    fi
  fi
}

# Run our hook after the existing prompt commands, without changing the $? and
# PIPESTATUS they see or joining our text to theirs. Expanding $? as an
# argument of eval saves the status without running a command, which would
# reset PIPESTATUS. PROMPT_COMMAND stays a string, since tools such as older
# bash-preexec versions only handle its first array entry.
#
# An empty PROMPT_COMMAND becomes ":", so that startup files can still add to
# it with "$PROMPT_COMMAND; ...".
#
# The 2>/dev/null suppresses "command not found" in subshells that inherit
# PROMPT_COMMAND without the function definitions. This also silences any
# errors from inside our hooks, but those are all terminal escape sequences
# and non-actionable.
#
# The end of the command is reported before the existing prompt commands. Any
# command would reset PIPESTATUS, so in a string this is a substitution among
# the arguments of eval. Before Bash 5.3 that costs a fork, which also runs a CHLD
# trap. An older shell that inherits an exported value could not parse the form
# without a fork, so that is left out there. In a shell with the prompt hook but not
# our functions, that form only returns the status. Neither form may add text for eval
# to run, which a DEBUG trap could print or REPLY could hold. So the output is discarded,
# and the value of the form without a fork is only a prefix to remove from $?, of which
# the rest becomes a comment. Bash 5.1+ restores the statuses for each array entry, so
# an array gets a separate first entry instead.
# shellcheck disable=SC2128,SC2178,SC2179
__ghostty_install_prompt_hook() {
  builtin local command="${PROMPT_COMMAND-}" quote="'" escaped="'\\''"
  builtin local start="eval '# Gmux" end=$'\n'"__ghostty_hook '\"\$?\"' 2>/dev/null'"
  # shellcheck disable=SC2016
  builtin local fork=' $({ builtin eval "__ghostty_command_end $?; builtin exit $?"; } >/dev/null 2>&1)'
  # shellcheck disable=SC2016
  builtin local substitution=' "#${?#"${|{ "${_ghostty_command_end-return}" "$?" ${_ghostty_command_end+"$_"} || return; } >/dev/null 2>&1; }"}"'
  builtin local finish="$fork"
  # Bash 5.1+ runs every array entry, and older versions only the first.
  builtin local runs="$command" attributes=""
  if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    runs="${PROMPT_COMMAND[*]-}" attributes="${PROMPT_COMMAND[*]+${PROMPT_COMMAND@a}}"
    if (( BASH_VERSINFO[0] > 5 || BASH_VERSINFO[1] >= 3 )) && [[ "$attributes" != *x* ]]; then
      finish="$substitution"
    fi
  fi

  __ghostty_install_bash_preexec_hook
  if [[ "$command" == *"$start"*"$end"* && "$command" != *__bp_* ]]; then
    # Unwrap ours, which may come from a parent shell, so that commands added
    # around it are wrapped together with the original. bash-preexec keeps the
    # status, and needs its own commands to stay outside.
    builtin local before="${command%%"$start"*}" after="${command#*"$end"}"
    after="${after#"$fork"}"
    after="${after#"$substitution"}"
    command="${command#*"$start"}"
    command="${command%%"$end"*}"
    command="${command#*$'\n'}"
    if [[ -z "$before" && "$command" == : && "$after" == *([[:blank:]])[$';\n']* ]]; then
      command="${after#*[$';\n']}"  # our placeholder would reset the status
    else
      command="$before${command//"$escaped"/$quote}$after"
    fi
  elif [[ "$attributes" == *a* ]]; then
    if [[ "$runs" != *"__ghostty_command_end "* ]]; then
      PROMPT_COMMAND=("__ghostty_command_end 2>/dev/null" "${PROMPT_COMMAND[@]}")
    fi
    if [[ "$runs" != *"__ghostty_hook "* ]]; then
      PROMPT_COMMAND+=("__ghostty_hook 2>/dev/null")
    fi
    builtin return 0
  elif [[ "$runs" == *"__ghostty_hook "* ]]; then
    builtin return 0
  fi

  command="${command:-:}"
  if [[ "$command" == : ]]; then finish=""; fi  # nothing prints before our hook
  command="${command//$quote/$escaped}"
  # List the commands in the comment too. Tools such as direnv look for
  # ";command;" to avoid adding theirs twice. bash-preexec turns ";:;" into a
  # newline, which would end the comment, so leave out colons and its commands.
  builtin local list=""
  if [[ "$command" != *__bp_* ]]; then list=";${command//[$':\n']/;};"; fi
  PROMPT_COMMAND="$start$list"$'\n'"$command$end$finish"
}
__ghostty_install_prompt_hook
