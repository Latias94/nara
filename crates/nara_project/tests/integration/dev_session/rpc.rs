use nara_dev_protocol::{
    dev_channel::{
        DevChannelClient, DevControlCommand as Cmd, DevControlEvent as Event, DevControlRequest,
        SessionReadiness, TOPIC_CONTROL,
    },
    session_rpc::*,
};
use nara_project::dev_session::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec, events::EventSpool,
};
use serde_json::json;
use std::{env, io, thread, time::Duration};

#[test]
fn rpc_guest() {
    if env::var_os("NARA_RPC_PEER").is_none() {
        return;
    }
    let stall = std::fs::File::open("stall.lock").ok();
    if let Some(lock) = &stall {
        lock.lock().unwrap();
    }
    let peer = DevChannelClient::connect_from_env().unwrap().unwrap();
    let ready = SessionReadiness {
        simulation_ready: true,
        content_ready: true,
        ..SessionReadiness::starting(DevLaunchMode::Headless)
    };
    let sender = peer.sender();
    sender
        .send_frame(Event::Readiness(ready).into_frame(0))
        .unwrap();
    if stall.is_some() {
        peer.flush(Duration::from_secs(1)).unwrap();
        // Ignore channel closure and termination requests. Only containment can
        // release our file lock before the watchdog expires.
        thread::park_timeout(Duration::from_secs(30));
        return;
    }
    let event = |tick| {
        wire::encode_event(&serde_json::from_value(json!({"channel":"runtime","level":"info","message":"progress","fixed_tick":tick,"session_epoch":7})).unwrap()).unwrap()
    };
    let mut deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let Some(frame) = peer.try_recv().unwrap() else {
            assert!(std::time::Instant::now() < deadline, "RPC guest stalled");
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        deadline = std::time::Instant::now() + Duration::from_secs(30);
        let seq = frame.sequence;
        if frame.topic == TOPIC_CONTROL {
            let request = DevControlRequest::from_frame(&frame).unwrap();
            let result = match request.command {
                Cmd::AcquireLease { .. } => Event::LeaseGranted { lease_id: 42 },
                Cmd::QueryReadiness => Event::Readiness(ready),
                Cmd::StepHostFrame => continue,
                Cmd::Stop => Event::Stopped,
                _ => panic!("unexpected control"),
            };
            let stopped = result == Event::Stopped;
            sender.send_frame(result.into_frame(seq)).unwrap();
            if stopped {
                peer.flush(Duration::from_secs(1)).unwrap();
                break;
            }
            continue;
        }
        let stamp = SessionSampleStamp {
            fixed_tick: 11,
            runtime_dropped_events: 7,
            ..Default::default()
        };
        let request = wire::decode_request(&frame).unwrap();
        if std::path::Path::new("hold").exists() {
            std::fs::write("submitted", b"").unwrap();
            while std::path::Path::new("hold").exists() {
                assert!(std::time::Instant::now() < deadline);
                thread::yield_now();
            }
        }
        let flood = matches!(request, SessionRpcRequest::Sync(_));
        let result = match request {
            SessionRpcRequest::Observe(q) => {
                assert_eq!(q.filter.limit, Some(3));
                sender.send_frame(event(11)).unwrap();
                sender.send_frame(Event::Paused.into_frame(seq)).unwrap();
                sender
                    .send_frame(
                        wire::encode_response(
                            seq + 100,
                            &SessionRpcResponse::Error {
                                code: "stale".into(),
                                message: "wrong ack".into(),
                            },
                        )
                        .unwrap(),
                    )
                    .unwrap();
                peer.flush(Duration::from_secs(2)).unwrap();
                SessionRpcResponse::Observe(ObserveResponse {
                    stamp,
                    view: q.view,
                    total_items: 1,
                    truncated: false,
                    data: json!({"ok":true}),
                })
            }
            SessionRpcRequest::Run(q) => {
                assert_eq!(q.lease_id, 42);
                if matches!(q.op, RunOp::HostFrame { .. }) {
                    continue;
                }
                assert!(matches!(q.op, RunOp::StepFixed { ticks: 4, .. }));
                SessionRpcResponse::Run(RunResponse {
                    stamp,
                    ticks_executed: 4,
                    condition_met: None,
                    input_receipts: vec![],
                    action_receipts: vec![],
                    replay_records: vec![],
                })
            }
            SessionRpcRequest::Patch(PatchRequest {
                op: PatchOp::FieldRevert { .. },
                ..
            })
            | SessionRpcRequest::Checkpoint(CheckpointRequest {
                op: CheckpointOp::Rollback { .. },
                ..
            }) => continue,
            SessionRpcRequest::Patch(q) => {
                assert_eq!(q.lease_id, 42);
                assert!(matches!(q.op, PatchOp::LookupOp { .. }));
                SessionRpcResponse::Patch(PatchResponse {
                    stamp,
                    status: PatchOutcomeStatus::Recorded,
                    committed_prefix: 1,
                    failed_index: None,
                    error: None,
                    field_versions: vec![],
                })
            }
            SessionRpcRequest::Checkpoint(q) => {
                assert_eq!(
                    q.lease_id,
                    if q.op == CheckpointOp::Capabilities {
                        None
                    } else {
                        Some(42)
                    }
                );
                SessionRpcResponse::Checkpoint(CheckpointResponse {
                    stamp,
                    status: if q.lease_id.is_some() {
                        CheckpointOutcomeStatus::Captured
                    } else {
                        CheckpointOutcomeStatus::Capabilities
                    },
                    checkpoint_id: q.lease_id,
                    admission: Default::default(),
                    reason: None,
                    recommend_disposable_session: true,
                })
            }
            SessionRpcRequest::Sync(q) => {
                assert_eq!(q.lease_id, 42);
                assert_eq!(q.paths, ["a"]);
                assert_eq!(q.timeout_ms, Some(125));
                SessionRpcResponse::Sync(ReloadSyncReceipt {
                    request_id: 1,
                    target_stage: q.target_stage,
                    reached_stage: Some(q.target_stage),
                    status: ReloadSyncStatus::Ok,
                    reason: None,
                    input_generation: 8,
                    products: vec![],
                    consumers: vec![],
                    renderer_generation: Some(9),
                    output_frame_index: Some(10),
                })
            }
        };
        sender
            .send_frame(wire::encode_response(seq, &result).unwrap())
            .unwrap();
        if flood {
            for i in 0..128 {
                loop {
                    match sender.send_frame(event(i)) {
                        Ok(_) => break,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::yield_now(),
                        Err(e) => panic!("{e}"),
                    }
                }
            }
            peer.flush(Duration::from_secs(2)).unwrap();
        }
    }
}

#[test]
fn typed_rpc_and_interleaved_events_preserve_lease_sequence_and_drop_totals() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 256).unwrap();
    let mut session = spawn_guest(&tmp);
    let run = RunOp::StepFixed {
        ticks: 4,
        inputs: vec![],
        actions: vec![],
    };
    assert!(matches!(
        session.run_op(run.clone()),
        Err(DevSessionError::LeaseRequired)
    ));
    assert!(matches!(
        session.checkpoint(CheckpointOp::Drop { checkpoint_id: 1 }),
        Err(DevSessionError::LeaseRequired)
    ));
    assert_eq!(
        session
            .checkpoint(CheckpointOp::Capabilities)
            .unwrap()
            .status,
        CheckpointOutcomeStatus::Capabilities
    );
    let observed = session
        .observe(serde_json::from_value(json!({"view":"entities","filter":{"limit":3}})).unwrap())
        .unwrap();
    assert_eq!(observed.view, ObserveView::Entities);
    assert_eq!(session.drain_events(&spool).unwrap(), 1);
    assert_eq!(spool.dropped_count(), 7);
    assert_eq!(spool.query(0, 1, None, None).events[0].fixed_tick, Some(11));
    session.acquire_mutation_lease("peer-test").unwrap();
    assert_eq!(session.run_op(run).unwrap().ticks_executed, 4);
    let key = PatchOperationKey {
        session_epoch: 7,
        caller_id: 1,
        op_id: 2,
        request_digest: None,
    };
    assert_eq!(
        session.patch(PatchOp::LookupOp { key }).unwrap().status,
        PatchOutcomeStatus::Recorded
    );
    assert_eq!(
        session
            .checkpoint(CheckpointOp::Capture { label: None })
            .unwrap()
            .checkpoint_id,
        Some(42)
    );
    assert_eq!(
        session
            .sync(
                ReloadSyncStage::Presented,
                vec!["a".into()],
                Duration::from_millis(125)
            )
            .unwrap()
            .output_frame_index,
        Some(10)
    );
    // The guest processes this request only after flushing all 128 events.
    session.readiness().unwrap();
    let drained = session.drain_events(&spool).unwrap();
    assert_eq!(session.drain_events(&spool).unwrap(), 0);
    assert!(spool.dropped_count() > 0);
    assert_eq!(drained as u64 + spool.dropped_count(), 128 + 7);
    assert_eq!(
        EventSpool::read_only_file(path, 256)
            .unwrap()
            .dropped_count(),
        spool.dropped_count()
    );
    session.stop().unwrap();
}

#[test]
fn supervisor_arguments_validate_batches_and_preserve_operation_identity() {
    let mut patch = json!({"op":"multi_mesh_write", "key":{"session_epoch":7,"caller_id":1,"op_id":2},
        "target":{"scene_instance":3,"entity_uuid":"b77b1875-a263-4fd1-b493-c73b4c69104a",
        "component":"nara.MultiMesh3d","instance_index":0,"expected_revision":4},"color":[1,0,0,1]});
    DevSession::validate_command("patch", patch.clone()).unwrap();
    patch["target"]["instance_revision"] = json!(5);
    assert!(DevSession::validate_command("patch", patch.clone()).is_err());
    patch["target"]
        .as_object_mut()
        .unwrap()
        .remove("expected_revision");
    patch["target"]["component"] = json!("nara.Transform");
    assert!(DevSession::validate_command("patch", patch).is_err());
    for args in [
        json!({"op":"input","input":{"kind":{"kind":"key_down","code":"KeyA"}}}),
        json!({"op":"action","action":{"action_id":"jump","args":{}}}),
        json!({"op":"step_until","ticks":3,"condition":{"kind":"action_queue_idle"}}),
        json!({"op":"host_frame","inputs":[]}),
    ] {
        DevSession::validate_command("run", args).unwrap();
    }
    for args in [
        json!({"op":"action","action":{"op":"host_frame"}}),
        json!({"op":"step_fixed","ticks":0}),
        json!({"op":"step_until","ticks":1}),
        json!({"op":"step_fixed","ticks":1,"lease_id":42}),
    ] {
        assert!(DevSession::validate_command("run", args).is_err());
    }
}

fn spawn_guest(tmp: &tempfile::TempDir) -> DevSession {
    DevSession::spawn(DevSessionSpec {
        executable: env::current_exe().unwrap(),
        args: vec!["--exact".into(), "dev_session::rpc::rpc_guest".into()],
        working_dir: tmp.path().into(),
        launch: DevLaunchConfig::new(DevLaunchMode::Headless),
        startup_timeout: Duration::from_secs(10),
        extra_env: vec![("NARA_RPC_PEER".into(), "1".into())],
    })
    .unwrap()
}

#[test]
fn dropping_a_session_reaps_an_unresponsive_game() {
    let tmp = tempfile::tempdir().unwrap();
    let lock = std::fs::File::create(tmp.path().join("stall.lock")).unwrap();
    let session = spawn_guest(&tmp);
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let start = std::time::Instant::now();
    drop(session);
    assert!(start.elapsed() < Duration::from_secs(3));
    lock.try_lock().expect("game survived session drop");
}

#[test]
fn timed_out_run_retires_the_process_before_returning() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = spawn_guest(&tmp);
    session.acquire_mutation_lease("timeout").unwrap();
    assert!(matches!(
        session.run_op_with_timeout(
            RunOp::HostFrame { inputs: vec![] },
            Duration::from_millis(100)
        ),
        Err(DevSessionError::ControlTimedOut)
    ));
    assert!(matches!(
        session.stop().unwrap(),
        nara_project::dev_session::DevSessionStop::AlreadyStopped
    ));
}

#[test]
fn rpc_overflow_replies_without_starving_control() {
    use nara_dev_protocol::dev_channel::DevChannelHost;
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let mut send = |frame: nara_dev_protocol::dev_channel::DevChannelFrame| loop {
        assert!(std::time::Instant::now() < deadline);
        match host.send_frame(frame.clone()) {
            Ok(id) => break id,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::yield_now(),
            Err(e) => panic!("{e}"),
        }
    };
    let rpc = wire::encode_request(&SessionRpcRequest::Checkpoint(CheckpointRequest {
        op: CheckpointOp::Capabilities,
        lease_id: None,
    }))
    .unwrap();
    let mut overflow = 0;
    for _ in 0..17 {
        overflow = send(rpc.clone());
    }
    for command in [Cmd::Pause, Cmd::Stop] {
        let seq = send(
            DevControlRequest {
                command,
                lease_id: Some(1),
            }
            .into_frame(),
        );
        loop {
            assert!(std::time::Instant::now() < deadline);
            if let Some(frame) = client.try_recv_control().unwrap() {
                assert_eq!(frame.sequence, seq);
                break;
            }
            thread::yield_now();
        }
    }
    loop {
        assert!(std::time::Instant::now() < deadline);
        if let Some(frame) = host.try_recv().unwrap() {
            assert_eq!(frame.sequence, overflow);
            assert!(
                matches!(wire::decode_response(&frame).unwrap(),SessionRpcResponse::Error{code,..} if code=="rpc_queue_full")
            );
            break;
        }
        thread::yield_now();
    }
}

#[test]
fn failed_actions_and_unmet_conditions_retain_the_receipt() {
    use nara_project::dev_session::rpc::classify_response;
    for (condition, code) in [
        (Some(false), "nara.run.condition_unmet"),
        (None, "nara.run.action_failed"),
    ] {
        let receipt = RunResponse {
            stamp: Default::default(),
            ticks_executed: 8,
            condition_met: condition,
            input_receipts: vec![],
            action_receipts: vec![ActionReceipt {
                index: 0,
                tick: 1,
                action_id: "jump".into(),
                ok: false,
                value: None,
                error: Some("blocked".into()),
            }],
            replay_records: vec![],
        };
        let expected = json!(receipt);
        let outcome = classify_response(&SessionRpcResponse::Run(receipt));
        assert!(!outcome.ok);
        assert_eq!(outcome.error_code, Some(code));
        assert_eq!(outcome.value, expected);
    }
}

#[test]
fn host_frame_timeout_retires_before_the_next_mutation() {
    uncertain_timeout("host_frame");
}
#[test]
fn patch_timeout_retires_before_the_next_mutation() {
    uncertain_timeout("patch");
}
#[test]
fn checkpoint_timeout_retires_before_the_next_mutation() {
    uncertain_timeout("checkpoint");
}

fn uncertain_timeout(method: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = spawn_guest(&tmp);
    session.acquire_mutation_lease("timeout").unwrap();
    let result = match method {
        "patch" => session.command("patch", json!({"op":"field_revert", "key":{"session_epoch":1,"caller_id":1,"op_id":2}, "target_operation":{"session_epoch":1,"caller_id":1,"op_id":1}})).map(drop),
        "checkpoint" => session.checkpoint(CheckpointOp::Rollback { checkpoint_id: 1 }).map(drop),
        _ => session.step_host_frame(),
    };
    assert!(
        matches!(result, Err(DevSessionError::ControlTimedOut)),
        "{result:?}"
    );
    assert!(matches!(
        session.acquire_mutation_lease("retry"),
        Err(DevSessionError::Closed)
    ));
    assert_eq!(
        session.stop().unwrap(),
        nara_project::dev_session::DevSessionStop::AlreadyStopped
    );
}

#[test]
fn expired_reads_skip_late_responses_without_retiring_the_game() {
    use std::{fs, time::Instant};
    let tmp = tempfile::tempdir().unwrap();
    let mut host = spawn_guest(&tmp);
    host.acquire_mutation_lease("read").unwrap();
    let hold = tmp.path().join("hold");
    let submitted = tmp.path().join("submitted");
    for (method, args) in [
        ("observe", json!({"view":"entities","filter":{"limit":3}})),
        ("checkpoint", json!({"op":"capabilities"})),
        (
            "patch",
            json!({"op":"lookup_op","key":{"session_epoch":1,"op_id":2,"caller_id":3}}),
        ),
    ] {
        fs::write(&hold, b"").unwrap();
        let result = host.command_until(
            method,
            args,
            Instant::now() + Duration::from_millis(200),
            || false,
        );
        assert!(
            matches!(result, Err(DevSessionError::ControlTimedOut)),
            "{result:?}"
        );
        assert!(submitted.exists());
        assert!(!host.outcome_unknown());
        fs::remove_file(&submitted).unwrap();
        fs::remove_file(&hold).unwrap();
        assert!(host.readiness().unwrap().is_ready());
    }
    assert!(matches!(
        host.command_until("run", json!({"op":"host_frame"}), Instant::now(), || false),
        Err(DevSessionError::ControlTimedOut)
    ));
    assert!(host.readiness().unwrap().is_ready());
    host.stop().unwrap();
}
