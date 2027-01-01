//! Explicit local daemon acquisition and completed shutdown, separate from connecting.
use crate::{ipc::Endpoint, runtime};
use anyhow::Context as _;
use gmux_platform::unix::{
    ipc::{Cancellation, RequestContext},
    storage,
};
use gmux_protocol::{control::DaemonAlreadyRunning, control::InternalRequest, transport};
use std::{
    os::fd::{FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::process::Command;

/// Start this gmux executable in a detached session. Reject an existing
/// daemon and return only after the new process's control handshake succeeds.
pub fn start_daemon() -> anyhow::Result<()> {
    runtime::block_on(async {
        let launcher = runtime::blocking(|| std::env::current_exe().map(Launcher::new)).await?;
        launcher.launch(ExistingDaemon::Reject, None).await
    })
}

/// Attach to local execution, starting the packaged CLI alongside this client if needed.
pub async fn ensure_daemon(cancellation: Option<&Cancellation>) -> anyhow::Result<()> {
    let launcher = runtime::cancellable(
        cancellation,
        runtime::blocking(|| {
            std::env::current_exe()
                .map(|p| Launcher::new(p.with_file_name("gmux")))
                .map_err(Into::into)
        }),
    )
    .await?;
    launcher.launch(ExistingDaemon::Connect, cancellation).await
}

#[derive(PartialEq, Eq)]
enum ExistingDaemon {
    Reject,
    Connect,
}

struct Launcher {
    command: Command,
    endpoint: Endpoint,
    log_directory: PathBuf,
    timeout: Duration,
}
impl Launcher {
    fn new(executable: PathBuf) -> Self {
        let mut command = Command::new(executable);
        command.arg("serve");
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The daemon outlives its launcher, so it must not keep files such
                // as locks that the launcher inherited. The libc crate only wraps
                // this call for glibc.
                if libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            command,
            endpoint: Endpoint::local(),
            log_directory: storage::config_dir(),
            timeout: Duration::from_secs(8),
        }
    }

    async fn launch(
        self,
        existing: ExistingDaemon,
        cancellation: Option<&Cancellation>,
    ) -> anyhow::Result<()> {
        let Self {
            mut command,
            endpoint,
            log_directory,
            timeout,
        } = self;
        let deadline = Instant::now() + timeout;
        let mut child = StartedChild(None);
        let spawn = |command, competing| {
            spawn_daemon(
                command,
                log_directory.clone(),
                cancellation.cloned(),
                competing,
            )
        };
        let result = async {
            if let Some(cancellation) = cancellation {
                cancellation.check()?;
            }
            if existing == ExistingDaemon::Reject {
                (command, child) = spawn(command, false).await?;
            }
            let context = RequestContext::from_cancellation(cancellation);
            let mut competing = false;
            loop {
                if let Some(cancellation) = cancellation {
                    cancellation.check()?;
                }
                let hello = tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline.into()) => {
                        anyhow::bail!("Timed out starting daemon")
                    }
                    status = child.wait() => {
                        let status = status?;
                        child.0.take();
                        if status.code() != Some(i32::from(DaemonAlreadyRunning::EXIT_CODE)) {
                            anyhow::bail!(
                                "Daemon exited with {status}. See daemon.log in {}",
                                log_directory.display()
                            );
                        }
                        if existing == ExistingDaemon::Reject {
                            return Err(DaemonAlreadyRunning.into());
                        }
                        competing = true;
                        continue;
                    }
                    reply = endpoint.call_async(
                        serde_json::to_value(InternalRequest::<u64, u64>::Hello {})?,
                        &context,
                    ) => reply,
                    Err(error) = check_stalled_handshake(&endpoint, &log_directory),
                        if child.0.is_none() => return Err(error),
                };
                if let Ok(value) = hello {
                    if existing == ExistingDaemon::Reject
                        && value["pid"].as_u64()
                            != child.0.as_ref().and_then(|p| p.id()).map(u64::from)
                    {
                        return Err(DaemonAlreadyRunning.into());
                    }
                    anyhow::ensure!(
                        value["version"] == transport::VERSION,
                        "Incompatible gmux daemon. Stop it with gmux stop before upgrading."
                    );
                    let quitting = value["quitting"]
                        .as_bool()
                        .context("Daemon handshake requires a quitting status")?;
                    if !quitting {
                        return Ok(());
                    }
                } else if child.0.is_none() {
                    (command, child) = spawn(command, competing).await?;
                }
                anyhow::ensure!(Instant::now() < deadline, "Timed out starting daemon");
                runtime::cancellable(cancellation, async {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    Ok(())
                })
                .await?;
            }
        }
        .await;
        if result.is_err()
            && !cancellation.is_some_and(|c| c.check().is_err())
            && let Some(process) = child.0.as_mut()
        {
            let _ = process.start_kill();
            let _ = process.wait().await;
            child.0.take();
        }
        // Success and cancellation both leave shared execution alive. The guard
        // also covers a dropped future, including cancellation during spawn.
        result
    }
}

async fn check_stalled_handshake(endpoint: &Endpoint, directory: &Path) -> anyhow::Result<()> {
    // Keep Hello in flight while a competing launcher holds the socket lock.
    if let Endpoint::Unix { control, .. } = endpoint {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let socket = control.clone();
            let directory = directory.to_owned();
            if !runtime::blocking(move || storage::socket_busy(&socket, &directory)).await? {
                break;
            }
        }
    }
    Ok(())
}

async fn spawn_daemon(
    mut command: Command,
    log_directory: PathBuf,
    cancellation: Option<Cancellation>,
    competing: bool,
) -> anyhow::Result<(Command, StartedChild)> {
    // Cancel queued work promptly. If fork/exec has already started, its child
    // guard still detaches and reaps execution when the result is dropped.
    let queued_cancellation = cancellation.clone();
    runtime::cancellable(
        queued_cancellation.as_ref(),
        runtime::blocking(move || {
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(cancellation) = &cancellation {
                cancellation.check()?;
            }
            // Retry Hello while the winning launcher owns this socket. If only
            // the state is busy, no daemon will appear here.
            if competing
                && storage::socket_busy(&gmux_platform::unix::ipc::socket_path(), &log_directory)?
            {
                return Ok((command, StartedChild(None)));
            }
            let exe = Path::new(command.as_std().get_program());
            anyhow::ensure!(
                exe.is_file(),
                "Missing {}. Install the gmux package alongside the GTK client.",
                exe.display()
            );
            std::fs::create_dir_all(&log_directory)?;
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(log_directory.join("daemon.log"))?;
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(log);
            if let Some(cancellation) = cancellation {
                cancellation.check()?;
            }
            let child = StartedChild(Some(command.spawn().context("Could not start daemon")?));
            Ok((command, child))
        }),
    )
    .await
}

/// Reap launched processes on the shared executor without a waiting thread per child.
struct StartedChild(Option<tokio::process::Child>);
impl StartedChild {
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self.0.as_mut() {
            Some(child) => child.wait().await,
            None => std::future::pending().await,
        }
    }
}
impl Drop for StartedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            runtime::spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

pub(crate) async fn stop(
    endpoint: &Endpoint,
    if_idle: bool,
    context: &RequestContext,
) -> anyhow::Result<gmux_protocol::control::StopReply> {
    let hello = endpoint
        .call_async(
            serde_json::to_value(InternalRequest::<u64, u64>::Hello {})?,
            context,
        )
        .await?;
    stop_after_hello(endpoint, hello, if_idle, context).await
}

/// An absent local daemon is already stopped. Never retry after sending Hello.
pub(crate) async fn stop_if_running(
    control: &Path,
    if_idle: bool,
    context: &RequestContext,
) -> anyhow::Result<Option<gmux_protocol::control::StopReply>> {
    let Some(hello) = Endpoint::call_unix_if_running(
        control,
        serde_json::to_value(InternalRequest::<u64, u64>::Hello {})?,
        context,
    )
    .await?
    else {
        // Nothing was sent, so the caller can still have canceled this request.
        if let Some(state) = &context.state
            && !state.begin()
        {
            return Err(gmux_platform::unix::ipc::RequestTimeout::not_started().into());
        }
        return Ok(None);
    };
    let endpoint = Endpoint::unix(
        control.to_owned(),
        gmux_platform::unix::ipc::companion_at(control, ".stream"),
    );
    stop_after_hello(&endpoint, hello, if_idle, context)
        .await
        .map(Some)
}

async fn stop_after_hello(
    endpoint: &Endpoint,
    hello: serde_json::Value,
    if_idle: bool,
    context: &RequestContext,
) -> anyhow::Result<gmux_protocol::control::StopReply> {
    stop_after_hello_with_timeout(
        endpoint,
        hello,
        if_idle,
        context,
        gmux_protocol::network::CONTROL_TIMEOUT,
    )
    .await
}

async fn stop_after_hello_with_timeout(
    endpoint: &Endpoint,
    hello: serde_json::Value,
    if_idle: bool,
    context: &RequestContext,
    exit_timeout: Duration,
) -> anyhow::Result<gmux_protocol::control::StopReply> {
    use gmux_protocol::control::ExecutionRequest;
    let pid = hello["pid"]
        .as_u64()
        .and_then(|pid| i32::try_from(pid).ok())
        .context("Daemon handshake requires a process ID")?;
    // Open before sending Stop to track this process through shutdown, including
    // release of the daemon locks, without looking up its PID again.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    anyhow::ensure!(
        fd >= 0,
        "Could not watch daemon shutdown: {}",
        std::io::Error::last_os_error()
    );
    // OwnedFd keeps the descriptor stable until its registration is dropped.
    let process = unsafe { tokio::io::unix::AsyncFd::register(OwnedFd::from_raw_fd(fd)) }?;
    let reply = endpoint
        .execute_async(&ExecutionRequest::Stop { if_idle }, context)
        .await?
        .into_stopped()?;
    if !reply.ok {
        return Ok(reply);
    }
    if let Some(state) = &context.state {
        state.mark_forwarded_started(reply.warning.as_deref());
    }
    runtime::cancellable(context.cancellation.as_ref(), async {
        let _ready = tokio::time::timeout(exit_timeout, process.readable())
            .await
            .map_err(|_| {
                let timeout = gmux_platform::unix::ipc::RequestTimeout::started(None)
                    .with_detail("Timed out stopping daemon");
                anyhow::Error::from(match reply.warning.as_deref() {
                    Some(warning) => timeout.with_detail(warning),
                    None => timeout,
                })
            })??;
        Ok(reply)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "gmux-launch-{}",
                gmux_platform::unix::identity::daemon_id().unwrap()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn launcher(&self) -> Launcher {
            let mut launcher = Launcher::new(PathBuf::from("/bin/sh"));
            launcher.command = Command::new("/bin/sh");
            launcher
                .command
                .args(["-c", "echo $$ > \"$1\"; exec /bin/sleep 30", "gmux-test"]);
            launcher.command.arg(self.0.join("pid"));
            launcher.endpoint = Endpoint::unix(self.0.join("control"), self.0.join("stream"));
            launcher.log_directory = self.0.join("logs");
            launcher.timeout = Duration::from_secs(2);
            launcher
        }
        async fn pid(&self) -> i32 {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(pid) = std::fs::read_to_string(self.0.join("pid"))
                        && let Ok(pid) = pid.trim().parse()
                    {
                        return pid;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // Also clean up on assertion failure. Successful tests verify reaping
            // before this fallback runs, so zombies cannot pass unnoticed.
            if let Ok(pid) = std::fs::read_to_string(self.0.join("pid"))
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn reaped(pid: i32) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if unsafe { libc::kill(pid, 0) } < 0 {
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::ESRCH)
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Launched child was not reaped");
    }

    /// Read a request and check that it carries a deadline.
    async fn read_request(stream: &mut tokio::net::UnixStream) -> serde_json::Value {
        let mut request = crate::io::read_json(&mut tokio::io::BufReader::new(stream), 4096)
            .await
            .unwrap();
        let deadline = request.as_object_mut().unwrap().remove("_gmux_deadline_ns");
        assert!(deadline.unwrap().as_u64().unwrap() > 0);
        request
    }

    #[test]
    fn acquisition_cancels_while_all_blocking_slots_are_occupied() {
        use std::sync::{Arc, Condvar, Mutex};
        struct OccupiedPool(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for OccupiedPool {
            fn drop(&mut self) {
                let (lock, released) = &*self.0;
                *lock.lock().unwrap() = true;
                released.notify_all();
            }
        }
        let fixture = Fixture::new();
        runtime::block_on(async {
            let pool = OccupiedPool(Arc::new((Mutex::new(false), Condvar::new())));
            let started = Arc::new(tokio::sync::Semaphore::new(0));
            let mut workers = Vec::new();
            for _ in 0..4 {
                let gate = pool.0.clone();
                let started = started.clone();
                workers.push(runtime::spawn(runtime::blocking(move || {
                    let (lock, released) = &*gate;
                    started.add_permits(1);
                    let _guard = released
                        .wait_while(lock.lock().unwrap(), |open| !*open)
                        .unwrap();
                })));
            }
            tokio::time::timeout(Duration::from_secs(2), started.acquire_many(4))
                .await
                .unwrap()
                .unwrap()
                .forget();
            let cancellation = Cancellation::default();
            let mut discovery = Box::pin(ensure_daemon(Some(&cancellation)));
            let mut spawning = Box::pin(
                fixture
                    .launcher()
                    .launch(ExistingDaemon::Reject, Some(&cancellation)),
            );
            // Poll both operations into their queued pool acquisitions before canceling.
            tokio::select! {
                biased;
                result = &mut discovery => panic!("Discovery bypassed the occupied pool: {result:?}"),
                result = &mut spawning => panic!("Spawn bypassed the occupied pool: {result:?}"),
                _ = tokio::task::yield_now() => {},
            }
            cancellation.cancel();
            tokio::time::timeout(Duration::from_millis(300), async {
                assert_eq!(discovery.await.unwrap_err().to_string(), "Request canceled");
                assert_eq!(spawning.await.unwrap_err().to_string(), "Request canceled");
            })
            .await
            .expect("Cancellation waited for a blocking slot");
            drop(pool);
            for worker in workers {
                worker.await.unwrap();
            }
        });
        assert!(!fixture.0.join("logs").exists());
        assert!(!fixture.0.join("pid").exists());
    }

    #[test]
    fn optional_stop_uses_one_hello_and_waits_for_process_exit() {
        let fixture = Fixture::new();
        runtime::block_on(async {
            let control = fixture.0.join("control");
            let listener = tokio::net::UnixListener::bind(&control).unwrap();
            let mut process = Command::new("/bin/sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = process.id().unwrap();
            let (replied, reply_received) = tokio::sync::oneshot::channel();
            let (exit, exit_requested) = tokio::sync::oneshot::channel();
            let server = runtime::spawn(async move {
                let (mut hello, _) = listener.accept().await.unwrap();
                assert_eq!(
                    read_request(&mut hello).await,
                    serde_json::to_value(InternalRequest::<u64, u64>::Hello {}).unwrap()
                );
                crate::io::write_json(&mut hello, &serde_json::json!({"pid":pid}))
                    .await
                    .unwrap();
                let (mut stop, _) = listener.accept().await.unwrap();
                assert_eq!(
                    read_request(&mut stop).await,
                    serde_json::json!({"method":"_execution","request":{"method":"stop"}})
                );
                crate::io::write_json(&mut stop, &serde_json::json!({"ok":true}))
                    .await
                    .unwrap();
                replied.send(()).unwrap();
                exit_requested.await.unwrap();
                process.kill().await.unwrap();
            });
            let mut stopping = runtime::spawn(async move {
                stop_if_running(&control, false, &RequestContext::default()).await
            });
            tokio::time::timeout(Duration::from_secs(2), reply_received)
                .await
                .unwrap()
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(25), &mut stopping)
                    .await
                    .is_err(),
                "Stop returned while execution was still running"
            );
            exit.send(()).unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(2), stopping)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let reply = reply.unwrap();
            assert!(reply.ok);
            assert!(reply.warning.is_none());
            server.await.unwrap();
            assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        });
    }

    #[test]
    fn stop_after_ack_timeout_reports_started_with_warning_and_marks_state() {
        let fixture = Fixture::new();
        runtime::block_on(async {
            let control = fixture.0.join("control");
            let listener = tokio::net::UnixListener::bind(&control).unwrap();
            let _process = Command::new("/bin/sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = _process.id().unwrap();
            let server = runtime::spawn(async move {
                let (mut stop, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    crate::io::read_json(&mut tokio::io::BufReader::new(&mut stop), 4096),
                )
                .await
                .unwrap()
                .unwrap();
                tokio::time::timeout(
                    Duration::from_secs(2),
                    crate::io::write_json(
                        &mut stop,
                        &serde_json::json!({"ok": true, "warning": "save failed"}),
                    ),
                )
                .await
                .unwrap()
                .unwrap();
            });
            let state = gmux_platform::unix::ipc::RequestState::with_deadline(
                Instant::now() + Duration::from_secs(2),
            );
            let context = RequestContext {
                cancellation: None,
                state: Some(state.clone()),
            };
            let endpoint = Endpoint::unix(control, fixture.0.join("stream"));
            let err = stop_after_hello_with_timeout(
                &endpoint,
                serde_json::json!({"pid": pid}),
                false,
                &context,
                Duration::from_millis(50),
            )
            .await
            .unwrap_err();
            let timeout = err
                .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
                .unwrap();
            assert_eq!(
                timeout.outcome,
                gmux_platform::unix::ipc::TimeoutOutcome::Started
            );
            assert!(timeout.created.is_none());
            assert!(timeout.message.contains("Timed out stopping daemon"));
            assert!(timeout.message.contains("save failed"));
            assert!(!state.is_expired());
            assert!(!state.cancel_if_pending());
            assert!(state.begin());
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn optional_stop_only_succeeds_offline_before_connecting() {
        let fixture = Fixture::new();
        runtime::block_on(async {
            let control = fixture.0.join("control");
            assert!(
                stop_if_running(&control, false, &RequestContext::default())
                    .await
                    .unwrap()
                    .is_none()
            );
            // A queued Stop does not succeed for a caller that already left.
            let upstream = fixture.0.join("upstream");
            let server = gmux_platform::unix::ipc::Server::start_at(
                upstream.clone(),
                gmux_platform::unix::ipc::Wake::new().unwrap(),
            )
            .unwrap();
            let mut caller = std::os::unix::net::UnixStream::connect(&upstream).unwrap();
            std::io::Write::write_all(&mut caller, b"{\"method\":\"quit\"}\n").unwrap();
            let queued = server
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            // A child forked by another test can briefly hold a copy of this socket.
            caller.shutdown(std::net::Shutdown::Both).unwrap();
            let context = RequestContext {
                cancellation: None,
                state: Some(queued.state),
            };
            let error = stop_if_running(&control, false, &context)
                .await
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
                    .unwrap()
                    .outcome,
                gmux_platform::unix::ipc::TimeoutOutcome::NotStarted
            );
            // A stale socket is also offline, but a failed or canceled handshake
            // after connecting must not be reported as a successful stop.
            let listener = UnixListener::bind(&control).unwrap();
            use std::os::fd::AsRawFd;
            assert_eq!(
                unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) },
                0
            );
            drop(listener);
            assert!(
                stop_if_running(&control, false, &RequestContext::default())
                    .await
                    .unwrap()
                    .is_none()
            );
            std::fs::remove_file(&control).unwrap();
            for cancel in [false, true] {
                let listener = tokio::net::UnixListener::bind(&control).unwrap();
                let cancellation = Cancellation::default();
                let pending = cancellation.clone();
                let (finished, request_finished) = tokio::sync::oneshot::channel();
                let server = runtime::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    crate::io::read_json(&mut tokio::io::BufReader::new(&mut stream), 4096)
                        .await
                        .unwrap();
                    if cancel {
                        pending.cancel();
                        // Keep EOF from racing cancellation while the client is
                        // still polling its reply on another runtime thread.
                        let _ = request_finished.await;
                    }
                    // Close the connected socket without a reply.
                });
                let error = tokio::time::timeout(
                    Duration::from_secs(2),
                    stop_if_running(
                        &control,
                        false,
                        &RequestContext::from_cancellation(Some(&cancellation)),
                    ),
                )
                .await
                .unwrap()
                .unwrap_err();
                let _ = finished.send(());
                if cancel {
                    assert_eq!(error.to_string(), "Request canceled");
                }
                server.await.unwrap();
                std::fs::remove_file(&control).unwrap();
            }
        });
    }

    #[test]
    fn readiness_timeout_bounds_a_silent_handshake_and_reaps_the_launched_child() {
        let fixture = Fixture::new();
        // Listen without replying. A transport response timeout is much longer
        // than this launch deadline, so a retry-only deadline would fail here.
        let _listener = UnixListener::bind(fixture.0.join("control")).unwrap();
        let mut launcher = fixture.launcher();
        launcher.timeout = Duration::from_millis(300);
        runtime::block_on(async {
            let started = Instant::now();
            let error = launcher
                .launch(ExistingDaemon::Reject, None)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "Timed out starting daemon");
            assert!(started.elapsed() < Duration::from_secs(2));
            reaped(fixture.pid().await).await;
        });
        // Clients never unlink the daemon's sockets, even after a failed launch.
        assert!(fixture.0.join("control").exists());
    }

    #[test]
    fn startup_failure_reports_exit_status_and_log_location() {
        let fixture = Fixture::new();
        let mut launcher = fixture.launcher();
        launcher.command = Command::new("/bin/sh");
        launcher
            .command
            .args(["-c", "echo startup-failed >&2; exit 17"]);
        let error = runtime::block_on(launcher.launch(ExistingDaemon::Reject, None)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Daemon exited with exit status: 17"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains(fixture.0.join("logs").to_str().unwrap()),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.0.join("logs/daemon.log")).unwrap(),
            "startup-failed\n"
        );
    }

    #[test]
    fn canceled_acquisition_leaves_execution_alive_and_reaps_it_after_exit() {
        let fixture = Fixture::new();
        let _listener = UnixListener::bind(fixture.0.join("control")).unwrap();
        let launcher = fixture.launcher();
        let cancellation = Cancellation::default();
        let requests = cancellation.clone();
        let task = runtime::spawn(async move {
            launcher
                .launch(ExistingDaemon::Reject, Some(&requests))
                .await
        });
        runtime::block_on(async {
            let pid = fixture.pid().await;
            cancellation.cancel();
            assert_eq!(
                task.await.unwrap().unwrap_err().to_string(),
                "Request canceled"
            );
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                0,
                "The daemon must survive its client"
            );
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            reaped(pid).await;
        });
    }

    #[test]
    fn dropping_acquisition_detaches_and_reaps_its_child() {
        let fixture = Fixture::new();
        let _listener = UnixListener::bind(fixture.0.join("control")).unwrap();
        let launcher = fixture.launcher();
        let task = runtime::spawn(launcher.launch(ExistingDaemon::Reject, None));
        runtime::block_on(async {
            let pid = fixture.pid().await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            reaped(pid).await;
        });
    }

    #[test]
    fn cancellation_before_launch_does_not_create_logs_or_a_process() {
        let fixture = Fixture::new();
        let cancellation = Cancellation::default();
        cancellation.cancel();
        let error = runtime::block_on(
            fixture
                .launcher()
                .launch(ExistingDaemon::Reject, Some(&cancellation)),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Request canceled");
        assert!(!fixture.0.join("logs").exists());
        assert!(!fixture.0.join("pid").exists());
    }
}
