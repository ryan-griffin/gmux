//! Track the foreground shell across exec and delayed PTY command markers.

use crate::engine::Engine;
use std::{cell::Cell, io::Read, os::unix::fs::MetadataExt, path::Path};

type Executable = (u64, u64);

#[derive(Clone, Copy, Default)]
enum Submission {
    #[default]
    None,
    Prompt,
    Pending(Executable),
}

pub(super) struct ShellTracker {
    executable: Option<Executable>,
    replaced: bool,
    submission: Cell<Submission>,
    command_owner: Option<Executable>,
}

impl ShellTracker {
    pub(super) fn new(pid: Option<u32>) -> Self {
        let executable = pid.and_then(executable_id);
        Self {
            executable,
            replaced: false,
            submission: Cell::new(executable.map_or(Submission::None, Submission::Pending)),
            command_owner: None,
        }
    }

    pub(super) fn replaced(&self) -> bool {
        self.replaced
    }

    pub(super) fn record_input(&self, pid: Option<u32>, bytes: &[u8], enter: bool) {
        let boundary = bytes.iter().position(|byte| matches!(byte, b'\r' | b'\n'));
        if !enter && boundary.is_none() {
            return;
        }
        // Only a single submission at a marked prompt has an unambiguous owner.
        let single = boundary.is_none_or(|i| !enter && i + 1 == bytes.len());
        let owner = if single && matches!(self.submission.get(), Submission::Prompt) {
            pid.and_then(executable_id)
        } else {
            None
        };
        self.submission
            .set(owner.map_or(Submission::None, Submission::Pending));
    }

    pub(super) fn handle_events(&mut self, pid: Option<u32>, engine: &mut Engine) {
        if engine.take_prompt() {
            self.command_owner = None;
            self.submission.set(Submission::Prompt);
        }
        let starts = engine.take_command_starts();
        if starts == 0 || !engine.semantic_busy() {
            return;
        }
        // A batch can span exec and a second command at the new shell's prompt.
        let current = self.observe(pid);
        self.command_owner = match self.submission.take() {
            Submission::Pending(owner) if starts == 1 => Some(owner),
            _ => current,
        };
        self.clear_stale_command(current, engine);
    }

    pub(super) fn refresh(&mut self, pid: Option<u32>, engine: &mut Engine) {
        let current = self.observe(pid);
        self.clear_stale_command(current, engine);
    }

    fn observe(&mut self, pid: Option<u32>) -> Option<Executable> {
        let pid = pid?;
        let current = executable_id(pid)?;
        if let Some(shell) = self.executable {
            self.replaced = current != shell;
            if self.replaced
                && let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
                && let Some(startup) = interactive_shell(&exe, pid)
            {
                // A delayed command marker and a startup read share the PTY. Preserve
                // the marker if the new shell could have emitted it before its prompt.
                if matches!(self.submission.get(), Submission::Pending(_))
                    && (startup == ShellStartup::MayRunCommands || inherited_startup_commands(pid))
                {
                    self.submission.set(Submission::None);
                }
                self.executable = Some(current);
                self.replaced = false;
            }
        }
        Some(current)
    }

    fn clear_stale_command(&mut self, current: Option<Executable>, engine: &mut Engine) {
        if !self.replaced
            && self
                .command_owner
                .zip(current)
                .is_some_and(|(owner, exe)| owner != exe)
        {
            engine.clear_running_command();
            self.command_owner = None;
        }
    }
}

fn executable_id(pid: u32) -> Option<Executable> {
    let metadata = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[derive(Debug, PartialEq, Eq)]
enum ShellStartup {
    MayRunCommands,
    NoRc,
}

fn interactive_shell(executable: &Path, pid: u32) -> Option<ShellStartup> {
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.strip_suffix(" (deleted)").unwrap_or(name));
    let Some(shell @ ("sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "nu" | "tcsh")) = name
    else {
        return None;
    };
    // Limit the synchronous read and only exempt recognizable interactive invocations.
    let mut buf = [0; 512];
    let Ok(len) = std::fs::File::open(format!("/proc/{pid}/cmdline"))
        .and_then(|mut file| file.read(&mut buf))
    else {
        return None;
    };
    if len == buf.len() {
        return None;
    }
    shell_startup(&buf[..len], shell)
}

fn inherited_startup_commands(pid: u32) -> bool {
    // If the environment is unavailable or truncated, keep close protection.
    const LIMIT: u64 = 64 * 1024;
    let mut env = Vec::new();
    let Ok(len) = std::fs::File::open(format!("/proc/{pid}/environ"))
        .and_then(|file| file.take(LIMIT).read_to_end(&mut env))
    else {
        return true;
    };
    len == LIMIT as usize
        || env.split(|&b| b == 0).any(|entry| {
            // Bash expands prompt escapes before evaluating command substitutions.
            if let [b'P', b'S', b'0'..=b'4', b'=', prompt @ ..] = entry {
                return prompt
                    .iter()
                    .any(|byte| matches!(byte, b'$' | b'`' | b'\\'));
            }
            // POSIX mode can be inherited and sources ENV even with --norc.
            entry
                .strip_prefix(b"PROMPT_COMMAND=")
                .or_else(|| entry.strip_prefix(b"ENV="))
                .is_some_and(|value| !value.is_empty())
        })
}

fn apply_zsh_option(name: &[u8], enabled: bool, stdin: &mut bool, sh_letters: &mut bool) {
    let normalized = name
        .iter()
        .filter(|&&b| !matches!(b, b'_' | b'-'))
        .map(u8::to_ascii_lowercase);
    let is = |option: &[u8]| normalized.clone().eq(option.iter().copied());
    if is(b"shinstdin") || is(b"stdin") {
        *stdin = enabled;
    } else if is(b"noshinstdin") || is(b"nostdin") {
        *stdin = !enabled;
    } else if is(b"shoptionletters") {
        *sh_letters = enabled;
    } else if is(b"noshoptionletters") {
        *sh_letters = !enabled;
    }
}

fn shell_startup(cmdline: &[u8], shell: &str) -> Option<ShellStartup> {
    let mut args = cmdline.strip_suffix(&[0])?.split(|&b| b == 0);
    let argv0 = args.next()?;
    let mut login = argv0.starts_with(b"-");
    let name = argv0.rsplit(|&b| b == b'/').next()?;
    // Zsh selects compatibility mode by the first letter after login and restricted prefixes.
    let name = name.strip_prefix(b"-").unwrap_or(name);
    let name = name.strip_prefix(b"r").unwrap_or(name);
    let mut sh_letters = matches!(name.first(), Some(b'b' | b's' | b'k'));
    if shell == "zsh" && args.clone().next() == Some(b"--emulate") {
        args.next();
        sh_letters = match args.next()? {
            b"sh" | b"ksh" => true,
            b"zsh" | b"csh" => false,
            _ => return None,
        };
    }
    let mut no_rc = false;
    let mut posix = false;
    let mut stdin_script = false;
    let mut end_options = false;
    while let Some(arg) = args.next() {
        if end_options {
            if !stdin_script {
                return None;
            }
            break;
        }
        match arg {
            b"--" | b"-" if matches!(shell, "bash" | "zsh") => end_options = true,
            b"+" | b"+-" if shell == "zsh" => end_options = true,
            [b'-' | b'+', b'-', name @ ..] if shell == "zsh" => {
                apply_zsh_option(name, arg[0] == b'-', &mut stdin_script, &mut sh_letters);
            }
            b"--rcfile" | b"--init-file" if shell == "bash" => {
                no_rc = args.next()? == b"/dev/null";
            }
            b"--noediting" | b"--restricted" | b"--verbose" if shell == "bash" => {}
            b"--login" => login = true,
            b"--norc" => no_rc = true,
            b"--posix" => posix = true,
            b"--interactive" | b"--noprofile" | b"--no-rcs" | b"--no-config" => {}
            [b'-' | b'+', flags @ ..] if shell == "bash" && !flags.is_empty() => {
                for flag in flags {
                    match flag {
                        b'o' | b'O' => {
                            posix |= args.next()? == b"posix";
                        }
                        b'l' => login = true,
                        b's' => stdin_script = true,
                        _ if b"abefhikmnprtuvxBCEHPT".contains(flag) => {}
                        _ => return None,
                    }
                }
            }
            [b'-' | b'+', flags @ ..] if shell == "zsh" && !flags.is_empty() => {
                for (index, flag) in flags.iter().enumerate() {
                    match flag {
                        b'o' => {
                            let name = if index + 1 == flags.len() {
                                args.next()?
                            } else {
                                &flags[index + 1..]
                            };
                            apply_zsh_option(
                                name,
                                arg[0] == b'-',
                                &mut stdin_script,
                                &mut sh_letters,
                            );
                            break;
                        }
                        b's' => stdin_script = arg[0] == b'-',
                        // With SH_OPTION_LETTERS, -b toggles job notifications.
                        b'b' => end_options |= !sh_letters,
                        b'-' if index + 1 == flags.len() => end_options = true,
                        // Ordinary zsh option aliases do not select a command source.
                        b'0'..=b'9' | b'B'..=b'Z' => {}
                        _ if b"adefghiklmnprtuvwxy".contains(flag) => {}
                        _ => return None,
                    }
                }
            }
            // With -s, operands become positional parameters.
            _ if stdin_script && !arg.starts_with(b"-") && !arg.starts_with(b"+") => break,
            [b'-', flags @ ..]
                if !flags.is_empty()
                    && flags.iter().all(|flag| matches!(flag, b'i' | b'l' | b'f')) => {}
            _ => return None,
        }
    }
    Some(if shell == "bash" && no_rc && !login && !posix {
        ShellStartup::NoRc
    } else {
        ShellStartup::MayRunCommands
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_shells_can_run_commands_even_without_rc_files() {
        assert_eq!(
            shell_startup(b"bash\0--norc\0-il\0", "bash"),
            Some(ShellStartup::MayRunCommands)
        );
        assert_eq!(
            shell_startup(b"bash\0--norc\0-i\0", "bash"),
            Some(ShellStartup::NoRc)
        );
    }

    #[test]
    fn interactive_invocations_are_exempt() {
        let cases: &[(&str, &[u8])] = &[
            ("bash", b"bash\0--norc\0--noediting\0-i\0"),
            ("bash", b"bash\0--norc\0-O\0extglob\0-i\0"),
            ("bash", b"bash\0--norc\0-i\0--\0"),
            ("bash", b"bash\0--norc\0-is\0"),
            ("bash", b"bash\0--posix\0-il\0"),
            ("bash", b"bash\0--rcfile\0/dev/null\0-i\0"),
            ("bash", b"bash\0-iO\0extglob\0+o\0history\0"),
            ("bash", b"bash\0-is\0--\0arg\0"),
            ("zsh", b"-zsh\0"),
            ("zsh", b"zsh\0--emulate\0zsh\0-f\0-i\0"),
            ("zsh", b"zsh\0-df\0"),
            ("zsh", b"zsh\0-f\0"),
            ("zsh", b"zsh\0-f\0-i\0+-vi\0-b\0"),
            ("zsh", b"zsh\0-f\0-i\0--\0"),
            ("zsh", b"zsh\0-f\0-im\0"),
            ("zsh", b"zsh\0-f\0-is\0"),
            ("zsh", b"zsh\0-f\0-is\0--vi\0--\0arg\0"),
            ("zsh", b"zsh\0-f\0-is\0-o\0vi\0--\0arg\0"),
            ("zsh", b"zsh\0-f\0-ix-\0"),
            ("zsh", b"zsh\0-f\0-ix\0"),
            ("zsh", b"zsh\0-f\0-o\0vi\0-i\0"),
            ("zsh", b"zsh\0-ifl\0"),
            ("zsh", b"zsh\0-ovi\0+o\0rcs\0"),
        ];
        for &(shell, args) in cases {
            assert!(
                shell_startup(args, shell).is_some(),
                "{:?}",
                String::from_utf8_lossy(args)
            );
        }
    }

    #[test]
    fn scripts_and_incomplete_options_remain_busy() {
        let cases: &[(&str, &[u8])] = &[
            ("bash", b"bash\0--init-file\0/dev/null\0script.sh\0"),
            ("bash", b"bash\0--rcfile\0"),
            ("bash", b"bash\0--rcfile\0/dev/null\0-c\0read answer\0"),
            ("bash", b"bash\0-O\0"),
            ("bash", b"bash\0-O\0extglob\0script.sh\0"),
            ("bash", b"bash\0-Oc\0extglob\0read answer\0"),
            ("bash", b"bash\0-i\0--\0-f\0"),
            ("bash", b"bash\0-isc\0read answer\0"),
            ("bash", b"bash\0-lc\0read answer\0"),
            ("sh", b"sh\0script.sh\0"),
            ("zsh", b"zsh\0--emulate\0sh\0-isb\0-c\0read answer\0"),
            ("zsh", b"zsh\0-f\0script.zsh\0"),
            ("zsh", b"zsh\0-fc\0read answer\0"),
            ("zsh", b"zsh\0-i\0--\0script.zsh\0"),
            ("zsh", b"zsh\0-ib\0-x\0"),
            ("zsh", b"zsh\0-is\0+-stdin\0script.zsh\0"),
            ("zsh", b"zsh\0-is\0+oSHIN_STDIN\0--\0script.zsh\0"),
            ("zsh", b"zsh\0-is\0--no-shin-stdin\0--\0script.zsh\0"),
            (
                "zsh",
                b"zsh\0-is\0--sh-option-letters\0-b\0-c\0read answer\0",
            ),
            (
                "zsh",
                b"zsh\0-is\0-o\0SH_OPTION_LETTERS\0-b\0-c\0read answer\0",
            ),
            ("zsh", b"zsh\0-is\0-o\0nostdin\0script.zsh\0"),
            ("zsh", b"zsh\0-isc\0read answer\0"),
            ("zsh", b"zsh\0-ix-\0-f\0"),
            ("zsh", b"zsh\0-ixm\0script.zsh\0"),
            ("zsh", b"zsh\0-ixmc\0read answer\0"),
            ("zsh", b"zsh\0-o\0"),
            ("zsh", b"zsh\0-o\0vi\0-c\0read answer\0"),
            ("zsh", b"zsh\0-o\0vi\0script.zsh\0"),
            ("zsh", b"zsh\0-s\0-o\0noshinstdin\0script.zsh\0"),
        ];
        for &(shell, args) in cases {
            assert!(
                shell_startup(args, shell).is_none(),
                "{:?}",
                String::from_utf8_lossy(args)
            );
        }
        for argv0 in ["rksh", "rsh", "ksh93", "-bash"] {
            let cmdline = format!("{argv0}\0-f\0-is\0-b\0-c\0read answer\0");
            assert!(shell_startup(cmdline.as_bytes(), "zsh").is_none());
        }
    }
}
