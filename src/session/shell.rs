//! Recognize when the pane's shell is replaced, and find its jobs.

use std::{
    cell::Cell,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// One executed program image. Every exec places its random seed at another random
/// address, so running the same executable again gives a different image.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Image {
    executable: (u64, u64),
    seed: usize,
}

impl Image {
    fn read(pid: u32) -> Option<Self> {
        let metadata = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
        Some(Self {
            executable: (metadata.dev(), metadata.ino()),
            seed: seed_address(pid)?,
        })
    }
}

/// Return the address from the auxiliary vector, which is empty until the exec is
/// complete. Other traces of an exec appear earlier.
fn seed_address(pid: u32) -> Option<usize> {
    const WORD: usize = size_of::<usize>();
    let vector = std::fs::read(format!("/proc/{pid}/auxv")).ok()?;
    vector
        .as_chunks::<{ 2 * WORD }>()
        .0
        .iter()
        .find_map(|entry| {
            let (key, value) = entry.split_at(WORD);
            (key == (libc::AT_RANDOM as usize).to_ne_bytes())
                .then(|| usize::from_ne_bytes(value.try_into().unwrap()))
        })
}

pub(super) struct ShellTracker {
    image: Option<Image>,
    replaced: bool,
    used: Cell<bool>,
}

impl ShellTracker {
    pub(super) fn new(pid: Option<u32>) -> Self {
        Self {
            image: pid.and_then(Image::read),
            replaced: false,
            used: Cell::new(false),
        }
    }

    /// Whether any input line was submitted, by a user or through the API.
    pub(super) fn used(&self) -> bool {
        self.used.get()
    }

    /// Whether another program took the shell's place and is not known to be an
    /// interactive shell that has shown its prompt.
    pub(super) fn replaced(&self) -> bool {
        self.replaced
    }

    pub(super) fn record_input(&self, bytes: &[u8], enter: bool) {
        if enter || bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            self.used.set(true);
        }
    }

    pub(super) fn observe(&mut self, pid: u32) {
        let Some(current) = Image::read(pid) else {
            return;
        };
        // The launch can report success just before its image is complete.
        let previous = self.image.replace(current);
        self.replaced |= previous.is_some_and(|image| image != current);
    }

    /// Accept the replacement as the pane's shell, now that it shows its prompt.
    pub(super) fn accept(&mut self) {
        self.replaced = false;
    }
}

/// The contents of `/proc/PID/stat`.
struct Stat(String);

impl Stat {
    fn read(pid: u32) -> Option<Self> {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .map(Self)
    }

    /// Return a field by its number in proc_pid_stat(5), from 3 on.
    fn field(&self, number: usize) -> Option<&str> {
        // The command name before these fields can contain spaces and parentheses.
        let (_, fields) = self.0.rsplit_once(')')?;
        fields.split_ascii_whitespace().nth(number - 3)
    }
}

fn ignores(pid: u32, signal: libc::c_int) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("SigIgn:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .is_some_and(|mask| mask >> (signal - 1) & 1 != 0)
    })
}

/// Whether the shell has background or suspended jobs that closing the pane ends.
///
/// A shell with job control starts each job as a child in its own process group.
/// Bash leaves process substitutions and other prompt helpers in the shell's group.
/// Processes that ignore the hangup, such as those of `nohup`, outlive the pane. The
/// kernel does not know about `disown`, so a disowned child still counts.
pub(super) fn has_jobs(pid: u32) -> bool {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    threads
        .flatten()
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .any(|children| {
            children
                .split_ascii_whitespace()
                .filter_map(|child| child.parse().ok())
                .any(|child| is_job(child, pid))
        })
}

fn is_job(child: u32, shell: u32) -> bool {
    let Some(stat) = Stat::read(child) else {
        return false;
    };
    let number = |field| stat.field(field).and_then(|value| value.parse().ok());
    !matches!(stat.field(3), Some("Z" | "X"))
        && number(5).is_some_and(|group: u32| group != shell)
        && number(6) == Some(shell)
        && !ignores(child, libc::SIGHUP)
}

/// Whether an interactive shell runs here and shows its prompt. `line_editor` tells
/// whether the terminal is set up for one. Anything unfamiliar, such as a script, a
/// command, or an unknown option, does not count.
pub(super) fn shows_prompt(pid: u32, line_editor: impl FnOnce() -> bool) -> bool {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let Ok(executable) = std::fs::read_link(proc.join("exe")) else {
        return false;
    };
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.strip_suffix(" (deleted)").unwrap_or(name));
    // These can prompt without a line editor.
    let basic = matches!(name, Some("sh" | "dash"));
    (basic || matches!(name, Some("bash" | "zsh" | "ksh" | "fish" | "nu" | "tcsh")))
        && plain_command_line(&proc)
        // Job control makes interactive shells ignore this. Scripts do not, even when
        // they arrive on standard input and take the terminal back later.
        && ignores(pid, libc::SIGTSTP)
        && !waits_for_command(&proc)
        // Scripts on standard input can open /dev/tty in its place, but a pane's shell
        // has the terminal's own name there. tcsh uses another descriptor.
        && (name == Some("tcsh") || opens(&proc.join("fd/0"), "/dev/pts"))
        // Check this last. A command that has just ended may have set up the terminal.
        && if basic {
            !reads_startup_file(&proc)
        } else {
            line_editor()
        }
}

/// Whether the shell sleeps until a child changes or writes to a pipe. Startup files
/// can run full-screen programs, which set up the terminal like a line editor and can
/// share the shell's process group.
fn waits_for_command(proc: &Path) -> bool {
    std::fs::read_to_string(proc.join("wchan")).is_ok_and(|function| {
        ["do_wait", "sigsuspend", "pipe_read"]
            .iter()
            .any(|wait| function.contains(wait))
    })
}

/// Whether a shell without a line editor still runs a startup file. It keeps that file
/// open on a descriptor of its own, from 10 on.
fn reads_startup_file(proc: &Path) -> bool {
    std::fs::read_dir(proc.join("fd")).is_ok_and(|descriptors| {
        descriptors.flatten().any(|entry| {
            let path = entry.path();
            entry.file_name().len() > 1 && !opens(&path, "/dev/pts") && !opens(&path, "/dev/tty")
        })
    })
}

fn opens(descriptor: &Path, location: &str) -> bool {
    std::fs::read_link(descriptor).is_ok_and(|file| file.starts_with(location))
}

fn plain_command_line(proc: &Path) -> bool {
    // Limit the synchronous read. A longer command line is not a plain launch.
    let mut buf = [0; 512];
    std::fs::File::open(proc.join("cmdline"))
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
