//! Execution endpoints and ordered request workers.
mod unix;
use crate::{io, runtime};
use anyhow::Context as _;
use gmux_platform::unix::ipc::{
    Cancellation, CommittedCreation, RequestContext, RequestState, RequestTimeout, Wake,
    companion_path, socket_path,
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
    time::{Duration, Instant},
};

async fn connect_unix(path: &std::path::Path) -> std::io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(gmux_platform::unix::ipc::connect_path(path)?.as_path()).await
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
    /// Select a connection as a user names it. No name means this computer.
    pub fn named(name: Option<String>) -> anyhow::Result<Self> {
        Ok(match name {
            Some(name) if !crate::connections::Catalog::selects_local(&name)? => {
                Self::remote(name, None)
            }
            _ => Self::local(),
        })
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
        let catalog = crate::connections::Catalog::load()?;
        // A pinned identity already distinguishes the remote from this computer.
        if daemon.is_none() {
            catalog.is_local(name)?;
        }
        let remote = catalog.remote(name, daemon)?.clone();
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
    /// Send a wait and return its connection, which carries replies until it closes.
    /// Runs `sending` just before the daemon can receive it. Fails unless the endpoint is
    /// `expected`, if given.
    pub(crate) async fn open_wait(
        &self,
        request: &ExecutionRequest,
        pane: u64,
        expected: Option<gmux_protocol::model::DaemonId>,
        sending: impl Fn(),
    ) -> anyhow::Result<Box<dyn tokio::io::AsyncBufRead + Unpin>> {
        let deadline = Instant::now() + gmux_protocol::network::TIMEOUT;
        match self {
            Self::Unix { control, .. } => {
                if crate::wait::may_be_own_pane(pane) {
                    let hello = Self::call_unix(
                        control,
                        serde_json::json!({"method":"_hello"}),
                        &RequestContext::default(),
                    )
                    .await?;
                    crate::wait::refuse_own_pane(serde_json::from_value(hello["daemon"].clone())?)?;
                }
                let mut stream = unix::connect_unix_with_deadline(control, deadline, false)
                    .await?
                    .expect("An absent socket is an error");
                let mut request = serde_json::to_value(request)?;
                if let Some(expected) = expected {
                    request["daemon"] = serde_json::to_value(expected)?;
                }
                let bytes = gmux_platform::unix::ipc::encode_request(&request, Some(deadline))?;
                sending();
                unix::write_request(&mut stream, &bytes, deadline).await?;
                Ok(Box::new(tokio::io::BufReader::new(stream)))
            }
            Self::Tcp {
                address,
                credentials,
                daemon,
            } => {
                let (mut stream, hello) = crate::network::connect_async(
                    address,
                    credentials,
                    gmux_protocol::network::Channel::Control,
                    *daemon,
                    deadline,
                )
                .await?;
                if let Some(expected) = expected {
                    gmux_protocol::control::ensure_expected_daemon(expected, hello.daemon)?;
                }
                if crate::wait::may_be_own_pane(pane) {
                    crate::wait::refuse_own_pane(hello.daemon)?;
                }
                // Notice a broken path, as nothing else limits the wait.
                gmux_platform::unix::network::configure_liveness(&stream)?;
                sending();
                runtime::deadline(deadline, io::write_json(&mut stream, request)).await?;
                Ok(Box::new(tokio::io::BufReader::new(stream)))
            }
            Self::Saved { name, daemon } => {
                let endpoint = Self::resolve_async(name, *daemon).await?;
                Box::pin(endpoint.open_wait(request, pane, expected, sending)).await
            }
        }
    }
    async fn call_inner(&self, body: Value, context: &RequestContext) -> anyhow::Result<Value> {
        match self {
            Self::Unix { control, .. } => Self::call_unix(control, body, context).await,
            Self::Tcp {
                address,
                credentials,
                daemon,
            } => {
                use gmux_protocol::control::{InternalRequest, Request};
                let request = Request::decode(body)?;
                if matches!(request, Request::Internal(InternalRequest::Hello {})) {
                    let deadline = Instant::now() + gmux_protocol::network::TIMEOUT;
                    let client =
                        connect_tcp(address, credentials, *daemon, deadline, context).await?;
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
                    self.execute_control_request_inner(request, context).await?,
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
                    context,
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
            } => {
                let deadline = Instant::now() + gmux_protocol::network::CONTROL_TIMEOUT;
                let mut client =
                    connect_tcp(address, credentials, *daemon, deadline, context).await?;
                let state = context
                    .state
                    .clone()
                    .unwrap_or_else(|| RequestState::with_deadline(deadline));
                let reply = client.call_async(request, deadline, &state).await;
                match &context.state {
                    Some(_) => reply.map_err(|error| crate::network::lost_reply(error, None)),
                    None => reply,
                }
            }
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
        context: &RequestContext,
    ) -> anyhow::Result<Value> {
        let bytes = Self::call_unix_bytes(control, &body, context).await?;
        gmux_platform::unix::ipc::parse_response(&bytes)
    }
    async fn call_unix_bytes(
        control: &std::path::Path,
        body: &impl serde::Serialize,
        context: &RequestContext,
    ) -> anyhow::Result<Vec<u8>> {
        Ok(Self::exchange_unix(control, body, false, context)
            .await?
            .expect("allow_absent=false always connects or returns Err"))
    }
    async fn exchange_unix(
        control: &std::path::Path,
        body: &impl serde::Serialize,
        allow_absent: bool,
        context: &RequestContext,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        match &context.state {
            Some(state) => {
                unix::exchange_bytes_with_state(control, body, allow_absent, state).await
            }
            None => unix::exchange_bytes(control, body, allow_absent).await,
        }
    }
    /// Decode a control request at an RPC boundary and carry its typed execution
    /// reply back to the caller. Unix requests retain daemon-side implicit targets.
    pub(crate) async fn execute_control_async(
        &self,
        body: Value,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        let request = gmux_protocol::control::Request::decode(body)?;
        self.request_async(request, context).await
    }
    /// Send an already decoded control request without a JSON value round trip.
    pub async fn request_async(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        let reply = self.execute_control_request_inner(request, context);
        match &context.state {
            Some(state) => reply_or_abandon(context.cancellation.as_ref(), state, reply).await,
            None => runtime::cancellable(context.cancellation.as_ref(), reply).await,
        }
    }
    /// Create a tab or pane and run `on_created` as soon as it is live.
    /// Its result does not wait for the daemon's save, and is returned even when the
    /// reply never arrives. Canceling a request that was already sent waits briefly for
    /// its receipt, because the daemon may still create the tab.
    pub async fn create_async<F: Future>(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
        on_created: impl FnOnce(CommittedCreation) -> F,
    ) -> anyhow::Result<(anyhow::Result<ExecutionReply>, F::Output)> {
        let state = context
            .state
            .clone()
            .unwrap_or_else(RequestState::originating);
        // Polling the exchange can send the request at once.
        if let Some(cancellation) = &context.cancellation
            && cancellation.check().is_err()
        {
            return Err(state.abandon().into());
        }
        let exchange = RequestContext {
            cancellation: None,
            state: Some(state.clone()),
        };
        let mut reply = std::pin::pin!(self.execute_control_request_inner(request, &exchange));
        let abandoned = async {
            match &context.cancellation {
                Some(cancellation) => cancellation.cancelled().await,
                None => std::future::pending().await,
            }
            if !state.withdraw() {
                tokio::time::sleep(gmux_protocol::network::TIMEOUT).await;
            }
        };
        let early = tokio::select! {
            biased;
            reply = &mut reply => Some(reply),
            _ = state.created() => None,
            _ = abandoned => return Err(state.abandon().into()),
        };
        let Some(created) = state.started_ids() else {
            early.expect("Nothing was created without a reply")?;
            anyhow::bail!("The daemon did not identify what it created");
        };
        let result = on_created(created).await;
        let reply = match early {
            Some(reply) => reply,
            None => reply_or_abandon(context.cancellation.as_ref(), &state, reply).await,
        };
        Ok((reply, result))
    }
    async fn execute_control_request_inner(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        if let Self::Unix { control, .. } = self {
            let bytes = Self::call_unix_bytes(control, &request, context).await?;
            return gmux_platform::unix::ipc::decode_response(&bytes, |bytes| {
                request.decode_reply(bytes)
            });
        }
        let (request, output_only) = request.into_execution(|pane| {
            pane.context("Remote pane requests require an explicit pane field")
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
        runtime::cancellable(context.cancellation.as_ref(), async {
            let Some(bytes) = Self::exchange_unix(control, &body, true, context).await? else {
                return Ok(None);
            };
            gmux_platform::unix::ipc::parse_response(&bytes).map(Some)
        })
        .await
    }
    pub async fn state_async(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        self.execute_async(
            &ExecutionRequest::State {},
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
        let context = RequestContext::from_cancellation(cancellation);
        runtime::cancellable(cancellation, self.command_inner(command, &context)).await
    }
    async fn command_inner(
        &self,
        command: gmux_protocol::control::Command,
        context: &RequestContext,
    ) -> anyhow::Result<gmux_protocol::control::CommandReply> {
        self.execute_control_request_inner(
            gmux_protocol::control::Request::Internal(
                gmux_protocol::control::InternalRequest::Command { command },
            ),
            context,
        )
        .await?
        .into_snapshot()
    }
    /// Stop execution and return after this daemon has shut down. With `if_idle`, a
    /// busy pane keeps it running and the reply's `ok` is false.
    pub fn stop(
        &self,
        if_idle: bool,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<StopReply> {
        runtime::block_on(self.stop_async(if_idle, cancellation))
    }
    pub async fn stop_async(
        &self,
        if_idle: bool,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<StopReply> {
        match self {
            Self::Unix { .. } => {
                crate::local::stop(
                    self,
                    if_idle,
                    &RequestContext::from_cancellation(cancellation),
                )
                .await
            }
            Self::Tcp { .. } => self
                .execute_async(
                    &gmux_protocol::control::ExecutionRequest::Stop { if_idle },
                    &RequestContext::from_cancellation(cancellation),
                )
                .await?
                .into_stopped(),
            Self::Saved { name, daemon } => {
                Box::pin(
                    Self::resolve_async(name, *daemon)
                        .await?
                        .stop_async(if_idle, cancellation),
                )
                .await
            }
        }
    }
    pub fn client(&self, wake: Wake) -> Client {
        Client::for_endpoint(self.clone(), wake)
    }
    pub fn connect_stream(&self) -> anyhow::Result<Stream> {
        runtime::block_on(async { Ok(self.connect_stream_async().await?.into_std()?) })
    }
    /// Open an attached session and its initial execution state. A TCP daemon
    /// needs one connection, with the attach request sent alongside the handshake.
    pub(crate) async fn open_session(
        &self,
        daemon: gmux_protocol::model::DaemonId,
        graphics: bool,
    ) -> anyhow::Result<(
        io::Socket,
        io::Buffered,
        gmux_protocol::control::CommandReply,
    )> {
        let attach = gmux_protocol::transport::StreamRequest::connection(
            gmux_protocol::transport::StreamCommand::Attach {
                version: gmux_protocol::transport::VERSION,
                daemon,
                remote: false,
                graphics,
            },
        );
        let deadline = || Instant::now() + gmux_protocol::network::TIMEOUT;
        match self {
            Self::Tcp {
                address,
                credentials,
                ..
            } => {
                let mut socket = io::Socket::Tcp(
                    crate::network::attach_async(address, credentials, daemon, &attach, deadline())
                        .await?,
                );
                let (state, buffered) = runtime::deadline(deadline(), socket.read_state()).await?;
                Ok((socket, buffered, state))
            }
            Self::Saved { name, daemon: pin } => {
                let endpoint = Self::resolve_async(name, *pin).await?;
                Box::pin(endpoint.open_session(daemon, graphics)).await
            }
            Self::Unix { .. } => {
                let mut socket = self.connect_stream_async().await?;
                runtime::deadline(deadline(), io::write_json(&mut socket.split().1, &attach))
                    .await?;
                let state = self.state_async(None).await?;
                Ok((socket, io::Buffered::default(), state))
            }
        }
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
/// Reduce an execution snapshot to the public command result at the client boundary.
fn command_outcome(
    reply: gmux_protocol::control::CommandReply,
) -> gmux_protocol::control::CommandOutcome {
    gmux_protocol::control::CommandOutcome {
        daemon: reply.daemon,
        result: reply.result,
    }
}

/// Wait for a reply until canceled, then report whether the request may have run.
async fn reply_or_abandon<T>(
    cancellation: Option<&Cancellation>,
    state: &RequestState,
    reply: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let Some(cancellation) = cancellation else {
        return reply.await;
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(state.abandon().into()),
        reply = reply => reply,
    }
}

/// Connect for a TCP request. One that GTK forwards for a local caller can still
/// expire or be canceled until the connection is ready to send it.
async fn connect_tcp(
    address: &str,
    credentials: &crate::network::Credentials,
    daemon: Option<gmux_protocol::model::DaemonId>,
    deadline: Instant,
    context: &RequestContext,
) -> anyhow::Result<crate::network::Client> {
    let Some(state) = &context.state else {
        return crate::network::Client::connect_async(address, credentials, daemon, deadline).await;
    };
    let client = crate::network::Client::connect_async(
        address,
        credentials,
        daemon,
        deadline.min(state.deadline()),
    )
    .await
    .map_err(|error| RequestTimeout::not_started_with(error.to_string()))?;
    if !state.mark_forwarded() {
        return Err(RequestTimeout::not_started().into());
    }
    Ok(client)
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
struct Jobs<R, Q> {
    queue: std::collections::VecDeque<Job<R, Q>>,
    closed: bool,
    cancel_requests: bool,
}
impl<R, Q> Default for Jobs<R, Q> {
    fn default() -> Self {
        Self {
            queue: Default::default(),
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
            async move {
                endpoint
                    .execute_control_async(request, &RequestContext::default())
                    .await
            }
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
                    if jobs.queue.is_empty() && jobs.closed {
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
            anyhow::ensure!(jobs.queue.len() < 128, "Request queue is full");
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
        self.next
            .set(id.checked_add(1).context("No request IDs remain")?);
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
    fn request_async_carries_state_deadline_and_rejects_expired_state_without_connecting() {
        use gmux_platform::unix::ipc::{RequestState, TimeoutOutcome};
        use gmux_protocol::{
            control::{Command, CommandOutcome, CommandOutput, CommandResult, Request, TabCommand},
            model::DaemonId,
        };
        use std::time::Instant;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        fn monotonic_now_ns() -> u64 {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) },
                0
            );
            time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
        }

        let path = std::env::temp_dir().join(format!(
            "gmux-request-context-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let _cleanup = Cleanup(path.clone());
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = Endpoint::unix(path.clone(), companion_at(&path, ".stream"));
        let make_request = || {
            Request::Layout(Command::Tab(TabCommand::Split {
                command: Vec::new(),
                pane: Some(7),
                down: false,
            }))
        };

        runtime::block_on(async {
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            let expired = RequestContext {
                cancellation: None,
                state: Some(RequestState::with_deadline(
                    Instant::now() - Duration::from_millis(1),
                )),
            };
            let err = endpoint
                .request_async(make_request(), &expired)
                .await
                .err()
                .unwrap();
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::NotStarted
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(20), listener.accept())
                    .await
                    .is_err()
            );

            let budget = Duration::from_secs(1);
            let before_ns = monotonic_now_ns();
            let state = RequestState::with_deadline(Instant::now() + budget);
            let after_ns = monotonic_now_ns();
            let forwarded = RequestContext {
                cancellation: None,
                state: Some(state.clone()),
            };
            let client_endpoint = endpoint.clone();
            let client = tokio::spawn(async move {
                client_endpoint
                    .request_async(make_request(), &forwarded)
                    .await
            });
            let (mut peer, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::io::BufReader::new(&mut peer).read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            let decoded: Value = serde_json::from_str(&line).unwrap();
            let target_ns = decoded["_gmux_deadline_ns"].as_u64().unwrap();
            assert!(target_ns > before_ns);
            assert!(target_ns <= after_ns + budget.as_nanos() as u64);
            assert!(!state.cancel_if_pending());

            let outcome = CommandOutcome {
                daemon: DaemonId::from_bytes([1; 16]),
                result: CommandResult {
                    output: CommandOutput::Split { pane: 7 },
                    warning: None,
                },
            };
            let mut reply = serde_json::to_vec(&outcome).unwrap();
            reply.push(b'\n');
            tokio::time::timeout(Duration::from_secs(2), peer.write_all(&reply))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                client.await.unwrap().unwrap(),
                ExecutionReply::Outcome(reply)
                    if matches!(reply.result.output, CommandOutput::Split { pane: 7 })
            ));
        });
    }
}

#[cfg(test)]
mod reply_tests;
