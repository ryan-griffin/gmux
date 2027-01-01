use super::*;
use crate::client::model::TabRef;
use crate::client::{control::Command, request::Target};
use control::{InternalRequest as Internal, PublicRequest as Public, Request as Execution};
use gmux_platform::unix::ipc::CommittedCreation;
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
        Backend::new(
            self.endpoint.clone(),
            gmux_platform::unix::ipc::Wake::new().unwrap(),
            self.store.clone(),
            self.local,
        )
    }
    fn incoming(&self) -> gmux_platform::unix::ipc::Request {
        self.server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
    }
    fn answer(&self, request: gmux_platform::unix::ipc::Request, daemon: DaemonId) {
        self.answer_with(
            request,
            daemon,
            control::CommandOutput::Done { ok: true }.into(),
        );
    }
    fn answer_with(
        &self,
        request: gmux_platform::unix::ipc::Request,
        daemon: DaemonId,
        result: control::CommandResult,
    ) {
        let reply = control::CommandReply {
            daemon,
            home_directory: "/home/test".into(),
            machine_kind: MachineKind::Server,
            hostname: "test-host".into(),
            revision: 1,
            result,
            execution: Default::default(),
            metadata: Vec::new(),
        };
        request
            .reply
            .send(serde_json::to_value(reply).unwrap())
            .unwrap();
    }
}
impl Fixture {
    fn add_workspace(&self, backend: &Backend) -> u64 {
        backend.request(workspace("Project"), None).unwrap();
        assert!(collect(backend, 1)[0].1.is_ok());
        self.store.snapshot().0.catalog.workspaces[0].id
    }
    /// Report a live creation the way the daemon does, before its save finishes.
    fn commit(&self, request: &gmux_platform::unix::ipc::Request) -> TabRef {
        assert!(request.state.begin());
        request.state.record_started(CommittedCreation {
            daemon: self.local,
            tab: 1,
            pane: 2,
        });
        TabRef {
            daemon: self.local,
            id: 1,
        }
    }
    fn wait_for_assignment(&self, tab: TabRef, workspace: u64) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.store.snapshot().0.assignments.get(&tab) != Some(&workspace) {
            assert!(Instant::now() < deadline, "The tab was not assigned");
            std::thread::sleep(Duration::from_millis(1));
        }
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
        workspace: None,
    }
}
fn create_in(daemon: DaemonId, workspace: u64) -> RoutedRequest {
    RoutedRequest::Execution {
        target: Target::Local(daemon),
        request: Execution::Internal(Internal::Command {
            command: control::Command::New {
                command: Vec::new(),
                directory: None,
                name: None,
            },
        }),
        workspace: Some(workspace),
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
    RoutedRequest::Organization(Command::WorkspaceAdd {
        name: name.into(),
        directory: None,
        directories: Default::default(),
        tab: None,
    })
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
        .request(
            execution(f.local, Execution::Public(Public::Status {})),
            None,
        )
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
        .request(
            execution(f.local, Execution::Internal(Internal::State {})),
            None,
        )
        .unwrap();
    f.incoming().reply.send(json!({"execution":{}})).unwrap();
    assert!(
        collect(&backend, 1)[0].1.is_err(),
        "Malformed snapshots must fail on the worker"
    );

    backend
        .request(
            execution(f.local, Execution::Internal(Internal::State {})),
            None,
        )
        .unwrap();
    f.answer(f.incoming(), f.local);
    let replies = collect(&backend, 1);
    assert!(
        matches!(&replies[0].1, Ok(BackendReply::Execution(control::ExecutionReply::Snapshot(reply))) if reply.daemon == f.local)
    );

    backend
        .request(
            execution(
                f.local,
                Execution::Internal(Internal::Busy { panes: vec![7] }),
            ),
            None,
        )
        .unwrap();
    f.incoming().reply.send(json!({"busy":false})).unwrap();
    let replies = collect(&backend, 1);
    assert!(matches!(&replies[0].1,
        Ok(BackendReply::Execution(control::ExecutionReply::Busy(reply))) if !reply.busy));

    backend
        .request(
            execution(
                f.local,
                Execution::Internal(Internal::Busy { panes: vec![7] }),
            ),
            None,
        )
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
        .request(
            RoutedRequest::Configuration(
                gmux_client::connections::ConfigurationRequest::ConnectionAdd {
                    name: None,
                    address: String::new(),
                    authentication: gmux_protocol::network::Authentication::None {},
                },
            ),
            None,
        )
        .unwrap();
    let replies = collect(&backend, 1);
    assert!(
        replies
            .iter()
            .any(|(id, result)| *id == setup && result.is_err())
    );
    backend
        .request(
            RoutedRequest::Configuration(
                gmux_client::connections::ConfigurationRequest::RemoteAccessSet {
                    remote_access: gmux_protocol::network::RemoteAccessChanges {
                        enabled: Some(true),
                        authentication: Some(gmux_protocol::network::Authentication::Token {
                            file: f.path.join("missing-token"),
                        }),
                        ..Default::default()
                    },
                },
            ),
            None,
        )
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
            .request(execution(daemon, rename("execution")), None)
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
            .request(execution(replacement, rename("overflow")), None)
            .is_err()
    );
    let removed = daemons[1];
    backend.retain_connections(|daemon| daemon != removed);
    backend
        .request(execution(replacement, rename("replacement")), None)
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
    let first = backend.request(execution(a, rename("a")), None).unwrap();
    let held = f.incoming();
    assert_eq!(held.body["command"]["name"], "a");
    let second = backend
        .request(execution(a, rename("renamed-a")), None)
        .unwrap();
    let local = backend
        .request(
            execution(f.local, Execution::Internal(Internal::State {})),
            None,
        )
        .unwrap();
    let local_request = f.incoming();
    assert_eq!(local_request.body["method"], "_state");
    f.answer(local_request, f.local);
    let other = backend.request(execution(b, rename("b")), None).unwrap();
    let other_request = f.incoming();
    assert_eq!(other_request.body["command"]["name"], "b");
    f.answer(other_request, b);
    let workspace = backend.request(workspace("Project"), None).unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1234,
                ..Default::default()
            },
            ObservedTabs::new(),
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
    let first = backend.request(execution(a, rename("a")), None).unwrap();
    let held = f.incoming();
    let second = backend.request(execution(a, rename("a")), None).unwrap();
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
    let third = backend.request(execution(a, rename("a")), None).unwrap();
    assert!(third > second);
    let held = f.incoming();
    backend.request(execution(a, rename("a")), None).unwrap();
    backend.request(workspace("Before close"), None).unwrap();
    backend.request(workspace("Queued edit"), None).unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1300,
                ..Default::default()
            },
            ObservedTabs::new(),
        )
        .unwrap();
    backend
        .save_desktop(
            DesktopState {
                width: 1400,
                ..Default::default()
            },
            ObservedTabs::new(),
        )
        .unwrap();
    let before = Instant::now();
    backend.shutdown();
    assert!(
        backend
            .request(
                execution(f.local, Execution::Internal(Internal::State {})),
                None
            )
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
        .request(execution(f.local, rename("default")), None)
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
fn canceled_request_state_skips_queued_execution_and_organization_work() {
    use gmux_platform::unix::ipc::{RequestTimeout, TimeoutOutcome};

    let f = Fixture::new();
    let backend = f.backend();

    // (a) Execution queued behind an unanswered request on the same lane.
    let first = backend
        .request(execution(f.local, rename("first")), None)
        .unwrap();
    let held = f.incoming();
    let exec_state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
    let skipped = backend
        .request(
            execution(f.local, rename("skipped")),
            Some(exec_state.clone()),
        )
        .unwrap();
    assert!(exec_state.cancel_if_pending());
    f.answer(held, f.local);
    let replies = collect(&backend, 2);
    assert!(replies.iter().any(|(id, r)| *id == first && r.is_ok()));
    let skipped_err = replies
        .iter()
        .find(|(id, _)| *id == skipped)
        .unwrap()
        .1
        .as_ref()
        .err()
        .unwrap();
    assert_eq!(
        skipped_err
            .downcast_ref::<RequestTimeout>()
            .unwrap()
            .outcome,
        TimeoutOutcome::NotStarted
    );
    assert!(
        f.server
            .receiver
            .recv_timeout(Duration::from_millis(50))
            .is_err()
    );

    // (b) Organization request with a cancelled state changes nothing in the store.
    let org_state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
    assert!(org_state.cancel_if_pending());
    let org_id = backend
        .request(workspace("ShouldNotExist"), Some(org_state))
        .unwrap();
    let replies = collect(&backend, 1);
    assert_eq!(replies[0].0, org_id);
    let org_err = replies[0].1.as_ref().err().unwrap();
    assert_eq!(
        org_err.downcast_ref::<RequestTimeout>().unwrap().outcome,
        TimeoutOutcome::NotStarted
    );
    assert!(f.store.snapshot().0.catalog.workspaces.is_empty());
}

#[test]
fn a_new_tab_joins_its_workspace_before_its_save_and_reports_one_result() {
    let f = Fixture::new();
    let backend = f.backend();
    let workspace = f.add_workspace(&backend);
    let created = || control::CommandResult {
        output: control::CommandOutput::New { tab: 1, pane: 2 },
        warning: Some("Could not save execution".into()),
    };
    let warning = |backend: &Backend| {
        let mut replies = collect(backend, 1);
        let Ok(BackendReply::Execution(reply)) = replies.remove(0).1 else {
            panic!("Expected a creation reply")
        };
        reply.into_snapshot().unwrap().result.warning.unwrap()
    };

    // A forwarded caller learns the IDs at the same time.
    let caller = RequestState::originating();
    backend
        .request(create_in(f.local, workspace), Some(caller.clone()))
        .unwrap();
    let request = f.incoming();
    let tab = f.commit(&request);
    f.wait_for_assignment(tab, workspace);
    assert_eq!(caller.started_ids().unwrap().tab, tab.id);
    assert!(backend.replies().is_empty());
    f.answer_with(request, f.local, created());
    assert_eq!(warning(&backend), "Could not save execution");

    // A failed assignment keeps the created tab's result.
    backend
        .request(create_in(f.local, workspace + 1), None)
        .unwrap();
    let request = f.incoming();
    f.commit(&request);
    f.answer_with(request, f.local, created());
    assert_eq!(
        warning(&backend),
        "Could not save execution; Could not add the tab to its workspace: Workspace does not exist"
    );
}

#[test]
fn closing_a_window_still_assigns_the_tab_it_was_creating() {
    let f = Fixture::new();
    let backend = f.backend();
    let workspace = f.add_workspace(&backend);
    backend
        .request(create_in(f.local, workspace), None)
        .unwrap();
    let request = f.incoming();
    backend.shutdown();
    let tab = f.commit(&request);
    // The daemon's save never finishes, and closing does not wait for it.
    let before = Instant::now();
    drop(backend);
    assert!(before.elapsed() < Duration::from_secs(1));
    let reopened = Store::at(f.path.join("state.json")).unwrap();
    assert_eq!(
        reopened.snapshot().0.assignments.get(&tab),
        Some(&workspace)
    );
}

#[test]
fn closing_a_window_does_not_cancel_a_sent_tab_or_split_without_a_workspace() {
    for command in [
        control::Command::New {
            command: Vec::new(),
            directory: None,
            name: None,
        },
        control::Command::Tab(control::TabCommand::Split {
            command: Vec::new(),
            pane: Some(2),
            down: false,
        }),
    ] {
        let f = Fixture::new();
        let backend = f.backend();
        backend
            .request(
                execution(f.local, Execution::Internal(Internal::Command { command })),
                None,
            )
            .unwrap();
        let request = f.incoming();
        backend.shutdown();
        // Give an incorrectly canceled worker time to drop its connection.
        std::thread::sleep(Duration::from_millis(50));
        f.commit(&request);
        let before = Instant::now();
        drop(backend);
        assert!(before.elapsed() < Duration::from_secs(1));
    }
}

#[test]
fn canceling_forwarded_requests_reports_whether_they_may_have_run() {
    use gmux_platform::unix::ipc::{RequestTimeout, TimeoutOutcome};
    let new = || {
        Execution::Internal(Internal::Command {
            command: control::Command::New {
                command: Vec::new(),
                directory: None,
                name: None,
            },
        })
    };
    for (request, created, expected) in [
        (new(), true, TimeoutOutcome::Started),
        (rename("Sent"), false, TimeoutOutcome::Unknown),
    ] {
        let f = Fixture::new();
        let backend = f.backend();
        let caller = RequestState::originating();
        backend
            .request(execution(f.local, request), Some(caller.clone()))
            .unwrap();
        let incoming = f.incoming();
        if created {
            f.commit(&incoming);
            let deadline = Instant::now() + Duration::from_secs(2);
            while caller.started_ids().is_none() {
                assert!(Instant::now() < deadline, "The receipt did not arrive");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        backend.retain_connections(|_| false);
        let error = collect(&backend, 1).remove(0).1.err().unwrap();
        let error = error.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(error.outcome, expected);
        assert_eq!(error.created, caller.started_ids());
        assert_eq!(error.created.is_some(), created);
    }
}

#[test]
fn a_lost_reply_still_reports_a_failed_workspace_assignment() {
    let f = Fixture::new();
    let backend = f.backend();
    let missing = 1;
    let expected = "Could not add the tab to its workspace: Workspace does not exist";
    // GTK's own socket answers its caller when no reply arrives in time.
    let socket = f.path.join("ui.sock");
    let ui = gmux_platform::unix::ipc::Server::start_at(
        socket.clone(),
        gmux_platform::unix::ipc::Wake::new().unwrap(),
    )
    .unwrap();
    let caller = std::thread::spawn(move || {
        gmux_platform::unix::ipc::call_at(&socket, json!({"method":"new"}))
    });
    let forwarded = ui.receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    backend
        .request(create_in(f.local, missing), Some(forwarded.state.clone()))
        .unwrap();
    let request = f.incoming();
    let tab = f.commit(&request);
    drop(request);
    let worker = collect(&backend, 1).remove(0).1.err().unwrap();
    assert!(worker.to_string().ends_with(expected), "{worker}");
    drop(forwarded);
    let error = caller.join().unwrap().unwrap_err();
    assert!(error.to_string().ends_with(expected), "{error}");
    let error = error
        .downcast_ref::<gmux_platform::unix::ipc::RequestTimeout>()
        .unwrap();
    assert_eq!(error.created.unwrap().tab, tab.id);
}
