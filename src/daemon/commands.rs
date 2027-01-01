//! Control commands and their ordered persistence.
use super::*;
use crate::persistence::{SaveMode, SaveResult};
use crate::session::{LaunchingSession, Program};
use gmux_platform::unix::ipc::CommittedCreation;
use gmux_protocol::control::*;
use gmux_protocol::directory::Directory;
use std::{ffi::OsString, path::PathBuf};

enum Cancellation {
    /// Local Unix IPC request: transitions Pending -> Started atomically before
    /// executing a mutation, expiring cleanly before that point.
    Local(gmux_platform::unix::ipc::RequestState),
    /// Remote TCP connection cancellation (revocation, timeout, disconnect).
    /// Shared across the connection, so starting one request does not lock out
    /// subsequent cancellation.
    Remote {
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        receipt: Option<RemoteReceipt>,
    },
}
/// Hands a live creation to the socket reactor before its save finishes.
#[derive(Clone)]
pub(super) struct RemoteReceipt {
    created: std::sync::Arc<std::sync::OnceLock<CommittedCreation>>,
    wake: gmux_platform::unix::ipc::Wake,
}
impl RemoteReceipt {
    pub(super) fn new(wake: gmux_platform::unix::ipc::Wake) -> Self {
        Self {
            created: Default::default(),
            wake,
        }
    }
    pub(super) fn get(&self) -> Option<CommittedCreation> {
        self.created.get().copied()
    }
}
impl Cancellation {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Local(state) => state.is_expired(),
            Self::Remote { cancelled, .. } => cancelled.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    fn begin(&self) -> bool {
        match self {
            Self::Local(state) => state.begin(),
            Self::Remote { cancelled, .. } => !cancelled.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    /// Start a request that is answered whenever it finishes. A local caller's socket
    /// moves here, which frees its handler and control slot.
    fn into_peer(self, reply: Reply) -> Option<waits::Peer> {
        if !self.begin() {
            return None;
        }
        match self {
            Self::Local(state) => state.detach().map(waits::Peer::Local),
            Self::Remote { cancelled, .. } => Some(waits::Peer::Remote {
                reply: reply.sender,
                wake: waits::WakeOnDrop(reply.wake?),
                cancelled,
            }),
        }
    }
    fn record_started(&self, ids: CommittedCreation) {
        match self {
            Self::Local(state) => state.record_started(ids),
            Self::Remote { receipt, .. } => {
                if let Some(receipt) = receipt {
                    let _ = receipt.created.set(ids);
                    receipt.wake.notify();
                }
            }
        }
    }
}

pub(super) struct ControlRequest {
    pub(super) body: Request,
    reply: Reply,
    cancellation: Cancellation,
}
impl ControlRequest {
    pub(super) fn decode(
        mut request: gmux_platform::unix::ipc::Request,
        daemon: DaemonId,
    ) -> Option<Self> {
        if request.state.is_expired() {
            return None;
        }
        let body = take_expected_daemon(&mut request.body).and_then(|expected| {
            if let Some(expected) = expected {
                ensure_expected_daemon(expected, daemon)?;
            }
            Request::decode(request.body)
        });
        match body {
            Ok(body) => Some(Self {
                body,
                reply: Reply::local(request.reply),
                cancellation: Cancellation::Local(request.state),
            }),
            Err(error) => {
                let _ = request.reply.try_send(json!({"error": error.to_string()}));
                None
            }
        }
    }
}
/// A completion never waits for socket I/O. Remote replies wake their I/O reactor.
pub(super) struct Reply {
    sender: std::sync::mpsc::SyncSender<Value>,
    wake: Option<gmux_platform::unix::ipc::Wake>,
}
impl Reply {
    fn local(sender: std::sync::mpsc::SyncSender<Value>) -> Self {
        Self { sender, wake: None }
    }
    pub(super) fn remote(
        sender: std::sync::mpsc::SyncSender<Value>,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> Self {
        Self {
            sender,
            wake: Some(wake),
        }
    }
    fn send(self, value: Value) {
        let _ = self.sender.try_send(value);
        // A refused wait closes its connection once the sender is gone.
        drop(self.sender);
        if let Some(wake) = self.wake {
            wake.notify();
        }
    }
}
impl ControlRequest {
    pub(super) fn remote(
        request: ExecutionRequest,
        reply: Reply,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        receipt: Option<RemoteReceipt>,
    ) -> Self {
        Self {
            body: Request::Internal(InternalRequest::Execution { request }),
            reply,
            cancellation: Cancellation::Remote { cancelled, receipt },
        }
    }
    pub(super) fn cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}
enum ControlValue {
    Execution(ExecutionReply),
    Command(CommandResult),
    Hello(Value),
}
struct ControlReply {
    sender: Reply,
    result: anyhow::Result<ControlValue>,
    output_only: bool,
}
enum ControlStep {
    Done(Mutation<ControlValue>),
    Cancelled,
    NeedIds {
        request: ExecutionRequest,
        count: u64,
    },
    Launching {
        session: Box<LaunchingSession>,
        creation: Creation,
    },
}
/// Where a new pane goes once its process has executed.
enum Creation {
    New { tab: u64, name: Option<String> },
    Split { target: u64, down: bool },
}
pub(super) enum StartOutcome {
    Complete,
    Launching(LaunchingControl),
    Saving(PendingControl),
    WaitingForIds(WaitingControl),
}
pub(super) struct WaitingControl {
    request: ExecutionRequest,
    reply: Reply,
    output_only: bool,
    cancellation: Cancellation,
    count: u64,
}
impl WaitingControl {
    pub(super) fn count(&self) -> u64 {
        self.count
    }
    pub(super) fn cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
    pub(super) fn fail(self, daemon: &Daemon, message: String) {
        ControlReply {
            sender: self.reply,
            result: Err(anyhow::anyhow!(message)),
            output_only: self.output_only,
        }
        .send(daemon);
    }
    pub(super) fn retry(self, daemon: &mut Daemon, worker: &Worker) -> StartOutcome {
        PendingControl::start_execution(
            self.request,
            self.reply,
            self.output_only,
            self.cancellation,
            daemon,
            worker,
        )
    }
}
/// A creation waiting for its process to execute.
pub(super) struct LaunchingControl {
    session: Box<LaunchingSession>,
    creation: Creation,
    reply: Reply,
    output_only: bool,
    cancellation: Cancellation,
}
impl LaunchingControl {
    pub(super) fn fail(self, daemon: &Daemon, message: String) {
        ControlReply {
            sender: self.reply,
            result: Err(anyhow::anyhow!(message)),
            output_only: self.output_only,
        }
        .send(daemon);
    }
    /// Create the pane, or keep waiting if its process is still starting.
    pub(super) fn finish(mut self, daemon: &mut Daemon, worker: &Worker) -> StartOutcome {
        let result = match self.session.finish() {
            Ok(result) => result,
            Err(session) => {
                self.session = session;
                return StartOutcome::Launching(self);
            }
        };
        let result =
            result.and_then(|session| daemon.create(self.creation, session, &self.cancellation));
        PendingControl::apply(result, self.reply, self.output_only, daemon, worker)
    }
}
pub(super) struct PendingControl {
    reply: ControlReply,
    effects: PendingEffects,
}
impl PendingControl {
    pub(super) fn start(
        request: ControlRequest,
        daemon: &mut Daemon,
        worker: &Worker,
    ) -> StartOutcome {
        if request.cancelled() {
            return StartOutcome::Complete;
        }
        if daemon.quitting && request.body.mutates_state() {
            request
                .reply
                .send(json!({"error":"Daemon is shutting down"}));
            return StartOutcome::Complete;
        }
        let prepared = (|| {
            if matches!(request.body, Request::Internal(InternalRequest::Hello {})) {
                return Ok(None);
            }
            // A wait can follow the end of the program that closed its pane.
            let finished = match &request.body {
                Request::Execution(wait)
                | Request::Internal(InternalRequest::Execution { request: wait }) => {
                    matches!(wait, ExecutionRequest::Wait { pane, text: None }
                        if daemon.waits.finished_program(*pane).is_some())
                }
                _ => false,
            };
            request
                .body
                .into_execution(|pane| match pane {
                    Some(pane) if finished => Ok(pane),
                    pane => daemon.resolve_pane(pane),
                })
                .map(Some)
        })();
        match prepared {
            Ok(None) => {
                ControlReply {
                    sender: request.reply,
                    result: Ok(ControlValue::Hello(daemon.hello())),
                    output_only: false,
                }
                .send(daemon);
                StartOutcome::Complete
            }
            Ok(Some((exec, output_only))) => Self::start_execution(
                exec,
                request.reply,
                output_only,
                request.cancellation,
                daemon,
                worker,
            ),
            Err(error) => {
                ControlReply {
                    sender: request.reply,
                    result: Err(error),
                    output_only: false,
                }
                .send(daemon);
                StartOutcome::Complete
            }
        }
    }

    fn start_execution(
        request: ExecutionRequest,
        sender: Reply,
        output_only: bool,
        cancellation: Cancellation,
        daemon: &mut Daemon,
        worker: &Worker,
    ) -> StartOutcome {
        if let ExecutionRequest::Wait { pane, text } = request {
            if let Some(peer) = cancellation.into_peer(sender) {
                daemon.start_wait(pane, text, peer);
            }
            return StartOutcome::Complete;
        }
        let result = match daemon.control(request, &cancellation) {
            Ok(ControlStep::Cancelled) => return StartOutcome::Complete,
            Ok(ControlStep::NeedIds { request, count }) => {
                return StartOutcome::WaitingForIds(WaitingControl {
                    request,
                    reply: sender,
                    output_only,
                    cancellation,
                    count,
                });
            }
            Ok(ControlStep::Launching { session, creation }) => {
                return StartOutcome::Launching(LaunchingControl {
                    session,
                    creation,
                    reply: sender,
                    output_only,
                    cancellation,
                });
            }
            Ok(ControlStep::Done(mutation)) => Ok(mutation),
            Err(error) => Err(error),
        };
        Self::apply(result, sender, output_only, daemon, worker)
    }

    fn apply(
        result: anyhow::Result<Mutation<ControlValue>>,
        sender: Reply,
        output_only: bool,
        daemon: &mut Daemon,
        worker: &Worker,
    ) -> StartOutcome {
        let (result, effects) = match result {
            Ok(Mutation { value, effects }) => (Ok(value), effects),
            Err(error) => (Err(error), Effects::None),
        };
        let reply = ControlReply {
            sender,
            result,
            output_only,
        };
        let progress = effects.start(daemon, worker, SaveMode::Explicit);
        match Self::progress(daemon, reply, progress) {
            Some(pending) => StartOutcome::Saving(pending),
            None => StartOutcome::Complete,
        }
    }

    fn progress(daemon: &Daemon, reply: ControlReply, progress: Progress) -> Option<Self> {
        match progress {
            Progress::Saving(effects) => Some(Self { reply, effects }),
            Progress::Complete(completion) => {
                reply.complete(completion).send(daemon);
                None
            }
        }
    }
    pub(super) fn id(&self) -> u64 {
        self.effects.id
    }
    pub(super) fn complete(
        self,
        daemon: &mut Daemon,
        worker: &Worker,
        result: SaveResult,
    ) -> Option<Self> {
        let progress = self.effects.complete(daemon, worker, result);
        Self::progress(daemon, self.reply, progress)
    }
}
impl ControlReply {
    fn complete(mut self, completion: Completion) -> Self {
        let warning = match completion {
            Completion::Saved => return self,
            Completion::Scrollback(reply) => {
                self.result = Ok(ControlValue::Execution(ExecutionReply::Scrollback(reply)));
                return self;
            }
            Completion::SavedWithWarning(warning) => warning,
            Completion::SaveFailed(error) => {
                format!("Could not save execution or scrollback: {error}")
            }
        };
        let target = match &mut self.result {
            Ok(ControlValue::Command(result)) => &mut result.warning,
            Ok(ControlValue::Execution(ExecutionReply::Stopped(reply))) => &mut reply.warning,
            _ => unreachable!("Only execution mutations and shutdown save before replying"),
        };
        if let Some(previous) = target {
            previous.push_str("; ");
            previous.push_str(&warning);
        } else {
            *target = Some(warning);
        }
        self
    }
    fn send(self, daemon: &Daemon) {
        let value = self
            .result
            .and_then(|value| {
                Ok(match value {
                    ControlValue::Command(result) if self.output_only => {
                        serde_json::to_value(CommandOutcome {
                            daemon: daemon.id,
                            result,
                        })?
                    }
                    ControlValue::Command(result) => {
                        let mut reply = daemon.execution_reply();
                        reply.result = result;
                        serde_json::to_value(reply)?
                    }
                    ControlValue::Execution(reply) => serde_json::to_value(reply)?,
                    ControlValue::Hello(value) => value,
                })
            })
            .unwrap_or_else(|error| json!({"error":error.to_string()}));
        self.sender.send(value);
    }
}
impl Daemon {
    pub(super) fn list(&mut self) -> anyhow::Result<ExecutionList> {
        self.refresh_state();
        let tabs: Vec<_> = self
            .state
            .tabs
            .iter()
            .map(|tab| {
                let ids = tab.layout.ids();
                let panes: Vec<_> = ids
                    .iter()
                    .filter_map(|id| self.sessions.get(id))
                    .map(|session| ListPane {
                        id: session.id(),
                        reference: PaneRef {
                            daemon: self.id,
                            id: session.id(),
                        },
                        title: session.title(),
                        directory: session.directory().to_owned(),
                        exited: session.exited(),
                        busy: session.busy(),
                        command: session.command_state(),
                        progress: session.progress(),
                        program_status: session.program_status().cloned(),
                        unread: self.unread.contains_key(&session.id()),
                    })
                    .collect();
                ListTab {
                    id: tab.id,
                    created_at: tab.created_at,
                    reference: TabRef {
                        daemon: self.id,
                        id: tab.id,
                    },
                    name: match panes.as_slice() {
                        [pane] if !tab.custom_name => pane.title.clone(),
                        _ => tab.name.clone(),
                    },
                    unread: ids.iter().any(|id| self.unread.contains_key(id)),
                    progress: gmux_protocol::progress::representative(
                        ids.iter()
                            .filter_map(|id| self.sessions.get(id).map(|s| (*id, s.progress()))),
                    ),
                    program_status: gmux_protocol::program_status::representative(
                        ids.iter().filter_map(|id| {
                            self.sessions.get(id).map(|s| (*id, s.program_status()))
                        }),
                    ),
                    layout: tab.layout.clone(),
                    panes,
                }
            })
            .collect();
        Ok(ExecutionList {
            daemon: self.id,
            tabs,
        })
    }
    fn launch(
        &self,
        pane: u64,
        tab: u64,
        directory: PathBuf,
        command: Vec<OsString>,
        creation: Creation,
    ) -> anyhow::Result<ControlStep> {
        let reference = PaneRef {
            daemon: self.id,
            id: pane,
        };
        let session = TerminalSession::launch(
            pane,
            Program::new(reference, tab, command)?,
            directory,
            CursorStyle::default(),
            &Theme::adwaita(true),
            self.limits,
            self.wake.clone(),
        )?;
        Ok(ControlStep::Launching {
            session: Box::new(session),
            creation,
        })
    }
    /// Add a pane whose process has executed. Dropping the session ends the process.
    fn create(
        &mut self,
        creation: Creation,
        mut session: TerminalSession,
        cancellation: &Cancellation,
    ) -> anyhow::Result<Mutation<ControlValue>> {
        session.attach_reapers(self.reapers.clone());
        // Limits can change while the process starts.
        session.set_scrollback_limits(self.limits)?;
        let pane = session.id();
        let directory = session.directory().to_path_buf();
        let (tab, output) = match creation {
            Creation::New { tab, name } => {
                let created_at = creation_timestamp(
                    self.state
                        .tabs
                        .iter()
                        .map(|tab| tab.created_at)
                        .max()
                        .unwrap_or(0),
                    SystemTime::now(),
                );
                self.state.tabs.insert(
                    0,
                    ExecutionTab {
                        id: tab,
                        created_at,
                        name: name.clone().unwrap_or_else(|| {
                            gmux_platform::unix::paths::directory_name(&directory)
                        }),
                        custom_name: name.is_some(),
                        layout: PaneTree::Pane(pane),
                        directories: HashMap::from([(pane, directory)]),
                    },
                );
                (tab, CommandOutput::New { tab, pane })
            }
            Creation::Split { target, down } => {
                let tab = self.split_target(target)?;
                tab.layout.split(target, pane, down);
                tab.directories.insert(pane, directory);
                (tab.id, CommandOutput::Split { pane })
            }
        };
        self.insert_session(session);
        cancellation.record_started(CommittedCreation {
            daemon: self.id,
            tab,
            pane,
        });
        Ok(self.execution_mutation(ControlValue::Command(output.into())))
    }
    fn split_target(&mut self, target: u64) -> anyhow::Result<&mut ExecutionTab> {
        let tab = self
            .state
            .tabs
            .iter_mut()
            .find(|tab| tab.layout.contains(target))
            .with_context(|| format!("Pane {target} does not exist"))?;
        anyhow::ensure!(
            tab.layout.ids().len() < 24,
            "A tab can have at most 24 panes"
        );
        Ok(tab)
    }
    fn control(
        &mut self,
        request: ExecutionRequest,
        cancellation: &Cancellation,
    ) -> anyhow::Result<ControlStep> {
        // Creation stays pending until the allocator has a durable range.
        if !matches!(
            request,
            ExecutionRequest::New { .. } | ExecutionRequest::Split { .. }
        ) && !cancellation.begin()
        {
            return Ok(ControlStep::Cancelled);
        }
        let value: anyhow::Result<ControlValue> = match request {
            ExecutionRequest::New {
                directory,
                name,
                command,
            } => {
                let directory = directory.unwrap_or_else(gmux_platform::unix::paths::home);
                let directory = gmux_platform::unix::paths::expand_home(&directory);
                anyhow::ensure!(
                    directory.is_dir(),
                    "{} is not a directory",
                    directory.display()
                );
                // IDs are allocated from a durably reserved block in daemon-id.json so
                // crashes before execution.json commits can never reuse them.
                let tab = match self.ids.allocate_if(2, || cancellation.begin()) {
                    AllocResult::Allocated(first) => first,
                    AllocResult::NeedRefill => {
                        return Ok(ControlStep::NeedIds {
                            request: ExecutionRequest::New {
                                directory: Some(directory),
                                name,
                                command,
                            },
                            count: 2,
                        });
                    }
                    AllocResult::Cancelled => return Ok(ControlStep::Cancelled),
                    AllocResult::Exhausted => anyhow::bail!("No IDs remain"),
                };
                let pane = tab + 1;
                let name = name.filter(|n| !n.trim().is_empty());
                return self.launch(pane, tab, directory, command, Creation::New { tab, name });
            }
            ExecutionRequest::Split {
                pane: target,
                down,
                command,
            } => {
                let tab = self.split_target(target)?.id;
                let pane = match self.ids.allocate_if(1, || cancellation.begin()) {
                    AllocResult::Allocated(id) => id,
                    AllocResult::NeedRefill => {
                        return Ok(ControlStep::NeedIds {
                            request: ExecutionRequest::Split {
                                pane: target,
                                down,
                                command,
                            },
                            count: 1,
                        });
                    }
                    AllocResult::Cancelled => return Ok(ControlStep::Cancelled),
                    AllocResult::Exhausted => anyhow::bail!("No IDs remain"),
                };
                self.sessions.get_mut(&target).unwrap().refresh_directory();
                let directory = self.sessions[&target].directory().to_path_buf();
                let creation = Creation::Split { target, down };
                return self.launch(pane, tab, directory, command, creation);
            }
            ExecutionRequest::Close { pane, if_idle } => {
                if if_idle && self.any_busy(&[pane]) {
                    return Ok(Self::refused_close());
                }
                self.close(pane);
                return Ok(self.completed_mutation());
            }
            ExecutionRequest::CloseTab { tab, if_idle } => {
                let panes = find_tab(&mut self.state.tabs, tab)?.layout.ids();
                if if_idle && self.any_busy(&panes) {
                    return Ok(Self::refused_close());
                }
                for pane in panes {
                    self.close(pane);
                }
                return Ok(self.completed_mutation());
            }
            ExecutionRequest::Rename { tab, name } => {
                let name = name.trim();
                anyhow::ensure!(!name.is_empty(), "Enter a tab name");
                let tab = find_tab(&mut self.state.tabs, tab)?;
                tab.name = name.to_owned();
                tab.custom_name = true;
                return Ok(self.completed_mutation());
            }
            ExecutionRequest::ResetName { tab } => {
                let tab = find_tab(&mut self.state.tabs, tab)?;
                let session = self
                    .sessions
                    .get_mut(&tab.layout.ids()[0])
                    .context("The tab's pane has been closed")?;
                session.refresh_directory();
                tab.name = session.title();
                tab.custom_name = false;
                return Ok(self.completed_mutation());
            }
            ExecutionRequest::Scrollback {
                max_bytes,
                max_lines,
            } => {
                if max_bytes.is_some() || max_lines.is_some() {
                    let limits = self.limits.update(max_bytes, max_lines)?;
                    return Ok(ControlStep::Done(Mutation {
                        value: ControlValue::Execution(ExecutionReply::Scrollback(
                            ScrollbackReply {
                                limits,
                                saved: Some(false),
                                applied: Some(false),
                                failures: vec![],
                                error: None,
                            },
                        )),
                        effects: Effects::ScrollbackSettings(limits),
                    }));
                }
                Ok(ControlValue::Execution(ExecutionReply::Scrollback(
                    ScrollbackReply {
                        limits: self.limits,
                        saved: None,
                        applied: None,
                        failures: vec![],
                        error: None,
                    },
                )))
            }
            ExecutionRequest::Status {} => {
                Ok(ControlValue::Execution(ExecutionReply::Status(json!({
                    "version": transport::VERSION,
                    "daemon": self.id,
                    "hostname": gmux_platform::unix::machine::hostname(),
                    "home_directory": Directory(gmux_platform::unix::paths::home()),
                    "machine_kind": gmux_platform::unix::machine::machine_kind(),
                    "bound_address": self.remote_access.bound_address(),
                    "pid": std::process::id(),
                    "local_clients": self.frontends.values().filter(|f| f.attached && !f.remote).count(),
                    "remote_clients": self.frontends.values().filter(|f| f.attached && f.remote).count(),
                    "panes": self.sessions.len(),
                    "waits": self.waits.len(),
                    "uptime_seconds": self.started.elapsed().as_secs(),
                    "snapshots": self.snapshots,
                    "sent_rows": self.sent_rows,
                    "frontend_resources": {
                        "streams": self.frontends.len(),
                        "output_capacity": self.output_budget.capacity(),
                        "screen_cache_bytes": self.frontends.values().map(Frontend::retained_screens).sum::<usize>(),
                        "views": self.view_resources.count(),
                        "view_limit": crate::engine::MAX_VIEWS,
                        "view_bytes": self.frontends.values().map(Frontend::retained_views).sum::<usize>(),
                        "view_render_bytes": self.view_resources.render_bytes(),
                        "view_native_reserved": self.view_resources.native_reserved(),
                        "view_native_limit": crate::engine::MAX_VIEW_NATIVE_BYTES,
                        "graphics_hold_bytes": self.view_resources.graphics_hold_bytes(),
                        "graphics_hold_limit": crate::engine::MAX_GRAPHICS_HOLD_BYTES,
                        "search_bytes": self.view_resources.search.used(),
                        "search_limit": crate::search::MAX_SEARCH_POOL_BYTES,
                        "search_view_limit": crate::search::MAX_SEARCH_BYTES,
                        "stream_limit": resources::MAX_FRONTENDS,
                        "output_limit": resources::MAX_OUTPUT,
                        "screen_cache_limit": resources::MAX_SCREEN_CACHES,
                    },
                    "scrollback_limits": self.limits,
                    "terminal_memory": self.sessions.values()
                        .map(TerminalSession::memory_usage).collect::<anyhow::Result<Vec<_>>>()?,
                    "git_subscribers": self.frontends.values().filter(|frontend| frontend.attached && frontend.has_git_subscriptions()).count(),
                    "git": self.git.as_ref().map_or_else(crate::branch::Stats::default, crate::branch::Service::stats),
                }))))
            }
            ExecutionRequest::Busy { panes } => {
                Ok(ControlValue::Execution(ExecutionReply::Busy(BusyReply {
                    busy: self.any_busy(&panes),
                })))
            }
            ExecutionRequest::State {} => {
                self.refresh_state();
                Ok(ControlValue::Execution(ExecutionReply::Snapshot(Box::new(
                    self.execution_reply(),
                ))))
            }
            ExecutionRequest::Metadata { pane: id } => {
                let session = self.sessions.get_mut(&id).unwrap();
                session.refresh_directory();
                Ok(ControlValue::Execution(ExecutionReply::Metadata(Box::new(
                    PaneMetadata {
                        meta: Self::metadata(session, self.unread.get(&id).copied().unwrap_or(0)),
                        program_status_records: session
                            .program_status_records()
                            .into_iter()
                            .cloned()
                            .collect(),
                    },
                ))))
            }
            ExecutionRequest::CommandOutput {
                pane: id,
                point,
                formats,
            } => {
                let content = self
                    .sessions
                    .get_mut(&id)
                    .unwrap()
                    .command_output(point, formats)?;
                Ok(ControlValue::Execution(ExecutionReply::Content(content)))
            }
            ExecutionRequest::Copy { pane: id, formats } => {
                let frontend = self
                    .frontends
                    .iter()
                    .filter(|(_, f)| f.view(id).is_some())
                    .max_by_key(|(client, f)| (f.focused, **client))
                    .map(|(&client, _)| client);
                let content = if let Some(client) = frontend {
                    let view = self
                        .frontends
                        .get_mut(&client)
                        .unwrap()
                        .view_mut(id)
                        .unwrap();
                    self.sessions
                        .get_mut(&id)
                        .unwrap()
                        .with_view(view, |active| active.copy_content(formats))??
                } else {
                    String::new().into()
                };
                Ok(ControlValue::Execution(ExecutionReply::Content(content)))
            }
            ExecutionRequest::Links { pane: id } => Ok(ControlValue::Execution(
                ExecutionReply::Links(self.sessions.get_mut(&id).unwrap().links()?),
            )),
            ExecutionRequest::Read {
                pane: id,
                ansi,
                start,
                end,
            } => Ok(ControlValue::Execution(ExecutionReply::Content(
                self.sessions
                    .get_mut(&id)
                    .unwrap()
                    .read(ansi, start, end)?
                    .into(),
            ))),
            ExecutionRequest::Stop { if_idle } => {
                let panes: Vec<_> = self.sessions.keys().copied().collect();
                if if_idle && self.any_busy(&panes) {
                    return Ok(ControlStep::Done(Mutation::unchanged(
                        ControlValue::Execution(ExecutionReply::Stopped(StopReply {
                            ok: false,
                            warning: None,
                        })),
                    )));
                }
                let Mutation { value, effects } = self.shutdown();
                return Ok(ControlStep::Done(Mutation {
                    value: ControlValue::Execution(ExecutionReply::Stopped(value)),
                    effects,
                }));
            }
            ExecutionRequest::List {} => {
                Ok(ControlValue::Execution(ExecutionReply::List(self.list()?)))
            }
            ExecutionRequest::Send {
                pane: id,
                text,
                paste,
                enter,
            } => {
                anyhow::ensure!(!self.quitting, "Daemon is shutting down");
                let session = self.sessions.get_mut(&id).unwrap();
                if paste {
                    session.send_text(&text, enter)?;
                } else {
                    session.send_with_enter(text.as_bytes(), enter)?;
                }
                Ok(ControlValue::Execution(ExecutionReply::Done(
                    Acknowledgement { ok: true },
                )))
            }
            ExecutionRequest::Key { pane: id, keys } => {
                anyhow::ensure!(!self.quitting, "Daemon is shutting down");
                self.sessions.get_mut(&id).unwrap().send_keys(&keys)?;
                Ok(ControlValue::Execution(ExecutionReply::Done(
                    Acknowledgement { ok: true },
                )))
            }
            ExecutionRequest::Wait { .. } => unreachable!("Waits are not answered at once"),
            ExecutionRequest::Notify {
                pane: id,
                title,
                message,
            } => {
                self.queue_notifications(id, [Notification::new(title, message)]);
                Ok(ControlValue::Execution(ExecutionReply::Done(
                    Acknowledgement { ok: true },
                )))
            }
        };
        Ok(ControlStep::Done(Mutation::unchanged(value?)))
    }
    fn any_busy(&mut self, panes: &[u64]) -> bool {
        panes.iter().any(|id| {
            self.sessions
                .get_mut(id)
                .is_some_and(TerminalSession::busy_for_close)
        })
    }
    fn refused_close() -> ControlStep {
        ControlStep::Done(Mutation::unchanged(ControlValue::Command(
            CommandOutput::Done { ok: false }.into(),
        )))
    }
    fn completed_mutation(&mut self) -> ControlStep {
        ControlStep::Done(self.execution_mutation(ControlValue::Command(
            CommandOutput::Done { ok: true }.into(),
        )))
    }
    fn hello(&self) -> Value {
        json!({
            "version": transport::VERSION,
            "daemon": self.id,
            "pid": std::process::id(),
            "machine_kind": gmux_platform::unix::machine::machine_kind(),
            "hostname": gmux_platform::unix::machine::hostname(),
            "home_directory": Directory(gmux_platform::unix::paths::home()),
            "quitting": self.quitting,
        })
    }
}

fn find_tab(tabs: &mut [ExecutionTab], id: u64) -> anyhow::Result<&mut ExecutionTab> {
    tabs.iter_mut()
        .find(|tab| tab.id == id)
        .with_context(|| format!("Tab {id} does not exist"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn request_with_deadline(
        body: Value,
        deadline: Instant,
    ) -> (ControlRequest, mpsc::Receiver<Value>) {
        let (reply, receiver) = mpsc::sync_channel(1);
        let request = ControlRequest {
            body: Request::decode(body).unwrap(),
            reply: Reply::local(reply),
            cancellation: Cancellation::Local(
                gmux_platform::unix::ipc::RequestState::with_deadline(deadline),
            ),
        };
        (request, receiver)
    }
    fn request(body: Value) -> (ControlRequest, mpsc::Receiver<Value>) {
        request_with_deadline(
            body,
            Instant::now() + gmux_platform::unix::ipc::RESPONSE_TIMEOUT,
        )
    }
    fn daemon() -> Daemon {
        let mut daemon = Daemon::empty_for_test();
        daemon.state.tabs.push(ExecutionTab {
            id: 1,
            created_at: 1,
            name: "Before".into(),
            custom_name: true,
            layout: PaneTree::Pane(2),
            directories: HashMap::new(),
        });
        daemon
    }

    fn start_control(
        request: ControlRequest,
        daemon: &mut Daemon,
        worker: &Worker,
    ) -> Option<PendingControl> {
        match PendingControl::start(request, daemon, worker) {
            StartOutcome::Saving(pending) => Some(pending),
            StartOutcome::Complete => None,
            StartOutcome::WaitingForIds(_) => panic!("Unexpected ID refill wait in test"),
            StartOutcome::Launching(_) => panic!("Unexpected shell launch in test"),
        }
    }

    fn finish_launch(
        mut outcome: StartOutcome,
        daemon: &mut Daemon,
        worker: &Worker,
    ) -> StartOutcome {
        let deadline = Instant::now() + Duration::from_secs(5);
        while let StartOutcome::Launching(launch) = outcome {
            assert!(Instant::now() < deadline, "The shell did not start");
            std::thread::sleep(Duration::from_millis(1));
            outcome = launch.finish(daemon, worker);
        }
        outcome
    }

    fn idle_worker() -> Worker {
        Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None))
    }

    #[test]
    fn live_revision_precedes_save_completion_and_reply_delivery() {
        let mut daemon = daemon();
        let mut worker = Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| {
            anyhow::bail!("disk failure")
        });
        let (rename, reply) = request(
            json!({"method":"_command", "command":{"method":"rename", "tab":1, "name":"After"}}),
        );
        let pending = start_control(rename, &mut daemon, &worker).unwrap();
        assert_eq!(daemon.revision, 1);
        assert!(reply.try_recv().is_err());
        // A read observes the published live revision, even before the owner
        // consumes the disk result. Reply delivery itself has no effects.
        let (state, read) = request(json!({"method":"_state"}));
        assert!(start_control(state, &mut daemon, &worker).is_none());
        let state = read.recv().unwrap();
        assert_eq!(state["revision"], 1);
        assert_eq!(state["execution"]["tabs"][0]["name"], "After");
        worker.finish();
        let (id, result) = worker.results().next().unwrap();
        assert_eq!(pending.id(), id);
        assert!(pending.complete(&mut daemon, &worker, result).is_none());
        let reply = reply.recv().unwrap();
        assert_eq!(reply["revision"], 1);
        assert!(
            reply["result"]["warning"]
                .as_str()
                .unwrap()
                .contains("disk failure")
        );
        assert_eq!(daemon.state.tabs[0].name, "After");

        let (invalid, reply) = request(json!({"method":"rename", "tab":1, "name":" "}));
        assert!(start_control(invalid, &mut daemon, &worker).is_none());
        assert!(reply.recv().unwrap()["error"].is_string());
        assert_eq!(daemon.revision, 1);
    }

    #[test]
    fn submission_failure_keeps_live_execution_but_does_not_apply_settings() {
        let mut daemon = daemon();
        let limits = daemon.limits;
        let mut worker = idle_worker();
        worker.finish();
        let (rename, reply) = request(json!({"method":"rename", "tab":1, "name":"Live"}));
        assert!(start_control(rename, &mut daemon, &worker).is_none());
        assert!(
            reply.recv().unwrap()["warning"]
                .as_str()
                .unwrap()
                .contains("closed")
        );
        assert_eq!(daemon.revision, 1);
        assert_eq!(daemon.state.tabs[0].name, "Live");

        let (settings, reply) = request(json!({"method":"scrollback", "max_lines":0}));
        assert!(start_control(settings, &mut daemon, &worker).is_none());
        let reply = reply.recv().unwrap();
        assert_eq!(reply["saved"], false);
        assert_eq!(reply["applied"], false);
        assert_eq!(daemon.limits, limits);
        assert_eq!(daemon.revision, 1);
    }

    #[test]
    fn shutdown_checkpoint_is_durable_only_after_success_and_failure_allows_retry() {
        let mut daemon = Daemon::empty_for_test();
        let mut worker = Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| {
            anyhow::bail!("checkpoint failure")
        });
        let (stop, reply) = request(json!({"method":"stop"}));
        let pending = start_control(stop, &mut daemon, &worker).unwrap();
        assert!(daemon.quitting);
        assert!(!daemon.checkpointed);
        worker.finish();
        let (_, result) = worker.results().next().unwrap();
        assert!(pending.complete(&mut daemon, &worker, result).is_none());
        assert!(
            reply.recv().unwrap()["warning"]
                .as_str()
                .unwrap()
                .contains("checkpoint failure")
        );
        assert!(!daemon.checkpointed);
        assert_eq!(daemon.revision, 0);

        let mut retry = Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| {
            Ok(Some("Pane omitted".into()))
        });
        let Progress::Saving(pending) =
            daemon
                .shutdown()
                .effects
                .start(&mut daemon, &retry, SaveMode::Explicit)
        else {
            panic!("Expected shutdown save");
        };
        retry.finish();
        let (_, result) = retry.results().next().unwrap();
        assert!(matches!(
            pending.complete(&mut daemon, &retry, result),
            Progress::Complete(Completion::SavedWithWarning(warning)) if warning == "Pane omitted"
        ));
        assert!(daemon.checkpointed);
    }

    #[test]
    fn expired_request_is_dropped_but_started_save_completes() {
        let mut daemon = daemon();
        let mut worker = idle_worker();

        let (reply, rx) = mpsc::sync_channel(1);
        assert!(
            ControlRequest::decode(
                gmux_platform::unix::ipc::Request {
                    body: json!({"method":"rename", "tab":1, "name":"Expired"}),
                    reply,
                    state: gmux_platform::unix::ipc::RequestState::with_deadline(Instant::now()),
                },
                daemon.id,
            )
            .is_none()
        );
        assert!(rx.try_recv().is_err());

        let (expired_rename, reply) = request_with_deadline(
            json!({"method":"rename", "tab":1, "name":"Stale"}),
            Instant::now(),
        );
        assert!(expired_rename.cancelled());
        assert!(start_control(expired_rename, &mut daemon, &worker).is_none());
        assert!(reply.try_recv().is_err());
        assert_eq!(daemon.revision, 0);
        assert_eq!(daemon.state.tabs[0].name, "Before");

        let (rename, reply) = request(json!({"method":"rename", "tab":1, "name":"Started"}));
        let Cancellation::Local(state) = &rename.cancellation else {
            unreachable!()
        };
        let state = state.clone();
        let pending = start_control(rename, &mut daemon, &worker).unwrap();
        assert!(!state.cancel_if_pending());
        worker.finish();
        let (id, result) = worker.results().next().unwrap();
        assert_eq!(pending.id(), id);
        assert!(pending.complete(&mut daemon, &worker, result).is_none());
        assert_eq!(reply.recv().unwrap()["ok"], true);
        assert_eq!(daemon.revision, 1);
        assert_eq!(daemon.state.tabs[0].name, "Started");
    }

    #[test]
    fn cancelled_waiting_new_skips_allocation_and_spawn_on_retry() {
        let mut daemon = Daemon::empty_for_test();
        daemon.ids = IdAllocator::for_test(daemon.id, 64, 64);
        let worker = idle_worker();
        let directory = std::env::temp_dir();

        // Local New stays Pending across NeedRefill and skips allocation/spawn after expiry.
        let (local_new, rx) = request(json!({"method":"new", "directory": directory}));
        let Cancellation::Local(state) = &local_new.cancellation else {
            unreachable!()
        };
        let state = state.clone();
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(local_new, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds at block boundary");
        };
        assert!(state.cancel_if_pending());
        assert!(waiting.cancelled());
        assert!(daemon.ids.complete_refill(128, Ok(128)).is_ok());
        assert!(matches!(
            waiting.retry(&mut daemon, &worker),
            StartOutcome::Complete
        ));
        assert!(rx.try_recv().is_err());
        assert!(daemon.state.tabs.is_empty());
        assert!(daemon.sessions.is_empty());
        assert_eq!(daemon.revision, 0);
        assert!(matches!(daemon.ids.allocate(1), AllocResult::Allocated(65)));

        // Remote New preserves connection cancellation across NeedRefill and retry.
        daemon.ids = IdAllocator::for_test(daemon.id, 128, 128);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (reply, rx) = mpsc::sync_channel(1);
        let remote_new = ControlRequest::remote(
            ExecutionRequest::New {
                directory: Some(directory),
                name: None,
                command: Vec::new(),
            },
            Reply::remote(reply, gmux_platform::unix::ipc::Wake::new().unwrap()),
            flag.clone(),
            None,
        );
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(remote_new, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds for remote New");
        };
        assert!(!waiting.cancelled());
        flag.store(true, std::sync::atomic::Ordering::Release);
        assert!(waiting.cancelled());
        assert!(daemon.ids.complete_refill(192, Ok(192)).is_ok());
        assert!(matches!(
            waiting.retry(&mut daemon, &worker),
            StartOutcome::Complete
        ));
        assert!(rx.try_recv().is_err());
        assert!(daemon.state.tabs.is_empty());
        assert!(daemon.sessions.is_empty());
        assert!(matches!(
            daemon.ids.allocate(1),
            AllocResult::Allocated(129)
        ));
    }

    #[test]
    fn new_and_split_record_committed_ids_only_after_topology_insert() {
        let mut daemon = Daemon::empty_for_test();
        daemon.ids = IdAllocator::for_test(daemon.id, 64, 64);
        let worker = idle_worker();
        let directory = std::env::temp_dir();

        let (new_req, _new_rx) = request(json!({"method":"new", "directory": directory}));
        let Cancellation::Local(new_state) = &new_req.cancellation else {
            unreachable!()
        };
        let new_state = new_state.clone();
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(new_req, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds for New");
        };
        assert_eq!(new_state.started_ids(), None);
        assert!(daemon.ids.complete_refill(128, Ok(128)).is_ok());
        let launch = waiting.retry(&mut daemon, &worker);
        assert_eq!(new_state.started_ids(), None);
        let StartOutcome::Saving(new_pending) = finish_launch(launch, &mut daemon, &worker) else {
            panic!("Expected Saving for New");
        };
        assert_eq!(
            new_state.started_ids(),
            Some(CommittedCreation {
                daemon: daemon.id,
                tab: 65,
                pane: 66,
            })
        );
        assert!(
            new_pending
                .complete(&mut daemon, &worker, Ok(None))
                .is_none()
        );

        daemon.ids = IdAllocator::for_test(daemon.id, 66, 66);
        let (split_req, _split_rx) = request(json!({"method":"split", "pane":66, "down":false}));
        let Cancellation::Local(split_state) = &split_req.cancellation else {
            unreachable!()
        };
        let split_state = split_state.clone();
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(split_req, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds for Split");
        };
        assert_eq!(split_state.started_ids(), None);
        assert!(daemon.ids.complete_refill(128, Ok(128)).is_ok());
        let launch = waiting.retry(&mut daemon, &worker);
        let StartOutcome::Saving(split_pending) = finish_launch(launch, &mut daemon, &worker)
        else {
            panic!("Expected Saving for Split");
        };
        assert_eq!(
            split_state.started_ids(),
            Some(CommittedCreation {
                daemon: daemon.id,
                tab: 65,
                pane: 67,
            })
        );
        assert!(
            split_pending
                .complete(&mut daemon, &worker, Ok(None))
                .is_none()
        );
        // The target can close while the new shell starts.
        let (orphan, reply) = request(json!({"method":"split", "pane":67, "down":false}));
        let launch = PendingControl::start(orphan, &mut daemon, &worker);
        daemon.close(67);
        assert!(matches!(
            finish_launch(launch, &mut daemon, &worker),
            StartOutcome::Complete
        ));
        assert!(
            reply.recv().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("67")
        );
        assert_eq!(daemon.sessions.len(), 1);
        daemon.close(66);
    }
}
