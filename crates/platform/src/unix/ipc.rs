mod deadline;
mod outcome;
mod state;
pub use deadline::encode_request;
pub use outcome::{
    CommittedCreation, RequestTimeout, TimeoutOutcome, decode_response, error_response,
    parse_receipt, parse_response, receipt_line,
};
use state::Peer;
pub use state::{RequestContext, RequestState};

use serde_json::Value;
use std::{
    io::Write,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

// Leave time for durable execution saves and GTK organization updates.
const SERVER_RESPONSE_TIMEOUT: Duration = gmux_protocol::network::CONTROL_TIMEOUT
    .saturating_add(gmux_protocol::network::TIMEOUT)
    .saturating_add(gmux_protocol::network::TIMEOUT);

/// Maximum reply line size for local Unix IPC (matches the stream packet bound).
pub const MAX_REPLY_BYTES: usize = gmux_protocol::transport::MAX_PACKET;

/// Allow a control reply to arrive after the server's response deadline.
pub const RESPONSE_TIMEOUT: Duration =
    SERVER_RESPONSE_TIMEOUT.saturating_add(Duration::from_secs(1));
/// Leave a margin over the shared network setup deadline for a control write.
pub const REQUEST_TIMEOUT: Duration =
    gmux_protocol::network::TIMEOUT.saturating_add(Duration::from_secs(1));

/// Coalesced, nonblocking notifications for a poll loop or GLib fd source.
#[derive(Clone)]
pub struct Wake(Arc<OwnedFd>);

impl Wake {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    pub fn notify(&self) {
        let value = 1u64;
        loop {
            let result = unsafe { libc::write(self.as_raw_fd(), (&value as *const u64).cast(), 8) };
            if result >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }

    pub fn drain(&self) {
        let mut value = 0u64;
        loop {
            let result =
                unsafe { libc::read(self.as_raw_fd(), (&mut value as *mut u64).cast(), 8) };
            if result >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }
}

impl AsRawFd for Wake {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Shared admission for local handlers and directly dispatched remote controls.
#[derive(Clone, Default)]
pub struct ControlAdmission(Arc<std::sync::atomic::AtomicUsize>);
pub struct ControlSlot(ControlAdmission);
impl ControlAdmission {
    pub fn acquire(&self) -> Option<ControlSlot> {
        use std::sync::atomic::Ordering;
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < 64).then_some(active + 1)
            })
            .ok()
            .map(|_| ControlSlot(self.clone()))
    }
}
impl Drop for ControlSlot {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn timeout_reply(state: &RequestState) -> Value {
    let ids = state.started_ids();
    if state.is_started() || ids.is_some() {
        let mut timeout = RequestTimeout::started(ids);
        if let Some(warning) = state.started_warning() {
            timeout = timeout.with_detail(warning);
        }
        timeout.to_json()
    } else if state.is_expired_phase() {
        RequestTimeout::not_started().to_json()
    } else {
        RequestTimeout::unknown().to_json()
    }
}

fn wait_for_reply(
    response: &mpsc::Receiver<Value>,
    state: &RequestState,
    completion_deadline: Instant,
    wake: &Wake,
) -> Value {
    match response.recv_timeout(state.remaining()) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) if state.cancel_if_pending() => {
            wake.notify();
            RequestTimeout::not_started().to_json()
        }
        Err(mpsc::RecvTimeoutError::Timeout) if state.is_expired_phase() => {
            RequestTimeout::not_started().to_json()
        }
        Err(mpsc::RecvTimeoutError::Timeout) if state.is_started() => {
            let remaining = completion_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timeout_reply(state)
            } else {
                match response.recv_timeout(remaining) {
                    Ok(value) => value,
                    Err(_) => timeout_reply(state),
                }
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected)
            if state.cancel_if_pending() || state.is_expired_phase() =>
        {
            RequestTimeout::not_started().to_json()
        }
        Err(_) => timeout_reply(state),
    }
}

pub struct Request {
    pub body: Value,
    pub reply: mpsc::SyncSender<Value>,
    pub state: RequestState,
}
pub struct Server {
    pub receiver: mpsc::Receiver<Request>,
    pub admission: ControlAdmission,
    _socket: SocketCleanup,
    stop: Wake,
    thread: Option<std::thread::JoinHandle<()>>,
}
pub fn socket_path() -> PathBuf {
    std::env::var_os("GMUX_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("gmux-{}", unsafe { libc::getuid() }))
                })
                .join("gmux.sock")
        })
}

/// Keep the socket inode open while connecting through a short Linux pathname.
pub struct ConnectPath<'a> {
    path: std::borrow::Cow<'a, Path>,
    _socket: Option<std::fs::File>,
}

impl ConnectPath<'_> {
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

pub fn connect_path(path: &Path) -> std::io::Result<ConnectPath<'_>> {
    use std::os::unix::fs::OpenOptionsExt;
    if std::os::unix::net::SocketAddr::from_pathname(path).is_ok() {
        return Ok(ConnectPath {
            path: path.into(),
            _socket: None,
        });
    }
    let socket = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    Ok(ConnectPath {
        path: PathBuf::from(format!("/proc/self/fd/{}", socket.as_raw_fd())).into(),
        _socket: Some(socket),
    })
}

/// Perform one nonblocking local Unix connect attempt while preserving
/// long socket paths and `NotFound` / `ConnectionRefused` errors. Returns `None` when
/// the listen backlog is full, so the server is present and the caller can retry.
pub fn connect_unix_attempt(path: &Path) -> std::io::Result<Option<UnixStream>> {
    let target = connect_path(path)?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    let addr = socket2::SockAddr::unix(target.as_path())?;
    match socket.connect(&addr) {
        Ok(()) => Ok(Some(UnixStream::from(OwnedFd::from(socket)))),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn wait_fd(
    fd: RawFd,
    events: libc::c_short,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    on_timeout: impl FnOnce() -> RequestTimeout,
) -> anyhow::Result<()> {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(on_timeout().into());
        }
        let ms = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready > 0 {
            if let Some(c) = cancellation {
                c.check()?;
            }
            return Ok(());
        }
    }
}

fn connect_with_deadline(
    path: &Path,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    allow_absent: bool,
) -> anyhow::Result<Option<UnixStream>> {
    let mut backoff = Duration::from_millis(2);
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(RequestTimeout::not_started_with(
                "Timed out connecting to gmux before sending request; safe to retry",
            )
            .into());
        }
        match connect_unix_attempt(path) {
            Ok(Some(stream)) => return Ok(Some(stream)),
            Ok(None) => {
                let wait_until = (Instant::now() + backoff).min(deadline);
                let cancelled = match cancellation {
                    Some(c) => c.wait_deadline(wait_until),
                    None => {
                        std::thread::sleep(wait_until.saturating_duration_since(Instant::now()));
                        false
                    }
                };
                if cancelled {
                    anyhow::bail!("Request canceled");
                }
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Err(error)
                if allow_absent
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
            {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Ok(None);
            }
            Err(error) => {
                return Err(if allow_absent {
                    error.into()
                } else {
                    anyhow::anyhow!(
                        "Cannot connect to gmux at {}: {error}. Run gmux serve first.",
                        path.display()
                    )
                });
            }
        }
    }
}

/// Write all bytes to a nonblocking Unix stream before `deadline`.
fn write_all_with_deadline(
    stream: &mut UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<()> {
    while !bytes.is_empty() {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(RequestTimeout::unknown().into());
        }
        match stream.write(bytes) {
            Ok(0) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::disconnected(
                    None,
                    "the connection closed before sending the request",
                )
                .into());
            }
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_fd(
                    stream.as_raw_fd(),
                    libc::POLLOUT,
                    deadline,
                    cancellation,
                    RequestTimeout::unknown,
                )?;
            }
            Err(error) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::from_disconnect(&error, None)
                    .map_or_else(|| anyhow::Error::from(error), Into::into));
            }
        }
    }
    Ok(())
}

/// Read a creation's optional receipt and the final newline-terminated reply of at most
/// `limit` bytes from a nonblocking Unix stream. A receipt identifies the creation in any
/// later timeout or disconnect. Bytes after the final reply are discarded.
fn read_reply_with_deadline(
    stream: &mut UnixStream,
    limit: usize,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut created = None;
    let mut response = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(RequestTimeout::timed_out(created).into());
        }
        let avail = (limit.saturating_add(1) - response.len()).min(buf.len());
        match stream.read(&mut buf[..avail]) {
            Ok(0) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                let detail = if response.is_empty() {
                    "the connection closed before receiving a reply"
                } else {
                    "the connection closed before completing the reply"
                };
                return Err(RequestTimeout::disconnected(created, detail).into());
            }
            Ok(read) => {
                let mut chunk = &buf[..read];
                while let Some(end) = chunk.iter().position(|&b| b == b'\n') {
                    response.extend_from_slice(&chunk[..=end]);
                    anyhow::ensure!(response.len() <= limit, "Invalid or oversized reply");
                    let Some(ids) = parse_receipt(&response)? else {
                        return Ok(response);
                    };
                    created = Some(ids);
                    response.clear();
                    chunk = &chunk[end + 1..];
                }
                response.extend_from_slice(chunk);
                anyhow::ensure!(response.len() <= limit, "Invalid or oversized reply");
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_fd(
                    stream.as_raw_fd(),
                    libc::POLLIN,
                    deadline,
                    cancellation,
                    || RequestTimeout::timed_out(created),
                )?;
            }
            Err(error) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::from_disconnect(&error, created)
                    .map_or_else(|| anyhow::Error::from(error), Into::into));
            }
        }
    }
}

pub struct SocketCleanup {
    path: PathBuf,
    socket: std::fs::File,
}

fn pin_socket(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    anyhow::ensure!(
        file.metadata()?.file_type().is_socket(),
        "Refusing to replace a non-socket file at {}",
        path.display()
    );
    Ok(file)
}

fn socket_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = path.symlink_metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

// Keep staging on the same filesystem so publication and recovery are atomic.
struct SocketStage(PathBuf);

impl SocketStage {
    fn new(path: &Path) -> anyhow::Result<Self> {
        let directory = path.with_file_name(format!(".gmux-{}", super::identity::daemon_id()?));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self(directory))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("socket")
    }
}

impl Drop for SocketStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn publish(source: &Path, destination: &Path) -> std::io::Result<()> {
    let from = std::ffi::CString::new(source.as_os_str().as_encoded_bytes())?;
    let to = std::ffi::CString::new(destination.as_os_str().as_encoded_bytes())?;
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn remove_socket(path: &Path, socket: &std::fs::File) -> anyhow::Result<()> {
    let metadata = socket.metadata()?;
    let identity = (metadata.dev(), metadata.ino());
    anyhow::ensure!(
        socket_identity(path)? == identity,
        "Socket changed at {}",
        path.display()
    );
    let stage = SocketStage::new(path)?;
    let moved = stage.socket();
    std::fs::rename(path, &moved)?;
    remove_claimed_socket(&moved, path, identity)
}

fn remove_claimed_socket(moved: &Path, path: &Path, identity: (u64, u64)) -> anyhow::Result<()> {
    if !socket_identity(moved).is_ok_and(|actual| actual == identity) {
        if let Err(error) = publish(moved, path) {
            eprintln!(
                "Could not restore {} from {}: {error}",
                path.display(),
                moved.display()
            );
        }
        anyhow::bail!("Socket changed at {}", path.display());
    }
    std::fs::remove_file(moved)?;
    Ok(())
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = remove_socket(&self.path, &self.socket);
    }
}

pub fn bind_socket(path: PathBuf) -> anyhow::Result<(UnixListener, SocketCleanup)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.try_exists()? {
        let socket = pin_socket(&path)?;
        let probe = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        probe.set_nonblocking(true)?;
        match probe.connect(&socket2::SockAddr::unix(format!(
            "/proc/self/fd/{}",
            socket.as_raw_fd()
        ))?) {
            Ok(()) => anyhow::bail!("gmux is already listening on {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                anyhow::bail!("gmux is already listening on {}", path.display())
            }
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                remove_socket(&path, &socket)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let stage = SocketStage::new(&path)?;
    let staged = stage.socket();
    // A short descriptor path also works when the final name exceeds sun_path.
    let directory = std::fs::File::open(&stage.0)?;
    let listener = UnixListener::bind(format!("/proc/self/fd/{}/socket", directory.as_raw_fd()))?;
    let mut cleanup = SocketCleanup {
        socket: pin_socket(&staged)?,
        path: staged,
    };
    std::fs::set_permissions(&cleanup.path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    publish(&cleanup.path, &path)?;
    cleanup.path = path;
    Ok((listener, cleanup))
}

impl Server {
    pub fn start_at(path: PathBuf, wake: Wake) -> anyhow::Result<Self> {
        let (listener, socket) = bind_socket(path)?;
        let stop = Wake::new()?;
        let stopping = stop.clone();
        let (sender, receiver) = mpsc::sync_channel(32);
        let admission = ControlAdmission::default();
        let slots = admission.clone();
        let thread = std::thread::spawn(move || {
            let mut fds = [
                libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stopping.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if fds[1].revents != 0 {
                    break;
                }
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    Err(_) => {
                        // A process out of descriptors leaves the caller queued.
                        // Retry as they free up, without spinning on readiness.
                        unsafe { libc::poll(&mut fds[1], 1, 100) };
                        continue;
                    }
                };
                let Some(slot) = slots.acquire() else {
                    continue;
                };
                let sender = sender.clone();
                let wake = wake.clone();
                std::thread::spawn(move || {
                    let _slot = slot;
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let stream = Arc::new(stream);
                    let mut line = String::new();
                    use std::io::{BufRead, Read};
                    let read = std::io::BufReader::new(&*stream)
                        .take(
                            (deadline::MAX_REQUEST_BYTES + deadline::MAX_DEADLINE_PREFIX_BYTES + 1)
                                as u64,
                        )
                        .read_line(&mut line);
                    let response = if let Err(error) = read {
                        if error.kind() == std::io::ErrorKind::WouldBlock {
                            RequestTimeout::not_started_with(
                                "Timed out reading the request; safe to retry",
                            )
                            .to_json()
                        } else {
                            serde_json::json!({"error": "Could not read request"})
                        }
                    } else {
                        match deadline::parse_request_line(&line, SERVER_RESPONSE_TIMEOUT) {
                            Err(error) => serde_json::json!({"error": error}),
                            Ok(None) => RequestTimeout::not_started().to_json(),
                            Ok(Some((body, start_deadline))) => {
                                let completion_deadline = Instant::now() + SERVER_RESPONSE_TIMEOUT;
                                let (reply, response) = mpsc::sync_channel(1);
                                let state = RequestState::with_peer(
                                    start_deadline,
                                    Peer {
                                        stream: Arc::downgrade(&stream),
                                        // Clients that send a deadline also read receipts.
                                        receipts: deadline::has_deadline(&line),
                                    },
                                );
                                if state.is_disconnected_or_expired() {
                                    RequestTimeout::not_started().to_json()
                                } else if sender
                                    .try_send(Request {
                                        body,
                                        reply,
                                        state: state.clone(),
                                    })
                                    .is_err()
                                {
                                    serde_json::json!({
                                        "error": "Request queue is full",
                                        "outcome": TimeoutOutcome::NotStarted,
                                    })
                                } else {
                                    wake.notify();
                                    let reply = wait_for_reply(
                                        &response,
                                        &state,
                                        completion_deadline,
                                        &wake,
                                    );
                                    if state.is_detached() {
                                        return;
                                    }
                                    reply
                                }
                            }
                        }
                    };
                    // One write wakes the client once instead of once per JSON token.
                    let _ = (&*stream).write_all(format!("{response}\n").as_bytes());
                });
            }
        });
        Ok(Self {
            receiver,
            admission,
            _socket: socket,
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn call(request: impl serde::Serialize) -> anyhow::Result<Value> {
    call_at(&socket_path(), request)
}
pub fn call_at(path: &Path, request: impl serde::Serialize) -> anyhow::Result<Value> {
    call_at_cancellable(path, request, None)
}
/// Probe a client socket, returning None only when no request could have been sent.
pub fn call_if_running(
    path: &Path,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Option<Value>> {
    call_socket(path, request, cancellation, true)
}

/// Interrupt one active control call or stream handshake without waiting for its socket timeout.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<CancellationState>);
#[derive(Default)]
struct CancellationState {
    call: Mutex<CancelableCall>,
    canceled: event_listener::Event,
}
#[derive(Default)]
struct CancelableCall {
    stopped: bool,
    socket: Option<OwnedFd>,
}
impl Cancellation {
    pub fn cancel(&self) {
        let mut call = self.0.call.lock().unwrap();
        call.stopped = true;
        if let Some(socket) = &call.socket {
            unsafe {
                libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR);
            }
        }
        drop(call);
        self.0.canceled.notify(usize::MAX);
    }
    /// Wait for cancellation without polling or blocking a worker.
    pub async fn cancelled(&self) {
        let listener = self.0.canceled.listen();
        if self.check().is_ok() {
            listener.await;
        }
    }
    /// Block until cancelled or `deadline` elapses. Returns `true` if cancelled.
    fn wait_deadline(&self, deadline: Instant) -> bool {
        use event_listener::Listener;
        let listener = self.0.canceled.listen();
        if self.check().is_err() {
            return true;
        }
        let _ = listener.wait_deadline(deadline);
        self.check().is_err()
    }
    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.0.call.lock().unwrap().stopped, "Request canceled");
        Ok(())
    }
    pub fn register(&self, socket: &impl AsRawFd) -> anyhow::Result<ActiveCall> {
        let mut call = self.0.call.lock().unwrap();
        anyhow::ensure!(!call.stopped, "Request canceled");
        anyhow::ensure!(
            call.socket.is_none(),
            "Request worker already has an active call"
        );
        let fd = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        call.socket = Some(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(ActiveCall(self.clone()))
    }
}
pub struct ActiveCall(Cancellation);
impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.0.0.call.lock().unwrap().socket.take();
    }
}
pub fn call_at_cancellable(
    path: &Path,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Value> {
    call_socket(path, request, cancellation, false)
        .map(|reply| reply.expect("allow_absent=false always connects or returns Err"))
}
fn call_socket(
    path: &Path,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
    allow_absent: bool,
) -> anyhow::Result<Option<Value>> {
    let now = Instant::now();
    let start_deadline = now + SERVER_RESPONSE_TIMEOUT;
    let read_deadline = now + RESPONSE_TIMEOUT;
    let Some(mut stream) = connect_with_deadline(path, start_deadline, cancellation, allow_absent)?
    else {
        return Ok(None);
    };
    let _active = cancellation
        .map(|cancellation| cancellation.register(&stream))
        .transpose()?;
    let write_deadline = (Instant::now() + REQUEST_TIMEOUT).min(start_deadline);
    let result = (|| {
        let bytes = encode_request(&request, Some(start_deadline))?;
        write_all_with_deadline(&mut stream, &bytes, write_deadline, cancellation)?;
        let response =
            read_reply_with_deadline(&mut stream, MAX_REPLY_BYTES, read_deadline, cancellation)?;
        parse_response(&response)
    })();
    if let Some(cancellation) = cancellation {
        cancellation.check()?;
    }
    result.map(Some)
}

/// Separate sockets share the explicitly selected runtime directory.
pub fn companion_path(suffix: &str) -> PathBuf {
    companion_at(&socket_path(), suffix)
}
pub fn companion_at(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn test_connect(path: &Path) -> UnixStream {
        connect_with_deadline(path, Instant::now() + SERVER_RESPONSE_TIMEOUT, None, false)
            .unwrap()
            .unwrap()
    }

    fn fill_send_buffer(stream: &mut UnixStream) {
        let fill = [b'z'; 1024];
        for chunk in [fill.as_slice(), &fill[..1]] {
            loop {
                match stream.write(chunk) {
                    Ok(0) => panic!("unexpected zero write while filling socket buffer"),
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("unexpected error while filling socket buffer: {error}"),
                }
            }
        }
    }

    #[test]
    fn long_ui_socket_can_be_published_probed_and_recovered() {
        let path = std::env::temp_dir().join(format!(
            "{}-{}.ui",
            super::super::identity::daemon_id().unwrap(),
            "s".repeat(99)
        ));
        let (listener, cleanup) = bind_socket(path.clone()).unwrap();
        assert!(bind_socket(path.clone()).is_err());
        let _ = test_connect(&path);
        drop(listener);
        let (_replacement, current) = bind_socket(path.clone()).unwrap();
        drop(cleanup);
        let _ = test_connect(&path);
        drop(current);
        assert!(!path.exists());
    }

    #[test]
    fn cleanup_restores_a_replacement_claimed_during_rename() {
        let directory = SocketStage::new(&std::env::temp_dir().join("socket")).unwrap();
        let path = directory.socket();
        let moved = directory.0.join("moved");
        std::fs::write(&moved, b"replacement").unwrap();
        assert!(remove_claimed_socket(&moved, &path, (0, 0)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_handlers_reserve_the_shared_control_allowance_until_reply() {
        let path = std::env::temp_dir().join(format!(
            "gmux-admission-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let _occupied: Vec<_> = (0..63)
            .map(|_| server.admission.acquire().unwrap())
            .collect();
        let client = std::thread::spawn(move || {
            call_at(&path, serde_json::json!({"method":"hello"})).unwrap()
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(server.admission.acquire().is_none());
        request.reply.send(serde_json::json!({"ok":true})).unwrap();
        assert_eq!(client.join().unwrap()["ok"], true);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.admission.acquire().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "Local handler retained admission"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn client_probe_falls_back_only_before_sending_a_request() {
        let path = std::env::temp_dir().join(format!(
            "gmux-client-probe-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let request = serde_json::json!({"method":"new"});
        assert!(call_if_running(&path, &request, None).unwrap().is_none());
        let listener = UnixListener::bind(&path).unwrap();
        // Another test can fork while this listener is open. Shutdown also
        // disables the child's inherited descriptor before it reaches exec.
        assert_eq!(
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) },
            0
        );
        drop(listener);
        assert!(path.exists());
        assert!(call_if_running(&path, &request, None).unwrap().is_none());
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(socket).read_line(&mut line).unwrap();
            assert!(
                deadline::canonical_deadline_prefix_len(&line).is_some(),
                "{line}"
            );
            let mut decoded = gmux_protocol::json::parse(line.as_bytes()).unwrap();
            assert!(
                decoded
                    .as_object_mut()
                    .unwrap()
                    .remove(deadline::DEADLINE_FIELD)
                    .and_then(|value| value.as_u64())
                    .is_some()
            );
            assert_eq!(decoded, request);
            // A crash after accepting a mutation must never resubmit it elsewhere.
        });
        assert!(call_if_running(&path, serde_json::json!({"method":"new"}), None).is_err());
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn canceling_a_client_probe_interrupts_the_reply_without_triggering_offline_fallback() {
        let path = std::env::temp_dir().join(format!(
            "gmux-cancel-probe-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let cancellation = Cancellation::default();
        let calls = cancellation.clone();
        let control = path.clone();
        let worker = std::thread::spawn(move || {
            call_if_running(
                &control,
                serde_json::json!({"method":"remote-access-get"}),
                Some(&calls),
            )
        });
        let held = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        cancellation.cancel();
        let started = std::time::Instant::now();
        assert_eq!(
            worker.join().unwrap().unwrap_err().to_string(),
            "Request canceled"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(held);
        drop(server);
        assert!(
            call_if_running(
                &path,
                serde_json::json!({"method":"remote-access-get"}),
                Some(&cancellation)
            )
            .is_err()
        );
    }

    #[test]
    fn dropping_a_server_releases_its_listener_and_allows_restarting() {
        let path = std::env::temp_dir().join(format!(
            "gmux-server-lifecycle-test-{}.sock",
            std::process::id()
        ));
        let wake = Wake::new().unwrap();
        let retained_wake = Arc::downgrade(&wake.0);
        let server = Server::start_at(path.clone(), wake).unwrap();
        assert!(retained_wake.upgrade().is_some());
        drop(server);
        assert!(retained_wake.upgrade().is_none());
        assert!(!path.exists());

        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let client = std::thread::spawn(move || {
            call_at(&path, serde_json::json!({"method": "hello"})).unwrap()
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(request.body["method"], "hello");
        request.reply.send(serde_json::json!({"ok": true})).unwrap();
        assert_eq!(client.join().unwrap()["ok"], true);
    }

    #[test]
    fn full_listen_backlog_bounds_connect_and_supports_cancellation() {
        for long in [false, true] {
            let path = if long {
                std::env::temp_dir().join(format!(
                    "{}-{}.ui",
                    crate::unix::identity::daemon_id().unwrap(),
                    "b".repeat(99)
                ))
            } else {
                std::env::temp_dir().join(format!(
                    "gmux-backlog-{}.sock",
                    crate::unix::identity::daemon_id().unwrap()
                ))
            };
            let target = {
                let socket =
                    socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
                        .unwrap();
                let bind = SocketStage::new(&path).unwrap();
                let dir = std::fs::File::open(&bind.0).unwrap();
                let staged = bind.socket();
                socket
                    .bind(
                        &socket2::SockAddr::unix(format!(
                            "/proc/self/fd/{}/socket",
                            dir.as_raw_fd()
                        ))
                        .unwrap(),
                    )
                    .unwrap();
                socket.listen(0).unwrap();
                publish(&staged, &path).unwrap();
                socket
            };
            let _blocker = test_connect(&path);
            assert!(connect_unix_attempt(&path).unwrap().is_none());

            // Short deadline times out instead of blocking or reporting Ok(None).
            let start = Instant::now();
            let err = connect_with_deadline(
                &path,
                Instant::now() + Duration::from_millis(120),
                None,
                true,
            )
            .unwrap_err();
            assert!(start.elapsed() < Duration::from_secs(2));
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::NotStarted
            );

            // Cancellation wakes the backlog retry loop promptly.
            let cancellation = Cancellation::default();
            let cancel_copy = cancellation.clone();
            let path_copy = path.clone();
            let waiter = std::thread::spawn(move || {
                connect_with_deadline(
                    &path_copy,
                    Instant::now() + Duration::from_secs(5),
                    Some(&cancel_copy),
                    true,
                )
            });
            std::thread::sleep(Duration::from_millis(30));
            let cancel_at = Instant::now();
            cancellation.cancel();
            assert_eq!(
                waiter.join().unwrap().unwrap_err().to_string(),
                "Request canceled"
            );
            assert!(cancel_at.elapsed() < Duration::from_secs(1));

            // Accepting the blocker unblocks a waiting caller cleanly.
            let path_copy = path.clone();
            let waiter = std::thread::spawn(move || {
                connect_with_deadline(
                    &path_copy,
                    Instant::now() + Duration::from_secs(2),
                    None,
                    true,
                )
            });
            std::thread::sleep(Duration::from_millis(30));
            let _accepted_blocker = target.accept().unwrap();
            assert!(waiter.join().unwrap().unwrap().is_some());
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn deadline_bounded_read_handles_partial_chunks_limits_and_eof() {
        // Multi-chunk partial reads assemble into the exact framed reply.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        peer.write_all(b"hel").unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            peer.write_all(b"lo\n").unwrap();
        });
        assert_eq!(
            read_reply_with_deadline(
                &mut client,
                64,
                Instant::now() + Duration::from_secs(2),
                None
            )
            .unwrap(),
            b"hello\n"
        );
        writer.join().unwrap();

        // Each chunk gap stays below the 180 ms absolute deadline, so a per-read
        // timeout would succeed while the absolute deadline must time out.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(180);
        let writer = std::thread::spawn(move || {
            for chunk in [b"a".as_slice(), b"b", b"c", b"d", b"e", b"\n"] {
                if peer.write_all(chunk).is_err() {
                    break;
                }
                if !chunk.ends_with(b"\n") {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
        });
        let err = read_reply_with_deadline(&mut client, 64, deadline, None).unwrap_err();
        drop(client);
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );
        writer.join().unwrap();

        // Exact limit ending in newline succeeds; limit + 1 and unterminated data fail.
        let mut exact = vec![b'a'; 1023];
        exact.push(b'\n');
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        peer.write_all(&exact).unwrap();
        assert_eq!(
            read_reply_with_deadline(
                &mut client,
                1024,
                Instant::now() + Duration::from_secs(1),
                None
            )
            .unwrap(),
            exact
        );

        let mut exact_over = vec![b'a'; 1024];
        exact_over.push(b'\n');
        for oversized in [exact_over, vec![b'a'; 1025]] {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            peer.write_all(&oversized).unwrap();
            let err = read_reply_with_deadline(
                &mut client,
                1024,
                Instant::now() + Duration::from_secs(1),
                None,
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "Invalid or oversized reply");
        }

        // Clean and truncated EOF both report an unknown disconnect with guidance.
        for (partial, detail) in [
            (None, "before receiving a reply"),
            (
                Some(b"{\"partial\":".as_slice()),
                "before completing the reply",
            ),
        ] {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            if let Some(bytes) = partial {
                peer.write_all(bytes).unwrap();
            }
            drop(peer);
            let err = read_reply_with_deadline(
                &mut client,
                1024,
                Instant::now() + Duration::from_secs(1),
                None,
            )
            .unwrap_err();
            let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
            assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
            assert!(timeout.message.contains(detail));
            assert!(timeout.message.contains("check state before retrying"));
        }
    }

    #[test]
    fn receipts_reach_only_clients_that_send_deadlines_and_identify_lost_replies() {
        let path = std::env::temp_dir().join(format!(
            "gmux-receipt-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let ids = CommittedCreation {
            daemon: crate::unix::identity::daemon_id().unwrap(),
            tab: 3,
            pane: 4,
        };
        let request = serde_json::json!({"method": "new"});
        let deadline = Instant::now() + Duration::from_secs(5);
        for (deadline, expected) in [(None, 1), (Some(deadline), 2)] {
            let mut stream = test_connect(&path);
            stream.set_nonblocking(false).unwrap();
            stream
                .write_all(&encode_request(&request, deadline).unwrap())
                .unwrap();
            let pending = server
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(pending.state.begin());
            pending.state.record_started(ids);
            pending.reply.send(serde_json::json!({"tab": 3})).unwrap();
            let lines: Vec<_> = BufReader::new(stream).lines().map(Result::unwrap).collect();
            assert_eq!(lines.len(), expected, "{lines:?}");
            assert_eq!(lines.last().unwrap(), r#"{"tab":3}"#);
        }

        // The daemon commits the tab, then stops responding.
        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        daemon.write_all(&receipt_line(ids)).unwrap();
        for closed in [false, true] {
            if closed {
                daemon.write_all(&receipt_line(ids)).unwrap();
                daemon.shutdown(std::net::Shutdown::Both).unwrap();
            }
            let deadline = Instant::now() + Duration::from_millis(30);
            let error = read_reply_with_deadline(&mut client, 1024, deadline, None).unwrap_err();
            let error = error.downcast_ref::<RequestTimeout>().unwrap();
            assert_eq!(error.outcome, TimeoutOutcome::Started);
            assert_eq!(error.created, Some(ids));
        }
    }

    #[test]
    fn deadline_bounded_write_handles_backpressure_disconnects_and_cancellation() {
        // Fill the send buffer, then slowly drain less than the payload across the deadline.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        fill_send_buffer(&mut client);
        let deadline = Instant::now() + Duration::from_millis(180);
        let drainer = std::thread::spawn(move || {
            use std::io::Read;
            let mut chunk = [0u8; 1024];
            for _ in 0..4 {
                std::thread::sleep(Duration::from_millis(60));
                if peer.read(&mut chunk).unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        let payload = vec![b'x'; 16 * 1024];
        let err = write_all_with_deadline(&mut client, &payload, deadline, None).unwrap_err();
        drop(client);
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );
        drainer.join().unwrap();

        // Writing to a closed peer surfaces an unknown disconnect with guidance.
        let (mut client, peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        drop(peer);
        let err = write_all_with_deadline(
            &mut client,
            b"hello\n",
            Instant::now() + Duration::from_secs(1),
            None,
        )
        .unwrap_err();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
        assert!(timeout.message.contains("connection broke"));

        // Cancellation interrupts a blocked write promptly.
        let (mut client, _peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        fill_send_buffer(&mut client);
        let cancellation = Cancellation::default();
        let _active = cancellation.register(&client).unwrap();
        let cancel_copy = cancellation.clone();
        let waiter = std::thread::spawn(move || {
            write_all_with_deadline(
                &mut client,
                b"blocked\n",
                Instant::now() + Duration::from_secs(5),
                Some(&cancel_copy),
            )
        });
        std::thread::sleep(Duration::from_millis(30));
        let cancel_at = Instant::now();
        cancellation.cancel();
        assert_eq!(
            waiter.join().unwrap().unwrap_err().to_string(),
            "Request canceled"
        );
        assert!(cancel_at.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn wake_coalesces_notifications_and_rearms_after_drain() {
        let wake = Wake::new().unwrap();
        let mut fd = libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = |fd: &mut libc::pollfd| unsafe { libc::poll(fd, 1, 0) };
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
        let writer = wake.clone();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                writer.notify();
            }
        })
        .join()
        .unwrap();
        assert_eq!(ready(&mut fd), 1);
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
        wake.notify();
        assert_eq!(ready(&mut fd), 1);
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
    }

    #[test]
    fn call_at_preserves_disconnect_and_structured_timeout_outcomes() {
        let path = std::env::temp_dir().join(format!(
            "gmux-timeout-outcome-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let ids = CommittedCreation {
            daemon: gmux_protocol::model::DaemonId::from_bytes([0x12; 16]),
            tab: 3,
            pane: 9,
        };
        let server = std::thread::spawn(move || {
            let (disconnected, _) = listener.accept().unwrap();
            drop(disconnected);

            let (mut reply_peer, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&reply_peer).read_line(&mut line).unwrap();
            let payload = error_response(&RequestTimeout::started(Some(ids)).into());
            writeln!(reply_peer, "{payload}").unwrap();
        });

        let disconnect = call_at(&path, serde_json::json!({"method": "new"})).unwrap_err();
        let disconnect = disconnect.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(disconnect.outcome, TimeoutOutcome::Unknown);
        assert_eq!(disconnect.created, None);
        assert!(disconnect.message.contains("connection "));
        assert!(disconnect.message.contains("check state before retrying"));

        let structured = call_at(&path, serde_json::json!({"method": "new"})).unwrap_err();
        let structured = structured.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(structured.outcome, TimeoutOutcome::Started);
        assert_eq!(structured.created, Some(ids));

        server.join().unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pending_request_expires_and_wakes_on_start_timeout() {
        let (_tx, rx) = mpsc::sync_channel::<Value>(1);
        let wake = Wake::new().unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_millis(30));
        let reply = wait_for_reply(
            &rx,
            &state,
            state.deadline() + Duration::from_secs(1),
            &wake,
        );
        assert_eq!(reply["outcome"], "not_started");
        assert!(state.is_expired());
        assert!(state.is_expired_phase());
        assert!(!state.begin());
        let mut pfd = libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 1);
        wake.drain();

        let (tx, rx) = mpsc::sync_channel::<Value>(1);
        drop(tx);
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(1));
        let reply = wait_for_reply(&rx, &state, state.deadline(), &wake);
        assert_eq!(reply["outcome"], "not_started");
        assert!(state.is_expired_phase());
    }

    #[test]
    fn claimed_request_finishes_within_completion_cap_and_reports_started_ids() {
        let (tx, rx) = mpsc::sync_channel(1);
        let wake = Wake::new().unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_millis(40));
        assert!(state.begin());
        let completion = state.deadline() + Duration::from_secs(1);
        let responder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(70));
            tx.send(serde_json::json!({"ok": true})).unwrap();
        });
        let reply = wait_for_reply(&rx, &state, completion, &wake);
        responder.join().unwrap();
        assert_eq!(reply, serde_json::json!({"ok": true}));

        let (_tx, rx) = mpsc::sync_channel::<Value>(1);
        let state = RequestState::with_deadline(Instant::now() + Duration::from_millis(30));
        assert!(state.begin());
        let ids = CommittedCreation {
            daemon: crate::unix::identity::daemon_id().unwrap(),
            tab: 3,
            pane: 9,
        };
        state.record_started(ids);
        let completion = state.deadline() + Duration::from_millis(30);
        let reply = wait_for_reply(&rx, &state, completion, &wake);
        assert!(Instant::now() >= completion);
        assert!(!state.is_expired());
        assert_eq!(reply["outcome"], "started");
        assert_eq!(reply["daemon"], serde_json::json!(ids.daemon));
        assert_eq!(reply["tab"], 3);
        assert_eq!(reply["pane"], 9);
    }

    #[test]
    fn forwarded_request_reports_ambiguous_or_started_outcome() {
        let (_tx, rx) = mpsc::sync_channel::<Value>(1);
        let wake = Wake::new().unwrap();
        let forwarded = RequestState::with_deadline(Instant::now() + Duration::from_millis(30));
        assert!(forwarded.mark_forwarded());
        assert!(!forwarded.cancel_if_pending());
        assert!(!forwarded.begin());
        let far_completion = forwarded.deadline() + Duration::from_secs(2);
        let reply = wait_for_reply(&rx, &forwarded, far_completion, &wake);
        assert!(Instant::now() < far_completion);
        assert_eq!(reply["outcome"], "unknown");

        let ids = CommittedCreation {
            daemon: crate::unix::identity::daemon_id().unwrap(),
            tab: 7,
            pane: 8,
        };
        forwarded.record_started(ids);
        // The receipt lets the caller wait for the reply until the completion cap.
        let completion = Instant::now() + Duration::from_millis(30);
        let reply = wait_for_reply(&rx, &forwarded, completion, &wake);
        assert!(Instant::now() >= completion);
        assert_eq!(reply["outcome"], "started");
        assert_eq!(reply["daemon"], serde_json::json!(ids.daemon));
        assert_eq!(reply["tab"], 7);
        assert_eq!(reply["pane"], 8);

        let acked = RequestState::with_deadline(Instant::now() + Duration::from_millis(30));
        assert!(acked.mark_forwarded());
        acked.mark_forwarded_started(Some("save failed"));
        assert!(acked.is_started());
        let completion = acked.deadline() + Duration::from_millis(30);
        let reply = wait_for_reply(&rx, &acked, completion, &wake);
        assert!(Instant::now() >= completion);
        assert_eq!(reply["outcome"], "started");
        assert!(reply["error"].as_str().unwrap().contains("save failed"));

        let pending = RequestState::with_deadline(Instant::now() + Duration::from_secs(1));
        pending.mark_forwarded_started(None);
        assert!(!pending.is_started());
        assert!(pending.cancel_if_pending());
        pending.mark_forwarded_started(None);
        assert!(pending.is_expired_phase());
    }

    fn peer_of(server: &Arc<UnixStream>) -> Peer {
        Peer {
            stream: Arc::downgrade(server),
            receipts: false,
        }
    }

    #[test]
    fn peer_close_cancels_unclaimed_request_while_allowing_shut_wr() {
        let (server, peer) = UnixStream::pair().unwrap();
        let server = Arc::new(server);
        let state =
            RequestState::with_peer(Instant::now() + Duration::from_secs(1), peer_of(&server));
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!state.peer_disconnected());
        assert!(state.begin());

        let (server, peer) = UnixStream::pair().unwrap();
        let server = Arc::new(server);
        let state =
            RequestState::with_peer(Instant::now() + Duration::from_secs(1), peer_of(&server));
        drop(peer);
        assert!(state.peer_disconnected());
        assert!(!state.begin());
        assert!(state.is_expired_phase());

        let (server, _peer) = UnixStream::pair().unwrap();
        let server = Arc::new(server);
        let state =
            RequestState::with_peer(Instant::now() + Duration::from_secs(1), peer_of(&server));
        drop(server);
        assert!(state.peer_disconnected());
        assert!(!state.begin());
        assert!(state.is_expired_phase());
    }

    #[test]
    fn server_rejects_expired_invalid_and_oversized_requests_and_strips_deadline() {
        let path = std::env::temp_dir().join(format!(
            "gmux-deadline-meta-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let send_raw = |line: String| -> Value {
            let mut stream = test_connect(&path);
            stream.set_nonblocking(false).unwrap();
            stream.write_all(line.as_bytes()).unwrap();
            let mut reply = String::new();
            BufReader::new(&stream).read_line(&mut reply).unwrap();
            gmux_protocol::json::parse(reply.as_bytes()).unwrap()
        };

        let expired = send_raw("{\"_gmux_deadline_ns\":0,\"method\":\"new\"}\n".into());
        assert_eq!(expired["outcome"], "not_started");
        let invalid = send_raw("{\"_gmux_deadline_ns\":\"bad\",\"method\":\"new\"}\n".into());
        assert_eq!(invalid["error"], "Invalid request deadline");
        let stalled = send_raw("{\"method\":\"new\"".into());
        assert_eq!(stalled["outcome"], "not_started");

        let max_body = format!(
            r#"{{"p":"{}"}}"#,
            "x".repeat(deadline::MAX_REQUEST_BYTES - r#"{"p":""}"#.len() - 1)
        );
        let max_over_body = format!(
            r#"{{"p":"{}"}}"#,
            "x".repeat(deadline::MAX_REQUEST_BYTES - r#"{"p":""}"#.len())
        );
        let too_big = send_raw(format!(
            "{{\"_gmux_deadline_ns\":{},{}}}\n",
            u64::MAX,
            &max_over_body[1..max_over_body.len() - 1]
        ));
        assert_eq!(too_big["error"], "Request is too large");
        assert!(server.receiver.try_recv().is_err());

        let exact_line = format!(
            "{{\"_gmux_deadline_ns\":{},{}}}\n",
            u64::MAX,
            &max_body[1..max_body.len() - 1]
        );
        assert_eq!(
            exact_line.len(),
            deadline::MAX_REQUEST_BYTES + deadline::MAX_DEADLINE_PREFIX_BYTES
        );
        let client_path = path.clone();
        let client = std::thread::spawn(move || {
            let mut stream = test_connect(&client_path);
            stream.set_nonblocking(false).unwrap();
            stream.write_all(exact_line.as_bytes()).unwrap();
            let mut reply = String::new();
            BufReader::new(&stream).read_line(&mut reply).unwrap();
            gmux_protocol::json::parse(reply.as_bytes()).unwrap()
        });
        let received = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(received.body.get(deadline::DEADLINE_FIELD).is_none());
        assert!(
            received
                .state
                .deadline()
                .saturating_duration_since(Instant::now())
                <= SERVER_RESPONSE_TIMEOUT
        );
        received
            .reply
            .send(serde_json::json!({"ok": true}))
            .unwrap();
        assert_eq!(client.join().unwrap()["ok"], true);
    }
}
