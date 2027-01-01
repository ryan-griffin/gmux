//! Terminal processes and state, independent of GTK widgets and rendering.

mod keys;
mod pty;
mod shell;

use crate::{
    engine::{Engine, kitty_media},
    scrollback::PaneCheckpoint,
    title::{ForegroundProcess, PaneTitle},
};
use anyhow::Context as _;
use gmux_protocol::model::PaneRef;
use gmux_protocol::{
    model::CursorStyle,
    session::SessionUpdate,
    theme::Theme,
    transport::{KeyAction, KeyLayout},
};
use pty::{Master, PtySize, Started};
use shell::ShellTracker;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::OsString,
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::mpsc,
    time::{Duration, Instant},
};

const INPUT_HIGH_WATER: usize = 2 * gmux_protocol::transport::MAX_PASTE;
const USER_INPUT_LIMIT: usize = INPUT_HIGH_WATER - 64 * 1024;
const IDLE_INPUT: usize = 64 * 1024;

fn grid_pixels(cells: u16, cell_size: u32, cell_subpixels: Option<u32>) -> u16 {
    let cells = u64::from(cells);
    let pixels = match cell_subpixels {
        Some(cell) => {
            (cells * u64::from(cell)).div_ceil(u64::from(gmux_protocol::graphics::SOURCE_SUBPIXELS))
        }
        None => cells * u64::from(cell_size),
    };
    pixels.min(u64::from(u16::MAX)) as u16
}

#[derive(Default)]
struct ViewReports {
    size: Vec<u8>,
    visibility: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TerminalGeometry {
    pty: PtySize,
    cell_size: (u32, u32),
    cell_subpixels: Option<[u32; 2]>,
}

struct ClosingChild {
    child: Child,
    kill_at: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Reapers(RefCell<Vec<ClosingChild>>);

impl Reapers {
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0
            .borrow()
            .iter()
            .filter_map(|child| child.kill_at)
            .min()
    }

    pub(crate) fn reap(&self, now: Instant) {
        self.0.borrow_mut().retain_mut(|pending| {
            match pending.child.try_wait() {
                Ok(Some(_)) => return false,
                Err(error) => return error.kind() == std::io::ErrorKind::Interrupted,
                Ok(None) => {}
            }
            if pending.kill_at.is_some_and(|deadline| now >= deadline) {
                unsafe {
                    libc::kill(pending.child.id() as i32, libc::SIGKILL);
                }
                pending.kill_at = None;
            }
            true
        });
    }
}

impl Drop for Reapers {
    fn drop(&mut self) {
        // The event loop has stopped. Share one shutdown deadline across all panes.
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.0.get_mut().is_empty() {
            let now = Instant::now();
            self.reap(now);
            if now >= deadline || self.0.get_mut().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Pty {
    reapers: Option<std::rc::Rc<Reapers>>,
    master: Master,
    child: Option<Child>,
    pending: RefCell<VecDeque<u8>>,
    deferred_reports: Option<Box<ViewReports>>,
    eof: bool,
}

impl Drop for Pty {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            if let Some(fg) = self.master.process_group_leader().filter(|pid| *pid > 1) {
                unsafe {
                    libc::kill(-fg, libc::SIGHUP);
                }
            }
            unsafe {
                libc::kill(child.id() as i32, libc::SIGHUP);
            }
            let reapers = self.reapers.take().unwrap_or_default();
            reapers.0.borrow_mut().push(ClosingChild {
                child,
                kill_at: Some(Instant::now() + Duration::from_millis(200)),
            });
        }
    }
}

#[derive(serde::Serialize)]
pub(crate) struct TerminalMemory {
    pane: u64,
    memory: crate::engine::MemoryUsage,
    compression: crate::compression::CompressionStats,
    scheduled: bool,
    program_status_bytes: usize,
}

pub(crate) struct TerminalSession {
    id: u64,
    kitty_media: Option<kitty_media::Pending>,
    engine: Engine,
    compression: crate::compression::IdleCompression,
    graphics_deadline: Option<Instant>,
    pty: Option<Pty>,
    pid: Option<u32>,
    /// Whether the process is a program given by the pane's creator, not a login shell.
    program: bool,
    exit_status: Option<i32>,
    shell: ShellTracker,
    /// Whether the shell had background or suspended jobs at the last refresh.
    jobs: bool,
    directory: PathBuf,
    geometry: TerminalGeometry,
    exited: bool,
    title: PaneTitle,
    title_polled: Instant,
    output_tail: Vec<u8>,
    read_yielded: bool,
    read_responding: bool,
    read_reservation: Cell<usize>,
    clipboard_queued: Cell<usize>,
    after_response: RefCell<Vec<u8>>,
    delayed_resize: Option<TerminalGeometry>,
}

/// A session whose process has not executed yet.
pub(crate) struct LaunchingSession {
    session: TerminalSession,
    started: mpsc::Receiver<anyhow::Result<Started>>,
}

impl LaunchingSession {
    fn start(
        session: TerminalSession,
        launch: pty::Launch,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> anyhow::Result<Self> {
        let (sender, started) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("gmux-launch".into())
            .spawn(move || {
                let _ = sender.send(launch.run());
                wake.notify();
            })?;
        Ok(Self { session, started })
    }

    /// Return the outcome, or the launch itself while its process is still starting.
    pub(crate) fn finish(
        mut self: Box<Self>,
    ) -> Result<anyhow::Result<TerminalSession>, Box<Self>> {
        let started = match self.started.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Err(self),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("The launch was interrupted"))
            }
        };
        Ok(started.map(|started| {
            self.session.attach_process(started);
            self.session
        }))
    }
}

/// The process that a new pane runs.
pub(crate) struct Program {
    command: Command,
    shell: bool,
}

impl Program {
    /// Run a program with its arguments, or a login shell if `command` is empty.
    pub(crate) fn new(pane: PaneRef, tab: u64, command: Vec<OsString>) -> anyhow::Result<Self> {
        let login_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut arguments = command.into_iter();
        let program = arguments.next();
        let shell = program.is_none();
        let mut command = if let Some(program) = program {
            anyhow::ensure!(!program.is_empty(), "The command has an empty program name");
            let mut command = Command::new(program);
            command.args(arguments);
            crate::shell::export_resources(&mut command);
            command
        } else {
            let mut command = Command::new(&login_shell);
            crate::shell::configure(&mut command, Path::new(&login_shell));
            command.arg("-l");
            command
        };
        command.env("SHELL", login_shell);
        command.env("GMUX_TAB", tab.to_string());
        command.env("GMUX_PANE", pane.id.to_string());
        command.env("GMUX_DAEMON", pane.daemon.to_string());
        Ok(Self { command, shell })
    }

    /// `PATH` with the directory of this executable, so that the pane can run `gmux`.
    fn search_path(&self) -> Option<OsString> {
        let executable = std::env::current_exe().ok()?;
        let own = executable.parent()?.as_os_str();
        let path = std::env::var_os("PATH").unwrap_or_default();
        // An empty entry would mean the working directory.
        if path.is_empty() {
            return Some(own.to_owned());
        }
        // Startup files of a shell can reorder PATH. Nothing does that for a program, so
        // it must not find other programs beside Gmux first.
        let (mut first, second) = if self.shell {
            (own.to_owned(), path)
        } else {
            (path, own.to_owned())
        };
        first.push(":");
        first.push(second);
        Some(first)
    }
}

impl TerminalSession {
    pub(crate) fn attach_graphics_budget(
        &mut self,
        budget: std::rc::Rc<crate::engine::GraphicsBudget>,
    ) {
        self.engine.attach_graphics_budget(budget);
    }

    /// Whether the saved checkpoint holds history this terminal has discarded.
    pub(crate) fn checkpoint_stale(&self) -> bool {
        self.engine.checkpoint_stale()
    }

    /// Whether that history was cleared, not just evicted by later output.
    pub(crate) fn checkpoint_cleared(&self) -> bool {
        self.engine.checkpoint_cleared()
    }

    /// Treat a checkpoint that could not be read as history above this empty
    /// terminal, so that it becomes stale once that history would be discarded.
    pub(crate) fn track_unread_checkpoint(&mut self) {
        self.engine.checkpoint_captured();
        self.engine.checkpoint_saved();
    }

    /// Whether the terminal may hold more than its shell's startup output.
    pub(crate) fn used(&self) -> bool {
        self.shell.used()
    }

    pub(crate) fn refresh_checkpoint(
        &mut self,
        limit: usize,
    ) -> anyhow::Result<Option<PaneCheckpoint>> {
        if !self.checkpoint_stale() {
            return Ok(None);
        }
        let (pane, _) = self.checkpoint(limit)?;
        self.engine.checkpoint_captured();
        Ok(Some(pane))
    }

    pub(crate) fn checkpoint_saved(&mut self) {
        self.engine.checkpoint_saved();
    }

    pub(crate) fn set_scrollback_limits(
        &mut self,
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<()> {
        self.engine.set_scrollback_limits(limits)
    }
    pub(crate) fn graphics_deadline(&self) -> Option<Instant> {
        self.graphics_deadline
    }
    pub(crate) fn resume_graphics(&mut self) {
        self.graphics_deadline = Some(Instant::now());
    }
    fn tick_graphics(&mut self, now: Instant) -> Vec<u32> {
        let (changed, next) = self.engine.tick_graphics();
        self.graphics_deadline = next.and_then(|delay| now.checked_add(delay));
        changed
    }
    pub(crate) fn compression_deadline(&self) -> Option<Instant> {
        self.compression.deadline
    }

    pub(crate) fn refresh_compression(&mut self, now: Instant) -> Option<Instant> {
        match self.engine.compression_activity() {
            Ok(activity) => self.compression.observe(activity, now),
            Err(_) => self.compression.deadline = None,
        }
        self.compression_deadline()
    }

    pub(crate) fn compress(&mut self) {
        let started = Instant::now();
        let result = self.engine.compress();
        self.compression
            .finish(result.as_ref().ok().copied(), started, Instant::now());
        if let Err(error) = result {
            eprintln!(
                "Could not compress scrollback for pane {}: {error}",
                self.id
            );
        }
    }

    pub(crate) fn memory_usage(&self) -> anyhow::Result<TerminalMemory> {
        Ok(TerminalMemory {
            pane: self.id,
            memory: self.engine.memory_usage()?,
            compression: self.compression.stats,
            scheduled: self.compression.deadline.is_some(),
            program_status_bytes: self.engine.program_status().memory_bytes(),
        })
    }

    pub(crate) fn progress(&self) -> gmux_protocol::progress::Progress {
        self.engine.progress()
    }
    pub(crate) fn program_status(&self) -> Option<&gmux_protocol::program_status::Summary> {
        self.engine.program_status().summary()
    }
    pub(crate) fn program_status_records(&self) -> Vec<&gmux_protocol::program_status::Record> {
        self.engine.program_status().records()
    }
    pub(crate) fn retain_exited(&self) -> bool {
        self.engine.program_status().has_result()
    }
    pub(crate) fn acknowledge_program_status(&mut self) -> bool {
        self.engine.program_status_mut().acknowledge();
        self.engine.program_status_mut().take_changed()
    }
    pub(crate) fn progress_deadline(&self) -> Option<Instant> {
        self.engine.progress_deadline()
    }
    fn pty_flags(&self) -> Option<libc::termios> {
        let fd = self.pty.as_ref()?.master.as_raw_fd();
        let mut termios = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // tcgetattr initializes termios on success.
        unsafe { (libc::tcgetattr(fd, termios.as_mut_ptr()) == 0).then(|| termios.assume_init()) }
    }

    fn pty_password_input(&self) -> bool {
        // Canonical input with echo disabled is commonly used for passwords.
        !self.exited
            && self
                .pty_flags()
                .is_some_and(|flags| flags.c_lflag & (libc::ICANON | libc::ECHO) == libc::ICANON)
    }
    pub(crate) fn refresh_password_input(&mut self) -> bool {
        self.engine
            .set_pty_password_input(self.pty_password_input())
    }
    pub(crate) fn set_visible(&mut self, visible: bool) {
        let start = self.engine.reply_bytes();
        self.engine.set_visible(visible);
        self.view_report(start, |reports| &mut reports.visibility);
    }

    fn view_report(&mut self, start: usize, select: impl FnOnce(&mut ViewReports) -> &mut Vec<u8>) {
        if self.engine.reply_bytes() == start {
            return;
        }
        // View changes continue while PTY reads are paused. Keep only the latest of each report.
        if let Some(pty) = &mut self.pty
            && pty.pending.get_mut().len() >= INPUT_HIGH_WATER
        {
            let report = select(pty.deferred_reports.get_or_insert_default());
            report.clear();
            report.extend(self.engine.drain_replies(start));
        } else {
            self.read_yielded = true;
        }
    }

    pub(crate) fn use_view_appearance(
        &mut self,
        view: &crate::engine::EngineView,
    ) -> anyhow::Result<()> {
        self.engine.use_view_appearance(view)
    }
    pub(crate) fn links(&mut self) -> anyhow::Result<gmux_protocol::control::PaneLinks> {
        self.engine
            .snapshot_with_password_input(self.pty_password_input())?;
        Ok(gmux_protocol::control::PaneLinks {
            frame: self.engine.frame,
            hyperlinks: self.engine.hyperlinks.clone(),
        })
    }
    #[cfg(test)]
    pub(crate) fn new_view(&self) -> anyhow::Result<crate::engine::EngineView> {
        self.engine.new_view()
    }
    pub(crate) fn new_view_in(
        &self,
        resources: &std::rc::Rc<crate::engine::ViewResources>,
    ) -> anyhow::Result<crate::engine::EngineView> {
        self.engine.new_view_in(resources)
    }
    /// Inject terminal output without PTY scheduling in daemon tests/benchmarks.
    #[cfg(test)]
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> (bool, usize) {
        self.engine.feed(bytes)
    }
    pub(crate) fn with_view<T>(
        &mut self,
        view: &mut crate::engine::EngineView,
        f: impl FnOnce(&mut crate::engine::ActiveView<'_>) -> T,
    ) -> anyhow::Result<T> {
        self.engine.with_view(view, f)
    }
    /// Start a login shell, waiting until it executes.
    pub(crate) fn spawn(
        pane: PaneRef,
        tab: u64,
        directory: PathBuf,
        cursor_style: CursorStyle,
        theme: &Theme,
        checkpoint: Option<&PaneCheckpoint>,
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<Self> {
        Self::spawn_command(
            pane.id,
            directory,
            cursor_style,
            theme,
            Program::new(pane, tab, Vec::new())?,
            checkpoint,
            limits,
        )
    }

    fn spawn_command(
        id: u64,
        directory: PathBuf,
        cursor_style: CursorStyle,
        theme: &Theme,
        program: Program,
        checkpoint: Option<&PaneCheckpoint>,
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<Self> {
        let (mut session, launch) = Self::prepare(
            id,
            directory,
            cursor_style,
            theme,
            program,
            checkpoint,
            limits,
        )?;
        session.attach_process(launch.run()?);
        Ok(session)
    }

    /// Start a program without waiting for it. `wake` signals completion.
    pub(crate) fn launch(
        id: u64,
        program: Program,
        directory: PathBuf,
        cursor_style: CursorStyle,
        theme: &Theme,
        limits: gmux_protocol::retention::ScrollbackLimits,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> anyhow::Result<LaunchingSession> {
        let (session, launch) =
            Self::prepare(id, directory, cursor_style, theme, program, None, limits)?;
        LaunchingSession::start(session, launch, wake)
    }

    fn attach_process(&mut self, started: Started) {
        self.pid = Some(started.child.id());
        self.shell = started.shell;
        self.pty.as_mut().unwrap().child = Some(started.child);
        // The process may have exited already, and its SIGCHLD may be gone. Poll once.
        self.read_yielded = true;
        self.refresh_title(None);
    }

    /// Set up everything except the process.
    fn prepare(
        id: u64,
        directory: PathBuf,
        cursor_style: CursorStyle,
        theme: &Theme,
        mut program: Program,
        checkpoint: Option<&PaneCheckpoint>,
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<(Self, pty::Launch)> {
        let restored = checkpoint.and_then(|pane| {
            match Engine::restore(&pane.snapshot, limits).and_then(|mut engine| {
                if let Some(subpixels) = pane.cell_subpixels {
                    let (cols, rows) = engine.dimensions();
                    let (cw, ch) = pane.cell_size;
                    engine.resize_with_cell_subpixels(cols, rows, cw, ch, Some(subpixels))?;
                }
                engine.prepare_shell(pane.cell_size)?;
                Ok((engine, pane.cell_size, pane.pixel_size, pane.cell_subpixels))
            }) {
                Ok(engine) => Some(engine),
                Err(error) => {
                    eprintln!("Could not restore terminal state for pane {id}: {error}");
                    None
                }
            }
        });
        let (mut engine, cell_size, (pixel_width, pixel_height), cell_subpixels) = match restored {
            Some(restored) => restored,
            None => {
                let mut engine = Engine::new()?;
                engine.set_scrollback_limits(limits)?;
                (engine, (0, 0), (0, 0), None)
            }
        };
        if kitty_media::enabled() {
            engine.enable_local_graphics_transfers(&std::env::temp_dir())?;
        }
        engine.set_cursor_style(cursor_style)?;
        engine.set_cursor_blink(true)?;
        engine.set_theme(theme)?;
        let mut compression = crate::compression::IdleCompression::default();
        compression.observe(engine.compression_activity()?, Instant::now());
        let (cols, rows) = engine.dimensions();
        let size = PtySize {
            rows,
            cols,
            pixel_width,
            pixel_height,
        };
        let (master, slave) = Master::open(size)?;
        let path = program.search_path();
        let Program { command, shell } = &mut program;
        command.current_dir(&directory);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "gmux");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        command.env(
            "GMUX_SOCKET",
            std::path::absolute(gmux_platform::unix::ipc::socket_path())?,
        );
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let session = Self {
            id,
            engine,
            compression,
            graphics_deadline: None,
            pty: Some(Pty {
                reapers: None,
                master,
                child: None,
                pending: RefCell::default(),
                deferred_reports: None,
                eof: false,
            }),
            pid: None,
            program: !*shell,
            exit_status: None,
            shell: ShellTracker::new(None, false),
            jobs: false,
            directory,
            geometry: TerminalGeometry {
                pty: size,
                cell_size,
                cell_subpixels,
            },
            exited: false,
            title: PaneTitle::default(),
            title_polled: Instant::now(),
            output_tail: Vec::new(),
            read_yielded: false,
            read_responding: false,
            read_reservation: Cell::new(0),
            clipboard_queued: Cell::new(0),
            after_response: RefCell::default(),
            delayed_resize: None,
            kitty_media: None,
        };
        let Program { command, shell } = program;
        let launch = pty::Launch {
            command,
            slave,
            shell,
        };
        Ok((session, launch))
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn size(&self) -> (u16, u16) {
        (self.geometry.pty.cols, self.geometry.pty.rows)
    }

    pub(crate) fn attach_reapers(&mut self, reapers: std::rc::Rc<Reapers>) {
        if let Some(pty) = &mut self.pty {
            pty.reapers = Some(reapers);
        }
    }

    pub(crate) fn exited(&self) -> bool {
        self.exited
    }

    pub(crate) fn title(&self) -> String {
        // Only a shell's pane is named after its directory.
        let shell = self.pid.filter(|_| !self.program);
        self.title.display(&self.directory, shell)
    }

    /// Whether the pane runs a program given by its creator instead of a login shell.
    pub(crate) fn runs_program(&self) -> bool {
        self.program
    }

    /// The exit status of that program, once it ended. A signal counts as 128 plus its
    /// number, as in shells.
    pub(crate) fn exit_status(&self) -> Option<i32> {
        self.exit_status.filter(|_| self.program)
    }

    pub(crate) fn send(&self, bytes: &[u8]) -> anyhow::Result<()> {
        self.send_with_enter(bytes, false)
    }

    pub(crate) fn send_with_enter(&self, bytes: &[u8], enter: bool) -> anyhow::Result<()> {
        self.queue_input(bytes, enter, false)
    }

    fn queue_input(&self, bytes: &[u8], enter: bool, reply: bool) -> anyhow::Result<()> {
        anyhow::ensure!(!self.exited, "This terminal's process has exited");
        let pty = self.pty.as_ref().context("Session is closed")?;
        let mut pending = pty.pending.borrow_mut();
        let mut after = self.after_response.borrow_mut();
        let queued = pending.len() + after.len() + self.read_reservation.get();
        // Keep the last feed's replies intact even when they cross the high-water mark.
        let fits = if reply {
            queued < INPUT_HIGH_WATER
        } else {
            queued + bytes.len() + usize::from(enter) <= USER_INPUT_LIMIT
        };
        anyhow::ensure!(fits, "Terminal input queue is full");
        if self.read_responding {
            after.extend(bytes);
            if enter {
                after.push(b'\r');
            }
        } else {
            pending.extend(bytes);
            if enter {
                pending.push_back(b'\r');
            }
        }
        if !reply {
            self.shell.record_input(bytes, enter);
            // A paste keeps its line breaks until Enter follows it.
            if enter
                || (bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n'))
                    && !bytes.starts_with(b"\x1b[200~"))
            {
                self.engine.commands().submit(Instant::now());
            }
        }
        Ok(())
    }

    pub(crate) fn send_text(&mut self, text: &str, enter: bool) -> anyhow::Result<()> {
        let bytes = self.paste(text)?;
        self.send_with_enter(&bytes, enter)
    }

    /// Press named keys in order, or send nothing if any is unknown.
    pub(crate) fn send_keys(&mut self, keys: &[String]) -> anyhow::Result<()> {
        let bytes = keys::encode(&mut self.engine, keys)?;
        self.send(&bytes)
    }

    pub(crate) fn clipboard_queue_budget(&self) -> usize {
        self.clipboard_queued.get()
    }
    pub(crate) fn read_pending(&self) -> u64 {
        self.engine.read_pending()
    }
    pub(crate) fn set_read_enabled(&mut self, enabled: bool) {
        self.engine.set_read_enabled(
            enabled && !self.exited && self.pty.as_ref().is_some_and(|p| p.child.is_some()),
        );
    }
    pub(crate) fn take_read_request(&mut self) -> Option<gmux_protocol::clipboard::ReadRequest> {
        self.engine.take_read_request()
    }
    pub(crate) fn clear_grants(&mut self) {
        self.engine.clear_grants();
    }
    pub(crate) fn needs_output_poll(&self) -> bool {
        if let Some(media) = &self.kitty_media {
            return media.ready();
        }
        (self.read_yielded || !self.output_tail.is_empty() || self.delayed_resize.is_some())
            && !self.output_paused()
    }
    pub(crate) fn kitty_media_deadline(&self) -> Option<Instant> {
        self.kitty_media.as_ref().map(|media| media.deadline)
    }
    fn queue_media_reply(&mut self) {
        // Only one transfer can be outstanding. Its reply belongs to the last
        // feed, even if that feed already filled the input queue.
        if let Some(pty) = &mut self.pty {
            pty.pending.get_mut().extend(self.engine.drain_replies(0));
        }
    }
    fn output_paused(&self) -> bool {
        self.kitty_media.is_some()
            || self.read_pending() != 0
            || self.pty.as_ref().is_some_and(|pty| {
                pty.child.is_some() && pty.pending.borrow().len() >= INPUT_HIGH_WATER
            })
    }
    pub(crate) fn complete_read(
        &mut self,
        result: &gmux_protocol::clipboard::ReadResult,
        data: &[u8],
        reservation: usize,
    ) -> anyhow::Result<()> {
        use gmux_protocol::clipboard::ReadStatus;
        if result.status == ReadStatus::Success {
            anyhow::ensure!(
                self.clipboard_queued.get() == 0,
                "A previous clipboard reply is queued"
            );
            let pty = self.pty.as_ref().context("Session is closed")?;
            anyhow::ensure!(
                pty.pending.borrow().len() + self.after_response.borrow().len() + reservation
                    <= USER_INPUT_LIMIT,
                "Terminal input is busy"
            );
        }
        let bytes = self.engine.complete_read(result, data)?;
        if !bytes.is_empty()
            && let Some(pty) = &self.pty
        {
            pty.pending.borrow_mut().extend(bytes);
        }
        if result.status == ReadStatus::Success {
            self.read_responding = true;
            self.read_reservation.set(reservation);
            self.clipboard_queued.set(reservation);
        }
        Ok(())
    }
    pub(crate) fn step_read(&mut self) -> anyhow::Result<bool> {
        if self.exited || self.read_pending() == 0 {
            return Ok(true);
        }
        let (done, bytes) = self.engine.step_read()?;
        let reserved = self.read_reservation.get();
        anyhow::ensure!(
            bytes.len() <= reserved,
            "Native clipboard response exceeded reservation"
        );
        self.read_reservation.set(reserved - bytes.len());
        if let Some(pty) = &mut self.pty {
            pty.pending.get_mut().extend(bytes);
        }
        if done {
            self.read_responding = false;
            self.read_reservation.set(0);
            let after = self.after_response.get_mut();
            if let Some(pty) = &mut self.pty {
                pty.pending.get_mut().extend(after.as_slice());
            }
            if after.capacity() > IDLE_INPUT {
                *after = Vec::new();
            } else {
                after.clear();
            }
        }
        Ok(done)
    }
    pub(crate) fn abort_read(&mut self) {
        // A failed encoder may have emitted an incomplete OSC. Close the PTY
        // rather than allowing unrelated bytes to continue inside that frame.
        self.pty.take();
        self.exited = true;
        self.clear_read();
        self.output_tail.clear();
    }
    fn clear_read(&mut self) {
        self.engine.discard_read();
        self.engine.clear_grants();
        self.read_responding = false;
        self.read_reservation.set(0);
        self.clipboard_queued.set(0);
        self.after_response.take();
    }
    pub(crate) fn user_paste(
        &mut self,
        destination: gmux_protocol::clipboard::Destination,
        mimes: &[String],
    ) -> anyhow::Result<()> {
        let bytes = self.engine.user_paste(destination, mimes)?;
        if let Err(error) = self.send(&bytes) {
            self.engine.clear_grants();
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn poll_with_clipboard(
        &mut self,
        enabled: bool,
        media: Option<&kitty_media::Loader>,
    ) -> (SessionUpdate, Vec<gmux_protocol::clipboard::Write>) {
        self.engine.set_clipboard_enabled(enabled);
        let update = self.poll_pty(Instant::now() + Duration::from_micros(500), media);
        self.engine.set_clipboard_enabled(false);
        (update, self.engine.take_clipboard_writes())
    }
    #[cfg(test)]
    pub(crate) fn poll(&mut self) -> SessionUpdate {
        self.poll_until(Instant::now() + Duration::from_micros(500))
    }
    #[cfg(test)]
    fn poll_until(&mut self, read_deadline: Instant) -> SessionUpdate {
        self.poll_pty(read_deadline, None)
    }
    pub(crate) fn poll_for_checkpoint(&mut self, media: Option<&kitty_media::Loader>) {
        self.poll_pty(Instant::now() + Duration::from_micros(500), media);
    }
    fn poll_pty(
        &mut self,
        read_deadline: Instant,
        media: Option<&kitty_media::Loader>,
    ) -> SessionUpdate {
        let mut update = SessionUpdate {
            changed: self.engine.expire_render_hold(),
            ..SessionUpdate::default()
        };
        if self
            .kitty_media
            .as_ref()
            .is_some_and(|media| media.ready() || Instant::now() >= media.deadline)
        {
            self.kitty_media.take().unwrap().finish(&mut self.engine);
            self.queue_media_reply();
            update.changed = true;
        }
        if !self.output_paused() {
            if let Some(geometry) = self.delayed_resize.take() {
                match self.apply_geometry(geometry) {
                    Ok(changed) => update.changed |= changed,
                    Err(error) => update.errors.push(error.to_string()),
                }
            }
            if !self.output_tail.is_empty() {
                let (changed, consumed) = self.engine.feed(&self.output_tail);
                update.changed |= changed;
                self.output_tail.drain(..consumed);
                queue_kitty_media(&mut self.engine, &mut self.kitty_media, media);
            }
        }
        let mut read_budget_exhausted = false;
        if let Some(pty) = &mut self.pty {
            if let Some(child) = &mut pty.child
                && let Ok(Some(status)) = child.try_wait()
            {
                self.exit_status = status
                    .code()
                    .or_else(|| status.signal().map(|signal| 128 + signal));
                pty.child = None;
            }
            if pty.child.is_none() {
                self.engine.set_read_enabled(false);
                if self.engine.read_pending() != 0 {
                    // Reaping must cancel even when an unread tail is parked
                    // behind the request. Drain that tail without desktop effects.
                    self.engine.discard_read();
                    self.engine.clear_grants();
                    self.read_responding = false;
                    self.read_reservation.set(0);
                    self.clipboard_queued.set(0);
                    self.after_response.take();
                    pty.pending.take();
                }
            }
            let fd = pty.master.as_raw_fd();
            let pending = pty.pending.get_mut();
            let mut budget = 512 * 1024;
            while !pending.is_empty() && budget > 0 {
                let (bytes, _) = pending.as_slices();
                let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len().min(budget)) };
                if n > 0 {
                    pending.drain(..n as usize);
                    budget -= n as usize;
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        update.errors.push(error.to_string());
                        pending.clear();
                    }
                    break;
                }
            }
            if pending.len() < INPUT_HIGH_WATER
                && let Some(reports) = pty.deferred_reports.take()
            {
                pending.extend(reports.size);
                pending.extend(reports.visibility);
            }
            if pending.is_empty() && !self.read_responding {
                if pending.capacity() > IDLE_INPUT {
                    *pending = VecDeque::new();
                }
                self.clipboard_queued.set(0);
            }
            // Bound work per session so a noisy process cannot block its owner.
            let mut buffer = [0u8; 16384];
            read_budget_exhausted = !pty.eof;
            for batch in 0..32 {
                if batch != 0 && Instant::now() >= read_deadline {
                    break;
                }
                if pty.eof
                    || (pty.child.is_some()
                        && pending.len() + self.engine.reply_bytes() >= INPUT_HIGH_WATER)
                    || self.engine.read_pending() != 0
                    || self.kitty_media.is_some()
                    || !self.output_tail.is_empty()
                {
                    read_budget_exhausted =
                        self.kitty_media.is_some() || !self.output_tail.is_empty();
                    break;
                }
                let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                if n > 0 {
                    let (changed, consumed) = self.engine.feed(&buffer[..n as usize]);
                    update.changed |= changed;
                    self.output_tail
                        .extend_from_slice(&buffer[consumed..n as usize]);
                    queue_kitty_media(&mut self.engine, &mut self.kitty_media, media);
                } else if n == 0 {
                    pty.eof = true;
                    read_budget_exhausted = false;
                    break;
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        pty.eof = true;
                    }
                    read_budget_exhausted = false;
                    break;
                }
            }
        }
        if update.changed
            || self
                .graphics_deadline
                .is_some_and(|at| Instant::now() >= at)
        {
            update.graphics_changed = self.tick_graphics(Instant::now());
        }
        self.read_yielded = read_budget_exhausted;
        let (replies, notifications) = self.engine.take_events();
        update.notifications = notifications;
        if !replies.is_empty()
            && let Err(error) = self.queue_input(&replies, false, true)
        {
            update.errors.push(error.to_string());
        }
        if self.engine.take_prompt() {
            self.refresh_shell();
        }
        if self.engine.take_directory_update() {
            let previous = self.directory.clone();
            self.refresh_directory();
            update.directory_changed = self.directory != previous;
            update.changed |= update.directory_changed;
        }
        let title_update = self.engine.take_title_update();
        self.refresh_title(title_update);
        if let Some(pty) = &mut self.pty {
            // Drain final output in bounded batches before publishing exit. A
            // final done/error report may follow more than one read budget.
            // Do not wait for EOF, which background descendants can delay.
            // Reaping before reading ensures this drain follows known exit;
            // no extra poll is needed after WouldBlock in a detached session.
            if pty.child.is_none() && !read_budget_exhausted {
                self.exited = true;
                // A result can keep the pane open, so the exit itself is news.
                update.changed = true;
            }
        }
        if self.exited {
            update.changed |= self.engine.set_pty_password_input(false);
            self.clear_read();
            self.pty.take();
            self.engine.clear_progress();
            self.engine.program_status_mut().end_execution();
        }
        update.progress_changed = self.engine.take_progress_changed();
        update.program_status_changed = self.engine.program_status_mut().take_changed();
        update.closed = self.exited && !self.retain_exited();
        update
    }

    fn foreground_pid(&self) -> Option<u32> {
        self.pty
            .as_ref()
            .and_then(|pty| pty.master.process_group_leader())
            .filter(|pid| *pid > 0)
            .map(|pid| pid as u32)
            .or(self.pid)
    }

    fn refresh_title(&mut self, title_update: Option<String>) {
        if self.exited {
            return;
        }
        let pid = self.foreground_pid();
        let now = Instant::now();
        if pid != self.title.foreground_pid()
            || title_update.is_some()
            || now.duration_since(self.title_polled) >= Duration::from_millis(250)
        {
            self.title
                .update(pid.and_then(ForegroundProcess::read), title_update);
            self.title_polled = now;
        }
    }

    pub(crate) fn refresh_directory(&mut self) {
        if self.exited {
            return;
        }
        self.refresh_shell();
        if let Some(directory) = self.foreground_directory() {
            self.directory = directory;
        } else {
            // Prefer the live process directory to stale OSC metadata after cd.
            let pwd = self.engine.metadata(true);
            if let Some(path) = directory_from_uri(&pwd)
                && path.is_dir()
            {
                self.directory = path;
            }
        }
        self.refresh_title(None);
    }

    fn foreground_directory(&self) -> Option<PathBuf> {
        let leader = self.foreground_pid()?;
        match process_directory(leader) {
            Ok(directory) => Some(directory),
            // The rest of a pipeline can outlive its first command, the group's leader.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                shell::group_members(self.pid?, leader).find_map(|pid| process_directory(pid).ok())
            }
            // Another user's program hides its directory.
            Err(_) => None,
        }
    }

    pub(crate) fn busy_for_close(&mut self) -> bool {
        if !self.exited {
            self.refresh_shell();
        }
        self.busy()
    }

    /// Whether closing the pane would interrupt something, as of the last refresh.
    pub(crate) fn busy(&self) -> bool {
        !self.exited
            && (self.shell.replaced()
                || self.jobs
                || self.engine.semantic_busy()
                || self
                    .foreground_pid()
                    .zip(self.pid)
                    .is_some_and(|(fg, pid)| fg != pid))
    }

    fn refresh_shell(&mut self) {
        let Some(pid) = self.pid else { return };
        self.shell.observe(pid);
        let foreground = self.foreground_pid() == Some(pid);
        if self.shell.replaced()
            && foreground
            && shell::shows_prompt(pid)
            // Check this last. A command that has just ended may have set it up.
            && self.line_editor()
        {
            self.shell.accept();
            // This belongs to the previous shell or to startup files.
            self.engine.clear_running_command();
        }
        // A foreground command makes the pane busy without its jobs.
        self.jobs = foreground && shell::has_jobs(pid);
    }

    /// Whether the terminal is set up for a line editor, which reads single keys and
    /// tells Enter from Ctrl+J. Zsh swaps the two characters, others keep both as they
    /// are. Builtins that only wait for a key still read Enter as a newline.
    fn line_editor(&self) -> bool {
        self.pty_flags().is_some_and(|flags| {
            flags.c_lflag & libc::ICANON == 0
                && flags.c_iflag & (libc::ICRNL | libc::INLCR) != libc::ICRNL
        })
    }

    pub(crate) fn commands(&self) -> &crate::commands::CommandTracker {
        self.engine.commands()
    }
    pub(crate) fn commands_mut(&mut self) -> &mut crate::commands::CommandTracker {
        self.engine.commands_mut()
    }
    pub(crate) fn command_state(&self) -> gmux_protocol::shell::CommandState {
        self.engine.command_state()
    }

    pub(crate) fn command_output(
        &mut self,
        point: Option<(u16, u32)>,
        formats: gmux_protocol::control::OutputFormat,
    ) -> anyhow::Result<gmux_protocol::clipboard::Content> {
        self.engine.command_output(point, formats)
    }

    pub(crate) fn take_resize_request(&mut self) -> Option<(u16, u16)> {
        let (cols, rows) = self.engine.take_resize_request()?;
        let cols = if cols == 0 {
            self.geometry.pty.cols
        } else {
            cols
        };
        let rows = if rows == 0 {
            self.geometry.pty.rows
        } else {
            rows
        };
        (!self.exited
            && (cols, rows) != self.size()
            && gmux_protocol::viewport::valid(cols.into(), rows.into()))
        .then_some((cols, rows))
    }

    pub(crate) fn resize_detached(&mut self, cols: u16, rows: u16) -> anyhow::Result<bool> {
        let size = self.geometry.pty;
        let (cw, ch) = self.geometry.cell_size;
        let subpixels = self.geometry.cell_subpixels;
        let width = if cols == size.cols {
            size.pixel_width
        } else {
            grid_pixels(cols, cw, subpixels.map(|cell| cell[0]))
        };
        let height = if rows == size.rows {
            size.pixel_height
        } else {
            grid_pixels(rows, ch, subpixels.map(|cell| cell[1]))
        };
        self.resize((cols, rows), (cw, ch), (width, height), subpixels)
    }

    /// Apply changed grid, cell, or pixel dimensions; return whether a resize ran.
    pub(crate) fn resize(
        &mut self,
        (cols, rows): (u16, u16),
        cell_size: (u32, u32),
        (pixel_width, pixel_height): (u16, u16),
        cell_subpixels: Option<[u32; 2]>,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(
            gmux_protocol::viewport::valid(cols as u64, rows as u64),
            "Invalid terminal size"
        );
        self.apply_geometry(TerminalGeometry {
            pty: PtySize {
                cols,
                rows,
                pixel_width,
                pixel_height,
            },
            cell_size,
            cell_subpixels,
        })
    }

    fn apply_geometry(&mut self, geometry: TerminalGeometry) -> anyhow::Result<bool> {
        if self.read_pending() != 0 {
            self.delayed_resize = Some(geometry);
            return Ok(false);
        }
        if self.geometry == geometry {
            return Ok(false);
        }
        let (cw, ch) = geometry.cell_size;
        let start = self.engine.reply_bytes();
        self.engine.resize_with_cell_subpixels(
            geometry.pty.cols,
            geometry.pty.rows,
            cw,
            ch,
            geometry.cell_subpixels,
        )?;
        self.view_report(start, |reports| &mut reports.size);
        if let Some(pty) = &self.pty {
            pty.master.resize(geometry.pty)?;
        }
        self.geometry = geometry;
        Ok(true)
    }

    pub(crate) fn checkpoint(&self, limit: usize) -> anyhow::Result<(PaneCheckpoint, bool)> {
        let (snapshot, omitted_images) = self.engine.capture_checkpoint(limit)?;
        Ok((
            PaneCheckpoint {
                snapshot,
                pixel_size: (
                    self.geometry.pty.pixel_width,
                    self.geometry.pty.pixel_height,
                ),
                cell_size: self.geometry.cell_size,
                cell_subpixels: self.geometry.cell_subpixels,
            },
            omitted_images,
        ))
    }

    pub(crate) fn read(
        &mut self,
        ansi: bool,
        start: Option<u32>,
        end: Option<u32>,
    ) -> anyhow::Result<String> {
        if !ansi && start.is_none() && end.is_none() {
            return self.text();
        }
        self.engine.read_rows(ansi, start, end)
    }

    pub(crate) fn text(&mut self) -> anyhow::Result<String> {
        self.engine.text()
    }

    pub(crate) fn clear_screen(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.read_pending() == 0, "Clipboard read is pending");
        self.engine.clear_screen()?;
        if let Some(media) = self.kitty_media.take() {
            media.cancel(&mut self.engine);
            self.queue_media_reply();
        }
        Ok(())
    }
    pub(crate) fn alternate_scroll(&self) -> bool {
        self.engine.alternate_scroll()
    }
    pub(crate) fn mouse_shift_capture(&self) -> bool {
        self.engine.mouse_shift_capture()
    }
    pub(crate) fn mode(&self, mode: i32) -> bool {
        self.engine.mode(mode)
    }

    pub(crate) fn checked_paste(&mut self, text: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.engine.encode_paste(text, false)
    }
    pub(crate) fn paste(&mut self, text: &str) -> anyhow::Result<Vec<u8>> {
        self.engine.paste(text)
    }

    pub(crate) fn key(
        &mut self,
        name: &str,
        layout: KeyLayout,
        mods: u16,
        action: KeyAction,
        text: &str,
    ) -> anyhow::Result<Vec<u8>> {
        self.engine.encode_key(name, layout, mods, action, text)
    }

    pub(crate) fn mouse(
        &mut self,
        position: (f32, f32),
        metrics: ((u32, u32), [u32; 2]),
        action: i32,
        button: i32,
        mods: u16,
        pressed: bool,
    ) -> Vec<u8> {
        self.engine
            .mouse(position, metrics, action, button, mods, pressed)
    }

    pub(crate) fn poll_fd(&self) -> Option<(libc::c_int, libc::c_short)> {
        let pty = self.pty.as_ref()?;
        if (pty.eof || self.output_paused()) && pty.pending.borrow().is_empty() {
            return None;
        }
        Some((
            pty.master.as_raw_fd(),
            if pty.eof || self.output_paused() {
                0
            } else {
                libc::POLLIN
            } | if pty.pending.borrow().is_empty() {
                0
            } else {
                libc::POLLOUT
            },
        ))
    }

    pub(crate) fn render_held(&self) -> bool {
        self.engine.mode(2026)
    }
    pub(crate) fn held_graphics(&self) -> bool {
        self.engine.held_graphics()
    }
}

fn queue_kitty_media(
    engine: &mut Engine,
    pending: &mut Option<kitty_media::Pending>,
    loader: Option<&kitty_media::Loader>,
) {
    if let Some(loader) = loader
        && let Some(request) = engine.take_kitty_media()
    {
        match loader.submit(request) {
            Ok(job) => *pending = Some(job),
            Err(request) => engine.finish_kitty_media(&request, kitty_media::Completion::Busy),
        }
    }
}

/// Read a process's working directory, removing the " (deleted)" suffix Linux
/// adds once it is unlinked. The result may not exist, or may have been recreated.
fn process_directory(pid: u32) -> std::io::Result<PathBuf> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let cwd = format!("/proc/{pid}/cwd");
    let path = std::fs::read_link(&cwd)?;
    let Some(original) = path.as_os_str().as_bytes().strip_suffix(b" (deleted)") else {
        return Ok(path);
    };
    // The suffix may instead be part of a live directory's name.
    let identity = |path: &Path| {
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    };
    if identity(Path::new(&cwd)).is_some_and(|cwd| identity(&path) == Some(cwd)) {
        return Ok(path);
    }
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(original)))
}

/// Decode OSC 7 file URIs without a desktop-library dependency. Paths may
/// contain arbitrary Unix bytes; malformed escapes and NUL are invalid.
fn directory_from_uri(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut path = uri.strip_prefix("file:")?;
    if let Some(authority) = path.strip_prefix("//") {
        path = &authority[authority.find('/')?..];
    }
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    let mut bytes = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    Some(std::ffi::OsString::from_vec(decoded).into())
}

#[cfg(test)]
mod uri_tests {
    use super::directory_from_uri;

    #[test]
    fn osc_directories_decode_paths_and_reject_malformed_uris() {
        for uri in [
            "file:/tmp/a%20b",
            "file:///tmp/a%20b",
            "file://host/tmp/a%20b",
        ] {
            assert_eq!(directory_from_uri(uri).unwrap().to_str(), Some("/tmp/a b"));
        }
        for uri in [
            "https://host/tmp",
            "file:relative",
            "file://host",
            "file:/tmp/%",
            "file:/tmp/%GG",
            "file:/tmp/%00",
            "file:/tmp/#fragment",
        ] {
            assert!(directory_from_uri(uri).is_none(), "{uri}");
        }
    }
}

#[cfg(test)]
mod tests {
    mod shell;

    use super::*;

    impl From<Command> for Program {
        fn from(command: Command) -> Self {
            Self {
                command,
                shell: true,
            }
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "gmux-session-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn start(id: u64, directory: &Path, script: &str) -> TerminalSession {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        // Scripts can start an interactive Bash, which saves its history on exit.
        command.env("HISTFILE", "");
        TerminalSession::spawn_command(
            id,
            directory.to_path_buf(),
            CursorStyle::default(),
            &Theme::adwaita(true),
            command.into(),
            None,
            Default::default(),
        )
        .unwrap()
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for session state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn notification(session: &mut TerminalSession, text: &str) -> bool {
        let update = session.poll();
        assert!(update.errors.is_empty(), "{:?}", update.errors);
        update
            .notifications
            .iter()
            .any(|message| message.body.as_ref() == text)
    }

    #[test]
    fn a_yielded_exit_drain_resumes_without_kernel_readiness() {
        let directory = TestDirectory::new();
        let mut session = start(1, &directory.0, "trap '' HUP; sleep 5 & printf FINAL");
        wait_for(|| {
            session
                .pty
                .as_mut()
                .unwrap()
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_some()
        });
        // An expired deadline forces a yield after the first read, before EAGAIN.
        assert!(!session.poll_until(Instant::now()).closed);
        assert!(session.needs_output_poll());
        let (fd, events) = session.poll_fd().unwrap();
        let mut ready = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 0) }, 0);
        assert!(session.poll_until(Instant::now()).closed);
        assert!(!session.needs_output_poll());
        assert!(session.pty.is_none());
        assert!(session.text().unwrap().contains("FINAL"));
    }

    #[test]
    fn exit_cancels_a_deferred_read_before_draining_its_parked_tail() {
        let directory = TestDirectory::new();
        let mut session = start(1, &directory.0, "printf '\\033]52;c;?\\007TAIL'; sleep 0.1");
        session.set_read_enabled(true);
        wait_for(|| {
            session.poll();
            session.read_pending() != 0
        });
        assert!(!session.output_tail.is_empty());
        assert!(session.take_read_request().is_some());
        wait_for(|| session.poll().closed);
        assert_eq!(session.read_pending(), 0);
        assert!(session.text().unwrap().contains("TAIL"));
    }

    #[test]
    fn user_paste_waits_for_the_complete_clipboard_response_transaction() {
        use gmux_protocol::clipboard::{Destination, ReadDescriptor, ReadResult, ReadStatus};
        let directory = TestDirectory::new();
        let mut session = start(1, &directory.0, "sleep 5");
        session.engine.write(b"\x1b[?5522h");
        session.set_read_enabled(true);
        session.engine.feed(b"\x1b]52;c;?\x07");
        let request = session.take_read_request().unwrap();
        let data = vec![b'x'; 128 * 1024];
        session
            .complete_read(
                &ReadResult {
                    id: request.id,
                    status: ReadStatus::Success,
                    epoch: 1,
                    available: vec![],
                    contents: vec![ReadDescriptor {
                        mime: "text/plain".into(),
                        len: data.len(),
                    }],
                },
                &data,
                1024 * 1024,
            )
            .unwrap();
        assert!(!session.step_read().unwrap());
        let prefix = session.pty.as_ref().unwrap().pending.borrow().len();
        session
            .user_paste(Destination::Clipboard, &["text/plain".into()])
            .unwrap();
        session.send_with_enter(&data, true).unwrap();
        assert!(!session.after_response.borrow().is_empty());
        assert_eq!(session.pty.as_ref().unwrap().pending.borrow().len(), prefix);
        while !session.step_read().unwrap() {}
        assert_eq!(session.after_response.borrow().capacity(), 0);
        let bytes: Vec<_> = session
            .pty
            .as_ref()
            .unwrap()
            .pending
            .borrow()
            .iter()
            .copied()
            .collect();
        let end = bytes.iter().position(|&b| b == 7).unwrap();
        assert!(bytes[..end].starts_with(b"\x1b]52;c;"));
        assert!(bytes[end + 1..].starts_with(b"\x1b]5522;"));
        assert!(bytes[end + 1..].windows(4).any(|s| s == b":pw="));
        assert!(bytes.strip_suffix(b"\r").unwrap().ends_with(&data));
    }

    #[test]
    fn a_resize_deferred_by_clipboard_resumes_without_pty_output() {
        use gmux_protocol::clipboard::{ReadResult, ReadStatus};
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r"stty -echo; printf '\033]9;ready\007'; exec sleep 5",
        );
        wait_for(|| notification(&mut session, "ready"));
        session.set_read_enabled(true);
        session.engine.feed(b"\x1b[8;31;92t\x1b]52;c;?\x07");
        let request = session.take_read_request().unwrap();
        let (cols, rows) = session.take_resize_request().unwrap();
        assert!(!session.resize_detached(cols, rows).unwrap());
        assert!(!session.needs_output_poll());
        session
            .complete_read(
                &ReadResult {
                    id: request.id,
                    status: ReadStatus::Denied,
                    epoch: 0,
                    available: vec![],
                    contents: vec![],
                },
                &[],
                0,
            )
            .unwrap();
        assert!(session.needs_output_poll());
        assert!(session.poll().changed);
        assert_eq!(session.size(), (92, 31));
        assert!(!session.needs_output_poll());
    }

    #[test]
    fn progress_is_cleared_on_process_exit() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            "stty -echo; printf '\\033]9;4;1;42\\007'; IFS= read -r line",
        );
        wait_for(|| {
            session.poll();
            session.progress().active()
        });
        session.send_text("exit", true).unwrap();
        wait_for(|| session.poll().closed);
        assert_eq!(session.progress(), Default::default());
        assert!(session.progress_deadline().is_none());
    }

    #[test]
    fn process_exit_drops_transients_and_keeps_results_until_interaction() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            "stty -echo; printf '\\033]7501;state=blocked:id=worker\\007'; IFS= read -r line; head -c 700000 /dev/zero | tr '\\000' x; printf '\\033]7501;state=done:id=result:msg=SGVsbG8=\\007'",
        );
        wait_for(|| {
            session.poll();
            session.program_status().is_some_and(|s| s.count == 1)
        });
        session.send_text("exit", true).unwrap();
        wait_for(|| {
            assert!(!session.poll().closed);
            session.exited()
        });
        assert!(session.retain_exited());
        assert!(session.poll_fd().is_none());
        assert_eq!(session.program_status().unwrap().record.id, "result");
        assert_eq!(session.program_status().unwrap().count, 1);
        assert!(session.acknowledge_program_status());
        assert!(session.poll().closed);
        assert!(session.program_status().is_none());
    }

    #[test]
    fn silent_exit_after_a_result_is_a_change() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            "stty -echo; printf '\\033]7501;state=done\\007'; IFS= read -r line",
        );
        wait_for(|| {
            session.poll();
            session.retain_exited()
        });
        session.send_text("exit", true).unwrap();
        wait_for(|| {
            let update = session.poll();
            assert!(update.changed || !session.exited());
            session.exited()
        });
    }

    #[test]
    fn headless_session_retains_scrollback_and_accepts_later_input() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r#"
            stty -echo
            printf '\033]9;ready\007'
            IFS= read -r request
            i=1
            while [ $i -le 40 ]; do printf 'line-%02d\n' $i; i=$((i + 1)); done
            printf '\033]2;Detached worker\007\033]9;finished\007'
            IFS= read -r request
            printf 'reattached:%s\n\033]9;input-received\007' "$request"
            IFS= read -r request
        "#,
        );
        wait_for(|| notification(&mut session, "ready"));
        session.resize((40, 3), (8, 16), (320, 48), None).unwrap();
        session.send_text("go", true).unwrap();
        let capacity = session.pty.as_ref().unwrap().pending.borrow().capacity();
        wait_for(|| notification(&mut session, "finished"));
        assert_eq!(
            session.pty.as_ref().unwrap().pending.borrow().capacity(),
            capacity
        );
        assert!(!session.exited());
        assert_eq!(session.size(), (40, 3));
        assert_eq!(session.title(), "Detached worker");
        assert!(session.text().unwrap().contains("line-40"));
        let mut view = session.new_view().unwrap();
        session
            .with_view(&mut view, |active| {
                active.scroll(-100, false);
                assert!(active.text().unwrap().contains("line-01"));
                active.scroll(0, true);
            })
            .unwrap();
        session.send_text("hello", true).unwrap();
        wait_for(|| notification(&mut session, "input-received"));
        assert!(session.text().unwrap().contains("reattached:hello"));
    }

    #[test]
    fn directory_messages_refresh_live_cwd_in_the_same_pty_update() {
        let directory = TestDirectory::new();
        let subdir = directory.0.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let mut session = start(
            1,
            &directory.0,
            r#"
            stty -echo
            printf '\033]9;ready\007'
            IFS= read -r request
            cd subdir
            printf '\033]7;file://localhost%s\007\033]9;changed\007' "$PWD"
            IFS= read -r request
            printf '\033]7;file://localhost/tmp/stale\007\033]9;stale\007'
            IFS= read -r request
        "#,
        );
        wait_for(|| notification(&mut session, "ready"));
        session.send_text("go", true).unwrap();
        let mut changed = false;
        wait_for(|| {
            let update = session.poll();
            if update.directory_changed {
                assert_eq!(session.directory(), subdir);
                changed = true;
            }
            if update
                .notifications
                .iter()
                .any(|message| message.body.as_ref() == "changed")
            {
                assert!(changed);
                assert_eq!(session.directory(), subdir);
                true
            } else {
                false
            }
        });
        session.send_text("go", true).unwrap();
        wait_for(|| notification(&mut session, "stale"));
        assert_eq!(
            session.directory(),
            subdir,
            "Live process cwd must override stale OSC metadata"
        );
    }
    #[test]
    fn headless_poll_delivers_terminal_replies_to_the_process() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r"
            stty raw -echo
            printf '\033[6n'
            dd bs=1 count=6 status=none > reply
            printf '\033]9;reply-received\007'
            dd bs=1 count=1 status=none > /dev/null
        ",
        );
        wait_for(|| notification(&mut session, "reply-received"));
        assert_eq!(
            std::fs::read(directory.0.join("reply")).unwrap(),
            b"\x1b[1;1R"
        );
    }

    #[test]
    fn full_input_queue_still_drains_output_and_reserves_terminal_replies() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r"
            stty raw -echo
            printf '\033]9;ready\007'
            while [ ! -e release ]; do sleep .01; done
            head -c 65536 /dev/zero
            printf '\033[6n\033]9;written\007'
            sleep 5
        ",
        );
        wait_for(|| notification(&mut session, "ready"));
        let capacity = USER_INPUT_LIMIT;
        session.send(&vec![b'x'; capacity]).unwrap();
        assert!(session.send(b"x").is_err());
        std::fs::write(directory.0.join("release"), []).unwrap();
        wait_for(|| notification(&mut session, "written"));
        let pending = session.pty.as_mut().unwrap().pending.get_mut();
        assert!(pending.make_contiguous().ends_with(b"\x1b[1;1R"));
    }

    #[test]
    fn stalled_reader_keeps_the_pending_kitty_completion() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r"stty raw -echo; printf '\033]9;ready\007'; exec sleep 5",
        );
        wait_for(|| notification(&mut session, "ready"));
        session
            .engine
            .enable_local_graphics_transfers(&directory.0)
            .unwrap();
        // A query for a directory (/tmp) returns a deterministic transfer error.
        session
            .engine
            .feed(b"\x1b_Ga=q,i=43,f=32,s=1,v=1,t=f;L3RtcA==\x1b\\");
        let loader =
            kitty_media::Loader::new(gmux_platform::unix::ipc::Wake::new().unwrap()).unwrap();
        queue_kitty_media(&mut session.engine, &mut session.kitty_media, Some(&loader));
        wait_for(|| session.kitty_media.as_ref().unwrap().ready());
        let pending = session.pty.as_mut().unwrap().pending.get_mut();
        pending.resize(INPUT_HIGH_WATER + 64 * 1024, b'x');
        assert!(session.poll().errors.is_empty());
        let pending = session.pty.as_mut().unwrap().pending.get_mut();
        assert!(pending.len() >= INPUT_HIGH_WATER);
        let bytes = pending.make_contiguous();
        let tail = &bytes[bytes.len() - 256..];
        let response = &tail[tail.iter().position(|&b| b == 27).unwrap()..];
        assert!(response.starts_with(b"\x1b_Gi=43;E"));
        assert!(response.ends_with(b"\x1b\\"));
    }

    #[test]
    fn stalled_reader_receives_all_replies_after_input_drains() {
        let directory = TestDirectory::new();
        let queries = 20_000;
        std::fs::write(directory.0.join("queries"), b"\x1b[6n".repeat(queries)).unwrap();
        let replies = b"\x1b[1;1R".repeat(queries);
        let reports = b"\x1b[48;50;120;1000;1200t\x1b[?999;1n";
        let mut session = start(
            1,
            &directory.0,
            &format!(
                r"
            stty raw -echo
            printf '\033]9;ready\007'
            while [ ! -e start ]; do sleep .01; done
            cat queries &
            while [ ! -e release ]; do sleep .01; done
            head -c {} > input
            printf '\033]9;done\007'
            ",
                USER_INPUT_LIMIT + replies.len() + reports.len()
            ),
        );
        wait_for(|| notification(&mut session, "ready"));
        session.set_visible(false);
        session.engine.write(b"\x1b[?2048h\x1b[?2033h");
        session.engine.take_events();
        session.send(&vec![b'x'; USER_INPUT_LIMIT]).unwrap();
        std::fs::write(directory.0.join("start"), []).unwrap();
        wait_for(|| {
            assert!(session.poll().errors.is_empty());
            session.poll_fd().unwrap().1 == libc::POLLOUT
        });
        assert!(!session.needs_output_poll());
        for cols in [100, 110, 120] {
            session
                .resize((cols, 50), (10, 20), (cols * 10, 1000), None)
                .unwrap();
            session.set_visible(cols != 110);
            assert!(session.poll().errors.is_empty());
        }
        std::fs::write(directory.0.join("release"), []).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !notification(&mut session, "done") {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_micros(100));
        }
        let input = std::fs::read(directory.0.join("input")).unwrap();
        let mut received = input[USER_INPUT_LIMIT..].to_vec();
        let index = received
            .windows(reports.len())
            .position(|bytes| bytes == reports)
            .unwrap();
        received.drain(index..index + reports.len());
        assert_eq!(received, replies);
    }

    #[test]
    fn wrapped_input_queues_preserve_bytes_through_partial_pty_writes() {
        let directory = TestDirectory::new();
        let mut session = start(
            1,
            &directory.0,
            r"
            stty raw -echo
            printf '\033]9;ready\007'
            dd bs=131072 count=1 iflag=fullblock status=none > input
            printf '\033]9;input-received\007'
            dd bs=1 count=1 status=none > /dev/null
        ",
        );
        wait_for(|| notification(&mut session, "ready"));
        let bytes: Vec<_> = (0..131072).map(|i| (i % 251) as u8).collect();
        {
            let mut pending = session.pty.as_ref().unwrap().pending.borrow_mut();
            *pending = VecDeque::with_capacity(bytes.len());
            pending.extend(std::iter::repeat_n(0, 32768));
            pending.extend(&bytes[..16384]);
            pending.drain(..32768);
        }
        session.send(&bytes[16384..]).unwrap();
        {
            let pending = session.pty.as_ref().unwrap().pending.borrow();
            let (first, second) = pending.as_slices();
            assert!(!first.is_empty() && !second.is_empty());
        }
        wait_for(|| notification(&mut session, "input-received"));
        assert_eq!(std::fs::read(directory.0.join("input")).unwrap(), bytes);
        assert_eq!(session.pty.as_ref().unwrap().pending.borrow().capacity(), 0);
    }

    #[test]
    fn headless_resize_and_directory_tracking_reach_the_process() {
        let directory = TestDirectory::new();
        std::fs::create_dir(directory.0.join("child")).unwrap();
        let mut session = start(
            1,
            &directory.0,
            r"
            stty -echo
            printf '\033]9;ready\007'
            IFS= read -r request
            stty size > dimensions
            cd child
            printf '\033]7;file:///\007\033]9;changed-directory\007'
            IFS= read -r request
        ",
        );
        wait_for(|| notification(&mut session, "ready"));
        assert!(session.resize((91, 37), (8, 16), (728, 592), None).unwrap());
        assert!(!session.resize((91, 37), (8, 16), (728, 592), None).unwrap());
        // Pixel and cell dimensions still reach the terminal when the grid
        // has not changed, as happens with zoom or fractional scaling.
        assert!(session.resize((91, 37), (9, 18), (819, 666), None).unwrap());
        let mut size = unsafe { std::mem::zeroed::<libc::winsize>() };
        let master = session.pty.as_ref().unwrap().master.as_raw_fd();
        assert_eq!(
            unsafe { libc::ioctl(master, libc::TIOCGWINSZ, &mut size) },
            0
        );
        assert_eq!((size.ws_xpixel, size.ws_ypixel), (819, 666));
        session.send_text("go", true).unwrap();
        wait_for(|| notification(&mut session, "changed-directory"));
        assert_eq!(
            std::fs::read_to_string(directory.0.join("dimensions")).unwrap(),
            "37 91\n"
        );
        session.refresh_directory();
        assert_eq!(session.directory(), directory.0.join("child"));
        session.engine.snapshot().unwrap();
        assert_eq!(
            (session.engine.frame.cols, session.engine.frame.rows),
            (91, 37)
        );
        assert_eq!(session.engine.cells.len(), 91 * 37);
    }

    #[test]
    fn deleted_directories_keep_their_original_path() {
        let directory = TestDirectory::new();
        let removed = directory.0.join("removed");
        let literal = directory.0.join("literal (deleted)");
        std::fs::create_dir(&removed).unwrap();
        std::fs::create_dir(&literal).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            r#"
            cd "$1"
            printf '\033]9;in-removed\007'
            IFS= read -r request
            cd "$2"
            printf '\033]9;in-literal\007'
            IFS= read -r request
            "#,
            "sh",
        ]);
        command.arg(&removed);
        command.arg(&literal);
        let mut session = TerminalSession::spawn_command(
            1,
            directory.0.clone(),
            CursorStyle::default(),
            &Theme::adwaita(true),
            command.into(),
            None,
            Default::default(),
        )
        .unwrap();
        wait_for(|| notification(&mut session, "in-removed"));

        // The directory disappears before the session ever observes it.
        assert_eq!(session.directory(), directory.0);
        std::fs::remove_dir(&removed).unwrap();
        session.refresh_directory();
        assert_eq!(session.directory(), removed);

        // An unrelated directory at the suffixed path is not the live one.
        std::fs::create_dir(&removed).unwrap();
        std::fs::create_dir(directory.0.join("removed (deleted)")).unwrap();
        session.refresh_directory();
        assert_eq!(session.directory(), removed);

        session.send_text("go", true).unwrap();
        wait_for(|| notification(&mut session, "in-literal"));
        session.refresh_directory();
        assert_eq!(session.directory(), literal);
    }

    #[test]
    fn dropping_session_terminates_its_process() {
        let directory = TestDirectory::new();
        let script = "trap '' HUP; printf '\\033]9;ready\\007'; exec sleep 15";
        let mut session = start(1, &directory.0, script);
        let reapers = std::rc::Rc::new(Reapers::default());
        session.attach_reapers(reapers.clone());
        wait_for(|| notification(&mut session, "ready"));
        let pid = session.pid.unwrap();
        drop(session);
        let deadline = reapers.deadline().unwrap();
        reapers.reap(deadline - Duration::from_millis(1));
        assert_eq!(reapers.deadline(), Some(deadline));
        reapers.reap(deadline);
        assert!(reapers.deadline().is_none());
        drop(reapers);
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}
