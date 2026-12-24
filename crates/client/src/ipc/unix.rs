//! Bounded async Unix control-socket transport.
use gmux_platform::unix::ipc::{
    MAX_REPLY_BYTES, REQUEST_TIMEOUT, RESPONSE_TIMEOUT, RequestState, RequestTimeout,
    connect_unix_attempt, encode_request, parse_receipt,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn connect_error(path: &Path, error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(
        "Cannot connect to gmux at {}: {error}. Run gmux serve first.",
        path.display()
    )
}

fn connect_timeout() -> RequestTimeout {
    RequestTimeout::not_started_with(
        "Timed out connecting to gmux before sending request; safe to retry",
    )
}

fn is_absent_or_refused(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

async fn connect_unix_with_deadline(
    path: &Path,
    deadline: Instant,
    allow_absent: bool,
) -> anyhow::Result<Option<tokio::net::UnixStream>> {
    let mut backoff = Duration::from_millis(2);
    loop {
        if Instant::now() >= deadline {
            return Err(connect_timeout().into());
        }
        match connect_unix_attempt(path) {
            Ok(Some(stream)) => {
                return Ok(Some(tokio::net::UnixStream::from_std(stream)?));
            }
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(connect_timeout().into());
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Err(error) if allow_absent && is_absent_or_refused(&error) => {
                return Ok(None);
            }
            Err(error) => {
                return Err(if allow_absent {
                    error.into()
                } else {
                    connect_error(path, error)
                });
            }
        }
    }
}

async fn write_request(
    stream: &mut tokio::net::UnixStream,
    bytes: &[u8],
    write_deadline: Instant,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    match tokio::time::timeout_at(write_deadline.into(), stream.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        Err(_) => Err(RequestTimeout::unknown().into()),
        Ok(Err(error)) => Err(RequestTimeout::from_disconnect(&error, None)
            .map_or_else(|| anyhow::Error::from(error), Into::into)),
    }
}

/// Read the final reply, recording a creation's receipt in `state` as soon as it arrives.
async fn read_reply(
    stream: &mut tokio::net::UnixStream,
    limit: usize,
    read_deadline: Instant,
    state: &RequestState,
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        let result = tokio::time::timeout_at(
            read_deadline.into(),
            (&mut reader)
                .take(limit as u64 + 1)
                .read_until(b'\n', &mut bytes),
        )
        .await;
        let created = state.started_ids();
        match result {
            Err(_) => return Err(RequestTimeout::timed_out(created).into()),
            Ok(Ok(0)) => {
                return Err(RequestTimeout::disconnected(
                    created,
                    "the connection closed before receiving a reply",
                )
                .into());
            }
            Ok(Ok(_)) => {
                anyhow::ensure!(bytes.len() <= limit, "Invalid or oversized reply");
                if bytes.last() != Some(&b'\n') {
                    return Err(RequestTimeout::disconnected(
                        created,
                        "the connection closed before completing the reply",
                    )
                    .into());
                }
                match parse_receipt(&bytes)? {
                    Some(created) => state.record_started(created),
                    None => return Ok(bytes),
                }
                bytes.clear();
            }
            Ok(Err(error)) => {
                return Err(RequestTimeout::from_disconnect(&error, created)
                    .map_or_else(|| anyhow::Error::from(error), Into::into));
            }
        }
    }
}

/// Send one originating Unix control request and return its raw reply line.
/// Returns `Ok(None)` only when `allow_absent` is true and the socket is absent
/// or refuses the connection before sending.
pub(super) async fn exchange_bytes(
    control: &Path,
    body: &impl serde::Serialize,
    allow_absent: bool,
) -> anyhow::Result<Option<Vec<u8>>> {
    exchange_bytes_with_state(control, body, allow_absent, &RequestState::originating()).await
}

/// Send one Unix control request bounded by an upstream request's deadline and
/// lifecycle state. Once sent, the reply is read even if the upstream caller leaves,
/// because the client may still need to act on the result.
pub(super) async fn exchange_bytes_with_state(
    control: &Path,
    body: &impl serde::Serialize,
    allow_absent: bool,
    state: &RequestState,
) -> anyhow::Result<Option<Vec<u8>>> {
    let now = Instant::now();
    let read_deadline = now + RESPONSE_TIMEOUT;
    let start_deadline = state.deadline().min(read_deadline);
    if state.is_expired() || now >= start_deadline {
        return Err(RequestTimeout::not_started().into());
    }
    let Some(mut stream) =
        connect_unix_with_deadline(control, start_deadline, allow_absent).await?
    else {
        return Ok(None);
    };
    let bytes = encode_request(body, Some(start_deadline))?;
    let write_deadline = (Instant::now() + REQUEST_TIMEOUT).min(start_deadline);
    if Instant::now() >= write_deadline {
        return Err(RequestTimeout::not_started().into());
    }
    if !state.mark_forwarded() {
        return Err(RequestTimeout::not_started().into());
    }
    write_request(&mut stream, &bytes, write_deadline).await?;
    read_reply(&mut stream, MAX_REPLY_BYTES, read_deadline, state)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;
    use gmux_platform::unix::ipc::{CommittedCreation, Server, TimeoutOutcome, Wake, receipt_line};
    use std::{
        io::{BufRead, BufReader, Write},
        os::{
            fd::AsRawFd,
            unix::net::{UnixListener, UnixStream},
        },
        path::PathBuf,
    };

    struct SocketFile(PathBuf);
    impl SocketFile {
        fn new(label: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "gmux-unix-{label}-{}.sock",
                gmux_platform::unix::identity::daemon_id().unwrap()
            )))
        }
    }
    impl Drop for SocketFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn async_pair() -> (tokio::net::UnixStream, UnixStream) {
        let (client, peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let client = tokio::net::UnixStream::from_std(client).unwrap();
        (client, peer)
    }

    fn async_listener(path: &Path) -> tokio::net::UnixListener {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        tokio::net::UnixListener::from_std(listener).unwrap()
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

    fn fill_send_buffer(stream: &mut UnixStream) {
        let chunk = [b'a'; 8192];
        while stream.write(&chunk).is_ok() {}
        while stream.write(b"a").is_ok() {}
    }

    #[test]
    fn full_backlog_times_out_as_not_started_and_recovers_when_accepted() {
        let socket = SocketFile::new("backlog");
        let listener = UnixListener::bind(&socket.0).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _blocker = UnixStream::connect(&socket.0).unwrap();
        assert!(connect_unix_attempt(&socket.0).unwrap().is_none());

        runtime::block_on(async {
            let start = Instant::now();
            let err = exchange_bytes_with_state(
                &socket.0,
                &serde_json::json!({"method": "hello"}),
                true,
                &RequestState::with_deadline(Instant::now() + Duration::from_millis(120)),
            )
            .await
            .unwrap_err();
            assert!(start.elapsed() < Duration::from_secs(2));
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::NotStarted
            );

            listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            let path = socket.0.clone();
            let waiter = tokio::spawn(async move {
                exchange_bytes_with_state(
                    &path,
                    &serde_json::json!({"method": "hello"}),
                    true,
                    &RequestState::with_deadline(Instant::now() + Duration::from_secs(2)),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _accepted_blocker = listener.accept().await.unwrap();
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut peer)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert!(
                    request["_gmux_deadline_ns"]
                        .as_u64()
                        .is_some_and(|ns| ns > 0)
                );
                assert_eq!(request["method"], "hello");
                peer.write_all(b"{\"ok\":true}\n").await.unwrap();
                assert_eq!(waiter.await.unwrap().unwrap().unwrap(), b"{\"ok\":true}\n");
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn forwarded_exchange_clamps_deadline_and_outlives_its_caller() {
        let upstream_socket = SocketFile::new("upstream");
        let downstream_socket = SocketFile::new("downstream");
        let upstream = Server::start_at(upstream_socket.0.clone(), Wake::new().unwrap()).unwrap();
        let read_upstream_reply = |mut client: UnixStream| {
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&mut client).read_line(&mut line).unwrap();
            (
                client,
                serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            )
        };

        runtime::block_on(async {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let downstream = async_listener(&downstream_socket.0);

            // Expired or canceled upstream state fails before sending anything.
            for state in [
                RequestState::with_deadline(Instant::now() - Duration::from_millis(1)),
                {
                    let state =
                        RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
                    assert!(state.cancel_if_pending());
                    state
                },
            ] {
                let err = exchange_bytes_with_state(
                    &downstream_socket.0,
                    &serde_json::json!({"method": "hello"}),
                    true,
                    &state,
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                    TimeoutOutcome::NotStarted
                );
            }

            // Overlong upstream deadlines are clamped to RESPONSE_TIMEOUT.
            let before_ns = monotonic_now_ns();
            let path = downstream_socket.0.clone();
            let clamped = tokio::spawn(async move {
                exchange_bytes_with_state(
                    &path,
                    &serde_json::json!({"method": "hello"}),
                    false,
                    &RequestState::with_deadline(Instant::now() + Duration::from_secs(3600)),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mut peer, _) = downstream.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut peer)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let target_ns = request["_gmux_deadline_ns"].as_u64().unwrap();
                let after_ns = monotonic_now_ns();
                assert!(target_ns > before_ns);
                assert!(target_ns <= after_ns + RESPONSE_TIMEOUT.as_nanos() as u64);
                peer.write_all(b"{\"ok\":true}\n").await.unwrap();
                assert_eq!(clamped.await.unwrap().unwrap().unwrap(), b"{\"ok\":true}\n");
            })
            .await
            .unwrap();

            // mark_forwarded() prevents upstream expiry from reporting NotStarted.
            let mut client = UnixStream::connect(&upstream_socket.0).unwrap();
            let slow_deadline = Instant::now() + Duration::from_millis(250);
            let slow_upper_ns = monotonic_now_ns() + Duration::from_millis(250).as_nanos() as u64;
            let bytes = encode_request(&serde_json::json!({"method": "slow"}), Some(slow_deadline))
                .unwrap();
            client.write_all(&bytes).unwrap();
            let req = upstream
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            let path = downstream_socket.0.clone();
            let forwarding = tokio::spawn(async move {
                exchange_bytes_with_state(&path, &req.body, false, &req.state).await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mut peer, _) = downstream.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut peer)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let target_ns = request["_gmux_deadline_ns"].as_u64().unwrap();
                assert!(target_ns <= slow_upper_ns);
                let (_client, reply) = runtime::blocking(move || read_upstream_reply(client)).await;
                assert_eq!(reply["outcome"], "unknown");
                peer.write_all(b"{\"ok\":true}\n").await.unwrap();
                assert_eq!(
                    forwarding.await.unwrap().unwrap().unwrap(),
                    b"{\"ok\":true}\n"
                );
            })
            .await
            .unwrap();

            // A caller that leaves after forwarding does not discard the reply.
            let mut client = UnixStream::connect(&upstream_socket.0).unwrap();
            client.write_all(b"{\"method\":\"drop\"}\n").unwrap();
            let req = upstream
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            let path = downstream_socket.0.clone();
            let forwarding = tokio::spawn(async move {
                exchange_bytes_with_state(&path, &req.body, false, &req.state).await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mut peer, _) = downstream.accept().await.unwrap();
                let mut line = String::new();
                tokio::io::BufReader::new(&mut peer)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                drop(client);
                peer.write_all(b"{\"ok\":true}\n").await.unwrap();
                assert_eq!(
                    forwarding.await.unwrap().unwrap().unwrap(),
                    b"{\"ok\":true}\n"
                );
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn absent_probe_returns_none_while_connected_eof_and_timeouts_are_unknown() {
        let missing = SocketFile::new("missing");
        runtime::block_on(async {
            assert_eq!(
                exchange_bytes(&missing.0, &serde_json::json!({"method": "hello"}), true)
                    .await
                    .unwrap(),
                None
            );
            let err = exchange_bytes(&missing.0, &serde_json::json!({"method": "hello"}), false)
                .await
                .unwrap_err();
            assert!(err.downcast_ref::<RequestTimeout>().is_none());
            assert!(err.to_string().contains("Cannot connect to gmux"), "{err}");

            // Post-connect EOF on a probe must fail as Unknown, never Ok(None).
            let socket = SocketFile::new("eof");
            let listener = UnixListener::bind(&socket.0).unwrap();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                drop(stream);
            });
            let err = exchange_bytes(&socket.0, &serde_json::json!({"method": "hello"}), true)
                .await
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::Unknown
            );
            server.join().unwrap();

            // Write timeout and broken-pipe disconnect classify as Unknown.
            let (mut raw_client, _peer) = UnixStream::pair().unwrap();
            raw_client.set_nonblocking(true).unwrap();
            fill_send_buffer(&mut raw_client);
            let mut client = tokio::net::UnixStream::from_std(raw_client).unwrap();
            let err = write_request(
                &mut client,
                &vec![b'x'; 16 * 1024],
                Instant::now() + Duration::from_millis(60),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::Unknown
            );

            let (mut client, peer) = async_pair();
            // A child forked by another test can briefly hold a copy of this socket.
            peer.shutdown(std::net::Shutdown::Both).unwrap();
            let err = write_request(
                &mut client,
                b"hello\n",
                Instant::now() + Duration::from_secs(1),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::Unknown
            );

            // Exact limit including newline succeeds; limit + 1 fails; silence/EOF are Unknown.
            let mut exact = vec![b'a'; 63];
            exact.push(b'\n');
            let (mut client, mut peer) = async_pair();
            peer.write_all(&exact).unwrap();
            assert_eq!(
                read_reply(
                    &mut client,
                    64,
                    Instant::now() + Duration::from_secs(1),
                    &RequestState::originating()
                )
                .await
                .unwrap(),
                exact
            );

            let mut over = vec![b'a'; 64];
            over.push(b'\n');
            let (mut client, mut peer) = async_pair();
            peer.write_all(&over).unwrap();
            assert_eq!(
                read_reply(
                    &mut client,
                    64,
                    Instant::now() + Duration::from_secs(1),
                    &RequestState::originating()
                )
                .await
                .unwrap_err()
                .to_string(),
                "Invalid or oversized reply"
            );

            let (mut client, mut peer) = async_pair();
            peer.write_all(b"{\"partial\":").unwrap();
            drop(peer);
            assert_eq!(
                read_reply(
                    &mut client,
                    64,
                    Instant::now() + Duration::from_secs(1),
                    &RequestState::originating()
                )
                .await
                .unwrap_err()
                .downcast_ref::<RequestTimeout>()
                .unwrap()
                .outcome,
                TimeoutOutcome::Unknown
            );

            let (mut client, _peer) = async_pair();
            assert_eq!(
                read_reply(
                    &mut client,
                    64,
                    Instant::now() + Duration::from_millis(60),
                    &RequestState::originating()
                )
                .await
                .unwrap_err()
                .downcast_ref::<RequestTimeout>()
                .unwrap()
                .outcome,
                TimeoutOutcome::Unknown
            );

            // A receipt identifies the creation when its final reply never arrives.
            let ids = CommittedCreation {
                daemon: gmux_protocol::model::DaemonId::from_bytes([1; 16]),
                tab: 3,
                pane: 4,
            };
            for (reply, closed) in [("", false), ("{\"partial\":", true), ("{}\n", true)] {
                let state = RequestState::originating();
                let (mut client, mut peer) = async_pair();
                peer.write_all(&receipt_line(ids)).unwrap();
                peer.write_all(reply.as_bytes()).unwrap();
                let peer = (!closed).then_some(peer);
                let deadline = Instant::now() + Duration::from_millis(60);
                let result = read_reply(&mut client, 256, deadline, &state).await;
                assert_eq!(state.started_ids(), Some(ids));
                if reply.ends_with('\n') {
                    assert_eq!(result.unwrap(), reply.as_bytes());
                } else {
                    let error = result.unwrap_err();
                    let error = error.downcast_ref::<RequestTimeout>().unwrap();
                    assert_eq!(error.outcome, TimeoutOutcome::Started);
                    assert_eq!(error.created, Some(ids));
                }
                drop(peer);
            }
        });
    }
}
