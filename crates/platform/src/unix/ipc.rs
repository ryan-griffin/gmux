use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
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

pub struct Request {
    pub body: Value,
    pub reply: mpsc::SyncSender<Value>,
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
                    let response =
                        if BufReader::new(&stream)
                            .take(1_048_577)
                            .read_line(&mut line)
                            .is_err()
                        {
                            serde_json::json!({"error": "Could not read request"})
                        } else if line.len() > 1_048_576 {
                            serde_json::json!({"error": "Request is too large"})
                        } else if let Ok(body) = gmux_protocol::json::parse(line.as_bytes()) {
                            let (reply, response) = mpsc::sync_channel(1);
                            if sender.try_send(Request { body, reply }).is_err() {
                                serde_json::json!({"error": "Request queue is full"})
                            } else {
                                wake.notify();
                                response.recv_timeout(SERVER_RESPONSE_TIMEOUT).unwrap_or_else(
                                |_| serde_json::json!({"error": "Application did not respond"}),
                            )
                            }
                        } else {
                            serde_json::json!({"error": "Invalid JSON request"})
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
    if let Some(cancellation) = cancellation {
        cancellation.check()?;
    }
    let stream = match connect(path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            if let Some(cancellation) = cancellation {
                cancellation.check()?;
            }
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    call_on(stream, request, cancellation).map(Some)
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
    call_on(stream, request, cancellation)
}
fn call_on(
    mut stream: UnixStream,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Value> {
    let _active = cancellation
        .map(|cancellation| cancellation.register(&stream))
        .transpose()?;
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    let result = (|| {
        serde_json::to_writer(&mut stream, &request)?;
        stream.write_all(b"\n")?;
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response)?;
        let value = gmux_protocol::json::parse(response.as_bytes())?;
        if let Some(error) = value.get("error") {
            anyhow::bail!("{}", error.as_str().unwrap_or("Request failed"));
        }
        Ok(value)
    })();
    if let Some(cancellation) = cancellation {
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
