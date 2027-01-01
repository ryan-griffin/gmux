//! Headless owner of PTYs, terminal engines, and the reconnectable live layout.
use crate::{
    persistence::{AllocResult, IdAllocator, IdWorker, Save, SavedExecution, Worker},
    session::TerminalSession,
};
use anyhow::Context;
use gmux_platform::unix::storage;
use gmux_protocol::{
    Cell, Frame,
    control::{CommandOutput, CommandResult},
    model::{CursorStyle, DaemonId, ExecutionTab, PaneRef, PaneTree, TabRef},
    theme::Theme,
    transport::{self, Metadata, Packet, PaneHeader},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
use std::path::PathBuf;

mod clipboard;
mod commands;
mod connection;
mod event_loop;
mod frontend;
mod mutation;
mod network;
mod prefetch;
mod profile;
mod remote_access;
mod resources;
mod waits;

use commands::{ControlRequest, LaunchingControl, PendingControl, StartOutcome, WaitingControl};
pub use event_loop::run;
use frontend::Frontend;
use mutation::{Completion, Effects, Mutation, PendingEffects, Progress};

use gmux_protocol::transport::{MAX_NOTIFICATION_BYTES, MAX_NOTIFICATIONS, Notification};

#[derive(Default)]
struct NotificationQueue {
    messages: VecDeque<Notification>,
    bytes: usize,
}
impl NotificationQueue {
    fn push(&mut self, mut message: Notification) {
        let mut remaining = MAX_NOTIFICATION_BYTES;
        for field in [&mut message.title, &mut message.body] {
            if field.len() > remaining {
                *field = field[..field.floor_char_boundary(remaining)].into();
            }
            remaining -= field.len();
        }
        // Leave room for JSON escaping alongside a full viewport and Find data.
        while self.messages.len() >= MAX_NOTIFICATIONS
            || self.bytes + message.text_bytes() > MAX_NOTIFICATION_BYTES
        {
            self.bytes -= self.messages.pop_front().unwrap().text_bytes();
        }
        self.bytes += message.text_bytes();
        self.messages.push_back(message);
    }
}

fn poll_timeout(deadline: Option<Instant>, now: Instant) -> Option<libc::timespec> {
    deadline.map(|deadline| {
        let remaining = deadline.saturating_duration_since(now);
        libc::timespec {
            tv_sec: remaining.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
            tv_nsec: remaining.subsec_nanos() as libc::c_long,
        }
    })
}

fn load_execution() -> anyhow::Result<(SavedExecution, u64)> {
    let saved = storage::load::<SavedExecution>("execution.json")?;
    let mut used = HashSet::new();
    let mut max_id = 0u64;
    for (index, tab) in saved.tabs.iter().enumerate() {
        tab.validate().with_context(|| {
            format!(
                "Invalid tab at position {} (ID {}) in execution.json",
                index + 1,
                tab.id
            )
        })?;
        for id in std::iter::once(tab.id).chain(tab.layout.ids()) {
            anyhow::ensure!(
                used.insert(id),
                "Duplicate saved ID {id} in tab {} in execution.json",
                tab.id
            );
            max_id = max_id.max(id);
        }
    }
    Ok((saved, max_id))
}

fn creation_timestamp(previous: u64, now: SystemTime) -> u64 {
    let micros = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    (micros.min(u64::MAX as u128) as u64).max(previous.saturating_add(1))
}

/// Errors waiting for the next broadcast, in order. Conditions such as a full
/// PTY can repeat on every poll, so each pane keeps one copy of a message.
#[derive(Default)]
struct PaneErrors(Vec<(u64, String)>);
impl PaneErrors {
    fn insert(&mut self, pane: u64, error: String) {
        let entry = (pane, error);
        if !self.0.contains(&entry) {
            self.0.push(entry);
        }
    }
}

struct Daemon {
    sessions: HashMap<u64, TerminalSession>,
    reapers: std::rc::Rc<crate::session::Reapers>,
    kitty_media: Option<crate::engine::kitty_media::Loader>,
    graphics_budget: std::rc::Rc<crate::engine::GraphicsBudget>,
    wake: gmux_platform::unix::ipc::Wake,
    id: DaemonId,
    ids: IdAllocator,
    remote_access: remote_access::RemoteAccess,
    state: SavedExecution,
    limits: gmux_protocol::retention::ScrollbackLimits,
    frontends: HashMap<u64, Frontend>,
    output_budget: resources::OutputBudget,
    view_resources: std::rc::Rc<crate::engine::ViewResources>,
    clipboard: clipboard::Broker,
    next_frontend: u64,
    focus_serial: u64,
    update_cursor: u64,
    flush_cursor: u64,
    revision: u64,
    changed: HashSet<u64>,
    metadata_changed: HashSet<u64>,
    acknowledged_exits: Vec<u64>,
    password_poll: Option<Instant>,
    notifications: HashMap<u64, NotificationQueue>,
    errors: PaneErrors,
    unread: HashMap<u64, u64>,
    waits: waits::Waits,
    alert_sequence: u64,
    quitting: bool,
    snapshots: u64,
    sent_rows: u64,
    started: Instant,
    checkpointed: bool,
    /// Saved checkpoints that startup could not read, but a later start might.
    /// Their panes opened empty, so they are not part of `state.scrollback`.
    unread_checkpoints: HashMap<u64, String>,
    git: Option<crate::branch::Service>,
    git_dirty: bool,
}
impl Daemon {
    fn sync_git(&mut self) {
        if !std::mem::take(&mut self.git_dirty) {
            return;
        }
        let wanted: HashMap<_, _> = self
            .frontends
            .values()
            .filter(|frontend| frontend.attached)
            .flat_map(Frontend::git_panes)
            .filter_map(|id| {
                self.sessions
                    .get(&id)
                    .map(|session| (id, session.directory().to_path_buf()))
            })
            .collect();
        if wanted.is_empty() {
            self.git = None;
        } else {
            self.git
                .get_or_insert_with(|| crate::branch::Service::new(self.wake.clone()))
                .sync(wanted);
        }
    }
    fn with_ids(ids: IdAllocator, wake: gmux_platform::unix::ipc::Wake) -> Self {
        Self {
            wake,
            clipboard: Default::default(),
            sessions: HashMap::new(),
            reapers: Default::default(),
            kitty_media: None,
            graphics_budget: Default::default(),
            limits: Default::default(),
            id: ids.daemon_id(),
            ids,
            remote_access: Default::default(),
            state: Default::default(),
            frontends: HashMap::new(),
            output_budget: Default::default(),
            view_resources: Default::default(),
            next_frontend: 0,
            focus_serial: 0,
            update_cursor: 0,
            flush_cursor: 0,
            revision: 0,
            changed: HashSet::new(),
            metadata_changed: HashSet::new(),
            acknowledged_exits: Vec::new(),
            password_poll: None,
            notifications: HashMap::new(),
            errors: PaneErrors::default(),
            unread: HashMap::new(),
            waits: Default::default(),
            alert_sequence: 0,
            quitting: false,
            snapshots: 0,
            sent_rows: 0,
            started: Instant::now(),
            checkpointed: false,
            unread_checkpoints: HashMap::new(),
            git: None,
            git_dirty: false,
        }
    }
    fn new(
        kitty_media: Option<crate::engine::kitty_media::Loader>,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> anyhow::Result<Self> {
        let limits =
            storage::load::<gmux_protocol::retention::ScrollbackLimits>("daemon-settings.json")?
                .resolve()?;
        let (saved, max_restored_id) = load_execution()?;
        let ids = IdAllocator::open(max_restored_id)?;
        let mut daemon = Self {
            kitty_media,
            limits,
            ..Self::with_ids(ids, wake)
        };
        let mut checkpoint_bytes = 0;
        let mut checkpoint_panes = 0;
        for tab in &saved.tabs {
            for id in tab.layout.ids() {
                let directory = tab
                    .directories
                    .get(&id)
                    .filter(|p| p.is_dir())
                    .cloned()
                    .unwrap_or_else(gmux_platform::unix::paths::home);
                let mut unread = None;
                let checkpoint = saved.scrollback.get(&id).and_then(|name| {
                    if checkpoint_panes >= crate::scrollback::MAX_PANES {
                        eprintln!(
                            "Skipping terminal checkpoint for pane {id}: restore pane limit reached"
                        );
                        return None;
                    }
                    checkpoint_panes += 1;
                    match crate::scrollback::load(
                        id,
                        name,
                        crate::scrollback::MAX_TOTAL_BYTES - checkpoint_bytes,
                    ) {
                        Ok(pane) => {
                            checkpoint_bytes += pane.snapshot.len();
                            Some(pane)
                        }
                        Err(error) => {
                            eprintln!("{error:#}");
                            if crate::scrollback::may_recover(&error) {
                                unread = Some(name.clone());
                            }
                            None
                        }
                    }
                });
                let mut session = TerminalSession::spawn(
                    PaneRef {
                        daemon: daemon.id,
                        id,
                    },
                    tab.id,
                    directory,
                    CursorStyle::default(),
                    &Theme::adwaita(true),
                    checkpoint.as_ref(),
                    daemon.limits,
                )
                .with_context(|| {
                    format!("Could not restore shell for pane {id} in tab {}", tab.id)
                })?;
                if checkpoint.is_some()
                    && let Some(name) = saved.scrollback.get(&id)
                {
                    daemon.state.scrollback.insert(id, name.clone());
                }
                if let Some(unread) = unread {
                    session.track_unread_checkpoint();
                    daemon.unread_checkpoints.insert(id, unread);
                }
                daemon.insert_session(session);
            }
        }
        daemon.state.tabs = saved.tabs;
        Ok(daemon)
    }
    fn metadata(session: &TerminalSession, unread_sequence: u64) -> Metadata {
        Metadata {
            id: session.id(),
            directory: session.directory().to_path_buf(),
            title: session.title(),
            size: session.size(),
            exited: session.exited(),
            unread_sequence,
            busy: session.busy(),
            command: session.command_state(),
            progress: session.progress(),
            program_status: session.program_status().cloned(),
            modes: [
                session.mode(0),
                session.mode(1004),
                session.alternate_scroll(),
                session.mouse_shift_capture(),
            ],
        }
    }
    fn queue_notifications(&mut self, id: u64, messages: impl IntoIterator<Item = Notification>) {
        let pending = self.notifications.entry(id).or_default();
        for message in messages {
            pending.push(message);
            self.alert_sequence = self.alert_sequence.wrapping_add(1).max(1);
            self.unread.insert(id, self.alert_sequence);
        }
    }
    fn resolve_pane(&self, pane: Option<u64>) -> anyhow::Result<u64> {
        let id = pane
            .or_else(|| (self.sessions.len() == 1).then(|| *self.sessions.keys().next().unwrap()))
            .context("Specify a pane when more than one terminal exists")?;
        anyhow::ensure!(self.sessions.contains_key(&id), "Pane {id} does not exist");
        Ok(id)
    }
    fn insert_session(&mut self, mut session: TerminalSession) {
        session.attach_reapers(self.reapers.clone());
        session.attach_graphics_budget(self.graphics_budget.clone());
        self.sessions.insert(session.id(), session);
    }

    fn close(&mut self, id: u64) {
        self.git_dirty |= self.git.is_some();
        let session = self.sessions.remove(&id);
        self.waits
            .close(id, session.and_then(|session| session.exit_status()));
        self.state.scrollback.remove(&id);
        self.unread_checkpoints.remove(&id);
        self.unread.remove(&id);
        self.notifications.remove(&id);
        self.broadcast_errors();
        self.changed.remove(&id);
        self.metadata_changed.remove(&id);
        for frontend in self.frontends.values_mut() {
            frontend.close_pane(id);
        }
        self.state.tabs.retain_mut(|tab| {
            if !tab.layout.contains(id) {
                return true;
            }
            let Some(layout) = tab.layout.clone().remove(id) else {
                return false;
            };
            tab.layout = layout;
            tab.directories.remove(&id);
            true
        });
    }
    fn refresh_state(&mut self) {
        for tab in &mut self.state.tabs {
            for id in tab.layout.ids() {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.refresh_directory();
                    tab.directories
                        .insert(id, session.directory().to_path_buf());
                }
            }
        }
    }
    /// Forget checkpoints whose history was cleared, so that a crash cannot
    /// bring it back. Each is dropped once, however often its pane is cleared.
    /// Unread checkpoints stay, because their history was never shown.
    fn drop_cleared_checkpoints(&mut self) -> bool {
        // The shutdown checkpoint replaces these references.
        if self.quitting {
            return false;
        }
        let saved = self.state.scrollback.len();
        let sessions = &self.sessions;
        self.state
            .scrollback
            .retain(|id, _| !sessions[id].checkpoint_cleared());
        self.state.scrollback.len() < saved
    }
    fn saved_execution(&mut self) -> SavedExecution {
        self.refresh_state();
        let mut saved = self.state.clone();
        saved.scrollback.extend(
            self.unread_checkpoints
                .iter()
                .map(|(&id, name)| (id, name.clone())),
        );
        saved
    }
    fn execution_reply(&self) -> gmux_protocol::control::CommandReply {
        gmux_protocol::control::CommandReply {
            daemon: self.id,
            home_directory: gmux_platform::unix::paths::home(),
            machine_kind: gmux_platform::unix::machine::machine_kind(),
            hostname: gmux_platform::unix::machine::hostname().into(),
            revision: self.revision,
            result: CommandOutput::Done { ok: true }.into(),
            execution: self.state.snapshot(),
            metadata: self
                .sessions
                .iter()
                .map(|(&id, session)| {
                    Self::metadata(session, self.unread.get(&id).copied().unwrap_or(0))
                })
                .collect(),
        }
    }
    fn state_save(&mut self) -> Save {
        Save::Execution(self.saved_execution())
    }

    fn prepare_checkpoint(&mut self) -> anyhow::Result<crate::scrollback::Checkpoint> {
        let mut panes = Vec::new();
        let mut kept = HashSet::new();
        let mut warnings = Vec::new();
        let mut bytes = 0;
        // Layout order makes the aggregate cap deterministic.
        for (index, id) in self
            .state
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.ids())
            .enumerate()
        {
            if index == crate::scrollback::MAX_PANES {
                warnings.push("Further panes omitted: checkpoint pane limit reached".into());
                break;
            }
            let Some(session) = self.sessions.get_mut(&id) else {
                continue;
            };
            let remaining = crate::scrollback::MAX_TOTAL_BYTES - bytes;
            if remaining == 0 {
                warnings.push("Further panes omitted: checkpoint byte budget reached".into());
                break;
            }
            session.poll_for_checkpoint(self.kitty_media.as_ref());
            // An unused shell has nothing worth replacing the unread history with.
            let restorable =
                self.unread_checkpoints.contains_key(&id) && !session.checkpoint_stale();
            if restorable && !session.used() {
                kept.insert(id);
                continue;
            }
            match session.checkpoint(remaining) {
                Ok((snapshot, omitted_images)) => {
                    bytes += snapshot.snapshot.len();
                    panes.push((id, snapshot));
                    if omitted_images {
                        warnings.push(format!(
                            "Pane {id}: Kitty images omitted to fit checkpoint budget"
                        ));
                    }
                }
                Err(error) => {
                    warnings.push(format!("Pane {id}: {error}"));
                    if restorable {
                        kept.insert(id);
                    }
                }
            }
        }
        let mut session = self.saved_execution();
        // A failed write falls back to the previous checkpoint. It must not
        // bring back history that a pane has discarded.
        session.scrollback.retain(|id, _| {
            kept.contains(id)
                || (panes.iter().any(|(pane, _)| pane == id)
                    && !self.sessions[id].checkpoint_stale())
        });
        crate::scrollback::Checkpoint::new(session, panes, warnings)
    }
}

#[cfg(test)]
impl Daemon {
    fn empty_for_test() -> Self {
        let id = gmux_platform::unix::identity::daemon_id().unwrap();
        Self::with_ids(
            IdAllocator::for_test(id, 0, 64),
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_timestamps_increase_when_the_clock_repeats_or_moves_backwards() {
        let now = UNIX_EPOCH + Duration::from_micros(900);
        assert_eq!(creation_timestamp(0, now), 900);
        assert_eq!(creation_timestamp(900, now), 901);
        assert_eq!(
            creation_timestamp(901, now - Duration::from_micros(100)),
            902
        );
    }

    #[test]
    fn notification_queues_keep_recent_messages_within_count_and_byte_limits() {
        let mut queue = NotificationQueue::default();
        for index in 0..100 {
            queue.push(Notification::new("", format!("alert-{index}")));
        }
        assert_eq!(queue.messages.len(), MAX_NOTIFICATIONS);
        assert_eq!(queue.messages.front().unwrap().body.as_ref(), "alert-36");
        assert_eq!(queue.messages.back().unwrap().body.as_ref(), "alert-99");

        let unicode = "a".to_owned() + &"é".repeat(MAX_NOTIFICATION_BYTES);
        queue.push(Notification::new("OK", unicode.clone()));
        assert_eq!(queue.messages.len(), 1);
        assert_eq!(queue.bytes, MAX_NOTIFICATION_BYTES - 1);
        assert_eq!(
            queue.messages[0],
            Notification::new("OK", &unicode[..MAX_NOTIFICATION_BYTES - 3])
        );
        queue.push(Notification::new("latest", ""));
        assert_eq!(queue.messages.len(), 1);
        assert_eq!(queue.bytes, "latest".len());
        assert_eq!(queue.messages[0], Notification::new("latest", ""));
    }

    #[test]
    fn escaped_alerts_fit_alongside_a_maximum_viewport_and_find_highlights() {
        let mut queue = NotificationQueue::default();
        queue.push(Notification::new("", "\x01".repeat(MAX_NOTIFICATION_BYTES)));
        let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
            header: PaneHeader {
                meta: Metadata {
                    id: 1,
                    directory: PathBuf::from("/tmp"),
                    title: "shell".into(),
                    size: (512, 256),
                    unread_sequence: 1,
                    ..Default::default()
                },
                frame: Some(Frame {
                    cols: 512,
                    rows: 256,
                    ..Frame::default()
                }),
                rows: (0..256).collect(),
                notifications: queue.messages.into_iter().collect(),
                find: Some(gmux_protocol::search::FindState {
                    current: 1,
                    total: gmux_protocol::viewport::MAX_CELLS,
                    pending: false,
                    resource_limited: false,
                    highlights: (0..gmux_protocol::viewport::MAX_CELLS)
                        .map(|i| (i, i + 1, 1))
                        .collect(),
                    serial: 0,
                }),
                ..PaneHeader::default()
            },
            cells: vec![Cell::default(); gmux_protocol::viewport::MAX_CELLS],
        });
        packet.encode_into(&mut Vec::new()).unwrap();
    }

    #[test]
    fn poll_deadlines_preserve_submillisecond_waits_without_spinning() {
        let now = Instant::now();
        assert!(poll_timeout(None, now).is_none());
        let past = poll_timeout(Some(now - Duration::from_millis(1)), now).unwrap();
        assert_eq!((past.tv_sec, past.tv_nsec), (0, 0));
        for (duration, expected) in [
            (Duration::from_nanos(1), (0, 1)),
            (Duration::from_micros(4167), (0, 4_167_000)),
            (Duration::new(2, 123), (2, 123)),
        ] {
            let timeout = poll_timeout(Some(now + duration), now).unwrap();
            assert_eq!((timeout.tv_sec, timeout.tv_nsec), expected);
        }
    }

    #[test]
    fn queued_packets_survive_partial_writes_and_buffer_compaction() {
        let (socket, mut reader) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        reader.set_nonblocking(true).unwrap();
        crate::test_support::set_send_buffer(&socket, 4096);
        let mut frontend = Frontend::new(socket, &resources::OutputBudget::default());
        frontend.attached = true;
        let packet = |text| {
            // Alternating colors keep cells out of shared runs.
            let cells = (0..80 * 24)
                .map(|index| {
                    let mut cell = Cell::default();
                    cell.set_text_bytes(&[text]).unwrap();
                    cell.fg = [(index % 2) as u8; 3];
                    cell
                })
                .collect();
            Packet::Pane(gmux_protocol::transport::PaneUpdate {
                header: PaneHeader {
                    meta: Metadata {
                        id: 1,
                        directory: PathBuf::from("/tmp"),
                        title: "shell".into(),
                        size: (80, 24),
                        ..Default::default()
                    },
                    frame: Some(Frame {
                        cols: 80,
                        rows: 24,
                        ..Frame::default()
                    }),
                    rows: (0..24).collect(),
                    ..PaneHeader::default()
                },
                cells,
            })
        };
        let mut expected = Vec::new();
        packet(b'a').encode_into(&mut expected).unwrap();
        packet(b'b').encode_into(&mut expected).unwrap();
        frontend.queue(packet(b'a')).unwrap();
        frontend.flush().unwrap();
        assert!(
            frontend.output.inspect().offset > 0
                && frontend.output.inspect().offset < frontend.output.inspect().bytes.len()
        );
        let mut received = Vec::new();
        let mut buffer = [0; 16384];
        let mut queued_second = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.len() < expected.len() {
            assert!(Instant::now() < deadline, "Timed out draining packets");
            match reader.read(&mut buffer) {
                Ok(n) if n > 0 => received.extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now()
                }
                result => panic!("Unexpected socket read: {result:?}"),
            }
            if !queued_second
                && frontend.output.inspect().offset >= frontend.output.inspect().bytes.len() / 2
            {
                let mut bytes = Vec::new();
                packet(b'b').encode_into(&mut bytes).unwrap();
                frontend.queue_encoded(&bytes).unwrap();
                assert_eq!(
                    frontend.output.inspect().offset,
                    0,
                    "Consumed bytes should be compacted"
                );
                queued_second = true;
            }
            frontend.flush().unwrap();
        }
        assert!(queued_second);
        assert_eq!(received, expected);
        assert!(frontend.output.is_empty());
    }
}
