//! Pseudoterminals and the processes started in them.

use super::shell::ShellTracker;
use std::{
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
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
}

/// A process that has replaced Gmux's image with its own program.
pub(super) struct Started {
    pub(super) child: Child,
    pub(super) shell: ShellTracker,
}

impl Launch {
    /// Wait until the program executes or fails to. Slow storage can delay this.
    pub(super) fn run(self) -> anyhow::Result<Started> {
        let Self { mut command, slave } = self;
        // A pane can outlive its saved directory.
        if !command.get_current_dir().is_some_and(|dir| dir.is_dir()) {
            command.current_dir(gmux_platform::unix::paths::home());
        }
        command
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        unsafe { command.pre_exec(enter_terminal) };
        let child = command.spawn().map_err(|error| {
            let program = command.get_program().display();
            let directory = command.get_current_dir().unwrap().display();
            anyhow::anyhow!("Could not start {program} in {directory}: {error}")
        })?;
        let shell = ShellTracker::new(Some(child.id()));
        Ok(Started { child, shell })
    }
}

/// Prepare the forked child. Only async-signal-safe calls are allowed here.
fn enter_terminal() -> io::Result<()> {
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
        // Let exec close inherited descriptors. Closing them now would also close the
        // pipe that Command uses to report whether exec succeeded.
        let result = libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        );
        check(result as libc::c_int)?;
    }
    Ok(())
}
