use super::*;
use crate::workflow::DevLaunchConfig;
use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevControlCommand as Cmd, DevControlEvent as Event, DevControlRequest,
    SessionReadiness,
};
use std::env;

#[test]
fn session_guest() {
    if env::var_os("NARA_CLI_TEST_GUEST").is_none() {
        return;
    }
    // Hold the readiness handshake until a new client has submitted its first request.
    let wait = Instant::now();
    let req = ProjectWorkspaceLayout::new(Path::new(".")).session_request();
    while !req.exists() {
        assert!(wait.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(2));
    }
    let mode = DevLaunchConfig::from_env().unwrap().unwrap().mode;
    assert_eq!(mode, DevLaunchMode::Headless);
    let peer = DevChannelClient::connect_from_env().unwrap().unwrap();
    let ready = SessionReadiness {
        simulation_ready: true,
        content_ready: true,
        ..SessionReadiness::starting(mode)
    };
    peer.sender()
        .send_frame(Event::Readiness(ready).into_frame(0))
        .unwrap();
    let mut last_request = Instant::now();
    loop {
        use nara_dev_protocol::session_rpc::*;
        if let Some(frame) = peer.try_recv_rpc().unwrap() {
            last_request = Instant::now();
            let stamp = SessionSampleStamp {
                fixed_tick: 9,
                ..Default::default()
            };
            let response = match wire::decode_request(&frame).unwrap() {
                SessionRpcRequest::Observe(q) if q.view == ObserveView::Status => {
                    SessionRpcResponse::Observe(ObserveResponse {
                        stamp,
                        view: q.view,
                        total_items: 1,
                        truncated: false,
                        data: json!({}),
                    })
                }
                SessionRpcRequest::Observe(q) => {
                    assert_eq!(q.filter.limit, Some(2));
                    let event=serde_json::from_value(json!({"channel":"runtime","level":"info","message":"runtime ready","fixed_tick":9})).unwrap();
                    peer.sender()
                        .send_frame(wire::encode_event(&event).unwrap())
                        .unwrap();
                    SessionRpcResponse::Observe(ObserveResponse {
                        stamp,
                        view: q.view,
                        total_items: 1,
                        truncated: false,
                        data: json!({"tick":9}),
                    })
                }
                SessionRpcRequest::Sync(q) => {
                    assert_eq!(q.lease_id, 42);
                    assert!(q.paths.is_empty() || q.paths == ["a", "b"]);
                    assert_eq!(q.timeout_ms, Some(150));
                    SessionRpcResponse::Sync(ReloadSyncReceipt {
                        request_id: 3,
                        target_stage: q.target_stage,
                        reached_stage: Some(q.target_stage),
                        status: if q.paths.is_empty() {
                            ReloadSyncStatus::TimedOut
                        } else {
                            ReloadSyncStatus::Ok
                        },
                        reason: None,
                        input_generation: 1,
                        products: vec![],
                        consumers: vec![],
                        renderer_generation: Some(2),
                        output_frame_index: Some(9),
                    })
                }
                SessionRpcRequest::Checkpoint(q)
                    if q.op == (CheckpointOp::Rollback { checkpoint_id: 35 }) =>
                {
                    SessionRpcResponse::Error {
                        code: "runtime.checkpoint.gone".into(),
                        message: "Checkpoint already dropped".into(),
                    }
                }
                SessionRpcRequest::Checkpoint(q) => {
                    assert_eq!(q.lease_id, Some(42));
                    let rejected = q.op == CheckpointOp::Rollback { checkpoint_id: 34 };
                    SessionRpcResponse::Checkpoint(CheckpointResponse {
                        stamp,
                        status: if rejected {
                            CheckpointOutcomeStatus::Rejected
                        } else {
                            CheckpointOutcomeStatus::Restored
                        },
                        checkpoint_id: Some(33),
                        admission: Default::default(),
                        reason: None,
                        recommend_disposable_session: false,
                    })
                }
                SessionRpcRequest::Patch(_) => SessionRpcResponse::Patch(PatchResponse {
                    stamp,
                    status: PatchOutcomeStatus::Rejected,
                    committed_prefix: 2,
                    failed_index: Some(2),
                    error: Some("x".repeat(300 * 1024)),
                    field_versions: vec![],
                }),
                _ => panic!("unexpected RPC"),
            };
            peer.sender()
                .send_frame(wire::encode_response(frame.sequence, &response).unwrap())
                .unwrap();
            continue;
        }
        let Some(frame) = peer.try_recv_control().unwrap() else {
            assert!(
                last_request.elapsed() < Duration::from_secs(30),
                "session guest stalled"
            );
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        last_request = Instant::now();
        let request = DevControlRequest::from_frame(&frame).unwrap();
        let event = match request.command {
            Cmd::AcquireLease { .. } => Event::LeaseGranted { lease_id: 42 },
            Cmd::QueryReadiness => Event::Readiness(ready),
            command => {
                assert_eq!(request.lease_id, Some(42));
                match command {
                    Cmd::Pause => Event::Paused,
                    Cmd::StepFixed { ticks: 3 } => Event::Stepped,
                    Cmd::Resume => Event::Running,
                    Cmd::Stop => Event::Stopped,
                    _ => panic!("unexpected control"),
                }
            }
        };
        let stopped = event == Event::Stopped;
        if stopped {
            let event = serde_json::from_value(
                json!({"channel":"runtime","level":"info","message":"final tick","fixed_tick":10}),
            )
            .unwrap();
            peer.sender()
                .send_frame(wire::encode_event(&event).unwrap())
                .unwrap();
        }
        peer.sender()
            .send_frame(event.into_frame(frame.sequence))
            .unwrap();
        if stopped {
            peer.flush(Duration::from_secs(1)).unwrap();
            break;
        }
    }
}

#[test]
fn published_but_unsynced_mutation_has_an_unknown_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_canonical_root(tmp.path()).unwrap();
    let mut stage = RequestStage::Unpublished;
    let err = stage
        .publish(&dir, b"request", || Err(io::Error::other("sync failed")))
        .unwrap_err();
    assert_eq!(
        fs::read(
            tmp.path()
                .join(ProjectWorkspaceLayout::SESSION_REQUEST_FILE)
        )
        .unwrap(),
        b"request"
    );
    let report = stage.failure("step", "test", true, "nara.session.publish", err);
    assert_eq!(report.data["nonce"], "test");
    assert_eq!(report.data["outcome_unknown"], true);
}
#[test]
fn claim_before_verification_is_not_retry_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_canonical_root(tmp.path()).unwrap();
    let name = ProjectWorkspaceLayout::SESSION_REQUEST_FILE;
    let mut stage = RequestStage::Unpublished;
    let mut file = dir.stage_file(false).unwrap();
    file.publish(name, true).unwrap();
    let path = tmp.path().join(name);
    fs::rename(&path, path.with_extension("claimed")).unwrap();
    let verification = dir.open_file(name).map(drop);
    let err = stage.record_publication(&file, verification).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    let report = stage.failure("step", "test", true, "nara.session.publish", err);
    assert_eq!(report.data["outcome_unknown"], true);
    assert_eq!(report.execution.unwrap().applied, None);
}
#[test]
fn malformed_reply_after_publication_returns_the_request_nonce() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(tmp.path());
    fs::create_dir_all(layout.session_dir()).unwrap();
    let owner = fs::File::create(layout.session_lock()).unwrap();
    owner.lock().unwrap();
    fs::write(layout.session_state(), br#"{"session_epoch":"epoch"}"#).unwrap();
    fs::write(layout.session_reply(), b"{").unwrap();
    let report = control(
        tmp.path(),
        SessionOptions {
            action: "step".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let published: Value =
        serde_json::from_slice(&fs::read(layout.session_request()).unwrap()).unwrap();
    assert_eq!(report.data["nonce"], published["nonce"]);
    assert_eq!(report.data["outcome_unknown"], true);
    assert_eq!(report.diagnostics[0].code, "nara.session.reply_decode");
}
#[test]
fn timeout_withdraws_queued_mutations_but_cannot_confirm_claimed_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let request = tmp
        .path()
        .join(ProjectWorkspaceLayout::SESSION_REQUEST_FILE);
    fs::write(&request, b"queued").unwrap();
    let queued = timeout_report(&request, "stop", "first", true);
    assert_eq!(queued.data["outcome_unknown"], false);
    assert!(!request.exists());

    let claimed = timeout_report(&request, "patch", "second", true);
    assert_eq!(claimed.data["outcome_unknown"], true);
    assert_eq!(claimed.diagnostics[0].code, "nara.session.timeout");
}

#[test]
fn foreground_session_forwards_controls_with_one_lease() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    let layout = ProjectWorkspaceLayout::new(project);
    fs::create_dir_all(layout.session_dir()).unwrap();
    let state = layout.session_state();
    let request = layout.session_request();
    let response = layout.session_reply();
    for path in [&state, &request, &response] {
        fs::write(
            path,
            json!({"session_epoch":"old","nonce":"old","action":"stop"}).to_string(),
        )
        .unwrap();
    }
    let spec = DevSessionSpec {
        executable: env::current_exe().unwrap(),
        working_dir: project.to_owned(),
        args: vec![
            "--exact".into(),
            "workflow::session::tests::session_guest".into(),
        ],
        launch: DevLaunchConfig::new(DevLaunchMode::Headless),
        extra_env: vec![("NARA_CLI_TEST_GUEST".into(), "1".into())],
        startup_timeout: Duration::from_secs(10),
    };
    let start = Instant::now();
    thread::scope(|scope| {
        // A large test binary can take most of the old global watchdog to
        // stage under load. Stop on client unwind and bound each wait separately.
        let client = std::sync::Arc::new(());
        let alive = std::sync::Arc::downgrade(&client);
        let owner = scope.spawn(move || {
            supervise(project, spec, &RunOptions::default(), || {
                alive.strong_count() == 0
            })
            .map(|r| r.data)
            .map_err(|e| e.to_string())
        });
        let epoch = loop {
            assert!(!owner.is_finished() && start.elapsed() < Duration::from_secs(12));
            let data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
            if data["session_epoch"] != "old" && data["status"] == "starting" {
                break data["session_epoch"].clone();
            }
            thread::sleep(Duration::from_millis(2));
        };
        assert!(epoch.is_string());
        // Seeing the state file may precede release of the startup lock.
        let startup = SafeDir::open_canonical_root(&layout.session_dir())
            .unwrap()
            .lock_file(ProjectWorkspaceLayout::SESSION_CLIENT_LOCK_FILE)
            .unwrap();
        startup.lock().unwrap();
        assert!(!request.exists() && !response.exists());
        drop(startup);
        let send = |action: &str| {
            control(
                project,
                SessionOptions {
                    action: action.into(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let starting = send("status");
        assert_eq!(starting.data["session_epoch"], epoch);
        assert_eq!(starting.data["status"], "starting");
        let submit = |data: Value| {
            let submitted = Instant::now();
            nara_core::vfs::write_atomic(&request, &serde_json::to_vec(&data).unwrap()).unwrap();
            loop {
                assert!(!owner.is_finished() && submitted.elapsed() < Duration::from_secs(30));
                if let Ok(bytes) = fs::read(&response) {
                    let reply: Value = serde_json::from_slice(&bytes).unwrap();
                    if reply["nonce"] == data["nonce"] {
                        assert_eq!(reply["session_epoch"], epoch);
                        return reply;
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        };
        // The first request releases the guest's startup barrier. A late stop must
        // never reach the guest, even though the supervisor epoch still matches.
        for action in ["stop", "patch"] {
            let reply = submit(json!({
                "session_epoch":epoch, "nonce":action, "action":action,
                "deadline_unix_ms":unix_ms().unwrap() - 1,
                "arguments":{"op":"field_revert","key":{"session_epoch":1,"caller_id":2,"op_id":4},
                    "target_operation":{"session_epoch":1,"caller_id":2,"op_id":3}}
            }));
            assert_eq!(reply["error_code"], "nara.session.expired");
            assert_eq!(reply["outcome_unknown"], false);
        }
        let missing = submit(json!({"session_epoch":epoch,"nonce":"missing","action":"stop"}));
        assert_eq!(missing["error_code"], "nara.session.expired");
        let first = send("resume");
        assert_eq!(first.data["session_epoch"], epoch);
        assert_eq!(first.data["status"], "running");
        for bytes in [b"{".to_vec(), vec![b'x'; CONTROL_LIMIT + 1]] {
            nara_core::vfs::write_atomic(&request, &bytes).unwrap();
            let submitted = Instant::now();
            while request.exists() {
                assert!(!owner.is_finished() && submitted.elapsed() < Duration::from_secs(8));
                thread::sleep(Duration::from_millis(2));
            }
        }
        for data in [
            json!({"session_epoch":"old","nonce":"stale","action":"stop"}),
            json!({"nonce":"invalid","action":"step","ticks":"three","session_epoch":epoch,
                "deadline_unix_ms":unix_ms().unwrap() + 8000}),
        ] {
            assert!(submit(data)["error"].is_string());
        }
        for (action, arguments, code, key, expected) in [
            (
                "checkpoint",
                json!({"op":"rollback","checkpoint_id":35}),
                "runtime.checkpoint.gone",
                "error",
                json!("Checkpoint already dropped"),
            ),
            (
                "patch",
                json!({"op":"lookup_op","key":{"session_epoch":1,"caller_id":2,"op_id":3}}),
                "nara.patch.rejected",
                "committed_prefix",
                json!(2),
            ),
            (
                "checkpoint",
                json!({"op":"rollback","checkpoint_id":34}),
                "nara.checkpoint.rejected",
                "checkpoint_id",
                json!(33),
            ),
            (
                "sync",
                json!({"stage":"presented","timeout_ms":150}),
                "nara.sync.timed_out",
                "request_id",
                json!(3),
            ),
        ] {
            let report = control(
                project,
                SessionOptions {
                    action: action.into(),
                    arguments,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                report.failure,
                Some(FailureKind::Domain),
                "{action}: {:?}",
                report.diagnostics
            );
            if action == "patch" {
                assert_eq!(report.data["error"].as_str().unwrap().len(), 300 * 1024);
                assert!(report.diagnostics[0].message.len() < 1024);
                let execution = report.execution.unwrap();
                assert_eq!(execution.committed_prefix, Some(2));
                assert_eq!(execution.applied, Some(true));
            }
            let mut output = report.data;
            output["diagnostics"] = json!(report.diagnostics);
            assert_eq!(output[key], expected);
            assert_eq!(output["diagnostics"][0]["code"], code);
        }
        for (action, arguments, key, expected) in [
            (
                "observe",
                json!({"view":"entities","filter":{"limit":2}}),
                "view",
                json!("entities"),
            ),
            (
                "sync",
                json!({"stage":"presented","paths":["a","b"],"timeout_ms":150}),
                "output_frame_index",
                json!(9),
            ),
            (
                "checkpoint",
                json!({"op":"rollback","checkpoint_id":33}),
                "checkpoint_id",
                json!(33),
            ),
        ] {
            let report = control(
                project,
                SessionOptions {
                    action: action.into(),
                    arguments,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                report.data[key], expected,
                "{action}: {:?}",
                report.diagnostics
            );
        }
        // No manifest in this fixture. The supervisor must report the failed build,
        // preserve the same client epoch, and still service the controls below.
        let failed=control(project,SessionOptions{action:"rebuild".into(),arguments:json!({"mode":"reconstruction","drive":"host_frame","target_tick":0,"binary":"game","release":true}),..Default::default()}).unwrap();
        assert_eq!(failed.data["status"], "compile_failed_kept_previous");
        assert_eq!(failed.data["stages"][1]["stage"], "compile");
        assert_eq!(failed.data["drive_mode"], "host_frame");
        assert_eq!(failed.data["replay_mode"], "reconstruction");
        assert!(!failed.diagnostics.is_empty());
        assert_eq!(send("status").data["session_epoch"], epoch);
        let page = control(
            project,
            SessionOptions {
                action: "events".into(),
                channels: vec![EventChannel::Runtime],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.data["events"][0]["fixed_tick"], 9);
        for (action, expected) in [
            ("status", "running"),
            ("pause", "paused"),
            ("step", "paused"),
            ("resume", "running"),
            ("stop", "stopped"),
        ] {
            let report = control(
                project,
                SessionOptions {
                    action: action.into(),
                    ticks: Some(3),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                report.data["status"], expected,
                "{action}: {} {:?}",
                report.data, report.diagnostics
            );
        }
        assert_eq!(owner.join().unwrap().unwrap()["status"], "stopped");
        let events = send("events");
        assert!(
            events.data["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["channel"] == "runtime" && e["fixed_tick"] == 10)
        );
    });
}
