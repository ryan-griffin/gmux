//! Pseudoterminals and the processes started in them.

use super::shell::ShellTracker;
use std::{
    collections::BTreeMap,
    ffi::CString,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PtySize {
    pub(super) rows: u16,
    pub(super) cols: u16,
    pub(super) pixel_width: u16,
    pub(super) pixel_height: u16,
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// The nonblocking controlling side of a pseudoterminal.
pub(super) struct Master(OwnedFd);

impl Master {
    /// Return the terminal and the side its process uses.
    pub(super) fn open(size: PtySize) -> io::Result<(Self, OwnedFd)> {
        // Threads can fork at any time, so every descriptor starts close-on-exec.
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        unsafe {
            let fd = check(libc::posix_openpt(flags | libc::O_NONBLOCK))?;
            let master = Self(OwnedFd::from_raw_fd(fd));
            check(libc::grantpt(fd))?;
            check(libc::unlockpt(fd))?;
            let slave = check(libc::ioctl(fd, libc::TIOCGPTPEER, flags))?;
            let slave = OwnedFd::from_raw_fd(slave);
            master.resize(size)?;
            Ok((master, slave))
        }
    }

    pub(super) fn resize(&self, size: PtySize) -> io::Result<()> {
        let size = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };
        check(unsafe { libc::ioctl(self.as_raw_fd(), libc::TIOCSWINSZ, &size) }).map(drop)
    }

    pub(super) fn process_group_leader(&self) -> Option<libc::pid_t> {
        Some(unsafe { libc::tcgetpgrp(self.as_raw_fd()) }).filter(|pid| *pid > 0)
    }
}

impl AsRawFd for Master {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// A command ready to run in its terminal.
pub(super) struct Launch {
    pub(super) command: Command,
    pub(super) slave: OwnedFd,
    /// Whether the command is the pane's login shell, not a program given by the caller.
    pub(super) shell: bool,
}

/// A process that has replaced Gmux's image with its own program.
pub(super) struct Started {
    pub(super) child: Child,
    pub(super) shell: ShellTracker,
}

impl Launch {
    /// Wait until the program executes or fails to. Slow storage can delay this.
    pub(super) fn run(self) -> anyhow::Result<Started> {
        let Self {
            command,
            slave,
            shell,
        } = self;
        let directory = command.get_current_dir().filter(|dir| dir.is_dir());
        // A pane can outlive its saved directory. A program could do harm in another one.
        anyhow::ensure!(
            shell || directory.is_some(),
            "Could not start {}: the pane's directory no longer exists",
            command.get_program().display()
        );
        let directory = directory.map_or_else(gmux_platform::unix::paths::home, Path::to_owned);
        let (mut status, sender) = io::pipe()?;
        let image = Image::new(&command, &directory, sender.as_raw_fd())?;
        // Command only forks and connects the terminal. The image executes itself, so
        // it can drop the daemon's descriptors first and still report a failure.
        let mut fork = Command::new(command.get_program());
        fork.stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        unsafe { fork.pre_exec(move || image.run()) };
        let mut child = fork.spawn()?;
        drop(sender);
        // Executing closes the pipe. Otherwise it carries the error.
        let mut error = Vec::new();
        status.read_to_end(&mut error)?;
        if let Ok(code) = error.try_into() {
            child.wait()?;
            let error = io::Error::from_raw_os_error(i32::from_ne_bytes(code));
            let program = command.get_program();
            let searched = !shell
                && error.kind() == io::ErrorKind::NotFound
                && !program.as_bytes().contains(&b'/');
            anyhow::bail!(
                "Could not start {} in {}: {error}{}",
                program.display(),
                directory.display(),
                if searched {
                    ". Programs are found through the daemon's PATH"
                } else {
                    ""
                }
            );
        }
        let shell = ShellTracker::new(Some(child.id()), !shell);
        Ok(Started { child, shell })
    }
}

/// Everything a forked child needs to become the program without allocating.
struct Image {
    program: CString,
    directory: CString,
    arguments: Strings,
    environment: Strings,
    /// The close-on-exec descriptor that reports a failure.
    status: RawFd,
}

/// A null-terminated array of C strings.
struct Strings {
    pointers: Vec<*const libc::c_char>,
    _owned: Vec<CString>,
}

// The pointers refer to heap storage that the same value owns and never changes.
unsafe impl Send for Strings {}
unsafe impl Sync for Strings {}

impl Strings {
    fn new(values: impl IntoIterator<Item = Vec<u8>>) -> anyhow::Result<Self> {
        let owned = values
            .into_iter()
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let pointers = owned
            .iter()
            .map(|value| value.as_ptr())
            .chain([std::ptr::null()])
            .collect();
        Ok(Self {
            pointers,
            _owned: owned,
        })
    }
}

impl Image {
    fn new(command: &Command, directory: &Path, status: RawFd) -> anyhow::Result<Self> {
        let mut environment: BTreeMap<_, _> = std::env::vars_os().collect();
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => environment.insert(name.to_owned(), value.to_owned()),
                None => environment.remove(name),
            };
        }
        let program = command.get_program();
        Ok(Self {
            program: CString::new(program.as_bytes())?,
            directory: CString::new(directory.as_os_str().as_bytes())?,
            arguments: Strings::new(
                std::iter::once(program)
                    .chain(command.get_args())
                    .map(|argument| argument.as_bytes().to_vec()),
            )?,
            environment: Strings::new(environment.into_iter().map(|(name, value)| {
                let mut entry = name.into_vec();
                entry.push(b'=');
                entry.extend(value.into_vec());
                entry
            }))?,
            status,
        })
    }

    /// Replace the forked child, or report why not and exit.
    fn run(&self) -> io::Result<()> {
        let Err(error) = self.execute();
        let code = error.raw_os_error().unwrap_or(libc::EIO).to_ne_bytes();
        unsafe {
            libc::write(self.status, code.as_ptr().cast(), code.len());
            libc::_exit(127)
        }
    }

    /// Only async-signal-safe calls are allowed here.
    fn execute(&self) -> io::Result<std::convert::Infallible> {
        unsafe extern "C" {
            static mut environ: *const *const libc::c_char;
        }
        unsafe {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            let mut mask = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut mask);
            check(libc::sigprocmask(
                libc::SIG_SETMASK,
                &mask,
                std::ptr::null_mut(),
            ))?;
            check(libc::setsid())?;
            check(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
            // The steps after this can stall on slow storage. Holding the daemon's locks
            // or the terminal's master meanwhile would outlast a daemon that stops.
            let status = self.status as libc::c_uint;
            if status > 3 {
                close_range(3, status - 1)?;
            }
            close_range(status + 1, libc::c_uint::MAX)?;
            check(libc::chdir(self.directory.as_ptr()))?;
            // execvp searches the new environment's PATH.
            environ = self.environment.pointers.as_ptr();
            libc::execvp(self.program.as_ptr(), self.arguments.pointers.as_ptr());
        }
        Err(io::Error::last_os_error())
    }
}

fn close_range(first: libc::c_uint, last: libc::c_uint) -> io::Result<()> {
    let result = unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) };
    check(result as libc::c_int).map(drop)
}
