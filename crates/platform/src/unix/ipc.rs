use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

// Leave time for durable execution saves and GTK organization updates.
const SERVER_RESPONSE_TIMEOUT: Duration = gmux_protocol::network::CONTROL_TIMEOUT
    .saturating_add(gmux_protocol::network::TIMEOUT)
    .saturating_add(gmux_protocol::network::TIMEOUT);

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

const REQUEST_PENDING: u8 = 0;
const REQUEST_STARTED: u8 = 1;
const REQUEST_EXPIRED: u8 = 2;
const MAX_REQUEST_BYTES: usize = 1_048_576;
const DEADLINE_FIELD: &str = "_gmux_deadline_ns";
const DEADLINE_PREFIX: &str = "{\"_gmux_deadline_ns\":";
// Extra bytes allowed solely for the canonical `"_gmux_deadline_ns":<u64>,` prefix.
// The leading `{` is already counted in MAX_REQUEST_BYTES.
const MAX_DEADLINE_PREFIX_BYTES: usize = DEADLINE_PREFIX.len() - 1 + 20 + 1;

/// Cancellation and deadline context shared across local Unix and client IPC calls.
#[derive(Clone, Default)]
pub struct RequestContext {
    pub cancellation: Option<Cancellation>,
    pub state: Option<RequestState>,
}

impl RequestContext {
    pub fn from_cancellation(cancellation: Option<&Cancellation>) -> Self {
        Self {
            cancellation: cancellation.cloned(),
            state: None,
        }
    }

    pub fn check(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        if let Some(state) = &self.state {
            anyhow::ensure!(!state.is_expired(), "Application did not respond");
        }
        Ok(())
    }

    /// Mark a non-forwarded request as started unless cancelled or expired.
    pub fn begin(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        if let Some(state) = &self.state {
            anyhow::ensure!(state.begin(), "Application did not respond");
        }
        Ok(())
    }

    pub fn without_state(&self) -> Self {
        Self {
            cancellation: self.cancellation.clone(),
            state: None,
        }
    }
}

/// Coordinates timeout expiry between the IPC server thread and a handler
/// before work begins. Once [`Self::begin`] succeeds, timeout expiry no longer
/// cancels the in-progress work. Forwarded requests can deliver a reply
/// until the server's own response deadline.
#[derive(Clone)]
pub struct RequestState(Arc<RequestStateInner>);

struct RequestStateInner {
    phase: AtomicU8,
    deadline: Instant,
}

impl RequestState {
    pub fn with_deadline(deadline: Instant) -> Self {
        Self(Arc::new(RequestStateInner {
            phase: AtomicU8::new(REQUEST_PENDING),
            deadline,
        }))
    }

    pub fn deadline(&self) -> Instant {
        self.0.deadline
    }

    pub fn is_expired(&self) -> bool {
        match self.0.phase.load(Ordering::Acquire) {
            REQUEST_EXPIRED => true,
            REQUEST_STARTED => false,
            _ => Instant::now() >= self.0.deadline,
        }
    }

    /// Mark a pending request as started unless it has already expired.
    pub fn begin(&self) -> bool {
        match self.0.phase.load(Ordering::Acquire) {
            REQUEST_STARTED => return true,
            REQUEST_EXPIRED => return false,
            _ => {}
        }
        if Instant::now() >= self.0.deadline {
            self.cancel_if_pending();
            return false;
        }
        match self.0.phase.compare_exchange(
            REQUEST_PENDING,
            REQUEST_STARTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(current) => current == REQUEST_STARTED,
        }
    }

    fn is_started(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_STARTED
    }

    fn remaining(&self) -> Duration {
        self.0.deadline.saturating_duration_since(Instant::now())
    }

    /// Returns true if cancellation won the race with the handler.
    pub fn cancel_if_pending(&self) -> bool {
        self.0
            .phase
            .compare_exchange(
                REQUEST_PENDING,
                REQUEST_EXPIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

fn monotonic_now_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|ns| ns.checked_add(time.tv_nsec as u64))
}

/// Encode a local Unix IPC request line, carrying the caller's remaining
/// monotonic deadline so forwarded requests cannot reset the daemon timeout.
pub fn encode_request(
    body: &impl serde::Serialize,
    state: Option<&RequestState>,
) -> anyhow::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct Forwarded<'a, T> {
        _gmux_deadline_ns: u64,
        #[serde(flatten)]
        body: &'a T,
    }
    let mut bytes = if let Some(state) = state {
        // Sample in this order so scheduling and serialization can only shorten the deadline.
        let now =
            monotonic_now_ns().ok_or_else(|| anyhow::anyhow!("Monotonic clock unavailable"))?;
        let remaining = state.remaining();
        anyhow::ensure!(
            !remaining.is_zero() && !state.is_expired(),
            "Application did not respond"
        );
        let deadline = now
            .checked_add(u64::try_from(remaining.as_nanos())?)
            .ok_or_else(|| anyhow::anyhow!("Invalid request deadline"))?;
        serde_json::to_vec(&Forwarded {
            _gmux_deadline_ns: deadline,
            body,
        })?
    } else {
        serde_json::to_vec(body)?
    };
    bytes.push(b'\n');
    Ok(bytes)
}

fn canonical_deadline_prefix_len(line: &str) -> Option<usize> {
    let rest = line.strip_prefix(DEADLINE_PREFIX)?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 20 {
        return None;
    }
    let (digits, after_digits) = rest.split_at(digits_len);
    if digits_len > 1 && digits.starts_with('0') {
        return None;
    }
    if after_digits.starts_with(',') {
        Some(DEADLINE_PREFIX.len() - 1 + digits_len + 1)
    } else if after_digits.starts_with('}') {
        Some(DEADLINE_PREFIX.len() - 1 + digits_len)
    } else {
        None
    }
}

fn parse_request_line(
    line: &str,
    max_timeout: Duration,
) -> Result<Option<(Value, Instant, Instant)>, &'static str> {
    let metadata_bytes = canonical_deadline_prefix_len(line).unwrap_or(0);
    if line.len() - metadata_bytes > MAX_REQUEST_BYTES {
        return Err("Request is too large");
    }
    let mut body =
        gmux_protocol::json::parse(line.as_bytes()).map_err(|_| "Invalid JSON request")?;
    let deadlines = extract_deadline(&mut body, max_timeout)?;
    Ok(deadlines.map(|(start, completion)| (body, start, completion)))
}

fn extract_deadline(
    body: &mut Value,
    max_timeout: Duration,
) -> Result<Option<(Instant, Instant)>, &'static str> {
    let now = Instant::now();
    let completion_deadline = now + max_timeout;
    let Some(value) = body
        .as_object_mut()
        .and_then(|object| object.remove(DEADLINE_FIELD))
    else {
        return Ok(Some((completion_deadline, completion_deadline)));
    };
    let Some(target_ns) = value.as_u64() else {
        return Err("Invalid request deadline");
    };
    let now_ns = monotonic_now_ns().ok_or("Monotonic clock unavailable")?;
    let remaining = Duration::from_nanos(target_ns.saturating_sub(now_ns));
    if remaining.is_zero() {
        return Ok(None);
    }
    Ok(Some((
        now + remaining.min(max_timeout),
        completion_deadline,
    )))
}

fn wait_for_reply(
    response: &mpsc::Receiver<Value>,
    state: &RequestState,
    completion_deadline: Instant,
    wake: &Wake,
) -> Value {
    let result = match response.recv_timeout(state.remaining()) {
        Err(mpsc::RecvTimeoutError::Timeout) if state.cancel_if_pending() => {
            wake.notify();
            Err(mpsc::RecvTimeoutError::Timeout)
        }
        Err(mpsc::RecvTimeoutError::Timeout)
            if state.is_started() && completion_deadline > state.deadline() =>
        {
            response.recv_timeout(completion_deadline.saturating_duration_since(Instant::now()))
        }
        result => result,
    };
    result.unwrap_or_else(|_| serde_json::json!({"error": "Application did not respond"}))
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

fn connect(path: &Path) -> std::io::Result<UnixStream> {
    UnixStream::connect(connect_path(path)?.as_path())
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
        Self::start_at_with_timeout(path, wake, SERVER_RESPONSE_TIMEOUT)
    }

    fn start_at_with_timeout(path: PathBuf, wake: Wake, timeout: Duration) -> anyhow::Result<Self> {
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
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    Err(_) => break,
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
                    let mut line = String::new();
                    use std::io::Read;
                    let response = if BufReader::new(&stream)
                        .take((MAX_REQUEST_BYTES + MAX_DEADLINE_PREFIX_BYTES + 1) as u64)
                        .read_line(&mut line)
                        .is_err()
                    {
                        serde_json::json!({"error": "Could not read request"})
                    } else {
                        match parse_request_line(&line, timeout) {
                            Err(error) => serde_json::json!({"error": error}),
                            Ok(None) => serde_json::json!({"error": "Application did not respond"}),
                            Ok(Some((body, start_deadline, completion_deadline))) => {
                                let (reply, response) = mpsc::sync_channel(1);
                                let state = RequestState::with_deadline(start_deadline);
                                if sender
                                    .try_send(Request {
                                        body,
                                        reply,
                                        state: state.clone(),
                                    })
                                    .is_err()
                                {
                                    serde_json::json!({"error": "Request queue is full"})
                                } else {
                                    wake.notify();
                                    wait_for_reply(&response, &state, completion_deadline, &wake)
                                }
                            }
                        }
                    };
                    let _ = writeln!(stream, "{response}");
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
    call_if_running_with_context(
        path,
        request,
        &RequestContext::from_cancellation(cancellation),
    )
}
pub fn call_if_running_with_context(
    path: &Path,
    request: impl serde::Serialize,
    context: &RequestContext,
) -> anyhow::Result<Option<Value>> {
    context.check()?;
    let stream = match connect(path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            context.check()?;
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    call_on(stream, request, context).map(Some)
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
    if let Some(cancellation) = cancellation {
        cancellation.check()?;
    }
    let stream = connect(path).map_err(|e| {
        anyhow::anyhow!(
            "Cannot connect to gmux at {}: {e}. Run gmux serve first.",
            path.display()
        )
    })?;
    call_on(
        stream,
        request,
        &RequestContext::from_cancellation(cancellation),
    )
}
fn call_on(
    mut stream: UnixStream,
    request: impl serde::Serialize,
    context: &RequestContext,
) -> anyhow::Result<Value> {
    let _active = context
        .cancellation
        .as_ref()
        .map(|cancellation| cancellation.register(&stream))
        .transpose()?;
    let write_timeout = if let Some(state) = &context.state {
        let remaining = state.remaining();
        anyhow::ensure!(
            !remaining.is_zero() && !state.is_expired(),
            "Application did not respond"
        );
        remaining.min(REQUEST_TIMEOUT)
    } else {
        REQUEST_TIMEOUT
    };
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.set_write_timeout(Some(write_timeout))?;
    let result = (|| {
        let bytes = encode_request(&request, context.state.as_ref())?;
        stream.write_all(&bytes)?;
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response)?;
        let value = gmux_protocol::json::parse(response.as_bytes())?;
        if let Some(error) = value.get("error") {
            anyhow::bail!("{}", error.as_str().unwrap_or("Request failed"));
        }
        Ok(value)
    })();
    if let Some(cancellation) = &context.cancellation {
        cancellation.check()?;
    }
    result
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

    #[test]
    fn long_ui_socket_can_be_published_probed_and_recovered() {
        let path = std::env::temp_dir().join(format!(
            "{}-{}.ui",
            super::super::identity::daemon_id().unwrap(),
            "s".repeat(99)
        ));
        let (listener, cleanup) = bind_socket(path.clone()).unwrap();
        assert!(bind_socket(path.clone()).is_err());
        connect(&path).unwrap();
        drop(listener);
        let (_replacement, current) = bind_socket(path.clone()).unwrap();
        drop(cleanup);
        connect(&path).unwrap();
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
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), request);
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
    fn timed_out_pending_request_expires_and_wakes_without_cancelling_started_work() {
        let path = std::env::temp_dir().join(format!(
            "gmux-expiry-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let wake = Wake::new().unwrap();
        let server =
            Server::start_at_with_timeout(path.clone(), wake.clone(), Duration::from_secs(4))
                .unwrap();

        wake.drain();
        let client = std::thread::spawn(move || {
            call_if_running_with_context(
                &path,
                serde_json::json!({"method": "new"}),
                &RequestContext {
                    cancellation: None,
                    state: Some(RequestState::with_deadline(
                        Instant::now() + Duration::from_millis(250),
                    )),
                },
            )
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let before = Instant::now();
        let error = client.join().unwrap().unwrap_err().to_string();
        assert!(before.elapsed() < Duration::from_secs(2));
        assert_eq!(error, "Application did not respond");
        assert!(request.state.is_expired());
        assert!(!request.state.begin());
        // eventfd sums both notifications (request arrival + timeout expiry) even if coalesced.
        let mut count = 0u64;
        assert_eq!(
            unsafe { libc::read(wake.as_raw_fd(), (&mut count as *mut u64).cast(), 8) },
            8
        );
        assert_eq!(count, 2);

        let started = RequestState::with_deadline(Instant::now() + SERVER_RESPONSE_TIMEOUT);
        assert!(started.begin());
        assert!(!started.cancel_if_pending());
        assert!(!started.is_expired());

        let expired = RequestState::with_deadline(Instant::now());
        assert!(!expired.begin());
        assert!(expired.is_expired());
    }

    #[test]
    fn forwarded_deadlines_can_only_shorten_the_server_timeout() {
        let original = RequestState::with_deadline(Instant::now() + Duration::from_secs(10));
        let body = serde_json::json!({"method": "hello"});
        let bytes = encode_request(&body, Some(&original)).unwrap();
        let mut forwarded = gmux_protocol::json::parse(&bytes).unwrap();
        let (deadline, completion) = extract_deadline(&mut forwarded, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(forwarded, body);
        assert!(deadline <= original.deadline());
        assert!(deadline > Instant::now());
        assert!(completion > deadline);

        let mut expired = serde_json::json!({DEADLINE_FIELD: 0});
        assert_eq!(
            extract_deadline(&mut expired, SERVER_RESPONSE_TIMEOUT),
            Ok(None)
        );
        let mut invalid = serde_json::json!({DEADLINE_FIELD: "invalid"});
        assert!(extract_deadline(&mut invalid, SERVER_RESPONSE_TIMEOUT).is_err());

        let mut oversized = serde_json::json!({DEADLINE_FIELD: u64::MAX});
        let before = Instant::now();
        let (clamped, completion) = extract_deadline(&mut oversized, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(clamped >= before + SERVER_RESPONSE_TIMEOUT);
        assert!(clamped <= Instant::now() + SERVER_RESPONSE_TIMEOUT);
        assert_eq!(clamped, completion);
    }

    #[test]
    fn claimed_request_still_times_out_at_the_completion_deadline() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let wake = Wake::new().unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_millis(50));
        assert!(state.begin());
        let completion = state.deadline() + Duration::from_millis(50);
        let reply = wait_for_reply(&rx, &state, completion, &wake);
        assert_eq!(reply["error"], "Application did not respond");
        assert!(Instant::now() >= completion);
    }

    #[test]
    fn request_size_limit_accounts_separately_for_the_canonical_deadline_prefix() {
        let send_with_len = |target: usize| {
            let overhead =
                r#"{"method":"send","pane":2,"text":"","paste":false,"enter":false}"#.len() + 1;
            serde_json::json!({
                "method": "send",
                "pane": 2,
                "text": "x".repeat(target - overhead),
                "paste": false,
                "enter": false,
            })
        };
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(10));

        // Exact 1 MiB public payload succeeds both directly and when forwarded with a deadline.
        let max_body = send_with_len(MAX_REQUEST_BYTES);
        let plain = String::from_utf8(encode_request(&max_body, None).unwrap()).unwrap();
        assert_eq!(plain.len(), MAX_REQUEST_BYTES);
        let (parsed, _, _) = parse_request_line(&plain, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed["text"].as_str().unwrap().len(),
            max_body["text"].as_str().unwrap().len()
        );

        let forwarded =
            String::from_utf8(encode_request(&max_body, Some(&state)).unwrap()).unwrap();
        assert!(forwarded.len() > MAX_REQUEST_BYTES);
        let (parsed, deadline, _) = parse_request_line(&forwarded, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(parsed.get(DEADLINE_FIELD).is_none());
        assert_eq!(
            parsed["text"].as_str().unwrap().len(),
            max_body["text"].as_str().unwrap().len()
        );
        assert!(deadline <= state.deadline());

        // 1 MiB + 1 public payload fails both directly and when forwarded with a deadline.
        let over_body = send_with_len(MAX_REQUEST_BYTES + 1);
        let over_plain = String::from_utf8(encode_request(&over_body, None).unwrap()).unwrap();
        assert_eq!(over_plain.len(), MAX_REQUEST_BYTES + 1);
        assert_eq!(
            parse_request_line(&over_plain, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let over_forwarded =
            String::from_utf8(encode_request(&over_body, Some(&state)).unwrap()).unwrap();
        assert_eq!(
            parse_request_line(&over_forwarded, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );

        // Duplicate deadline keys and non-canonical prefixes cannot bypass limits or uniqueness.
        let duplicate =
            format!("{DEADLINE_PREFIX}100,\"_gmux_deadline_ns\":200,\"method\":\"hello\"}}\n");
        assert_eq!(
            parse_request_line(&duplicate, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Invalid JSON request"
        );
        let leading_zero = format!("{DEADLINE_PREFIX}01,{}\n", &plain[1..plain.len() - 1]);
        assert_eq!(
            parse_request_line(&leading_zero, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let too_many_digits = format!(
            "{DEADLINE_PREFIX}111111111111111111111,{}\n",
            &plain[1..plain.len() - 1]
        );
        assert_eq!(
            parse_request_line(&too_many_digits, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let empty = format!("{DEADLINE_PREFIX}100}}\n");
        assert_eq!(
            parse_request_line(&empty, SERVER_RESPONSE_TIMEOUT),
            Ok(None)
        );

        // Exercise Server's socket read bound end-to-end for forwarded 1 MiB and 1 MiB + 1 payloads.
        let path = std::env::temp_dir().join(format!(
            "gmux-size-limit-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let client_path = path.clone();
        let state_copy = state.clone();
        let ok_client = std::thread::spawn(move || {
            call_if_running_with_context(
                &client_path,
                max_body,
                &RequestContext {
                    cancellation: None,
                    state: Some(state_copy),
                },
            )
            .unwrap()
            .unwrap()
        });
        let received = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(received.body.get(DEADLINE_FIELD).is_none());
        received
            .reply
            .send(serde_json::json!({"ok": true}))
            .unwrap();
        assert_eq!(ok_client.join().unwrap()["ok"], true);

        let err = call_if_running_with_context(
            &path,
            over_body,
            &RequestContext {
                cancellation: None,
                state: Some(state),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "Request is too large");
        assert!(server.receiver.try_recv().is_err());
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
}
