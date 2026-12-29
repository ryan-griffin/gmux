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
    used: Cell<bool>,
    command_owner: Option<Executable>,
}

impl ShellTracker {
    pub(super) fn new(pid: Option<u32>) -> Self {
        let executable = pid.and_then(executable_id);
        Self {
            executable,
            replaced: false,
            submission: Cell::new(executable.map_or(Submission::None, Submission::Pending)),
            used: Cell::new(false),
            command_owner: None,
        }
    }

    /// Whether any input line was submitted, by a user or through the API.
    pub(super) fn used(&self) -> bool {
        self.used.get()
    }

    pub(super) fn replaced(&self) -> bool {
        self.replaced
    }

    pub(super) fn record_input(&self, pid: Option<u32>, bytes: &[u8], enter: bool) {
        let boundary = bytes.iter().position(|byte| matches!(byte, b'\r' | b'\n'));
        if !enter && boundary.is_none() {
            return;
        }
        self.used.set(true);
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
            // Returning to the original executable can still launch a script.
            self.replaced |= current != shell;
            if self.replaced
                && let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
                && interactive_shell(&exe, pid)
            {
                // Startup files can run commands, so a delayed command marker may
                // belong to the new shell.
                if matches!(self.submission.get(), Submission::Pending(_)) {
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

/// Recognize plain interactive launches. Anything else, such as a script, a
/// command, or an unfamiliar option, keeps the pane busy.
fn interactive_shell(executable: &Path, pid: u32) -> bool {
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.strip_suffix(" (deleted)").unwrap_or(name));
    if !matches!(
        name,
        Some("sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "nu" | "tcsh")
    ) {
        return false;
    }
    // Limit the synchronous read. A longer command line is not a plain launch.
    let mut buf = [0; 512];
    std::fs::File::open(format!("/proc/{pid}/cmdline"))
        .and_then(|mut file| file.read(&mut buf))
        .is_ok_and(|len| len < buf.len() && plain_launch(&buf[..len]))
}

fn plain_launch(cmdline: &[u8]) -> bool {
    let Some(args) = cmdline.strip_suffix(&[0]) else {
        return false;
    };
    args.split(|&b| b == 0).skip(1).all(|arg| {
        matches!(
            arg,
            b"-i"
                | b"-l"
                | b"-il"
                | b"-li"
                | b"--interactive"
                | b"--login"
                | b"--noprofile"
                | b"--norc"
                | b"--posix"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_interactive_launches_are_exempt() {
        for args in [
            &b"bash\0"[..],
            b"-zsh\0",
            b"bash\0--login\0-i\0",
            // Shell integration starts Bash this way.
            b"bash\0--posix\0-l\0",
            b"fish\0-il\0",
            b"bash\0--noprofile\0--norc\0-i\0",
        ] {
            assert!(plain_launch(args), "{:?}", String::from_utf8_lossy(args));
        }
        for args in [
            &b""[..],
            b"bash\0script.sh\0",
            b"bash\0-c\0read answer\0",
            b"bash\0-lc\0read answer\0",
            b"bash\0-i\0script.sh\0",
            b"bash\0--norc\0script.sh\0",
            b"bash\0--rcfile\0rc\0-i\0",
            b"zsh\0-s\0",
            b"bash\0\0",
        ] {
            assert!(!plain_launch(args), "{:?}", String::from_utf8_lossy(args));
        }
    }
}
