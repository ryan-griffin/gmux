//! This daemon's TCP listener configuration. Outgoing destinations belong to clients.
use super::network as server;
use gmux_platform::unix::storage;
use gmux_protocol::model::DaemonId;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};

/// The PTY thread reads only this cache. File I/O and listener replacement run
/// on a serialized worker, created on the first edit to avoid idle overhead.
pub(super) struct RemoteAccess {
    status: Arc<Mutex<Status>>,
    state: Option<State>,
    worker: Option<Worker>,
}
struct Status {
    config: gmux_protocol::network::RemoteAccess,
    bound_address: Option<std::net::SocketAddr>,
    error: Option<String>,
}
#[derive(Default)]
struct State {
    config: gmux_protocol::network::RemoteAccess,
    server: Option<server::Server>,
    error: Option<String>,
    dispatch: Option<server::Dispatch>,
}
struct Update {
    changes: gmux_protocol::network::RemoteAccessChanges,
    reply: mpsc::SyncSender<Value>,
    state: gmux_platform::unix::ipc::RequestState,
}
struct Worker {
    requests: Option<mpsc::SyncSender<Update>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
enum Request {
    RemoteAccessGet {},
    RemoteAccessSet {
        remote_access: gmux_protocol::network::RemoteAccessChanges,
    },
}
impl Default for RemoteAccess {
    fn default() -> Self {
        Self::from_state(State::default())
    }
}
impl RemoteAccess {
    fn from_state(state: State) -> Self {
        Self {
            status: Arc::new(Mutex::new(state.status())),
            state: Some(state),
            worker: None,
        }
    }
    pub fn start(
        daemon: DaemonId,
        dispatch: server::Dispatch,
        config: gmux_protocol::network::RemoteAccess,
    ) -> Self {
        let mut state = State {
            config,
            dispatch: Some(dispatch.clone()),
            ..Default::default()
        };
        if state.config.enabled {
            let result = gmux_platform::unix::network::token(&state.config.authentication)
                .and_then(|token| server::Server::prepare(state.config.listen_address, token));
            match result {
                Ok(prepared) => {
                    state.server = Some(prepared.start(state.dispatch.clone().unwrap(), daemon))
                }
                Err(error) => state.error = Some(error.to_string()),
            }
        }
        Self::from_state(state)
    }
    pub fn bound_address(&self) -> Option<std::net::SocketAddr> {
        self.status.lock().unwrap().bound_address
    }
    pub fn handles(method: &str) -> bool {
        matches!(method, "remote-access-get" | "remote-access-set")
    }
    pub fn handle(&mut self, daemon: DaemonId, request: gmux_platform::unix::ipc::Request) {
        if request.state.is_expired() {
            return;
        }
        let result = (|| -> anyhow::Result<Option<Value>> {
            match serde_json::from_value(request.body)? {
                Request::RemoteAccessGet {} => {
                    let status = self.status.lock().unwrap();
                    Ok(Some(
                        json!({"local":{"name":gmux_platform::unix::machine::hostname(),"daemon":daemon,"machine_kind":gmux_platform::unix::machine::machine_kind()},"hostname":gmux_platform::unix::machine::hostname(),"remote_access":status.config,"remote_access_error":status.error,"bound_address":status.bound_address}),
                    ))
                }
                Request::RemoteAccessSet { remote_access } => {
                    let worker = self.worker.get_or_insert_with(|| {
                        Worker::start(self.state.take().unwrap(), self.status.clone(), daemon)
                    });
                    worker
                        .requests
                        .as_ref()
                        .unwrap()
                        .try_send(Update {
                            changes: remote_access,
                            reply: request.reply.clone(),
                            state: request.state,
                        })
                        .map_err(|error| {
                            let message = match error {
                                mpsc::TrySendError::Full(_) => "Remote access update queue is full",
                                mpsc::TrySendError::Disconnected(_) => {
                                    "Remote access update queue is closed"
                                }
                            };
                            anyhow::Error::from(
                                gmux_platform::unix::ipc::RequestTimeout::not_started_with(message),
                            )
                        })?;
                    Ok(None)
                }
            }
        })();
        let response = match result {
            Ok(None) => return,
            Ok(Some(value)) => value,
            Err(error) => gmux_platform::unix::ipc::error_response(&error),
        };
        let _ = request.reply.try_send(response);
    }
}
impl State {
    fn status(&self) -> Status {
        Status {
            config: self.config.clone(),
            bound_address: self
                .server
                .as_ref()
                .filter(|server| server.listening())
                .map(|server| server.address),
            error: self.error.clone(),
        }
    }
    fn set(
        &mut self,
        config: gmux_protocol::network::RemoteAccess,
        daemon: DaemonId,
        save: impl FnOnce(&gmux_protocol::network::RemoteAccess) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let token = if config.enabled {
            gmux_platform::unix::network::token(&config.authentication)?
        } else {
            None
        };
        let mut paused = false;
        let prepared = (|| {
            let prepared = if config.enabled
                && self.server.as_ref().is_none_or(|server| {
                    !server.listening()
                        || (self.config.listen_address != config.listen_address
                            && server.address != config.listen_address)
                }) {
                match server::Server::prepare(config.listen_address, token.clone()) {
                    Ok(prepared) => Some(prepared),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
                            && self.server.as_ref().is_some_and(|server| {
                                server.listening()
                                    && server.address.port() == config.listen_address.port()
                            }) =>
                    {
                        // Wildcard and specific addresses can cover the same port.
                        // Keep existing clients alive until the replacement commits.
                        self.server.as_mut().unwrap().pause();
                        paused = true;
                        Some(server::Server::prepare(
                            config.listen_address,
                            token.clone(),
                        )?)
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            save(&config)?;
            Ok(prepared)
        })();
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                // The failed replacement has dropped its socket before rebinding.
                if paused && let Err(restore) = self.server.as_mut().unwrap().resume(daemon) {
                    self.error = Some(format!("Could not restore TCP listener: {restore}"));
                    anyhow::bail!("{error}; {}", self.error.as_ref().unwrap());
                }
                return Err(error);
            }
        };
        if let Some(prepared) = prepared {
            self.server = Some(prepared.start(self.dispatch.clone().unwrap(), daemon));
        } else if !config.enabled {
            self.server = None;
        } else if let Some(server) = &self.server
            && !server.token_matches(&token)
        {
            server.set_token(token);
        }
        self.config = config;
        self.error = None;
        Ok(())
    }
}
impl Worker {
    fn start(state: State, status: Arc<Mutex<Status>>, daemon: DaemonId) -> Self {
        Self::start_with_save(state, status, daemon, |config| {
            storage::save("remote-access.json", config)
        })
    }

    fn start_with_save(
        mut state: State,
        status: Arc<Mutex<Status>>,
        daemon: DaemonId,
        save: impl Fn(&gmux_protocol::network::RemoteAccess) -> anyhow::Result<()> + Send + 'static,
    ) -> Self {
        let (requests, receiver) = mpsc::sync_channel::<Update>(32);
        let thread = std::thread::spawn(move || {
            for update in receiver {
                if !update.state.begin() {
                    continue;
                }
                // Merge here, after every earlier update has been applied.
                let check_only = update.changes.is_empty();
                let config = match update.changes.merge(&state.config) {
                    Ok(config) => config,
                    Err(conflict) => {
                        let _ = update
                            .reply
                            .try_send(json!({"daemon":daemon,"conflict":conflict.current}));
                        continue;
                    }
                };
                let result = if check_only {
                    Ok(())
                } else {
                    state.set(config, daemon, &save)
                };
                *status.lock().unwrap() = state.status();
                let response = match result {
                    Ok(()) => json!({"ok":true,"daemon":daemon,"remote_access":state.config}),
                    Err(error) => json!({"error":format!("{error:#}")}),
                };
                let _ = update.reply.try_send(response);
            }
        });
        Self {
            requests: Some(requests),
            thread: Some(thread),
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpListener, time::Duration};

    #[test]
    fn expired_queued_remote_access_update_does_not_apply_after_slow_save() {
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        let (started, began) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let saved_ports = Arc::new(Mutex::new(Vec::new()));
        let recorded = saved_ports.clone();
        let status = Arc::new(Mutex::new(State::default().status()));
        let worker =
            Worker::start_with_save(State::default(), status.clone(), daemon, move |config| {
                let mut ports = recorded.lock().unwrap();
                let first = ports.is_empty();
                ports.push(config.listen_address.port());
                drop(ports);
                if first {
                    started.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(())
            });
        let changes = |port| gmux_protocol::network::RemoteAccessChanges {
            listen_address: Some(std::net::SocketAddr::from(([127, 0, 0, 1], port))),
            ..Default::default()
        };
        let (first_reply, first_rx) = mpsc::sync_channel(1);
        let (expired_reply, expired_rx) = mpsc::sync_channel(1);
        let (last_reply, last_rx) = mpsc::sync_channel(1);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let sender = worker.requests.as_ref().unwrap();
        for (port, reply, state_deadline) in [
            (7331, first_reply, deadline),
            (7332, expired_reply, std::time::Instant::now()),
            (7333, last_reply, deadline),
        ] {
            sender
                .send(Update {
                    changes: changes(port),
                    reply,
                    state: gmux_platform::unix::ipc::RequestState::with_deadline(state_deadline),
                })
                .unwrap();
            if port == 7331 {
                began.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        }
        release.send(()).unwrap();
        assert_eq!(
            first_rx.recv_timeout(Duration::from_secs(3)).unwrap()["ok"],
            true
        );
        assert_eq!(
            last_rx.recv_timeout(Duration::from_secs(3)).unwrap()["ok"],
            true
        );
        assert!(matches!(
            expired_rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert_eq!(*saved_ports.lock().unwrap(), [7331, 7333]);
        assert_eq!(status.lock().unwrap().config.listen_address.port(), 7333);
        drop(worker);
    }

    #[test]
    fn overlapping_listener_edits_commit_or_restore_the_listener_and_its_clients() {
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        let (dispatch, _incoming) = server::Dispatch::new(
            gmux_platform::unix::ipc::Wake::new().unwrap(),
            Default::default(),
        );
        let mut state = State {
            dispatch: Some(dispatch),
            ..Default::default()
        };
        state
            .set(
                gmux_protocol::network::RemoteAccess {
                    enabled: true,
                    // Allocate across all interfaces so another address cannot
                    // already own the port when we later widen the listener.
                    listen_address: "0.0.0.0:0".parse().unwrap(),
                    authentication: gmux_protocol::network::Authentication::None {},
                },
                daemon,
                |_| Ok(()),
            )
            .unwrap();
        let address = std::net::SocketAddr::from((
            [127, 0, 0, 1],
            state.status().bound_address.unwrap().port(),
        ));
        state
            .set(
                gmux_protocol::network::RemoteAccess {
                    listen_address: address,
                    ..state.config.clone()
                },
                daemon,
                |_| Ok(()),
            )
            .unwrap();
        let original = state.config.clone();
        let connect = || {
            gmux_client::network::connect(
                &address.to_string(),
                &gmux_client::network::Credentials::default(),
                gmux_protocol::network::Channel::Control,
                Some(daemon),
            )
            .unwrap()
            .0
        };
        let mut client = connect();
        client
            .set_read_timeout(Some(Duration::from_millis(25)))
            .unwrap();
        let replacement = gmux_protocol::network::RemoteAccess {
            listen_address: std::net::SocketAddr::from(([0, 0, 0, 0], address.port())),
            ..original.clone()
        };
        for occupied in [false, true] {
            let _other = occupied.then(|| {
                TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 2], address.port())))
                    .unwrap()
            });
            let mut saved = false;
            let error = state
                .set(replacement.clone(), daemon, |_| {
                    saved = true;
                    anyhow::bail!("disk write failed")
                })
                .unwrap_err();
            assert_eq!(saved, !occupied, "Listener replacement failed: {error:#}");
            assert!(
                if occupied {
                    error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
                } else {
                    error.to_string().contains("disk write failed")
                },
                "occupied={occupied}: {error:#}"
            );
            assert!(state.config == original);
            assert_eq!(state.status().bound_address, Some(address));
            assert!(state.error.is_none());
            // Rollback preserves existing authenticated clients and accepts new ones.
            let error = client.peek(&mut [0]).unwrap_err();
            assert!(matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ));
            drop(connect());
        }
        state.set(replacement.clone(), daemon, |_| Ok(())).unwrap();
        assert!(state.config == replacement);
        assert_eq!(
            state.status().bound_address,
            Some(replacement.listen_address)
        );
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        drop(connect());
        // Narrowing the wildcard listener back to loopback uses the same replacement path.
        let loopback = gmux_protocol::network::RemoteAccess {
            listen_address: address,
            ..original
        };
        state.set(loopback, daemon, |_| Ok(())).unwrap();
        assert_eq!(state.status().bound_address, Some(address));
        drop(connect());
    }
}
