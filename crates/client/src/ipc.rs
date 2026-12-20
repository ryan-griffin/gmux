//! Execution endpoints and ordered request workers.
use crate::{io, runtime};
use gmux_platform::unix::ipc::{
    Cancellation, ConnectAttempt, RequestContext, RequestState, RequestTimeout, StartedIds,
    UnixDeadlines, Wake, companion_path, connect_unix_attempt, socket_path,
};
use gmux_protocol::control::{ExecutionReply, ExecutionRequest, StopReply};
use serde_json::Value;
use std::{
    io::Write,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

/// Committed live IDs emitted by a local daemon before an execution save completes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartedTab {
    pub daemon: gmux_protocol::model::DaemonId,
    pub tab: u64,
    pub pane: u64,
    pub name: String,
}

type StartedCallback = Box<dyn FnOnce(StartedTab) + Send>;

enum StartedMode {
    None,
    /// Opt into committed ID-only progress without emitting a new-tab event.
    Ids,
    /// Opt into committed new-tab progress and invoke the callback with its name.
    Tab(StartedCallback),
}

impl StartedMode {
    fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::None)
    }
}

async fn connect_unix(path: &std::path::Path) -> std::io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(gmux_platform::unix::ipc::connect_path(path)?.as_path()).await
}

async fn connect_unix_with_deadline(
    path: &std::path::Path,
    deadline: std::time::Instant,
) -> anyhow::Result<Option<tokio::net::UnixStream>> {
    let mut backoff = Duration::from_millis(2);
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(RequestTimeout::not_started_with(
                "Timed out connecting to gmux before sending request; safe to retry",
            )
            .into());
        }
        match connect_unix_attempt(path) {
            Ok(ConnectAttempt::Connected(stream)) => {
                return Ok(Some(tokio::net::UnixStream::from_std(stream)?));
            }
            Ok(ConnectAttempt::Retry) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(RequestTimeout::not_started_with(
                        "Timed out connecting to gmux before sending request; safe to retry",
                    )
                    .into());
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Ok(ConnectAttempt::InProgress(stream)) => {
                let stream = tokio::net::UnixStream::from_std(stream)?;
                let result = runtime::deadline(deadline, async {
                    stream.writable().await?;
                    if let Some(error) = stream.take_error()? {
                        return Err(error.into());
                    }
                    Ok(())
                })
                .await;
                match result {
                    Ok(()) => return Ok(Some(stream)),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut) =>
                    {
                        return Err(RequestTimeout::not_started_with(
                            "Timed out connecting to gmux before sending request; safe to retry",
                        )
                        .into());
                    }
                    Err(error)
                        if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::ConnectionRefused
                            )
                        }) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// An execution destination. Connecting never starts a daemon.
#[derive(Clone)]
pub enum Endpoint {
    Unix {
        control: PathBuf,
        stream: PathBuf,
    },
    Tcp {
        address: String,
        credentials: crate::network::Credentials,
        daemon: Option<gmux_protocol::model::DaemonId>,
    },
    Saved {
        name: String,
        daemon: Option<gmux_protocol::model::DaemonId>,
    },
}
impl Endpoint {
    pub fn local() -> Self {
        Self::unix(socket_path(), companion_path(".stream"))
    }
    pub fn unix(control: PathBuf, stream: PathBuf) -> Self {
        Self::Unix { control, stream }
    }
    pub fn remote(name: String, daemon: Option<gmux_protocol::model::DaemonId>) -> Self {
        Self::Saved { name, daemon }
    }
    pub fn tcp(
        address: String,
        credentials: crate::network::Credentials,
        daemon: Option<gmux_protocol::model::DaemonId>,
    ) -> Self {
        Self::Tcp {
            address,
            credentials,
            daemon,
        }
    }
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Unix { .. })
    }
    pub fn pin(&mut self, id: gmux_protocol::model::DaemonId) {
        match self {
            Self::Tcp { daemon, .. } | Self::Saved { daemon, .. } => *daemon = Some(id),
            Self::Unix { .. } => (),
        }
    }
    fn resolve(name: &str, daemon: Option<gmux_protocol::model::DaemonId>) -> anyhow::Result<Self> {
        Self::resolve_inner(name, daemon).map_err(crate::network::ConnectionRejected::from_error)
    }
    fn resolve_inner(
        name: &str,
        daemon: Option<gmux_protocol::model::DaemonId>,
    ) -> anyhow::Result<Self> {
        let remote = crate::connections::Catalog::load()?
            .remote(name, daemon)?
            .clone();
        Ok(Self::tcp(
            remote.address,
            crate::network::credentials(&remote.authentication)?,
            Some(remote.daemon),
        ))
    }
    /// JSON control API for CLI/RPC boundaries and dynamic configuration.
    /// Application execution uses `execute`, `state`, or `command`.
    pub fn call(&self, request: impl serde::Serialize) -> anyhow::Result<Value> {
        runtime::block_on(
            self.call_async(serde_json::to_value(request)?, &RequestContext::default()),
        )
    }
    pub fn call_cancellable(
        &self,
        request: impl serde::Serialize,
        cancellation: &Cancellation,
    ) -> anyhow::Result<Value> {
        runtime::block_on(self.call_async(
            serde_json::to_value(request)?,
            &RequestContext::from_cancellation(Some(cancellation)),
        ))
    }
    pub async fn call_async(&self, body: Value, context: &RequestContext) -> anyhow::Result<Value> {
        runtime::cancellable(
            context.cancellation.as_ref(),
            self.call_inner(body, context),
        )
        .await
    }
    async fn resolve_async(
        name: &str,
        daemon: Option<gmux_protocol::model::DaemonId>,
    ) -> anyhow::Result<Self> {
        let name = name.to_owned();
        runtime::blocking(move || Self::resolve(&name, daemon)).await
    }
    async fn call_inner(&self, body: Value, context: &RequestContext) -> anyhow::Result<Value> {
        match self {
            Self::Unix { control, .. } => {
                Self::call_unix(control, body, context.state.as_ref()).await
            }
            Self::Tcp {
                address,
                credentials,
                daemon,
            } => {
                use gmux_protocol::control::{InternalRequest, Request};
                let request = Request::decode(body)?;
                if matches!(request, Request::Internal(InternalRequest::Hello)) {
                    let client = crate::network::Client::connect_async(
                        address,
                        credentials,
                        *daemon,
                        std::time::Instant::now() + gmux_protocol::network::TIMEOUT,
                    )
                    .await?;
                    return Ok(serde_json::json!({
                        "version": gmux_protocol::transport::VERSION,
                        "daemon": client.daemon,
                        "hostname": client.hostname,
                        "home_directory": gmux_protocol::directory::Directory(client.home_directory),
                        "machine_kind": client.machine_kind,
                        "quitting": false,
                    }));
                }
                Ok(serde_json::to_value(
                    self.execute_control_request_inner(request, context, StartedMode::None)
                        .await?,
                )?)
            }
            Self::Saved { name, daemon } => {
                Box::pin(
                    Self::resolve_async(name, *daemon)
                        .await?
                        .call_inner(body, context),
                )
                .await
            }
        }
    }
    /// Execute the same typed request over Unix or TCP. Mutation replies include
    /// execution state; callers decide how to display their command results.
    pub fn execute(
        &self,
        request: &gmux_protocol::control::ExecutionRequest,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<ExecutionReply> {
        runtime::block_on(
            self.execute_async(request, &RequestContext::from_cancellation(cancellation)),
        )
    }
    pub async fn execute_async(
        &self,
        request: &gmux_protocol::control::ExecutionRequest,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        runtime::cancellable(
            context.cancellation.as_ref(),
            self.execute_inner(request, context),
        )
        .await
    }
    async fn execute_inner(
        &self,
        request: &gmux_protocol::control::ExecutionRequest,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        match self {
            Self::Unix { control, .. } => {
                let bytes = Self::call_unix_bytes(
                    control,
                    &ExecutionCall {
                        method: "_execution",
                        request,
                    },
                    context.state.as_ref(),
                )
                .await?;
                gmux_platform::unix::ipc::decode_response(&bytes, |bytes| {
                    request.decode_reply(bytes)
                })
            }
            Self::Tcp {
                address,
                credentials,
                daemon,
            } => crate::network::call_async(address, credentials, *daemon, request).await,
            Self::Saved { name, daemon } => {
                Box::pin(
                    Self::resolve_async(name, *daemon)
                        .await?
                        .execute_inner(request, context),
                )
                .await
            }
        }
    }
    async fn call_unix(
        control: &std::path::Path,
        body: Value,
        state: Option<&RequestState>,
    ) -> anyhow::Result<Value> {
        let bytes = Self::call_unix_bytes(control, &body, state).await?;
        gmux_platform::unix::ipc::parse_response(&bytes)
    }
    async fn call_unix_bytes(
        control: &std::path::Path,
        body: &impl serde::Serialize,
        state: Option<&RequestState>,
    ) -> anyhow::Result<Vec<u8>> {
        Self::call_unix_bytes_with_started(control, body, state, None, StartedMode::None).await
    }
    async fn call_unix_bytes_with_started(
        control: &std::path::Path,
        body: &impl serde::Serialize,
        state: Option<&RequestState>,
        cancellation: Option<&Cancellation>,
        started_mode: StartedMode,
    ) -> anyhow::Result<Vec<u8>> {
        let originating;
        let state = match state {
            Some(state) => state,
            None => {
                originating = RequestState::originating();
                &originating
            }
        };
        if state.is_expired() {
            return Err(RequestTimeout::not_started().into());
        }
        let deadlines = UnixDeadlines::new(state);
        let Some(mut stream) = runtime::cancellable(cancellation, async {
            connect_unix_with_deadline(control, deadlines.start)
                .await
                .map_err(|error| {
                    if error.downcast_ref::<RequestTimeout>().is_some() {
                        error
                    } else {
                        anyhow::anyhow!(
                            "Cannot connect to gmux at {}: {error}. Run gmux serve first.",
                            control.display()
                        )
                    }
                })
        })
        .await?
        else {
            anyhow::bail!(
                "Cannot connect to gmux at {}: Connection refused. Run gmux serve first.",
                control.display()
            );
        };
        exchange_unix_bytes(
            &mut stream,
            body,
            state,
            cancellation,
            deadlines,
            started_mode,
        )
        .await
    }
    /// Decode a control request at an RPC boundary and carry its typed execution
    /// reply back to the caller. Unix requests retain daemon-side implicit targets.
    pub(crate) async fn execute_control_async(
        &self,
        body: Value,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<ExecutionReply> {
        let request = gmux_protocol::control::Request::decode(body)?;
        self.request_async(request, &RequestContext::from_cancellation(cancellation))
            .await
    }
    /// Send an already decoded control request without a JSON value round trip.
    pub async fn request_async(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        runtime::cancellable(
            context.cancellation.as_ref(),
            self.execute_control_request_inner(request, context, StartedMode::None),
        )
        .await
    }
    /// Send a decoded control request, recording committed live IDs when a local
    /// Unix daemon emits ID-only progress (for example on a forwarded split).
    pub async fn request_with_started_ids_async(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        let mode = if context.state.is_some() {
            StartedMode::Ids
        } else {
            StartedMode::None
        };
        runtime::cancellable(
            context.cancellation.as_ref(),
            self.execute_control_request_inner(request, context, mode),
        )
        .await
    }
    /// Send a decoded control request, invoking `on_started` when a local Unix
    /// daemon emits committed live IDs before its execution save finishes.
    pub async fn request_with_started_async(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
        on_started: impl FnOnce(StartedTab) + Send + 'static,
    ) -> anyhow::Result<ExecutionReply> {
        let mode = StartedMode::Tab(Box::new(on_started));
        if let Self::Unix { control, .. } = self {
            let bytes = Self::call_unix_bytes_with_started(
                control,
                &request,
                context.state.as_ref(),
                context.cancellation.as_ref(),
                mode,
            )
            .await?;
            return gmux_platform::unix::ipc::decode_response(&bytes, |bytes| {
                request.decode_reply(bytes)
            });
        }
        runtime::cancellable(
            context.cancellation.as_ref(),
            self.execute_control_request_inner(request, context, mode),
        )
        .await
    }
    async fn execute_control_request_inner(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
        started_mode: StartedMode,
    ) -> anyhow::Result<ExecutionReply> {
        if let Self::Unix { control, .. } = self {
            let bytes = Self::call_unix_bytes_with_started(
                control,
                &request,
                context.state.as_ref(),
                None,
                started_mode,
            )
            .await?;
            return gmux_platform::unix::ipc::decode_response(&bytes, |bytes| {
                request.decode_reply(bytes)
            });
        }
        let (request, output_only) = request.into_execution(|pane| {
            pane.ok_or_else(|| {
                anyhow::anyhow!("Remote pane requests require an explicit pane field")
            })
        })?;
        let reply = self.execute_inner(&request, context).await?;
        Ok(if output_only {
            ExecutionReply::Outcome(command_outcome(reply.into_snapshot()?))
        } else {
            reply
        })
    }
    /// Return None only when the Unix socket is absent or refuses the connection.
    /// Once connected, every request or reply failure remains an error.
    pub(crate) async fn call_unix_if_running(
        control: &std::path::Path,
        body: Value,
        context: &RequestContext,
    ) -> anyhow::Result<Option<Value>> {
        context.check()?;
        let originating;
        let state = match context.state.as_ref() {
            Some(state) => state,
            None => {
                originating = RequestState::originating();
                &originating
            }
        };
        let deadlines = UnixDeadlines::new(state);
        runtime::cancellable(context.cancellation.as_ref(), async {
            let Some(mut stream) = connect_unix_with_deadline(control, deadlines.start).await?
            else {
                context.check()?;
                return Ok(None);
            };
            let bytes = exchange_unix_bytes(
                &mut stream,
                &body,
                state,
                None,
                deadlines,
                StartedMode::None,
            )
            .await?;
            gmux_platform::unix::ipc::parse_response(&bytes).map(Some)
        })
        .await
    }
    pub async fn state_async(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        self.execute_async(
            &ExecutionRequest::State,
            &RequestContext::from_cancellation(cancellation),
        )
        .await?
        .into_snapshot()
    }

    pub fn state(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        runtime::block_on(self.state_async(cancellation))
    }
    /// Apply a layout command and receive its typed result and execution state.
    pub fn command(
        &self,
        command: gmux_protocol::control::Command,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        runtime::block_on(self.command_async(command, cancellation))
    }
    pub async fn command_async(
        &self,
        command: gmux_protocol::control::Command,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        runtime::cancellable(cancellation, self.command_inner(command)).await
    }
    async fn command_inner(
        &self,
        command: gmux_protocol::control::Command,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        self.execute_control_request_inner(
            gmux_protocol::control::Request::Internal(
                gmux_protocol::control::InternalRequest::Command { command },
            ),
            &RequestContext::default(),
            StartedMode::None,
        )
        .await?
        .into_snapshot()
    }
    /// Return only the typed command result. Local commands avoid transferring
    /// an execution snapshot; TCP replies are reduced at the control API boundary.
    pub fn command_result(
        &self,
        command: gmux_protocol::control::Command,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandOutcome> {
        runtime::block_on(self.command_result_async(command, cancellation))
    }
    pub async fn command_result_async(
        &self,
        command: gmux_protocol::control::Command,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandOutcome> {
        runtime::cancellable(cancellation, self.command_result_inner(command)).await
    }
    async fn command_result_inner(
        &self,
        command: gmux_protocol::control::Command,
    ) -> anyhow::Result<gmux_protocol::control::CommandOutcome> {
        match self
            .execute_control_request_inner(
                gmux_protocol::control::Request::Layout(command),
                &RequestContext::default(),
                StartedMode::None,
            )
            .await?
        {
            ExecutionReply::Outcome(outcome) => Ok(outcome),
            _ => anyhow::bail!("Expected a command outcome reply"),
        }
    }
    /// Stop execution and return after this daemon has shut down.
    pub fn stop(&self, cancellation: Option<&Cancellation>) -> anyhow::Result<StopReply> {
        runtime::block_on(self.stop_async(cancellation))
    }
    pub async fn stop_async(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<StopReply> {
        match self {
            Self::Unix { .. } => {
                crate::local::stop(self, &RequestContext::from_cancellation(cancellation)).await
            }
            Self::Tcp { .. } => self
                .execute_async(
                    &gmux_protocol::control::ExecutionRequest::Stop,
                    &RequestContext::from_cancellation(cancellation),
                )
                .await?
                .into_stopped(),
            Self::Saved { name, daemon } => {
                Box::pin(
                    Self::resolve_async(name, *daemon)
                        .await?
                        .stop_async(cancellation),
                )
                .await
            }
        }
    }
    pub fn client(&self, wake: Wake) -> Client {
        Client::for_endpoint(self.clone(), wake)
    }
    pub fn connect_stream(&self) -> anyhow::Result<Stream> {
        self.connect_stream_inner(None)
    }
    pub fn connect_stream_cancellable(
        &self,
        cancellation: &Cancellation,
    ) -> anyhow::Result<Stream> {
        self.connect_stream_inner(Some(cancellation))
    }
    fn connect_stream_inner(&self, cancellation: Option<&Cancellation>) -> anyhow::Result<Stream> {
        runtime::block_on(runtime::cancellable(cancellation, async {
            self.connect_stream_async()
                .await?
                .into_std()
                .map_err(Into::into)
        }))
    }
    pub(crate) async fn connect_stream_async(&self) -> anyhow::Result<io::Socket> {
        match self {
            Self::Unix { stream, .. } => Ok(io::Socket::Unix(connect_unix(stream).await?)),
            Self::Tcp {
                address,
                credentials,
                daemon,
            } => {
                let (socket, _) = crate::network::connect_async(
                    address,
                    credentials,
                    gmux_protocol::network::Channel::Stream,
                    *daemon,
                    std::time::Instant::now() + gmux_protocol::network::TIMEOUT,
                )
                .await?;
                Ok(io::Socket::Tcp(socket))
            }
            Self::Saved { name, daemon } => {
                Box::pin(
                    Self::resolve_async(name, *daemon)
                        .await?
                        .connect_stream_async(),
                )
                .await
            }
        }
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StartedPayload {
    daemon: gmux_protocol::model::DaemonId,
    tab: u64,
    pane: u64,
    name: Option<String>,
}

fn parse_started(bytes: &[u8]) -> anyhow::Result<StartedPayload> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        started: StartedPayload,
    }
    Ok(serde_json::from_slice::<Envelope>(bytes)?.started)
}

async fn read_unix_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    limit: usize,
    started: Option<StartedIds>,
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut bytes = Vec::new();
    match reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await
    {
        Ok(0) => {
            return Err(RequestTimeout::disconnected(
                started,
                "the connection closed before receiving a reply",
            )
            .into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Err(error.into()),
        Err(error) => {
            return Err(RequestTimeout::from_disconnect(&error, started)
                .map_or_else(|| anyhow::Error::from(error), Into::into));
        }
    }
    if bytes.len() > limit {
        anyhow::bail!("Invalid or oversized reply");
    }
    if bytes.last() != Some(&b'\n') {
        return Err(RequestTimeout::disconnected(
            started,
            "the connection closed before completing the reply",
        )
        .into());
    }
    Ok(bytes)
}

async fn wait_peer_hup(state: &RequestState, until: std::time::Instant) -> bool {
    let Some(peer) = state.peer_stream() else {
        return false;
    };
    if state.peer_disconnected() {
        return true;
    }
    // Arc<UnixStream> keeps the descriptor stable until its registration is dropped.
    // WRITABLE wakes on EPOLLHUP without hitting Tokio's sticky READ_CLOSED flag
    // on a valid upstream SHUT_WR half-close; poll(POLLHUP | POLLERR) confirms full loss.
    let Ok(async_fd) = (unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(peer, tokio::io::Interest::WRITABLE)
    }) else {
        return state.peer_disconnected();
    };
    let deadline = tokio::time::Instant::from_std(until);
    loop {
        let mut ready = tokio::select! {
            ready = async_fd.ready(tokio::io::Interest::WRITABLE) => match ready {
                Ok(ready) => ready,
                Err(_) => return state.peer_disconnected(),
            },
            _ = tokio::time::sleep_until(deadline) => return false,
        };
        if state.peer_disconnected() {
            return true;
        }
        ready.clear_ready();
    }
}

async fn exchange_unix_bytes(
    stream: &mut tokio::net::UnixStream,
    body: &impl serde::Serialize,
    state: &RequestState,
    cancellation: Option<&Cancellation>,
    deadlines: UnixDeadlines,
    mut started_mode: StartedMode,
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let notify_started = started_mode.is_enabled();
    let has_peer = state.peer_stream().is_some();
    let started_rdhup =
        matches!(started_mode, StartedMode::Tab(_)) && (has_peer || cancellation.is_some());
    let write_deadline = deadlines.write_deadline(std::time::Instant::now());
    if write_deadline <= std::time::Instant::now() || state.is_expired() {
        return Err(RequestTimeout::not_started().into());
    }
    if let Some(cancellation) = cancellation {
        cancellation.check()?;
    }
    let bytes = match started_mode {
        StartedMode::Tab(_) if started_rdhup => {
            gmux_platform::unix::ipc::encode_request_with_started_cancel(body, state)?
        }
        StartedMode::Tab(_) | StartedMode::Ids => {
            gmux_platform::unix::ipc::encode_request_with_started(body, state)?
        }
        StartedMode::None => gmux_platform::unix::ipc::encode_request(body, Some(state))?,
    };
    if !state.mark_forwarded() {
        return Err(RequestTimeout::not_started().into());
    }
    let mut seen_started: Option<StartedIds> = state.started_ids();
    let mut peer_watch = (seen_started.is_none() && has_peer)
        .then(|| Box::pin(wait_peer_hup(state, deadlines.start)));
    let mut cancel_watch = started_rdhup
        .then_some(cancellation)
        .flatten()
        .map(|c| Box::pin(c.cancelled()));
    let mut canceled = false;
    let mut sent_rdhup = false;
    {
        let mut write_fut = std::pin::pin!(stream.write_all(&bytes));
        runtime::deadline(write_deadline, async {
            loop {
                tokio::select! {
                    biased;
                    res = &mut write_fut => {
                        res?;
                        break;
                    }
                    hup = async { peer_watch.as_mut().unwrap().await }, if peer_watch.is_some() => {
                        peer_watch = None;
                        if hup {
                            return Err(RequestTimeout::disconnected(
                                None,
                                "the caller closed the connection before finishing the request",
                            )
                            .into());
                        }
                    }
                    () = async { cancel_watch.as_mut().unwrap().await }, if cancel_watch.is_some() => {
                        anyhow::bail!("Request canceled");
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|error| {
            if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
                if io_error.kind() == std::io::ErrorKind::TimedOut {
                    return RequestTimeout::unknown().into();
                }
                if let Some(disconnected) = RequestTimeout::from_disconnect(io_error, seen_started)
                {
                    return disconnected.into();
                }
            }
            error
        })?;
    }
    let (read_half, mut write_half) = stream.split();
    runtime::deadline(deadlines.read, async {
        let mut reader = tokio::io::BufReader::new(read_half);
        loop {
            let mut read_fut = std::pin::pin!(read_unix_line(
                &mut reader,
                gmux_platform::unix::ipc::MAX_REPLY_BYTES,
                seen_started,
            ));
            let line = loop {
                tokio::select! {
                    biased;
                    line = &mut read_fut => break line?,
                    hup = async { peer_watch.as_mut().unwrap().await }, if peer_watch.is_some() => {
                        peer_watch = None;
                        if hup {
                            if started_rdhup {
                                if !sent_rdhup {
                                    sent_rdhup = true;
                                    // Signal loss without closing read side so unclaimed work
                                    // cancels at claim while claimed work still delivers started.
                                    let _ = write_half.shutdown().await;
                                }
                            } else {
                                return Err(RequestTimeout::disconnected(
                                    None,
                                    "the caller closed the connection before a reply",
                                )
                                .into());
                            }
                        }
                    }
                    () = async { cancel_watch.as_mut().unwrap().await }, if cancel_watch.is_some() => {
                        cancel_watch = None;
                        canceled = true;
                        if seen_started.is_some() {
                            return Err(anyhow::anyhow!("Request canceled"));
                        }
                        peer_watch = None;
                        if !sent_rdhup {
                            sent_rdhup = true;
                            let _ = write_half.shutdown().await;
                        }
                    }
                }
            };
            if notify_started && line.starts_with(b"{\"started\":") {
                let mode = started_mode.take();
                if matches!(mode, StartedMode::None) {
                    anyhow::bail!("Duplicate started notification");
                }
                let started = parse_started(&line)?;
                let ids = StartedIds {
                    daemon: started.daemon,
                    tab: started.tab,
                    pane: started.pane,
                };
                match mode {
                    StartedMode::Tab(callback) => {
                        let name = started.name.ok_or_else(|| {
                            anyhow::anyhow!("Started tab notification missing name")
                        })?;
                        seen_started = Some(ids);
                        state.record_started(ids);
                        peer_watch = None;
                        callback(StartedTab {
                            daemon: started.daemon,
                            tab: started.tab,
                            pane: started.pane,
                            name,
                        });
                        if canceled || cancellation.is_some_and(|c| c.check().is_err()) {
                            return Err(anyhow::anyhow!("Request canceled"));
                        }
                    }
                    StartedMode::Ids => {
                        seen_started = Some(ids);
                        state.record_started(ids);
                        peer_watch = None;
                    }
                    StartedMode::None => unreachable!(),
                }
                continue;
            }
            return Ok(line);
        }
    })
    .await
    .map_err(|error| {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
        {
            if seen_started.is_some() {
                RequestTimeout::started(seen_started).into()
            } else {
                RequestTimeout::unknown().into()
            }
        } else {
            error
        }
    })
}

/// Reduce an execution snapshot to the public command result at the client boundary.
fn command_outcome(
    reply: gmux_protocol::control::CommandReply,
) -> gmux_protocol::control::CommandOutcome {
    gmux_protocol::control::CommandOutcome {
        daemon: reply.daemon,
        result: reply.result,
    }
}

#[derive(serde::Serialize)]
struct ExecutionCall<'a> {
    method: &'static str,
    request: &'a ExecutionRequest,
}

/// A direct daemon stream over a Unix socket or TCP.
pub enum Stream {
    Unix(UnixStream),
    Tcp(std::net::TcpStream),
}
impl From<UnixStream> for Stream {
    fn from(s: UnixStream) -> Self {
        Self::Unix(s)
    }
}
impl From<std::net::TcpStream> for Stream {
    fn from(s: std::net::TcpStream) -> Self {
        Self::Tcp(s)
    }
}
impl Stream {
    pub fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }
    pub fn shutdown(&self, how: std::net::Shutdown) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.shutdown(how),
            Self::Tcp(s) => s.shutdown(how),
        }
    }
    pub fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_read_timeout(t),
            Self::Tcp(s) => s.set_read_timeout(t),
        }
    }
    pub fn set_write_timeout(&self, t: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_write_timeout(t),
            Self::Tcp(s) => s.set_write_timeout(t),
        }
    }
}
impl std::io::Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(b),
            Self::Tcp(s) => s.read(b),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(b),
            Self::Tcp(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}
impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Unix(s) => s.as_raw_fd(),
            Self::Tcp(s) => s.as_raw_fd(),
        }
    }
}

enum Operation<R, Q> {
    Request(Q),
    Update(Box<dyn FnOnce() -> anyhow::Result<R> + Send>),
}
struct Job<R, Q> {
    id: u64,
    operation: Operation<R, Q>,
    coalesce: Option<&'static str>,
}
/// Returned when a request worker's bounded admission queue is full.
#[derive(Debug)]
pub struct QueueFull;
impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Request queue is full")
    }
}
impl std::error::Error for QueueFull {}

/// Reserved slot on a [`Client`] queue, consumed at most once or released on drop.
pub struct Reservation<R: Send + 'static, Q: Send + 'static> {
    jobs: Arc<(Mutex<Jobs<R, Q>>, tokio::sync::Notify)>,
    consumed: bool,
}
impl<R: Send + 'static, Q: Send + 'static> Reservation<R, Q> {
    /// Submit the pre-reserved job even after the worker has started draining.
    pub fn enqueue(mut self, id: u64, request: Q) {
        self.consumed = true;
        let (lock, ready) = &*self.jobs;
        let mut jobs = lock.lock().unwrap();
        debug_assert!(jobs.reserved > 0);
        jobs.reserved -= 1;
        jobs.queue.push_back(Job {
            id,
            operation: Operation::Request(request),
            coalesce: None,
        });
        ready.notify_one();
    }
}
impl<R: Send + 'static, Q: Send + 'static> Drop for Reservation<R, Q> {
    fn drop(&mut self) {
        if !self.consumed {
            let (lock, ready) = &*self.jobs;
            let mut jobs = lock.lock().unwrap();
            debug_assert!(jobs.reserved > 0);
            jobs.reserved -= 1;
            ready.notify_one();
        }
    }
}

struct Jobs<R, Q> {
    queue: std::collections::VecDeque<Job<R, Q>>,
    reserved: usize,
    closed: bool,
    cancel_requests: bool,
}
impl<R, Q> Default for Jobs<R, Q> {
    fn default() -> Self {
        Self {
            queue: Default::default(),
            reserved: 0,
            closed: false,
            cancel_requests: false,
        }
    }
}
/// Ordered request queue. Callers can carry typed input and replies through the worker.
pub struct Client<R: Send + 'static = ExecutionReply, Q: Send + 'static = Value> {
    jobs: Arc<(Mutex<Jobs<R, Q>>, tokio::sync::Notify)>,
    replies: mpsc::Receiver<(u64, anyhow::Result<R>)>,
    next: std::cell::Cell<u64>,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl Client<ExecutionReply> {
    fn for_endpoint(endpoint: Endpoint, wake: Wake) -> Self {
        Self::with_async_handler(wake, move |request| {
            let endpoint = endpoint.clone();
            async move { endpoint.execute_control_async(request, None).await }
        })
    }
}
impl<R: Send + 'static, Q: Send + 'static> Client<R, Q> {
    pub fn with_async_handler<F, Fut>(wake: Wake, handler: F) -> Self
    where
        F: Fn(Q) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<R>> + Send + 'static,
    {
        let jobs = Arc::new((Mutex::new(Jobs::default()), tokio::sync::Notify::new()));
        let worker = jobs.clone();
        let (sender, replies) = mpsc::channel();
        let task = runtime::spawn(async move {
            loop {
                let job = {
                    let jobs = &mut *worker.0.lock().unwrap();
                    if jobs.queue.is_empty() && jobs.closed && jobs.reserved == 0 {
                        break;
                    }
                    jobs.queue.pop_front().map(|job| {
                        let canceled = jobs.cancel_requests
                            && job.coalesce.is_none()
                            && matches!(job.operation, Operation::Request(_));
                        (job, canceled)
                    })
                };
                let Some((job, canceled)) = job else {
                    worker.1.notified().await;
                    continue;
                };
                let result = if canceled {
                    Err(anyhow::anyhow!("Request canceled"))
                } else {
                    match job.operation {
                        Operation::Request(body) => handler(body).await,
                        Operation::Update(update) => runtime::blocking(update).await,
                    }
                };
                if sender.send((job.id, result)).is_err() {
                    break;
                }
                wake.notify();
            }
        });
        Self {
            jobs,
            replies,
            next: std::cell::Cell::new(1),
            task: Some(task),
        }
    }
    pub fn request_with_id(&self, id: u64, request: Q) -> anyhow::Result<()> {
        self.enqueue(Job {
            id,
            operation: Operation::Request(request),
            coalesce: None,
        })
    }
    /// Run a typed automatic update on the worker without serializing its data on the caller.
    pub fn update_with(
        &self,
        key: &'static str,
        update: impl FnOnce() -> anyhow::Result<R> + Send + 'static,
    ) -> anyhow::Result<()> {
        self.enqueue(Job {
            id: 0,
            operation: Operation::Update(Box::new(update)),
            coalesce: Some(key),
        })
    }
    /// Reserve one bounded queue slot so a required follow-up request cannot be displaced.
    pub fn reserve(&self) -> anyhow::Result<Reservation<R, Q>> {
        let (lock, _) = &*self.jobs;
        let mut jobs = lock.lock().unwrap();
        anyhow::ensure!(!jobs.closed, "Request worker is closed");
        if jobs.queue.len() + jobs.reserved >= 128 {
            return Err(QueueFull.into());
        }
        jobs.reserved += 1;
        Ok(Reservation {
            jobs: self.jobs.clone(),
            consumed: false,
        })
    }
    fn enqueue(&self, job: Job<R, Q>) -> anyhow::Result<()> {
        let (lock, ready) = &*self.jobs;
        let mut jobs = lock.lock().unwrap();
        anyhow::ensure!(!jobs.closed, "Request worker is closed");
        if job.coalesce.is_some()
            && jobs
                .queue
                .back()
                .is_some_and(|last| last.coalesce == job.coalesce)
        {
            *jobs.queue.back_mut().unwrap() = job;
        } else {
            if jobs.queue.len() + jobs.reserved >= 128 {
                return Err(QueueFull.into());
            }
            jobs.queue.push_back(job);
        }
        ready.notify_one();
        Ok(())
    }
    pub fn replies(&self) -> impl Iterator<Item = (u64, anyhow::Result<R>)> + '_ {
        self.replies.try_iter()
    }
    /// Cancel queued explicit requests, while flushing automatic updates.
    /// The handler's active I/O can be interrupted with its Cancellation token.
    pub fn cancel_requests(&self) {
        let (lock, ready) = &*self.jobs;
        let mut jobs = lock.lock().unwrap();
        jobs.cancel_requests = true;
        jobs.closed = true;
        ready.notify_one();
    }
    /// Finish queued work and stop accepting requests without waiting for the worker.
    pub fn close(&self) {
        let (lock, ready) = &*self.jobs;
        lock.lock().unwrap().closed = true;
        ready.notify_one();
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|task| task.is_finished())
    }
    pub fn join(&mut self) {
        self.close();
        if let Some(task) = self.task.take() {
            let _ = runtime::block_on(task);
        }
    }
}
impl<R: Send + 'static> Client<R> {
    pub fn request(&self, request: impl serde::Serialize) -> anyhow::Result<u64> {
        let id = self.next.get();
        self.next.set(
            id.checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("No request IDs remain"))?,
        );
        self.request_with_id(id, serde_json::to_value(request)?)?;
        Ok(id)
    }
    /// Queue an automatic update, coalescing adjacent updates of the same kind.
    pub fn update(&self, key: &'static str, request: impl serde::Serialize) -> anyhow::Result<()> {
        self.enqueue(Job {
            id: 0,
            operation: Operation::Request(serde_json::to_value(request)?),
            coalesce: Some(key),
        })
    }
}
impl<R: Send + 'static, Q: Send + 'static> Drop for Client<R, Q> {
    fn drop(&mut self) {
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gmux_platform::unix::ipc::{call_at, companion_at};
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
    };
    #[test]
    fn slow_requests_leave_the_caller_free_and_automatic_updates_preserve_command_order() {
        let path =
            std::env::temp_dir().join(format!("gmux-worker-test-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let (started, ready) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for i in 0..6 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&socket).read_line(&mut line).unwrap();
                let body: Value = serde_json::from_str(&line).unwrap();
                if i == 0 {
                    started.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                seen.push(body);
                writeln!(socket, "{{\"ok\":true}}").unwrap();
            }
            seen
        });
        let endpoint = Endpoint::unix(path.clone(), companion_at(&path, ".stream"));
        let client = Client::<Value>::with_async_handler(Wake::new().unwrap(), move |request| {
            let endpoint = endpoint.clone();
            async move {
                endpoint
                    .call_async(request, &RequestContext::default())
                    .await
            }
        });
        client
            .request(serde_json::json!({"method":"slow"}))
            .unwrap();
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        client
            .update(
                "focus",
                serde_json::json!({"method":"focus","tab":1,"pane":10}),
            )
            .unwrap();
        client
            .update(
                "focus",
                serde_json::json!({"method":"focus","tab":2,"pane":20}),
            )
            .unwrap();
        let saved_path = path.clone();
        client
            .update_with("save", move || {
                call_at(&saved_path, serde_json::json!({"session":{"width":1}}))
            })
            .unwrap();
        let saved_path = path.clone();
        client
            .update_with("save", move || {
                call_at(&saved_path, serde_json::json!({"session":{"width":2}}))
            })
            .unwrap();
        client
            .request(serde_json::json!({"method":"command"}))
            .unwrap();
        client
            .update(
                "focus",
                serde_json::json!({"method":"focus","tab":3,"pane":30}),
            )
            .unwrap();
        let saved_path = path.clone();
        client
            .update_with("save", move || {
                call_at(&saved_path, serde_json::json!({"session":{"width":3}}))
            })
            .unwrap();
        release.send(()).unwrap();
        let seen = worker.join().unwrap();
        assert_eq!(seen.len(), 6);
        assert_eq!(seen[1]["method"], "focus");
        assert_eq!(seen[1]["tab"], 2);
        assert_eq!(seen[1]["pane"], 20);
        assert_eq!(seen[2]["session"]["width"], 2);
        assert_eq!(seen[3]["method"], "command");
        assert_eq!(seen[4]["tab"], 3);
        assert_eq!(seen[5]["session"]["width"], 3);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn forwarded_unix_request_waits_for_completion_past_start_deadline() {
        let path = std::env::temp_dir().join(format!(
            "gmux-forwarded-completion-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let server =
            gmux_platform::unix::ipc::Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let endpoint = Endpoint::unix(path.clone(), companion_at(&path, ".stream"));
        let deadline = std::time::Instant::now() + Duration::from_millis(300);
        let client = std::thread::spawn(move || {
            runtime::block_on(endpoint.call_async(
                serde_json::json!({"method":"new"}),
                &RequestContext {
                    cancellation: None,
                    state: Some(RequestState::with_deadline(deadline)),
                },
            ))
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(request.state.deadline() <= deadline);
        assert!(request.state.begin());
        std::thread::sleep(
            deadline.saturating_duration_since(std::time::Instant::now())
                + Duration::from_millis(30),
        );
        request.reply.send(serde_json::json!({"ok":true})).unwrap();
        assert_eq!(client.join().unwrap().unwrap()["ok"], true);
    }

    #[test]
    fn originating_client_unix_calls_encode_an_absolute_start_deadline() {
        let path = std::env::temp_dir().join(format!(
            "gmux-client-originating-deadline-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&socket).read_line(&mut line).unwrap();
                tx.send(line).unwrap();
                writeln!(socket, "{{\"ok\":true}}").unwrap();
            }
        });
        let endpoint = Endpoint::unix(path.clone(), companion_at(&path, ".stream"));
        for use_probe in [false, true] {
            let reply = runtime::block_on(async {
                if use_probe {
                    Endpoint::call_unix_if_running(
                        &path,
                        serde_json::json!({"method":"hello"}),
                        &RequestContext::default(),
                    )
                    .await
                    .unwrap()
                    .unwrap()
                } else {
                    endpoint
                        .call_async(
                            serde_json::json!({"method":"new"}),
                            &RequestContext::default(),
                        )
                        .await
                        .unwrap()
                }
            });
            assert_eq!(reply["ok"], true);
            let line = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                line.starts_with("{\"_gmux_deadline_ns\":"),
                "Expected canonical deadline prefix, got {line}"
            );
            let parsed = gmux_protocol::json::parse(line.as_bytes()).unwrap();
            assert!(parsed["_gmux_deadline_ns"].as_u64().is_some());
        }
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn async_full_backlog_times_out_as_not_started_without_fallback() {
        let path = std::env::temp_dir().join(format!(
            "gmux-async-backlog-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _blocker = UnixStream::connect(&path).unwrap();

        let err = runtime::block_on(Endpoint::call_unix_if_running(
            &path,
            serde_json::json!({"method": "new"}),
            &RequestContext {
                cancellation: None,
                state: Some(RequestState::with_deadline(
                    std::time::Instant::now() + Duration::from_millis(120),
                )),
            },
        ))
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::NotStarted
        );
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
mod reply_tests;
