//! Execution endpoints and ordered request workers.
use crate::{io, runtime};
use gmux_platform::unix::ipc::{
    Cancellation, RequestContext, RequestState, Wake, companion_path, socket_path,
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
                    context.state.as_ref(),
                )
                .await?;
                request.decode_reply(&bytes)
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
        let value = gmux_protocol::json::parse(&bytes)?;
        gmux_protocol::network::check_error(&value)?;
        Ok(value)
    }
    async fn call_unix_bytes(
        control: &std::path::Path,
        body: &impl serde::Serialize,
        state: Option<&RequestState>,
    ) -> anyhow::Result<Vec<u8>> {
        if state.is_some_and(RequestState::is_expired) {
            anyhow::bail!("Application did not respond");
        }
        let deadlines = unix_deadlines(state);
        let mut stream = runtime::deadline(deadlines.start, async {
            connect_unix(control).await.map_err(|e| {
                anyhow::anyhow!(
                    "Cannot connect to gmux at {}: {e}. Run gmux serve first.",
                    control.display()
                )
            })
        })
        .await?;
        exchange_unix_bytes(&mut stream, body, state, deadlines).await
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
            self.execute_control_request_inner(request, context),
        )
        .await
    }
    async fn execute_control_request_inner(
        &self,
        request: gmux_protocol::control::Request,
        context: &RequestContext,
    ) -> anyhow::Result<ExecutionReply> {
        if let Self::Unix { control, .. } = self {
            let bytes = Self::call_unix_bytes(control, &request, context.state.as_ref()).await?;
            return request.decode_reply(&bytes);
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
        let deadlines = unix_deadlines(context.state.as_ref());
        runtime::cancellable(context.cancellation.as_ref(), async {
            let stream = runtime::deadline(deadlines.start, async {
                match connect_unix(control).await {
                    Ok(stream) => Ok(Some(stream)),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        context.check()?;
                        Ok(None)
                    }
                    Err(error) => Err(error.into()),
                }
            })
            .await?;
            let Some(mut stream) = stream else {
                return Ok(None);
            };
            let bytes =
                exchange_unix_bytes(&mut stream, &body, context.state.as_ref(), deadlines).await?;
            let value = gmux_protocol::json::parse(&bytes)?;
            gmux_protocol::network::check_error(&value)?;
            Ok(Some(value))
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
struct UnixDeadlines {
    start: std::time::Instant,
    write: std::time::Instant,
    read: std::time::Instant,
}

fn unix_deadlines(state: Option<&RequestState>) -> UnixDeadlines {
    let now = std::time::Instant::now();
    // The daemon enforces the start deadline. Keep the reply channel open for claimed work.
    let read = now + gmux_platform::unix::ipc::RESPONSE_TIMEOUT;
    let start = state.map_or(read, |state| state.deadline().min(read));
    let write = (now + gmux_platform::unix::ipc::REQUEST_TIMEOUT).min(start);
    UnixDeadlines { start, write, read }
}

async fn exchange_unix_bytes(
    stream: &mut tokio::net::UnixStream,
    body: &impl serde::Serialize,
    state: Option<&RequestState>,
    deadlines: UnixDeadlines,
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let bytes = gmux_platform::unix::ipc::encode_request(body, state)?;
    runtime::deadline(deadlines.write, async {
        stream.write_all(&bytes).await?;
        Ok(())
    })
    .await?;
    runtime::deadline(
        deadlines.read,
        io::read_json_bytes(
            &mut tokio::io::BufReader::new(stream),
            gmux_protocol::transport::MAX_PACKET,
        ),
    )
    .await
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
}

#[cfg(test)]
mod reply_tests;
