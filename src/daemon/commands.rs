//! Control commands and their ordered persistence.
use super::*;
use crate::persistence::{SaveMode, SaveResult};
use gmux_protocol::control::*;
use gmux_protocol::directory::Directory;

enum Cancellation {
    /// Local Unix IPC request: transitions Pending -> Started atomically before
    /// executing a mutation, expiring cleanly before that point.
    Local(gmux_platform::unix::ipc::RequestState),
    /// Remote TCP connection cancellation (revocation, timeout, disconnect).
    /// Shared across the connection, so starting one request does not lock out
    /// subsequent cancellation.
    Remote(std::sync::Arc<std::sync::atomic::AtomicBool>),
}
impl Cancellation {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Local(state) => state.is_expired(),
            Self::Remote(flag) => flag.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    fn begin(&self) -> bool {
        match self {
            Self::Local(state) => state.begin(),
            Self::Remote(flag) => !flag.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    fn rdhup_watch(
        &self,
    ) -> Option<(
        std::sync::Arc<std::os::unix::net::UnixStream>,
        gmux_platform::unix::ipc::RequestState,
    )> {
        match self {
            Self::Local(state) => state.rdhup_peer().map(|peer| (peer, state.clone())),
            Self::Remote(_) => None,
        }
    }
}

pub(super) struct ControlRequest {
    pub(super) body: Request,
    reply: Reply,
    cancellation: Cancellation,
}
impl ControlRequest {
    pub(super) fn decode(request: gmux_platform::unix::ipc::Request) -> Option<Self> {
        if request.state.is_expired() {
            return None;
        }
        match Request::decode(request.body) {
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
pub(super) enum Reply {
    Local(gmux_platform::unix::ipc::ReplySender),
    Remote {
        sender: std::sync::mpsc::SyncSender<Value>,
        wake: gmux_platform::unix::ipc::Wake,
    },
}
impl Reply {
    fn local(sender: gmux_platform::unix::ipc::ReplySender) -> Self {
        Self::Local(sender)
    }
    pub(super) fn remote(
        sender: std::sync::mpsc::SyncSender<Value>,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> Self {
        Self::Remote { sender, wake }
    }
    fn wants_started(&self) -> bool {
        matches!(self, Self::Local(sender) if sender.wants_started())
    }
    fn send_committed(&self, ids: gmux_platform::unix::ipc::StartedIds, name: Option<String>) {
        if let Self::Local(sender) = self {
            sender.send_committed(ids, name);
        }
    }
    fn send(self, value: Value) -> bool {
        match self {
            Self::Local(sender) => sender.send(value).is_ok(),
            Self::Remote { sender, wake } => {
                let delivered = sender.try_send(value).is_ok();
                wake.notify();
                delivered
            }
        }
    }
}
impl ControlRequest {
    pub(super) fn remote(
        request: ExecutionRequest,
        reply: Reply,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            body: Request::Internal(InternalRequest::Execution { request }),
            reply,
            cancellation: Cancellation::Remote(cancelled),
        }
    }
    pub(super) fn cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
    pub(super) fn rdhup_watch(
        &self,
    ) -> Option<(
        std::sync::Arc<std::os::unix::net::UnixStream>,
        gmux_platform::unix::ipc::RequestState,
    )> {
        self.cancellation.rdhup_watch()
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
    NeedIds { request: ExecutionRequest },
}
pub(super) enum StartOutcome {
    Complete,
    Saving(PendingControl),
    WaitingForIds(WaitingControl),
}
pub(super) struct WaitingControl {
    request: ExecutionRequest,
    reply: Reply,
    output_only: bool,
    cancellation: Cancellation,
}
impl WaitingControl {
    pub(super) fn cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
    pub(super) fn rdhup_watch(
        &self,
    ) -> Option<(
        std::sync::Arc<std::os::unix::net::UnixStream>,
        gmux_platform::unix::ipc::RequestState,
    )> {
        self.cancellation.rdhup_watch()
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
            if matches!(request.body, Request::Internal(InternalRequest::Hello)) {
                return Ok(None);
            }
            request
                .body
                .into_execution(|pane| daemon.resolve_pane(pane))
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
        let (result, effects) = match daemon.control(request, &cancellation) {
            Ok(ControlStep::Cancelled) => return StartOutcome::Complete,
            Ok(ControlStep::NeedIds { request }) => {
                return StartOutcome::WaitingForIds(WaitingControl {
                    request,
                    reply: sender,
                    output_only,
                    cancellation,
                });
            }
            Ok(ControlStep::Done(Mutation { value, effects })) => (Ok(value), effects),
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
            Progress::Saving(effects) => {
                // Record committed IDs nonblockingly so timeout replies stay
                // actionable and opted-in GTK callers can persist new tabs
                // before execution.json finishes saving. Splits never emit
                // early `started` tab notifications.
                if let Ok(ControlValue::Command(result)) = &reply.result {
                    let committed = match result.output {
                        CommandOutput::New { tab, pane } => {
                            let notify_name = reply.sender.wants_started().then(|| {
                                daemon
                                    .state
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == tab)
                                    .map(|t| t.name.clone())
                                    .unwrap_or_default()
                            });
                            Some((tab, pane, notify_name))
                        }
                        CommandOutput::Split { pane } => daemon
                            .state
                            .tabs
                            .iter()
                            .find(|t| t.layout.contains(pane))
                            .map(|tab| (tab.id, pane, None)),
                        _ => None,
                    };
                    if let Some((tab, pane, notify_name)) = committed {
                        reply.sender.send_committed(
                            gmux_platform::unix::ipc::StartedIds {
                                daemon: daemon.id,
                                tab,
                                pane,
                            },
                            notify_name,
                        );
                    }
                }
                Some(Self { reply, effects })
            }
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
        let warning = match &self.result {
            Ok(ControlValue::Command(result)) => result.warning.clone(),
            Ok(ControlValue::Execution(ExecutionReply::Stopped(reply))) => reply.warning.clone(),
            _ => None,
        };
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
        if !self.sender.send(value)
            && let Some(warning) = warning
        {
            eprintln!("{warning}");
        }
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
            ExecutionRequest::New { directory, name } => {
                let directory = directory.unwrap_or_else(gmux_platform::unix::paths::home);
                let directory = gmux_platform::unix::paths::expand_home(&directory);
                anyhow::ensure!(
                    directory.is_dir(),
                    "{} is not a directory",
                    directory.display()
                );
                let tab = match self.ids.allocate_if(2, || cancellation.begin()) {
                    AllocResult::Allocated(first) => first,
                    AllocResult::NeedRefill => {
                        return Ok(ControlStep::NeedIds {
                            request: ExecutionRequest::New {
                                directory: Some(directory),
                                name,
                            },
                        });
                    }
                    AllocResult::Cancelled => return Ok(ControlStep::Cancelled),
                    AllocResult::Exhausted => anyhow::bail!("No IDs remain"),
                };
                let pane = tab + 1;
                let session = TerminalSession::spawn(
                    pane,
                    tab,
                    directory.clone(),
                    CursorStyle::default(),
                    &Theme::adwaita(true),
                    None,
                    self.limits,
                )?;
                self.insert_session(session);
                let name = name.filter(|n| !n.trim().is_empty());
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
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::New { tab, pane }.into()),
                )));
            }
            ExecutionRequest::Split { pane: target, down } => {
                let tab = self
                    .state
                    .tabs
                    .iter()
                    .find(|t| t.layout.contains(target))
                    .ok_or_else(|| anyhow::anyhow!("Pane has no tab"))?;
                anyhow::ensure!(
                    tab.layout.ids().len() < 24,
                    "A tab can have at most 24 panes"
                );
                let tab_id = tab.id;
                let pane = match self.ids.allocate_if(1, || cancellation.begin()) {
                    AllocResult::Allocated(id) => id,
                    AllocResult::NeedRefill => {
                        return Ok(ControlStep::NeedIds {
                            request: ExecutionRequest::Split { pane: target, down },
                        });
                    }
                    AllocResult::Cancelled => return Ok(ControlStep::Cancelled),
                    AllocResult::Exhausted => anyhow::bail!("No IDs remain"),
                };
                self.sessions.get_mut(&target).unwrap().refresh_directory();
                let directory = self.sessions[&target].directory().to_path_buf();
                let session = TerminalSession::spawn(
                    pane,
                    tab_id,
                    directory.clone(),
                    CursorStyle::default(),
                    &Theme::adwaita(true),
                    None,
                    self.limits,
                )?;
                self.insert_session(session);
                let tab = self.state.tabs.iter_mut().find(|t| t.id == tab_id).unwrap();
                tab.layout.split(target, pane, down);
                tab.directories.insert(pane, directory);
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::Split { pane }.into()),
                )));
            }
            ExecutionRequest::Close { pane } => {
                self.close(pane);
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::Done { ok: true }.into()),
                )));
            }
            ExecutionRequest::CloseTab { tab } => {
                let panes = self
                    .state
                    .tabs
                    .iter()
                    .find(|t| t.id == tab)
                    .ok_or_else(|| anyhow::anyhow!("Tab {tab} does not exist"))?
                    .layout
                    .ids();
                for pane in panes {
                    self.close(pane);
                }
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::Done { ok: true }.into()),
                )));
            }
            ExecutionRequest::Rename { tab, name } => {
                let name = name.trim();
                anyhow::ensure!(!name.is_empty(), "Enter a tab name");
                let tab = self
                    .state
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab)
                    .ok_or_else(|| anyhow::anyhow!("Tab {tab} does not exist"))?;
                tab.name = name.to_owned();
                tab.custom_name = true;
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::Done { ok: true }.into()),
                )));
            }
            ExecutionRequest::ResetName { tab } => {
                let tab = self
                    .state
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab)
                    .ok_or_else(|| anyhow::anyhow!("Tab {tab} does not exist"))?;
                let session = self
                    .sessions
                    .get_mut(&tab.layout.ids()[0])
                    .ok_or_else(|| anyhow::anyhow!("The tab's pane has been closed"))?;
                session.refresh_directory();
                tab.name = session.title();
                tab.custom_name = false;
                return Ok(ControlStep::Done(self.execution_mutation(
                    ControlValue::Command(CommandOutput::Done { ok: true }.into()),
                )));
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
            ExecutionRequest::Status => {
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
            ExecutionRequest::Busy { panes: ids } => {
                let busy = ids.into_iter().any(|id| {
                    self.sessions
                        .get_mut(&id)
                        .is_some_and(TerminalSession::busy_for_close)
                });
                Ok(ControlValue::Execution(ExecutionReply::Busy(BusyReply {
                    busy,
                })))
            }
            ExecutionRequest::State => {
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
            ExecutionRequest::Stop => {
                let Mutation { value, effects } = self.shutdown();
                return Ok(ControlStep::Done(Mutation {
                    value: ControlValue::Execution(ExecutionReply::Stopped(value)),
                    effects,
                }));
            }
            ExecutionRequest::List => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use gmux_platform::unix::ipc::{ReplyReceiver, reply_channel};
    use std::sync::mpsc;

    fn request_with_deadline(body: Value, deadline: Instant) -> (ControlRequest, ReplyReceiver) {
        let (reply, receiver) = reply_channel();
        let request = ControlRequest {
            body: Request::decode(body).unwrap(),
            reply: Reply::local(reply),
            cancellation: Cancellation::Local(
                gmux_platform::unix::ipc::RequestState::with_deadline(deadline),
            ),
        };
        (request, receiver)
    }
    fn request(body: Value) -> (ControlRequest, ReplyReceiver) {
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
        }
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
        let mut worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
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
        let mut worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
        let (expired_rename, reply) = request_with_deadline(
            json!({"method":"rename", "tab":1, "name":"Stale"}),
            Instant::now(),
        );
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
    fn expired_or_remote_cancelled_waiting_new_skips_allocation_and_spawn_on_retry() {
        let mut daemon = Daemon::empty_for_test();
        daemon.ids = IdAllocator::for_test(daemon.id, 64, 64);
        let worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
        let directory = std::env::temp_dir();

        // Local New hits NeedRefill without starting, then expires before retry.
        let state = gmux_platform::unix::ipc::RequestState::with_deadline(
            Instant::now() + Duration::from_secs(10),
        );
        let (reply, rx) = reply_channel();
        let request = ControlRequest {
            body: Request::decode(json!({"method":"new", "directory": directory})).unwrap(),
            reply: Reply::local(reply),
            cancellation: Cancellation::Local(state.clone()),
        };
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(request, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds at block boundary");
        };
        assert!(state.cancel_if_pending());
        assert!(waiting.cancelled());
        // Simulate refill finishing right before retry: begin() refuses to allocate or spawn.
        assert!(daemon.ids.complete_refill(Ok(128)).is_ok());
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
        let request = ControlRequest::remote(
            ExecutionRequest::New {
                directory: Some(directory),
                name: None,
            },
            Reply::remote(reply, gmux_platform::unix::ipc::Wake::new().unwrap()),
            flag.clone(),
        );
        let StartOutcome::WaitingForIds(waiting) =
            PendingControl::start(request, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds for remote New");
        };
        assert!(!waiting.cancelled());
        flag.store(true, std::sync::atomic::Ordering::Release);
        assert!(waiting.cancelled());
        assert!(daemon.ids.complete_refill(Ok(192)).is_ok());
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
    fn new_emits_committed_started_ids_before_save_completion_and_not_when_waiting() {
        let mut daemon = Daemon::empty_for_test();
        let worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
        let directory = std::env::temp_dir();

        // NeedRefill must not emit started IDs.
        daemon.ids = IdAllocator::for_test(daemon.id, 64, 64);
        let path = std::env::temp_dir().join(format!(
            "gmux-cmd-started-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let server = gmux_platform::unix::ipc::Server::start_at(
            path.clone(),
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        )
        .unwrap();
        let state = gmux_platform::unix::ipc::RequestState::with_deadline(
            Instant::now() + Duration::from_secs(10),
        );
        let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let line = gmux_platform::unix::ipc::encode_request_with_started(
            &json!({"method":"_command","command":{"method":"new","directory":directory,"name":"Early"}}),
            &state,
        )
        .unwrap();
        std::io::Write::write_all(&mut client, &line).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let req = ControlRequest::decode(incoming).unwrap();
        let StartOutcome::WaitingForIds(waiting) = PendingControl::start(req, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds");
        };
        assert!(daemon.ids.complete_refill(Ok(128)).is_ok());
        let StartOutcome::Saving(pending) = waiting.retry(&mut daemon, &worker) else {
            panic!("Expected Saving");
        };
        let mut reader = std::io::BufReader::new(&client);
        let mut first_line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut first_line).unwrap();
        let started = gmux_protocol::json::parse(first_line.as_bytes()).unwrap();
        assert_eq!(started["started"]["daemon"], json!(daemon.id));
        assert_eq!(started["started"]["tab"], 65);
        assert_eq!(started["started"]["pane"], 66);
        assert_eq!(started["started"]["name"], "Early");
        assert!(daemon.sessions.contains_key(&66));
        assert_eq!(daemon.revision, 1);

        // Clean up the pending save and spawned shell.
        pending.complete(&mut daemon, &worker, Ok(None));
        let mut second_line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut second_line).unwrap();
        let final_reply = gmux_protocol::json::parse(second_line.as_bytes()).unwrap();
        assert_eq!(final_reply["result"]["tab"], 65);
        assert_eq!(final_reply["result"]["pane"], 66);
        daemon.close(66);
    }

    #[test]
    fn split_records_committed_ids_without_emitting_started_tab_notice() {
        let mut daemon = Daemon::empty_for_test();
        let worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
        let directory = std::env::temp_dir();

        // Create tab 1 / pane 2 first.
        daemon.ids = IdAllocator::for_test(daemon.id, 0, 8);
        let (tx, _rx) = gmux_platform::unix::ipc::reply_channel();
        let new_req = ControlRequest::decode(gmux_platform::unix::ipc::Request {
            body: json!({"method":"_command","command":{"method":"new","directory":directory}}),
            reply: tx,
            state: gmux_platform::unix::ipc::RequestState::with_deadline(
                Instant::now() + Duration::from_secs(10),
            ),
        })
        .unwrap();
        let StartOutcome::Saving(new_pending) =
            PendingControl::start(new_req, &mut daemon, &worker)
        else {
            panic!("Expected Saving for initial New");
        };
        new_pending.complete(&mut daemon, &worker, Ok(None));
        assert_eq!(daemon.state.tabs[0].id, 1);
        assert_eq!(daemon.state.tabs[0].layout.ids(), vec![2]);

        // Split during NeedRefill must not record started IDs or emit a notice.
        let path = std::env::temp_dir().join(format!(
            "gmux-cmd-split-started-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let server = gmux_platform::unix::ipc::Server::start_at(
            path.clone(),
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        )
        .unwrap();
        let state = gmux_platform::unix::ipc::RequestState::with_deadline(
            Instant::now() + Duration::from_secs(10),
        );
        let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let line = gmux_platform::unix::ipc::encode_request(
            &json!({"method":"_command","command":{"method":"split","pane":2,"down":false}}),
            Some(&state),
        )
        .unwrap();
        std::io::Write::write_all(&mut client, &line).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let incoming_state = incoming.state.clone();
        daemon.ids = IdAllocator::for_test(daemon.id, 8, 8);
        let req = ControlRequest::decode(incoming).unwrap();
        let StartOutcome::WaitingForIds(waiting) = PendingControl::start(req, &mut daemon, &worker)
        else {
            panic!("Expected WaitingForIds for Split");
        };
        assert_eq!(incoming_state.started_ids(), None);

        // Non-opt-in Split records daemon/tab/new-pane IDs without an early wire line.
        assert!(daemon.ids.complete_refill(Ok(16)).is_ok());
        let StartOutcome::Saving(split_pending) = waiting.retry(&mut daemon, &worker) else {
            panic!("Expected Saving for Split");
        };
        split_pending.complete(&mut daemon, &worker, Ok(None));

        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = std::io::BufReader::new(&client);
        let mut reply_line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut reply_line).unwrap();
        let reply = gmux_protocol::json::parse(reply_line.as_bytes()).unwrap();
        assert!(reply.get("started").is_none(), "{reply}");
        assert_eq!(reply["result"]["pane"], 9, "{reply}");
        assert_eq!(
            incoming_state.started_ids(),
            Some(gmux_platform::unix::ipc::StartedIds {
                daemon: daemon.id,
                tab: 1,
                pane: 9,
            })
        );

        // Opt-in Split emits ID-only progress (no tab name) before the final reply.
        let mut opt_client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        opt_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let opt_line = gmux_platform::unix::ipc::encode_request_with_started(
            &json!({"method":"_command","command":{"method":"split","pane":2,"down":false}}),
            &state,
        )
        .unwrap();
        std::io::Write::write_all(&mut opt_client, &opt_line).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let req = ControlRequest::decode(incoming).unwrap();
        let StartOutcome::Saving(opt_pending) = PendingControl::start(req, &mut daemon, &worker)
        else {
            panic!("Expected Saving for opt-in Split");
        };
        let mut opt_reader = std::io::BufReader::new(&opt_client);
        let mut first = String::new();
        std::io::BufRead::read_line(&mut opt_reader, &mut first).unwrap();
        let started = gmux_protocol::json::parse(first.as_bytes()).unwrap();
        assert_eq!(started["started"]["daemon"], json!(daemon.id));
        assert_eq!(started["started"]["tab"], 1);
        assert_eq!(started["started"]["pane"], 10);
        assert!(started["started"].get("name").is_none(), "{started}");
        opt_pending.complete(&mut daemon, &worker, Ok(None));
        let mut second = String::new();
        std::io::BufRead::read_line(&mut opt_reader, &mut second).unwrap();
        let final_reply = gmux_protocol::json::parse(second.as_bytes()).unwrap();
        assert_eq!(final_reply["result"]["pane"], 10, "{final_reply}");

        daemon.close(10);
        daemon.close(9);
        daemon.close(2);
    }

    #[test]
    fn started_cancel_waiting_new_skips_spawn_and_replies_not_started_on_retry() {
        let mut daemon = Daemon::empty_for_test();
        daemon.ids = IdAllocator::for_test(daemon.id, 64, 64);
        let worker =
            Worker::with_save(gmux_platform::unix::ipc::Wake::new().unwrap(), |_| Ok(None));
        let path = std::env::temp_dir().join(format!(
            "gmux-cmd-rdhup-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let server = gmux_platform::unix::ipc::Server::start_at(
            path.clone(),
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        )
        .unwrap();
        let state = gmux_platform::unix::ipc::RequestState::with_deadline(
            Instant::now() + Duration::from_secs(10),
        );
        let line = gmux_platform::unix::ipc::encode_request_with_started_cancel(
            &json!({"method":"_command","command":{"method":"new","directory":std::env::temp_dir()}}),
            &state,
        )
        .unwrap();
        let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        std::io::Write::write_all(&mut client, &line).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let StartOutcome::WaitingForIds(waiting) = PendingControl::start(
            ControlRequest::decode(incoming).unwrap(),
            &mut daemon,
            &worker,
        ) else {
            panic!("Expected WaitingForIds");
        };
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(daemon.ids.complete_refill(Ok(128)).is_ok());
        assert!(matches!(
            waiting.retry(&mut daemon, &worker),
            StartOutcome::Complete
        ));
        assert!(daemon.state.tabs.is_empty());
        assert!(daemon.sessions.is_empty());
        assert_eq!(daemon.revision, 0);
        assert!(matches!(daemon.ids.allocate(1), AllocResult::Allocated(65)));
        let mut reply_line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(&client), &mut reply_line)
            .unwrap();
        assert_eq!(
            gmux_protocol::json::parse(reply_line.as_bytes()).unwrap()["outcome"],
            "not_started"
        );
    }
}
