//! Recognize when the pane's shell is replaced, and find its jobs.

use std::{cell::Cell, collections::VecDeque, path::PathBuf, time::Duration};

/// Identify the executed program image by the address of its random seed. Every exec
/// places it anew, so running the same executable again gives another address. It is
/// missing until the exec is complete.
fn image(pid: u32) -> Option<usize> {
    random_seed(&std::fs::read(format!("/proc/{pid}/auxv")).ok()?)
}

/// Find the seed's address in an auxiliary vector. A 64-bit kernel also runs 32-bit
/// programs, whose vectors have smaller entries.
fn random_seed(vector: &[u8]) -> Option<usize> {
    const WORD: usize = size_of::<usize>();
    let (native, _) = vector.as_chunks::<WORD>();
    let (narrow, _) = vector.as_chunks::<4>();
    seed_entry(native.iter().map(|word| usize::from_ne_bytes(*word)))
        .or_else(|| seed_entry(narrow.iter().map(|word| u32::from_ne_bytes(*word) as usize)))
}

fn seed_entry(mut words: impl Iterator<Item = usize>) -> Option<usize> {
    while let (Some(key), Some(value)) = (words.next(), words.next()) {
        if key == libc::AT_RANDOM as usize {
            return Some(value);
        }
    }
    None
}

/// Return the image of a process that has just started its exec. Without it, a later
/// exec would go unnoticed.
fn started_image(pid: u32) -> Option<usize> {
    loop {
        let image = image(pid);
        // The link is gone once the process exits.
        if image.is_some() || std::fs::read_link(format!("/proc/{pid}/exe")).is_err() {
            return image;
        }
        std::thread::sleep(Duration::from_micros(20));
    }
}

pub(super) struct ShellTracker {
    image: Option<usize>,
    replaced: bool,
    used: Cell<bool>,
}

impl ShellTracker {
    /// A program that runs instead of the login shell counts as its replacement.
    pub(super) fn new(pid: Option<u32>, replaced: bool) -> Self {
        Self {
            image: pid.and_then(started_image),
            replaced,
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
        let Some(current) = image(pid) else {
            return;
        };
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

    fn group(&self) -> Option<u32> {
        self.field(5)?.parse().ok()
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
    children(pid).any(|child| is_job(child, pid))
}

fn children(pid: u32) -> impl Iterator<Item = u32> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_ascii_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<_>>()
        })
}

/// The members of a process group among the shell's descendants, nearest first. The
/// group can belong to a shell started inside this one.
pub(super) fn group_members(shell: u32, group: u32) -> impl Iterator<Item = u32> {
    let mut parents = VecDeque::from([shell]);
    std::iter::from_fn(move || {
        parents.pop_front().map(|parent| {
            let children: Vec<_> = children(parent).collect();
            parents.extend(&children);
            children
        })
    })
    .flatten()
    .filter(move |pid| Stat::read(*pid).and_then(|stat| stat.group()) == Some(group))
}

fn is_job(child: u32, shell: u32) -> bool {
    let Some(stat) = Stat::read(child) else {
        return false;
    };
    !matches!(stat.field(3), Some("Z" | "X"))
        && stat.group().is_some_and(|group| group != shell)
        && stat.field(6).and_then(|session| session.parse().ok()) == Some(shell)
        && !ignores(child, libc::SIGHUP)
}

/// Whether an interactive shell runs here and shows its prompt, given a terminal that is
/// set up for a line editor. Startup files and scripts can imitate this, but only by
/// setting up the terminal that way themselves.
pub(super) fn shows_prompt(pid: u32) -> bool {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let Ok(executable) = std::fs::read_link(proc.join("exe")) else {
        return false;
    };
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.strip_suffix(" (deleted)").unwrap_or(name));
    matches!(name, Some("bash" | "zsh" | "fish" | "nu" | "tcsh"))
        // Job control makes interactive shells ignore this. Scripts do not.
        && ignores(pid, libc::SIGTSTP)
        // Startup files can run full-screen programs, which set up the terminal like a
        // line editor. The shell then waits for a child or its output.
        && std::fs::read_to_string(proc.join("wchan")).is_ok_and(|function| {
            !function.contains("do_wait") && !function.contains("pipe_read")
        })
}

#[cfg(test)]
mod tests {
    use super::random_seed;

    #[test]
    fn program_images_are_found_in_vectors_of_both_word_sizes() {
        let seed = libc::AT_RANDOM as u32;
        let words = [6, 4096, seed, 0xffd0_1234, 0, 0];
        let narrow: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let native: Vec<u8> = words
            .iter()
            .flat_map(|word| (*word as usize).to_ne_bytes())
            .collect();
        for vector in [narrow, native] {
            assert_eq!(random_seed(&vector), Some(0xffd0_1234));
        }
        // The kernel fills in the vector at the end of exec.
        assert_eq!(random_seed(&[0; 64]), None);
    }
}
