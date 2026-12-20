use super::*;
use gmux_protocol::{
    control::{Command, CommandOutput, CommandReply, TabCommand},
    model::{DaemonId, MachineKind},
    network::{ConnectionInfo, Handshake, read_json, write_json},
};
use serde_json::json;
use std::{io::BufReader, net::TcpListener, os::unix::net::UnixListener};

fn snapshot(daemon: DaemonId) -> CommandReply {
    CommandReply {
        daemon,
        home_directory: "/home/test".into(),
        machine_kind: MachineKind::Server,
        hostname: "test".into(),
        revision: 17,
        result: gmux_protocol::control::CommandResult {
            output: CommandOutput::Split { pane: 7 },
            warning: Some("Could not save execution".into()),
        },
        execution: Default::default(),
        metadata: vec![],
    }
}

/// Exercise the real framing and endpoint APIs with a controlled socket peer.
fn peer(tcp: bool, replies: Vec<Value>) -> (Endpoint, std::thread::JoinHandle<()>) {
    let daemon = DaemonId::from_bytes([1; 16]);
    if tcp {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = Endpoint::tcp(
            listener.local_addr().unwrap().to_string(),
            Default::default(),
            Some(daemon),
        );
        let server = std::thread::spawn(move || {
            for reply in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let handshake: Handshake =
                    serde_json::from_value(read_json(&mut reader, 4096).unwrap()).unwrap();
                assert_eq!(handshake.daemon, Some(daemon));
                write_json(
                    &mut socket,
                    &ConnectionInfo {
                        version: gmux_protocol::transport::VERSION,
                        daemon,
                        home_directory: "/home/test".into(),
                        machine_kind: MachineKind::Server,
                        hostname: "test".into(),
                    },
                )
                .unwrap();
                let request = read_json(&mut reader, 4096).unwrap();
                assert_ne!(request["method"], "_execution");
                write_json(&mut socket, &reply).unwrap();
            }
        });
        (endpoint, server)
    } else {
        let path = std::env::temp_dir().join(format!(
            "gmux-reply-{}.sock",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let endpoint = Endpoint::unix(path.clone(), companion_path(".stream"));
        let server = std::thread::spawn(move || {
            for reply in replies {
                let (mut socket, _) = listener.accept().unwrap();
                read_json(&mut BufReader::new(socket.try_clone().unwrap()), 4096).unwrap();
                write_json(&mut socket, &reply).unwrap();
            }
            std::fs::remove_file(path).unwrap();
        });
        (endpoint, server)
    }
}

#[test]
fn sync_async_and_queued_execution_preserve_payloads_and_errors_on_both_transports() {
    for tcp in [false, true] {
        let daemon = DaemonId::from_bytes([1; 16]);
        let replies = vec![
            serde_json::to_value(snapshot(daemon)).unwrap(),
            json!({"text":"hello\n", "html":"<pre>hello</pre>"}),
            json!({"text":""}),
            json!({"ok":false}),
            json!({"busy":false}),
            json!({"error":"Pane 7 does not exist", "busy":true}),
            json!({"ok":true}), // Malformed busy reply must not silently become true.
            json!({"ok":true, "warning":"Could not capture scrollback"}),
        ];
        let (endpoint, server) = peer(tcp, replies);
        let reply = endpoint
            .command(
                Command::Tab(TabCommand::Split {
                    pane: Some(7),
                    down: false,
                }),
                None,
            )
            .unwrap();
        assert_eq!(reply.revision, 17);
        assert_eq!(reply.daemon, daemon);
        assert_eq!(
            reply.result.warning.as_deref(),
            Some("Could not save execution")
        );
        assert!(matches!(
            reply.result.output,
            CommandOutput::Split { pane: 7 }
        ));
        runtime::block_on(async {
            let reply = endpoint
                .execute_async(
                    &ExecutionRequest::CommandOutput {
                        pane: 7,
                        point: None,
                        formats: gmux_protocol::control::OutputFormat::TextHtml,
                    },
                    &gmux_platform::unix::ipc::RequestContext::default(),
                )
                .await
                .unwrap();
            let ExecutionReply::Content(content) = reply else {
                panic!("Expected clipboard content")
            };
            assert_eq!(content.text, "hello\n");
            assert_eq!(content.html.as_deref(), Some("<pre>hello</pre>"));
        });
        let reply = endpoint
            .execute(
                &ExecutionRequest::Copy {
                    pane: 7,
                    formats: Default::default(),
                },
                None,
            )
            .unwrap();
        assert!(
            matches!(reply, ExecutionReply::Content(content) if content.text.is_empty() && content.html.is_none())
        );
        let reply = endpoint
            .execute(
                &ExecutionRequest::Send {
                    pane: 7,
                    text: "input".into(),
                    paste: false,
                    enter: false,
                },
                None,
            )
            .unwrap();
        assert!(matches!(reply, ExecutionReply::Done(reply) if !reply.ok));
        let mut client = endpoint.client(Wake::new().unwrap());
        let ids: Vec<_> = (0..3)
            .map(|_| {
                client
                    .request(gmux_protocol::control::InternalRequest::<u64, u64>::Busy {
                        panes: vec![7],
                    })
                    .unwrap()
            })
            .collect();
        client.join();
        let mut replies = client.replies();
        let (id, reply) = replies.next().unwrap();
        assert_eq!(id, ids[0]);
        assert!(!reply.unwrap().into_busy().unwrap());
        let (id, reply) = replies.next().unwrap();
        assert_eq!(id, ids[1]);
        assert_eq!(reply.err().unwrap().to_string(), "Pane 7 does not exist");
        let (id, reply) = replies.next().unwrap();
        assert_eq!(id, ids[2]);
        assert!(reply.is_err());
        let reply = if tcp {
            endpoint.stop(None)
        } else {
            endpoint
                .execute(&ExecutionRequest::Stop, None)
                .unwrap()
                .into_stopped()
        }
        .unwrap();
        assert_eq!(
            reply.warning.as_deref(),
            Some("Could not capture scrollback")
        );
        server.join().unwrap();
    }
}

#[test]
fn command_outcomes_keep_warnings_and_rpc_json_keeps_qualified_identity() {
    for tcp in [false, true] {
        let daemon = DaemonId::from_bytes([1; 16]);
        let outcome = json!({"daemon":daemon,"pane":7,"warning":"Could not save execution"});
        let wire = if tcp {
            serde_json::to_value(snapshot(daemon)).unwrap()
        } else {
            outcome.clone()
        };
        let (endpoint, server) = peer(
            tcp,
            vec![wire.clone(), wire, json!({"error":"Cannot split"})],
        );
        let command = || {
            Command::Tab(TabCommand::Split {
                pane: Some(7),
                down: false,
            })
        };
        let reply = runtime::block_on(endpoint.command_result_async(command(), None)).unwrap();
        assert_eq!(reply.daemon, daemon);
        assert_eq!(
            reply.result.warning.as_deref(),
            Some("Could not save execution")
        );
        assert_eq!(endpoint.call(command()).unwrap(), outcome);
        assert_eq!(
            endpoint
                .command_result(command(), None)
                .err()
                .unwrap()
                .to_string(),
            "Cannot split"
        );
        server.join().unwrap();
    }
}

#[test]
fn typed_and_untyped_unix_calls_preserve_timeout_outcomes_without_changing_tcp() {
    let daemon = DaemonId::from_bytes([2; 16]);
    let started = json!({
        "error": "Request started but did not finish in time; check state before retrying (tab 3, pane 4)",
        "outcome": "started",
        "daemon": daemon,
        "tab": 3,
        "pane": 4,
    });
    let not_started = json!({
        "error": "Request expired before starting; safe to retry",
        "outcome": "not_started",
    });
    let plain = json!({"error": "Tab 9 does not exist"});

    let (endpoint, server) = peer(
        false,
        vec![
            started.clone(),
            not_started.clone(),
            plain.clone(),
            started.clone(),
            plain.clone(),
            started.clone(),
            plain.clone(),
        ],
    );
    let unix_path = match &endpoint {
        Endpoint::Unix { control, .. } => control.clone(),
        _ => unreachable!(),
    };
    runtime::block_on(async {
        let context = RequestContext::default();
        // Typed ExecutionRequest::execute_async preserves RequestTimeout and plain errors.
        let err = endpoint
            .execute_async(&ExecutionRequest::List, &context)
            .await
            .err()
            .unwrap();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(
            timeout.outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::Started
        );
        assert_eq!(
            timeout.started,
            Some(StartedIds {
                daemon,
                tab: 3,
                pane: 4,
            })
        );
        let err = endpoint
            .execute_async(&ExecutionRequest::List, &context)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::NotStarted
        );
        let err = endpoint
            .execute_async(&ExecutionRequest::List, &context)
            .await
            .err()
            .unwrap();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());
        assert_eq!(err.to_string(), "Tab 9 does not exist");

        // Typed Request::request_async preserves RequestTimeout and plain errors.
        let req = gmux_protocol::control::Request::decode(json!({"method": "list"})).unwrap();
        let err = endpoint.request_async(req, &context).await.err().unwrap();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::Started
        );
        let req = gmux_protocol::control::Request::decode(json!({"method": "list"})).unwrap();
        let err = endpoint.request_async(req, &context).await.err().unwrap();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());
        assert_eq!(err.to_string(), "Tab 9 does not exist");

        // Untyped call_async and call_unix_if_running preserve RequestTimeout and plain errors.
        let err = endpoint
            .call_async(json!({"method": "list"}), &context)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::Started
        );
        let err = Endpoint::call_unix_if_running(&unix_path, json!({"method": "list"}), &context)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());
        assert_eq!(err.to_string(), "Tab 9 does not exist");
    });
    server.join().unwrap();

    // TCP keeps its existing error contract without synthesizing RequestTimeout.
    let (tcp_endpoint, tcp_server) = peer(true, vec![started]);
    let err = runtime::block_on(
        tcp_endpoint.execute_async(&ExecutionRequest::List, &RequestContext::default()),
    )
    .err()
    .unwrap();
    assert!(err.downcast_ref::<RequestTimeout>().is_none());
    assert!(err.to_string().contains("tab 3, pane 4"));
    tcp_server.join().unwrap();
}

#[test]
fn tcp_reply_identity_is_checked_after_the_authenticated_handshake() {
    let wrong = DaemonId::from_bytes([2; 16]);
    let (endpoint, server) = peer(
        true,
        vec![
            serde_json::to_value(snapshot(wrong)).unwrap(),
            json!({"daemon":wrong,"tabs":[]}),
            json!({"daemon":wrong,"diagnostics":{}}),
            json!({"daemon":wrong,"ok":true}),
            json!({"daemon":wrong,"text":"clipboard"}),
        ],
    );
    for request in [
        ExecutionRequest::State,
        ExecutionRequest::List,
        ExecutionRequest::Status,
        ExecutionRequest::Notify {
            title: "Job".into(),
            pane: 7,
            message: "hello".into(),
        },
        ExecutionRequest::Copy {
            pane: 7,
            formats: Default::default(),
        },
    ] {
        assert_eq!(
            endpoint.execute(&request, None).err().unwrap().to_string(),
            "Remote connection identity changed"
        );
    }
    server.join().unwrap();
}

#[test]
fn canceled_commands_do_not_resolve_or_connect_to_saved_endpoints() {
    let endpoint = Endpoint::remote("missing connection".into(), None);
    let cancellation = Cancellation::default();
    cancellation.cancel();
    let command = || {
        Command::Tab(TabCommand::Split {
            pane: Some(7),
            down: false,
        })
    };
    assert_eq!(
        endpoint
            .command(command(), Some(&cancellation))
            .err()
            .unwrap()
            .to_string(),
        "Request canceled"
    );
    assert_eq!(
        runtime::block_on(endpoint.command_result_async(command(), Some(&cancellation)))
            .err()
            .unwrap()
            .to_string(),
        "Request canceled"
    );
}

#[test]
fn unix_control_replies_do_not_require_resolving_implicit_targets() {
    let daemon = DaemonId::from_bytes([1; 16]);
    let (endpoint, server) = peer(
        false,
        vec![
            serde_json::to_value(snapshot(daemon)).unwrap(),
            json!({"text":"implicit target"}),
            json!({"text":"public target"}),
            json!({"error":"Daemon rejected the directory"}),
        ],
    );
    endpoint
        .command(
            Command::Tab(TabCommand::Split {
                pane: None,
                down: false,
            }),
            None,
        )
        .unwrap();
    let mut client = endpoint.client(Wake::new().unwrap());
    client
        .request(gmux_protocol::control::InternalRequest::<u64, u64>::Read { pane: None })
        .unwrap();
    client
        .request(gmux_protocol::control::PaneRequest::<u64>::Read {
            pane: None,
            ansi: false,
            start: None,
            end: None,
        })
        .unwrap();
    client
        .request(
            gmux_protocol::control::InternalRequest::<u64, u64>::Execution {
                request: ExecutionRequest::New {
                    directory: Some("relative".into()),
                    name: None,
                },
            },
        )
        .unwrap();
    client.join();
    let mut replies = client.replies();
    assert!(
        matches!(replies.next().unwrap().1.unwrap(), ExecutionReply::Content(content) if content.text == "implicit target")
    );
    assert!(
        matches!(replies.next().unwrap().1.unwrap(), ExecutionReply::Content(content) if content.text == "public target")
    );
    assert_eq!(
        replies.next().unwrap().1.err().unwrap().to_string(),
        "Daemon rejected the directory"
    );
    server.join().unwrap();
}

#[test]
fn unix_disconnects_preserve_outcome_and_started_ids_without_changing_tcp() {
    use gmux_platform::unix::ipc::{TimeoutOutcome, error_response, parse_response};
    use std::io::{BufRead, Write};

    let daemon = DaemonId::from_bytes([7; 16]);
    let started_wire = format!(
        "{}\n",
        json!({
            "started": {
                "daemon": daemon,
                "tab": 5,
                "pane": 6,
                "name": "Build",
            }
        })
    );
    let expected_ids = StartedIds {
        daemon,
        tab: 5,
        pane: 6,
    };
    let started_ids_wire = format!(
        "{}\n",
        json!({
            "started": {
                "daemon": daemon,
                "tab": 5,
                "pane": 6,
            }
        })
    );
    let mut started_then_partial = started_wire.clone().into_bytes();
    started_then_partial.extend_from_slice(br#"{"daemon":"#);

    let replies = vec![
        Vec::new(),
        started_wire.clone().into_bytes(),
        br#"{"tab":5"#.to_vec(),
        started_then_partial,
        b"{not-json\n".to_vec(),
        Vec::new(),
        started_ids_wire.clone().into_bytes(),
        started_wire.into_bytes(),
        started_ids_wire.into_bytes(),
    ];
    let path = std::env::temp_dir().join(format!(
        "gmux-async-disconnect-{}.sock",
        gmux_platform::unix::identity::daemon_id().unwrap()
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let endpoint = Endpoint::unix(path.clone(), companion_path(".stream"));
    let server = std::thread::spawn(move || {
        for bytes in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(socket.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            if !bytes.is_empty() {
                socket.write_all(&bytes).unwrap();
            }
        }
    });

    // Clean EOF after the peer reads a complete request line.
    let err = endpoint.call(json!({"method": "new"})).unwrap_err();
    let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
    assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
    assert_eq!(timeout.started, None);
    assert!(timeout.message.contains("closed before receiving a reply"));
    assert!(timeout.message.contains("check state before retrying"));
    assert!(!timeout.message.to_ascii_lowercase().contains("timed out"));
    let roundtrip =
        parse_response(&serde_json::to_vec(&error_response(&err)).unwrap()).unwrap_err();
    assert_eq!(
        roundtrip.downcast_ref::<RequestTimeout>().unwrap().outcome,
        TimeoutOutcome::Unknown
    );

    runtime::block_on(async {
        let context = RequestContext::default();

        // request_with_started_async preserves callback and IDs on clean EOF.
        let (tx, rx) = std::sync::mpsc::channel();
        let req = gmux_protocol::control::Request::decode(json!({"method": "new"})).unwrap();
        let err = endpoint
            .request_with_started_async(req, &context, move |tab| {
                let _ = tx.send(tab);
            })
            .await
            .err()
            .unwrap();
        let tab = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((tab.daemon, tab.tab, tab.pane), (daemon, 5, 6));
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Started);
        assert_eq!(timeout.started, Some(expected_ids));
        assert!(timeout.message.contains("tab 5, pane 6"));
        assert!(timeout.message.contains("check state before retrying"));

        // Truncated EOF without started.
        let err = endpoint
            .call_async(json!({"method": "new"}), &context)
            .await
            .unwrap_err();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
        assert!(timeout.message.contains("before completing the reply"));

        // Truncated EOF after started preserves known IDs.
        let req = gmux_protocol::control::Request::decode(json!({"method": "new"})).unwrap();
        let err = endpoint
            .request_with_started_async(req, &context, |_| {})
            .await
            .err()
            .unwrap();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Started);
        assert_eq!(timeout.started, Some(expected_ids));
        assert!(timeout.message.contains("before completing the reply"));

        // Complete malformed JSON stays a parse error.
        let err = endpoint
            .call_async(json!({"method": "new"}), &context)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());

        // call_unix_if_running must not fall back to Ok(None) after send.
        let err = Endpoint::call_unix_if_running(&path, json!({"method": "new"}), &context)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );

        // Oversized replies stay oversized errors without socket writes.
        for input in [
            b"0123456789abcdefx".as_slice(),
            b"0123456789abcdef\n".as_slice(),
        ] {
            let mut reader = std::io::Cursor::new(input);
            let err = read_unix_line(&mut reader, 16, Some(expected_ids))
                .await
                .unwrap_err();
            assert!(err.downcast_ref::<RequestTimeout>().is_none());
            assert_eq!(err.to_string(), "Invalid or oversized reply");
        }

        // ID-only progress records IDs across clean EOF and rejects tab-named notices.
        let ids_state = RequestState::originating();
        let ids_ctx = RequestContext {
            cancellation: None,
            state: Some(ids_state.clone()),
        };
        let req =
            gmux_protocol::control::Request::decode(json!({"method": "split", "pane": 5})).unwrap();
        let err = endpoint
            .request_with_started_ids_async(req, &ids_ctx)
            .await
            .err()
            .unwrap();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Started);
        assert_eq!(timeout.started, Some(expected_ids));
        assert_eq!(ids_state.started_ids(), Some(expected_ids));

        // ID-only progress accepts optional name (for _execution new) and ignores it.
        let req =
            gmux_protocol::control::Request::decode(json!({"method": "split", "pane": 5})).unwrap();
        let named_ids_state = RequestState::originating();
        let err = endpoint
            .request_with_started_ids_async(
                req,
                &RequestContext {
                    cancellation: None,
                    state: Some(named_ids_state.clone()),
                },
            )
            .await
            .err()
            .unwrap();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Started);
        assert_eq!(timeout.started, Some(expected_ids));
        assert_eq!(named_ids_state.started_ids(), Some(expected_ids));

        // Tab progress rejects ID-only notices missing a name.
        let req = gmux_protocol::control::Request::decode(json!({"method": "new"})).unwrap();
        let err = endpoint
            .request_with_started_async(req, &context, |_| panic!("unexpected callback"))
            .await
            .err()
            .unwrap();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());
    });
    server.join().unwrap();
    std::fs::remove_file(&path).unwrap();

    // Direct TCP disconnects keep the existing error contract.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_daemon = DaemonId::from_bytes([8; 16]);
    let tcp_endpoint = Endpoint::tcp(
        listener.local_addr().unwrap().to_string(),
        Default::default(),
        Some(tcp_daemon),
    );
    let tcp_server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let _: Handshake = serde_json::from_value(read_json(&mut reader, 4096).unwrap()).unwrap();
        write_json(
            &mut socket,
            &ConnectionInfo {
                version: gmux_protocol::transport::VERSION,
                daemon: tcp_daemon,
                home_directory: "/home/test".into(),
                machine_kind: MachineKind::Server,
                hostname: "test".into(),
            },
        )
        .unwrap();
        let _ = read_json(&mut reader, 4096).unwrap();
    });
    let err = runtime::block_on(
        tcp_endpoint.execute_async(&ExecutionRequest::List, &RequestContext::default()),
    )
    .err()
    .unwrap();
    assert!(err.downcast_ref::<RequestTimeout>().is_none());
    assert_eq!(err.to_string(), "Invalid or oversized network message");
    tcp_server.join().unwrap();
}

#[test]
fn forwarded_unix_peer_hup_drops_downstream_only_before_committed_progress() {
    use std::io::{BufRead, Read, Write};
    let daemon = DaemonId::from_bytes([9; 16]);
    let upstream_path = std::env::temp_dir().join(format!(
        "gmux-fwd-up-{}.sock",
        gmux_platform::unix::identity::daemon_id().unwrap()
    ));
    let downstream_path = std::env::temp_dir().join(format!(
        "gmux-fwd-down-{}.sock",
        gmux_platform::unix::identity::daemon_id().unwrap()
    ));
    let upstream =
        gmux_platform::unix::ipc::Server::start_at(upstream_path.clone(), Wake::new().unwrap())
            .unwrap();
    let down_listener = UnixListener::bind(&downstream_path).unwrap();
    let down_endpoint = Endpoint::unix(downstream_path.clone(), companion_path(".stream"));
    let started_wire = format!(
        "{}\n",
        json!({"started": {"daemon": daemon, "tab": 2, "pane": 3, "name": "Keep"}})
    );
    let reply_wire = format!("{}\n", json!({"ok": true}));

    let (case0_read_tx, case0_read_rx) = std::sync::mpsc::channel();
    let (case0_ack_tx, case0_ack_rx) = std::sync::mpsc::channel();
    let (case1_read_tx, case1_read_rx) = std::sync::mpsc::channel();
    let (case2_send_final_tx, case2_send_final_rx) = std::sync::mpsc::channel();
    let (case3_send_tail_tx, case3_send_tail_rx) = std::sync::mpsc::channel();
    let (case4_accept_tx, case4_accept_rx) = std::sync::mpsc::channel();
    let (case4_done_tx, case4_done_rx) = std::sync::mpsc::channel();

    let down_server = std::thread::spawn(move || {
        // Case 0: upstream SHUT_WR half-close stays open; keep downstream open until ack.
        let (mut sock, _) = down_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(sock.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        case0_read_tx.send(()).unwrap();
        sock.write_all(reply_wire.as_bytes()).unwrap();
        case0_ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Case 1: upstream SHUT_WR followed by SHUT_RDWR closes downstream promptly.
        let (mut sock, _) = down_listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut line = String::new();
        BufReader::new(sock.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        case1_read_tx.send(()).unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(sock.read(&mut byte).unwrap(), 0);

        // Case 2: upstream SHUT_RDWR after committed started still receives final reply.
        let (mut sock, _) = down_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(sock.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        sock.write_all(started_wire.as_bytes()).unwrap();
        case2_send_final_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        sock.write_all(format!("{}\n", json!({"daemon": daemon, "tab": 2, "pane": 3})).as_bytes())
            .unwrap();

        // Case 3: partial reply split across the start deadline preserves the prefix.
        let (mut sock, _) = down_listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(sock.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        sock.write_all(br#"{"ok":"#).unwrap();
        case3_send_tail_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        sock.write_all(b"true}\n").unwrap();

        // Case 4: read 1 byte so write_all is definitely in flight, then stall.
        let (mut sock, _) = down_listener.accept().unwrap();
        let mut one = [0u8; 1];
        assert_eq!(sock.read(&mut one).unwrap(), 1);
        case4_accept_tx.send(()).unwrap();
        case4_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    });

    let send_upstream = |timeout: Duration| {
        let mut client = std::os::unix::net::UnixStream::connect(&upstream_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let state = RequestState::with_deadline(std::time::Instant::now() + timeout);
        let encoded =
            gmux_platform::unix::ipc::encode_request(&json!({"method": "new"}), Some(&state))
                .unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = upstream
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        (client, incoming)
    };

    runtime::block_on(async {
        // Case 0: SHUT_WR half-close finishes promptly without spinning.
        let (client, incoming) = send_upstream(Duration::from_secs(5));
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let ctx = RequestContext {
            cancellation: None,
            state: Some(incoming.state),
        };
        let t0 = std::time::Instant::now();
        let value = down_endpoint
            .call_async(json!({"method": "new"}), &ctx)
            .await
            .unwrap();
        case0_read_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        case0_ack_tx.send(()).unwrap();
        assert_eq!(value["ok"], true);
        assert!(t0.elapsed() < Duration::from_secs(1));
        drop(client);

        // Case 1: SHUT_WR then SHUT_RDWR drops downstream well before deadline.
        let (client, incoming) = send_upstream(Duration::from_secs(5));
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let ctx = RequestContext {
            cancellation: None,
            state: Some(incoming.state),
        };
        let closer = std::thread::spawn(move || {
            case1_read_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            client.shutdown(std::net::Shutdown::Both).unwrap();
            drop(client);
        });
        let started_at = std::time::Instant::now();
        let err = down_endpoint
            .call_async(json!({"method": "new"}), &ctx)
            .await
            .unwrap_err();
        closer.join().unwrap();
        assert!(started_at.elapsed() < Duration::from_secs(2));
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::Unknown
        );

        // Case 2: SHUT_RDWR after committed started delivers callback + final reply.
        let (client, incoming) = send_upstream(Duration::from_secs(5));
        let ctx = RequestContext {
            cancellation: None,
            state: Some(incoming.state),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let req = gmux_protocol::control::Request::decode(json!({"method": "new"})).unwrap();
        let reply = down_endpoint
            .request_with_started_async(req, &ctx, move |tab| {
                client.shutdown(std::net::Shutdown::Both).unwrap();
                drop(client);
                let _ = tx.send(tab);
                case2_send_final_tx.send(()).unwrap();
            })
            .await
            .ok()
            .unwrap();
        let tab = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((tab.daemon, tab.tab, tab.pane), (daemon, 2, 3));
        assert!(matches!(reply, ExecutionReply::Outcome(_)));

        // Case 3: partial reply across start deadline keeps consumed bytes.
        let (client, incoming) = send_upstream(Duration::from_millis(120));
        let ctx = RequestContext {
            cancellation: None,
            state: Some(incoming.state),
        };
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            case3_send_tail_tx.send(()).unwrap();
        });
        let value = down_endpoint
            .call_async(json!({"method": "new"}), &ctx)
            .await
            .unwrap();
        releaser.join().unwrap();
        assert_eq!(value["ok"], true);
        drop(client);

        // Case 4: upstream SHUT_RDWR interrupts a stalled downstream write promptly.
        let (client, incoming) = send_upstream(Duration::from_secs(5));
        let ctx = RequestContext {
            cancellation: None,
            state: Some(incoming.state),
        };
        let closer = std::thread::spawn(move || {
            case4_accept_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            client.shutdown(std::net::Shutdown::Both).unwrap();
            drop(client);
        });
        let t0 = std::time::Instant::now();
        let payload = json!({"method": "send", "pane": 1, "text": "x".repeat(900_000)});
        let err = down_endpoint.call_async(payload, &ctx).await.unwrap_err();
        closer.join().unwrap();
        case4_done_tx.send(()).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            gmux_platform::unix::ipc::TimeoutOutcome::Unknown
        );
    });
    down_server.join().unwrap();
    drop(upstream);
    std::fs::remove_file(downstream_path).unwrap();
}
