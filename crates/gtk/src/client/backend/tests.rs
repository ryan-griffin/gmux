use super::*;
use crate::client::{
    control::Command,
    request::{OrganizationRequest, Target},
};
use control::{InternalRequest as Internal, PublicRequest as Public, Request as Execution};
use gmux_protocol::{control, model::MachineKind};
use serde_json::json;
use std::{
    collections::HashSet,
    path::PathBuf,
    time::{Duration, Instant},
};

struct Fixture {
    path: PathBuf,
    local: DaemonId,
    store: Arc<Store>,
    endpoint: ipc::Endpoint,
    server: gmux_platform::unix::ipc::Server,
}
impl Fixture {
    fn new() -> Self {
        let local = gmux_platform::unix::identity::daemon_id().unwrap();
        let path = std::env::temp_dir().join(format!("gmux-backend-{local}"));
        std::fs::create_dir_all(&path).unwrap();
        let control = path.join("control.sock");
        let endpoint = ipc::Endpoint::unix(control.clone(), path.join("stream.sock"));
        let server = gmux_platform::unix::ipc::Server::start_at(
            control,
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        )
        .unwrap();
        let store = Store::at(path.join("state.json")).unwrap();
        Self {
            path,
            local,
            store,
            endpoint,
            server,
        }
    }
    fn backend(&self) -> Backend {
        self.backend_with_wake(gmux_platform::unix::ipc::Wake::new().unwrap())
    }
    fn backend_with_wake(&self, wake: gmux_platform::unix::ipc::Wake) -> Backend {
        Backend::new(self.endpoint.clone(), wake, self.store.clone(), self.local)
    }
    fn incoming(&self) -> gmux_platform::unix::ipc::Request {
        self.server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
    }
    fn answer(&self, request: gmux_platform::unix::ipc::Request, daemon: DaemonId) {
        let reply = control::CommandReply {
            daemon,
            home_directory: "/home/test".into(),
            machine_kind: MachineKind::Server,
            hostname: "test-host".into(),
            revision: 1,
            result: control::CommandOutput::Done { ok: true }.into(),
            execution: Default::default(),
            metadata: Vec::new(),
        };
        request
            .reply
            .send(serde_json::to_value(reply).unwrap())
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
fn execution(daemon: DaemonId, request: Execution) -> RoutedRequest {
    RoutedRequest::Execution {
        target: Target::Local(daemon),
        request,
    }
}
fn rename(name: &str) -> Execution {
    Execution::Internal(Internal::Command {
        command: control::Command::Tab(control::TabCommand::Rename {
            tab: 1,
            name: name.into(),
        }),
    })
}
fn workspace(name: &str) -> RoutedRequest {
    RoutedRequest::Organization(OrganizationRequest::Command(Command::WorkspaceAdd {
        name: name.into(),
        directory: None,
        directories: Default::default(),
        tab: None,
    }))
}
fn collect(backend: &Backend, count: usize) -> Vec<(u64, anyhow::Result<BackendReply>)> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut replies = Vec::new();
    while replies.iter().filter(|(id, _)| *id != 0).count() < count {
        replies.extend(backend.replies());
        assert!(
            Instant::now() < deadline,
            "Backend replies did not complete"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    replies
}

#[test]
fn workers_decode_snapshots_by_request_and_preserve_ordinary_response_fields() {
    let f = Fixture::new();
    let backend = f.backend();
    backend
        .request(execution(f.local, Execution::Public(Public::Status)))
        .unwrap();
    f.incoming()
        .reply
        .send(json!({"execution":"diagnostic"}))
        .unwrap();
    let replies = collect(&backend, 1);
    assert!(
        matches!(&replies[0].1, Ok(BackendReply::Execution(control::ExecutionReply::Status(value))) if value["execution"] == "diagnostic")
    );

    backend
        .request(execution(f.local, Execution::Internal(Internal::State)))
        .unwrap();
    f.incoming().reply.send(json!({"execution":{}})).unwrap();
    assert!(
        collect(&backend, 1)[0].1.is_err(),
        "Malformed snapshots must fail on the worker"
    );

    backend
        .request(execution(f.local, Execution::Internal(Internal::State)))
        .unwrap();
    f.answer(f.incoming(), f.local);
    let replies = collect(&backend, 1);
    assert!(
        matches!(&replies[0].1, Ok(BackendReply::Execution(control::ExecutionReply::Snapshot(reply))) if reply.daemon == f.local)
    );

    backend
        .request(execution(
            f.local,
            Execution::Internal(Internal::Busy { panes: vec![7] }),
        ))
        .unwrap();
    f.incoming().reply.send(json!({"busy":false})).unwrap();
    let replies = collect(&backend, 1);
    assert!(matches!(&replies[0].1,
        Ok(BackendReply::Execution(control::ExecutionReply::Busy(reply))) if !reply.busy));

    backend
        .request(execution(
            f.local,
            Execution::Internal(Internal::Busy { panes: vec![7] }),
        ))
        .unwrap();
    f.incoming()
        .reply
        .send(json!({"error":"Daemon is shutting down","busy":false}))
        .unwrap();
    assert_eq!(
        collect(&backend, 1)[0]
            .1
            .as_ref()
            .err()
            .unwrap()
            .to_string(),
        "Daemon is shutting down"
    );
}

#[test]
fn full_remote_capacity_leaves_room_for_local_daemon_and_configuration() {
    let f = Fixture::new();
    let backend = f.backend();
    // Invalid setup still allocates its independent lane without starting a handshake.
    let setup = backend
        .request(RoutedRequest::Configuration(
            gmux_client::connections::ConfigurationRequest::ConnectionAdd {
                name: None,
                address: String::new(),
                authentication: gmux_protocol::network::Authentication::None,
            },
        ))
        .unwrap();
    let replies = collect(&backend, 1);
    assert!(
        replies
            .iter()
            .any(|(id, result)| *id == setup && result.is_err())
    );
    backend
        .request(RoutedRequest::Configuration(
            gmux_client::connections::ConfigurationRequest::RemoteAccessSet {
                remote_access: gmux_protocol::network::RemoteAccess {
                    enabled: true,
                    authentication: gmux_protocol::network::Authentication::Token {
                        file: f.path.join("missing-token"),
                    },
                    ..Default::default()
                },
            },
        ))
        .unwrap();
    assert!(
        collect(&backend, 1)
            .iter()
            .all(|(_, result)| result.is_err())
    );

    let daemons: Vec<_> = std::iter::once(f.local)
        .chain(
            (0..gmux_client::connections::MAX_REMOTES)
                .map(|_| gmux_platform::unix::identity::daemon_id().unwrap()),
        )
        .collect();
    for &daemon in &daemons {
        let id = backend
            .request(execution(daemon, rename("execution")))
            .unwrap();
        f.answer(f.incoming(), daemon);
        let replies = collect(&backend, 1);
        assert!(
            replies
                .iter()
                .any(|(reply, result)| *reply == id && result.is_ok())
        );
    }
    let replacement = gmux_platform::unix::identity::daemon_id().unwrap();
    assert!(
        backend
            .request(execution(replacement, rename("overflow")))
            .is_err()
    );
    let removed = daemons[1];
    backend.retain_connections(|daemon| daemon != removed);
    backend
        .request(execution(replacement, rename("replacement")))
        .unwrap();
    f.answer(f.incoming(), replacement);
    assert!(
        collect(&backend, 1)
            .iter()
            .all(|(_, result)| result.is_ok())
    );
    assert_eq!(backend.outstanding.get(), 0);
}

#[test]
fn stalled_remote_does_not_block_other_connections_or_organization_and_preserves_its_order() {
    let f = Fixture::new();
    let backend = f.backend();
    let a = gmux_platform::unix::identity::daemon_id().unwrap();
    let b = gmux_platform::unix::identity::daemon_id().unwrap();
    let first = backend.request(execution(a, rename("a"))).unwrap();
    let held = f.incoming();
    assert_eq!(held.body["command"]["name"], "a");
    let second = backend.request(execution(a, rename("renamed-a"))).unwrap();
    let local = backend
        .request(execution(f.local, Execution::Internal(Internal::State)))
        .unwrap();
    let local_request = f.incoming();
    assert_eq!(local_request.body["method"], "_state");
    f.answer(local_request, f.local);
    let other = backend.request(execution(b, rename("b"))).unwrap();
    let other_request = f.incoming();
    assert_eq!(other_request.body["command"]["name"], "b");
    f.answer(other_request, b);
    let workspace = backend.request(workspace("Project")).unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1234,
                ..Default::default()
            },
            f.store.revision(),
        )
        .unwrap();
    let replies = collect(&backend, 3);
    let completed: HashSet<_> = replies
        .iter()
        .filter(|(_, result)| result.is_ok())
        .map(|(id, _)| *id)
        .collect();
    assert!(completed.is_superset(&HashSet::from([local, other, workspace])));
    assert!(!completed.contains(&first) && !completed.contains(&second));
    let deadline = Instant::now() + Duration::from_secs(2);
    while f.store.snapshot().0.desktop.width != 1234 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    f.answer(held, a);
    let next = f.incoming();
    assert_eq!(next.body["command"]["name"], "renamed-a");
    f.answer(next, a);
    let replies = collect(&backend, 2);
    assert_eq!(
        replies
            .iter()
            .filter(|(id, _)| *id != 0)
            .map(|(id, result)| {
                result.as_ref().unwrap();
                *id
            })
            .collect::<Vec<_>>(),
        [first, second]
    );
    assert_eq!(backend.outstanding.get(), 0);
}

#[test]
fn removing_a_connection_cancels_its_requests_and_shutdown_flushes_the_latest_save() {
    let f = Fixture::new();
    let backend = f.backend();
    let a = gmux_platform::unix::identity::daemon_id().unwrap();
    let first = backend.request(execution(a, rename("a"))).unwrap();
    let held = f.incoming();
    let second = backend.request(execution(a, rename("a"))).unwrap();
    let before = Instant::now();
    backend.retain_connections(|daemon| daemon == f.local);
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "Removal waited for a network timeout"
    );
    let replies = collect(&backend, 2);
    assert_eq!(
        replies.iter().map(|(id, _)| *id).collect::<HashSet<_>>(),
        HashSet::from([first, second])
    );
    assert!(
        replies
            .iter()
            .all(|(_, result)| result.as_ref().err().unwrap().to_string() == "Request canceled")
    );
    assert!(backend.workers.borrow().is_empty());
    assert!(
        f.server.receiver.try_recv().is_err(),
        "A queued remote request was sent after cancellation"
    );
    drop(held);
    // A new queue can use the same daemon after removal without reusing request IDs.
    let third = backend.request(execution(a, rename("a"))).unwrap();
    assert!(third > second);
    let held = f.incoming();
    backend.request(execution(a, rename("a"))).unwrap();
    backend.request(workspace("Before close")).unwrap();
    backend.request(workspace("Queued edit")).unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1300,
                ..Default::default()
            },
            f.store.revision(),
        )
        .unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1400,
                ..Default::default()
            },
            f.store.revision(),
        )
        .unwrap();
    let before = Instant::now();
    backend.shutdown();
    assert!(
        backend
            .request(execution(f.local, Execution::Internal(Internal::State)))
            .is_err()
    );
    drop(backend);
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "Closing waited for a network timeout"
    );
    let reopened = Store::at(f.path.join("state.json")).unwrap();
    assert_eq!(reopened.snapshot().0.desktop.width, 1400);
    assert_eq!(
        reopened
            .snapshot()
            .0
            .catalog
            .workspaces
            .iter()
            .map(|workspace| workspace.name.as_str())
            .collect::<Vec<_>>(),
        ["Before close", "Queued edit"]
    );
    assert!(f.server.receiver.try_recv().is_err());
    drop(held);
}

#[test]
fn removing_the_default_remote_cancels_its_execution_queue() {
    let f = Fixture::new();
    let backend = f.backend();
    let request = backend
        .request(execution(f.local, rename("default")))
        .unwrap();
    let held = f.incoming();
    let before = Instant::now();
    backend.retain_connections(|_| false);
    let replies = collect(&backend, 1);
    assert!(before.elapsed() < Duration::from_secs(1));
    assert_eq!(replies[0].0, request);
    assert_eq!(
        replies[0].1.as_ref().err().unwrap().to_string(),
        "Request canceled"
    );
    assert!(backend.workers.borrow().is_empty());
    drop(held);
}

#[test]
fn backend_queue_skips_expired_local_requests_and_forwards_remaining_deadline() {
    let f = Fixture::new();
    let backend = f.backend();
    let now = Instant::now();

    // Already-expired request is rejected without consuming queue capacity or hitting the daemon.
    let already_expired = gmux_platform::unix::ipc::RequestState::with_deadline(now);
    assert!(
        backend
            .request_with_state(execution(f.local, rename("gone")), Some(already_expired))
            .is_err()
    );
    assert_eq!(backend.available_requests(), 128);
    assert!(f.server.receiver.try_recv().is_err());

    let first_id = backend
        .request(execution(f.local, rename("first")))
        .unwrap();
    let first = f.incoming();
    let deadline = Instant::now() + Duration::from_secs(10);
    let queued = gmux_platform::unix::ipc::RequestState::with_deadline(deadline);
    let expired_id = backend
        .request_with_state(execution(f.local, rename("expired")), Some(queued.clone()))
        .unwrap();
    let forwarded_id = backend
        .request_with_state(
            execution(f.local, rename("forwarded")),
            Some(gmux_platform::unix::ipc::RequestState::with_deadline(
                deadline,
            )),
        )
        .unwrap();

    // Expire the queued command while the worker is still awaiting the first reply.
    assert!(queued.cancel_if_pending());
    f.answer(first, f.local);
    let forwarded = f.incoming();
    assert_eq!(forwarded.body["command"]["name"], "forwarded");
    assert!(forwarded.state.deadline() <= deadline);
    assert!(forwarded.state.begin());
    f.answer(forwarded, f.local);

    let replies = collect(&backend, 3);
    assert_eq!(backend.available_requests(), 128);
    let reply_for = |id| &replies.iter().find(|(reply, _)| *reply == id).unwrap().1;
    assert!(reply_for(first_id).is_ok());
    assert!(reply_for(expired_id).is_err());
    assert!(reply_for(forwarded_id).is_ok());
}

#[test]
fn local_new_emits_started_event_before_a_delayed_or_timed_out_reply() {
    let f = Fixture::new();
    let backend = f.backend();
    let id = backend
        .request(execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: Some("Delayed".into()),
                },
            }),
        ))
        .unwrap();
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    let other = gmux_platform::unix::identity::daemon_id().unwrap();
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 9,
            pane: 10,
        },
        Some("Delayed".into()),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let started = loop {
        let events = backend.events();
        assert!(events.replies.is_empty(), "Final reply arrived prematurely");
        if !events.started.is_empty() {
            break events.started;
        }
        assert!(Instant::now() < deadline, "Started event did not arrive");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].0, id);
    assert_eq!(started[0].1.daemon, f.local);
    assert_eq!(started[0].1.tab, 9);
    assert_eq!(started[0].1.pane, 10);
    assert_eq!(started[0].1.name, "Delayed");
    assert_eq!(backend.available_requests(), 127);

    incoming
        .reply
        .send(
            gmux_platform::unix::ipc::RequestTimeout::started(Some(
                gmux_platform::unix::ipc::StartedIds {
                    daemon: f.local,
                    tab: 9,
                    pane: 10,
                },
            ))
            .to_json(),
        )
        .unwrap();
    let replies = collect(&backend, 1);
    assert_eq!(replies[0].0, id);
    let timeout = replies[0]
        .1
        .as_ref()
        .err()
        .unwrap()
        .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
        .unwrap();
    assert_eq!(
        timeout.outcome,
        gmux_platform::unix::ipc::TimeoutOutcome::Started
    );
    assert_eq!(
        timeout.started,
        Some(gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 9,
            pane: 10,
        })
    );
    assert_eq!(backend.available_requests(), 128);

    // Mismatched daemon identity in started is rejected without emitting a started event.
    let id = backend
        .request(execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: Some("Wrong".into()),
                },
            }),
        ))
        .unwrap();
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: other,
            tab: 11,
            pane: 12,
        },
        Some("Wrong".into()),
    );
    incoming
        .reply
        .send(gmux_platform::unix::ipc::RequestTimeout::unknown().to_json())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = backend.events();
        assert!(
            events.started.is_empty(),
            "Accepted mismatched started daemon"
        );
        if !events.replies.is_empty() {
            assert_eq!(events.replies[0].0, id);
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(backend.available_requests(), 128);
}

fn wait_for_wakes(wake: &gmux_platform::unix::ipc::Wake, expected: u64) {
    use std::os::fd::AsRawFd;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut total = 0u64;
    let mut fd = libc::pollfd {
        fd: wake.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while total < expected {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "Timed out waiting for worker events ({total}/{expected})"
        );
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        assert!(
            ready >= 0,
            "poll failed: {}",
            std::io::Error::last_os_error()
        );
        if ready == 0 {
            continue;
        }
        let mut count = 0u64;
        let n = unsafe { libc::read(wake.as_raw_fd(), (&mut count as *mut u64).cast(), 8) };
        assert_eq!(
            n,
            8,
            "eventfd read failed: {}",
            std::io::Error::last_os_error()
        );
        total += count;
    }
}

#[test]
fn started_and_final_arrive_together_and_assignments_bypass_general_saturation() {
    let f = Fixture::new();
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let backend = f.backend_with_wake(wake.clone());
    let local_new = execution(
        f.local,
        Execution::Internal(Internal::Command {
            command: control::Command::New {
                directory: None,
                name: Some("Burst".into()),
            },
        }),
    );
    assert!(local_new.is_local_new());
    assert!(
        !RoutedRequest::Execution {
            target: Target::Remote {
                name: "remote".into(),
                daemon: f.local,
            },
            request: Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: None,
                },
            }),
        }
        .is_local_new()
    );
    assert!(!execution(f.local, rename("not-new")).is_local_new());
    assert!(
        !execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::Tab(control::TabCommand::Split {
                    pane: Some(2),
                    down: false,
                }),
            }),
        )
        .is_local_new()
    );

    // Emit started and final back-to-back, then retire the worker immediately.
    let id = backend.request(local_new).unwrap();
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 21,
            pane: 22,
        },
        Some("Burst".into()),
    );
    incoming
        .reply
        .send(
            gmux_platform::unix::ipc::RequestTimeout::started(Some(
                gmux_platform::unix::ipc::StartedIds {
                    daemon: f.local,
                    tab: 21,
                    pane: 22,
                },
            ))
            .to_json(),
        )
        .unwrap();
    // Wait until the worker signals both started and final enqueue without
    // draining either channel, then retire and drain once.
    wait_for_wakes(&wake, 2);
    backend.retain_connections(|_| false);
    let events = backend.events();
    assert_eq!(events.started.len(), 1);
    assert_eq!(events.started[0].0, id);
    assert_eq!(events.started[0].1.tab, 21);
    assert_eq!(events.replies.len(), 1);
    assert_eq!(events.replies[0].0, id);
    assert_eq!(
        events.replies[0]
            .1
            .as_ref()
            .err()
            .unwrap()
            .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
            .unwrap()
            .outcome,
        gmux_platform::unix::ipc::TimeoutOutcome::Started
    );
    assert_eq!(backend.available_requests(), 128);

    // Block W0 on the store lock, fill the organization queue (128 queued
    // entries after W0 is popped), and verify required assignment fails
    // predictably once the organization queue itself is full.
    let lock_path = f.path.join(".state.json.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) },
        0
    );
    let tab = crate::client::model::DesktopTab {
        reference: crate::client::model::TabRef {
            daemon: f.local,
            id: 21,
        },
        workspace: None,
        layout: crate::client::model::Layout::Pane(crate::client::model::PaneRef {
            daemon: f.local,
            id: 22,
        }),
        active: crate::client::model::PaneRef {
            daemon: f.local,
            id: 22,
        },
        name: "Burst".into(),
    };
    backend.request(workspace("W0")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !f.store.is_editing() {
        assert!(Instant::now() < deadline, "W0 did not acquire store lock");
        std::thread::yield_now();
    }
    for i in 1..128 {
        backend.request(workspace(&format!("W{i}"))).unwrap();
    }
    assert_eq!(backend.available_requests(), 0);
    // 127 queued after W0 was popped; first assign fills slot 128, second fails.
    backend.assign(tab.clone()).unwrap();
    assert_eq!(backend.available_requests(), 0);
    assert_eq!(
        backend.assign(tab.clone()).unwrap_err().to_string(),
        "Request queue is full"
    );
    let state = gmux_platform::unix::ipc::RequestState::with_deadline(
        Instant::now() + Duration::from_secs(2),
    );
    let err = backend
        .request_with_state(workspace("W-overflow"), Some(state))
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
            .unwrap()
            .outcome,
        gmux_platform::unix::ipc::TimeoutOutcome::NotStarted
    );
    assert_eq!(err.to_string(), "Request queue is full");
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_UN) },
        0
    );
    let _ = collect(&backend, 129);
    assert_eq!(backend.available_requests(), 128);

    // Forwarded local split propagates ID-only progress into RequestState
    // without emitting a started-tab event.
    let split = execution(
        f.local,
        Execution::Internal(Internal::Command {
            command: control::Command::Tab(control::TabCommand::Split {
                pane: Some(2),
                down: false,
            }),
        }),
    );
    assert!(!split.is_local_new());
    assert!(split.needs_started_ids());
    for req in [
        Execution::Internal(Internal::Execution {
            request: control::ExecutionRequest::New {
                directory: None,
                name: Some("Inner".into()),
            },
        }),
        Execution::Internal(Internal::Execution {
            request: control::ExecutionRequest::Split {
                pane: 2,
                down: false,
            },
        }),
        Execution::Layout(control::Command::New {
            directory: None,
            name: None,
        }),
        Execution::Layout(control::Command::Tab(control::TabCommand::Split {
            pane: Some(2),
            down: false,
        })),
    ] {
        let routed = execution(f.local, req);
        assert!(!routed.is_local_new());
        assert!(routed.needs_started_ids());
    }
    assert!(
        !execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: None,
                },
            }),
        )
        .needs_started_ids()
    );
    assert!(!execution(f.local, rename("not-new")).needs_started_ids());
    let split_state = gmux_platform::unix::ipc::RequestState::with_deadline(
        Instant::now() + Duration::from_secs(2),
    );
    let split_id = backend
        .request_with_state(split, Some(split_state.clone()))
        .unwrap();
    let incoming = f.incoming();
    assert!(incoming.reply.wants_started());
    assert!(incoming.state.begin());
    let split_ids = gmux_platform::unix::ipc::StartedIds {
        daemon: f.local,
        tab: 1,
        pane: 3,
    };
    incoming.reply.send_committed(split_ids, None);
    drop(incoming.reply);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = backend.events();
        assert!(events.started.is_empty(), "{:?}", events.started);
        if let Some((id, result)) = events.replies.into_iter().next() {
            assert_eq!(id, split_id);
            let err = result.err().unwrap();
            let timeout = err
                .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
                .unwrap();
            assert_eq!(
                timeout.outcome,
                gmux_platform::unix::ipc::TimeoutOutcome::Started
            );
            assert_eq!(timeout.started, Some(split_ids));
            assert_eq!(split_state.started_ids(), Some(split_ids));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Timed out waiting for split reply"
        );
        std::thread::yield_now();
    }
    assert_eq!(backend.available_requests(), 128);

    // Fill all 128 general slots with execution requests while leaving the
    // organization queue free: required assignment succeeds without a spare slot.
    let mut held = Vec::new();
    for i in 0..128 {
        backend
            .request(execution(
                f.local,
                if i == 0 {
                    rename("head")
                } else {
                    rename("queued")
                },
            ))
            .unwrap();
    }
    held.push(f.incoming());
    assert_eq!(backend.available_requests(), 0);
    let assign_id = backend.assign(tab).unwrap();
    assert_eq!(backend.available_requests(), 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = backend.events();
        if let Some((_, result)) = events.replies.into_iter().find(|(id, _)| *id == assign_id) {
            result.unwrap();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Assignment stalled behind full execution queue"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    for req in held {
        f.answer(req, f.local);
    }
    for _ in 1..128 {
        f.answer(f.incoming(), f.local);
    }
    let _ = collect(&backend, 128);
    assert_eq!(backend.available_requests(), 128);
}

#[test]
fn reserved_local_new_assignment_survives_queue_saturation_and_teardown() {
    let f = Fixture::new();
    let backend = f.backend();
    let local_new = |name: &str| {
        execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: Some(name.into()),
                },
            }),
        )
    };
    let ws = match f
        .store
        .command(
            f.local,
            Command::WorkspaceAdd {
                name: "Keep".into(),
                directory: None,
                directories: Default::default(),
                tab: None,
            },
        )
        .unwrap()
    {
        crate::client::control::CommandOutput::Workspace { workspace } => workspace,
        _ => panic!("Expected Workspace output"),
    };
    let lock_path = f.path.join(".state.json.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) },
        0
    );

    // Block W0 on the store lock, admit local New with reserved assignment,
    // fill the remaining 126 general slots, then let an automatic save_desktop
    // occupy slot 127 so queue.len() + reserved == 128.
    backend.request(workspace("W0")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !f.store.is_editing() {
        assert!(Instant::now() < deadline, "W0 did not acquire store lock");
        std::thread::yield_now();
    }
    let new_id = backend
        .request_with_assignment(local_new("Reserved"), None, Some(Some(ws)))
        .unwrap();
    for i in 1..127 {
        backend.request(workspace(&format!("W{i}"))).unwrap();
    }
    backend
        .save_desktop(f.store.snapshot().0.desktop.clone(), f.store.revision())
        .unwrap();
    let dummy_tab = crate::client::model::DesktopTab {
        reference: crate::client::model::TabRef {
            daemon: f.local,
            id: 99,
        },
        workspace: Some(ws),
        layout: crate::client::model::Layout::Pane(crate::client::model::PaneRef {
            daemon: f.local,
            id: 100,
        }),
        active: crate::client::model::PaneRef {
            daemon: f.local,
            id: 100,
        },
        name: "Dummy".into(),
    };
    assert!(
        backend
            .assign(dummy_tab)
            .unwrap_err()
            .is::<ipc::QueueFull>()
    );
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 41,
            pane: 42,
        },
        Some("Reserved".into()),
    );
    f.answer(incoming, f.local);
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_UN) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got_assigned = false;
    let mut seen_replies = 0;
    while !got_assigned || seen_replies < 128 {
        let events = backend.events();
        if let Some((id, result)) = events.assigned.into_iter().next() {
            assert_eq!(id, new_id);
            assert!(result.is_ok(), "{:?}", result.err());
            got_assigned = true;
        }
        seen_replies += events.replies.len();
        if !got_assigned || seen_replies < 128 {
            assert!(
                Instant::now() < deadline,
                "Reserved assignment or queued replies did not complete"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let snapshot = f.store.snapshot().0;
    assert!(
        snapshot.desktop.tabs.iter().any(|tab| tab.reference
            == crate::client::model::TabRef {
                daemon: f.local,
                id: 41,
            }
            && tab.workspace == Some(ws)),
        "Tab 41 was not assigned to workspace {ws}"
    );

    // Teardown race: shut down backend right after the daemon commits `started`
    // without draining Backend::events first; the committed assignment still flushes.
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let teardown_backend = f.backend_with_wake(wake.clone());
    teardown_backend
        .request_with_assignment(local_new("Closing"), None, Some(Some(ws)))
        .unwrap();
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 51,
            pane: 52,
        },
        Some("Closing".into()),
    );
    wait_for_wakes(&wake, 1);
    teardown_backend.shutdown();
    drop(incoming.reply);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !teardown_backend.is_finished() {
        assert!(
            Instant::now() < deadline,
            "Retired backend did not finish flushing assignment"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let snapshot = f.store.snapshot().0;
    assert!(
        snapshot.desktop.tabs.iter().any(|tab| tab.reference
            == crate::client::model::TabRef {
                daemon: f.local,
                id: 51,
            }
            && tab.workspace == Some(ws)),
        "Tab 51 was not assigned to workspace {ws}"
    );

    // Automatic save_desktop failures (id == 0) remain visible in events.replies
    // without consuming general request capacity.
    let backend = f.backend();
    let state_path = f.path.join("state.json");
    let saved_state = std::fs::read(&state_path).unwrap();
    std::fs::write(&state_path, b"{broken").unwrap();
    backend
        .save_desktop(f.store.snapshot().0.desktop.clone(), f.store.revision())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = backend.events();
        if let Some((id, result)) = events.replies.into_iter().next() {
            assert_eq!(id, 0);
            assert!(result.is_err());
            assert_eq!(backend.available_requests(), 128);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "save_desktop error was not surfaced"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    std::fs::write(&state_path, &saved_state).unwrap();

    // Retiring an execution lane while its reserved assignment is still stalled
    // on organization must still deliver the assignment completion.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) },
        0
    );
    let stalled_id = backend
        .request_with_assignment(local_new("Retired"), None, Some(Some(ws)))
        .unwrap();
    let incoming = f.incoming();
    assert!(incoming.state.begin());
    incoming.reply.send_committed(
        gmux_platform::unix::ipc::StartedIds {
            daemon: f.local,
            tab: 61,
            pane: 62,
        },
        Some("Retired".into()),
    );
    f.answer(incoming, f.local);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !f.store.is_editing() {
        assert!(
            Instant::now() < deadline,
            "Reserved assignment did not reach store lock"
        );
        std::thread::yield_now();
    }
    backend.retain_connections(|_| false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !backend.retired.borrow().is_empty() {
        let _ = backend.events();
        assert!(
            Instant::now() < deadline,
            "Retired execution lane did not finish"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_UN) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let events = backend.events();
        if let Some((id, result)) = events.assigned.into_iter().next() {
            assert_eq!(id, stalled_id);
            assert!(result.is_ok(), "{:?}", result.err());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Assignment reply lost after retiring execution lane"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn forwarded_local_new_handles_upstream_disconnect_for_both_orderings() {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let f = Fixture::new();
    let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
    let backend = f.backend_with_wake(wake.clone());
    let upstream_path = f.path.join("upstream.ui");
    let upstream = gmux_platform::unix::ipc::Server::start_at(
        upstream_path.clone(),
        gmux_platform::unix::ipc::Wake::new().unwrap(),
    )
    .unwrap();
    let local_new = || {
        execution(
            f.local,
            Execution::Internal(Internal::Command {
                command: control::Command::New {
                    directory: None,
                    name: Some("Forwarded".into()),
                },
            }),
        )
    };
    let ws = match f
        .store
        .command(
            f.local,
            Command::WorkspaceAdd {
                name: "Work".into(),
                directory: None,
                directories: Default::default(),
                tab: None,
            },
        )
        .unwrap()
    {
        crate::client::control::CommandOutput::Workspace { workspace } => workspace,
        _ => panic!("Expected workspace output"),
    };
    let base_revision = f.store.revision();

    for claimed in [true, false] {
        let mut client = UnixStream::connect(&upstream_path).unwrap();
        let state = gmux_platform::unix::ipc::RequestState::with_deadline(
            Instant::now() + Duration::from_secs(5),
        );
        let line =
            gmux_platform::unix::ipc::encode_request(&json!({"method": "new"}), Some(&state))
                .unwrap();
        client.write_all(&line).unwrap();
        let up_req = upstream
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let id = backend
            .request_with_assignment(local_new(), Some(up_req.state), Some(Some(ws)))
            .unwrap();
        let incoming = f.incoming();
        if claimed {
            assert!(incoming.state.begin());
        }
        client.shutdown(Shutdown::Both).unwrap();
        drop(client);
        // Wait for GTK to half-close its downstream write side after observing upstream loss.
        let peer = incoming.state.peer_stream().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!((&*peer).read(&mut [0u8; 1]).unwrap(), 0);
        drop(peer);

        let mut incoming = Some(incoming);
        if claimed {
            incoming.as_ref().unwrap().reply.send_committed(
                gmux_platform::unix::ipc::StartedIds {
                    daemon: f.local,
                    tab: 71,
                    pane: 72,
                },
                Some("Claimed".into()),
            );
        } else {
            assert!(!incoming.as_ref().unwrap().state.begin());
            drop(incoming.take());
        }

        let (mut got_started, mut got_assigned, mut got_reply) = (false, false, false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(got_reply && (!claimed || (got_started && got_assigned))) {
            assert!(Instant::now() < deadline, "Timed out (claimed={claimed})");
            let events = backend.events();
            if claimed {
                for (event_id, tab) in events.started {
                    assert_eq!(event_id, id);
                    assert_eq!((tab.daemon, tab.tab, tab.pane), (f.local, 71, 72));
                    assert!(!got_started);
                    got_started = true;
                }
                for (event_id, result) in events.assigned {
                    assert_eq!(event_id, id);
                    assert!(result.is_ok());
                    assert!(!got_assigned);
                    got_assigned = true;
                }
            } else {
                assert!(events.started.is_empty());
                assert!(events.assigned.is_empty());
            }
            for (event_id, result) in events.replies {
                assert_eq!(event_id, id);
                assert!(!got_reply);
                if claimed {
                    assert!(result.is_ok());
                } else {
                    let Err(err) = result else {
                        panic!("Expected not_started error");
                    };
                    assert_eq!(
                        err.downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
                            .unwrap()
                            .outcome,
                        gmux_platform::unix::ipc::TimeoutOutcome::NotStarted
                    );
                }
                got_reply = true;
            }
            if claimed
                && got_started
                && let Some(req) = incoming.take()
            {
                f.answer(req, f.local);
                continue;
            }
            if !(got_reply && (!claimed || (got_started && got_assigned))) {
                wait_for_wakes(&wake, 1);
            }
        }
        assert_eq!(f.store.revision(), base_revision + 1);
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(f.path.join("state.json")).unwrap()).unwrap();
        let tabs = persisted["desktop"]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0]["reference"], json!({"daemon": f.local, "id": 71}));
        assert_eq!(tabs[0]["workspace"], ws);
        assert_eq!(backend.available_requests(), 128);
    }

    // Worker shutdown on UI-originated local New (no upstream peer) also half-closes
    // with SHUT_WR, cancels unclaimed work, and flushes committed workspace assignments
    // without waiting for the daemon's final save reply.
    for (claimed, tab_id) in [(true, 81), (false, 83)] {
        let teardown = f.backend_with_wake(gmux_platform::unix::ipc::Wake::new().unwrap());
        let before_rev = f.store.revision();
        teardown
            .request_with_assignment(local_new(), None, Some(Some(ws)))
            .unwrap();
        let incoming = f.incoming();
        if claimed {
            assert!(incoming.state.begin());
        }
        teardown.shutdown();
        let peer = incoming.state.peer_stream().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!((&*peer).read(&mut [0u8; 1]).unwrap(), 0);
        drop(peer);
        let mut incoming = Some(incoming);
        if claimed {
            incoming.as_ref().unwrap().reply.send_committed(
                gmux_platform::unix::ipc::StartedIds {
                    daemon: f.local,
                    tab: tab_id,
                    pane: tab_id + 1,
                },
                Some("Teardown".into()),
            );
        } else {
            assert!(!incoming.as_ref().unwrap().state.begin());
            drop(incoming.take());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !teardown.is_finished() {
            assert!(
                Instant::now() < deadline,
                "Teardown stalled (claimed={claimed})"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(f.path.join("state.json")).unwrap()).unwrap();
        let tabs = persisted["desktop"]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 2);
        if claimed {
            assert_eq!(f.store.revision(), before_rev + 1);
            assert!(tabs.iter().any(|tab| tab["reference"]
                == json!({"daemon": f.local, "id": tab_id})
                && tab["workspace"] == ws));
        } else {
            assert_eq!(f.store.revision(), before_rev);
        }
        drop(incoming);
    }
}
