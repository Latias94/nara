use super::*;
use nara_dev_protocol::{
    dev_channel::{DevChannelClient, DevControlEvent, SessionReadiness, TOPIC_CONTROL},
    session_rpc::*,
};

#[test]
fn managed_peer() {
    if std::env::var_os("NARA_MANAGED_PEER").is_none() {
        return;
    }
    let peer = DevChannelClient::connect_from_env().unwrap().unwrap();
    let ready = SessionReadiness {
        content_ready: true,
        simulation_ready: true,
        ..SessionReadiness::starting(DevLaunchMode::Headless)
    };
    peer.sender()
        .send_frame(DevControlEvent::Readiness(ready).into_frame(0))
        .unwrap();
    let stamp = SessionSampleStamp {
        fixed_tick: 100,
        ..Default::default()
    };
    loop {
        let Some(frame) = peer.try_recv().unwrap() else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        if frame.topic == TOPIC_CONTROL {
            let stop = frame.sequence != 1;
            let event = if stop {
                DevControlEvent::Stopped
            } else {
                DevControlEvent::LeaseGranted { lease_id: 8 }
            };
            peer.sender()
                .send_frame(event.into_frame(frame.sequence))
                .unwrap();
            if stop {
                peer.flush(Duration::from_secs(1)).unwrap();
                return;
            }
            continue;
        }
        let response = match wire::decode_request(&frame).unwrap() {
            SessionRpcRequest::Observe(q) => {
                assert_eq!(q.filter.name_prefix.as_deref(), Some("hero"));
                assert_eq!(q.fence.unwrap().fixed_tick, Some(100));
                assert_eq!(q.max_bytes, Some(2048));
                SessionRpcResponse::Observe(ObserveResponse {
                    stamp,
                    view: q.view,
                    truncated: false,
                    total_items: 1,
                    data: json!({"hero":1}),
                })
            }
            SessionRpcRequest::Run(q) => {
                assert_eq!(q.lease_id, 8);
                SessionRpcResponse::Run(RunResponse {
                    stamp,
                    ticks_executed: 3,
                    condition_met: Some(true),
                    input_receipts: vec![],
                    action_receipts: vec![],
                    replay_records: vec![],
                })
            }
            SessionRpcRequest::Sync(q) => {
                assert_eq!(q.paths, ["a"]);
                SessionRpcResponse::Sync(ReloadSyncReceipt {
                    request_id: 11,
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
            SessionRpcRequest::Checkpoint(q) => {
                SessionRpcResponse::Checkpoint(CheckpointResponse {
                    stamp,
                    status: CheckpointOutcomeStatus::Captured,
                    checkpoint_id: q.lease_id,
                    admission: Default::default(),
                    reason: None,
                    recommend_disposable_session: false,
                })
            }
            SessionRpcRequest::Patch(q) => {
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
        };
        peer.sender()
            .send_frame(wire::encode_response(frame.sequence, &response).unwrap())
            .unwrap();
    }
}

#[test]
fn managed_tools_prefer_game_unless_editor_is_explicit() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let mut session = Session::new(root.path(), &options, None);
    let mode = DevLaunchMode::Headless;
    let executable = std::env::current_exe().unwrap();
    let mut host = DevSession::spawn(DevSessionSpec {
        executable: executable.clone(),
        args: vec![
            "--exact".into(),
            "workflow::mcp::control::managed_rpc::managed_peer".into(),
        ],
        working_dir: root.path().to_owned(),
        launch: DevLaunchConfig::new(mode),
        startup_timeout: Duration::from_secs(10),
        extra_env: vec![("NARA_MANAGED_PEER".into(), "1".into())],
    })
    .unwrap();
    host.acquire_mutation_lease("mcp").unwrap();
    let host = Arc::new(std::sync::Mutex::new(host));
    session.spool.bind_session(&host);
    session.managed.active = Some(Game {
        host,
        spool: session.spool.clone(),
        mode,
        executable,
        artifacts: Arc::new(tempfile::tempdir().unwrap()),
        paused: false,
    });
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    for (tool, args, key, value) in [
        (
            Tool::Observe,
            json!({"view":"entities","filter":{"name_prefix":"hero"},"max_bytes":2048,"fence":{"fixed_tick":100}}),
            "view",
            json!("entities"),
        ),
        (
            Tool::Run,
            json!({"op":"step_until","ticks":3,"condition":{"kind":"fixed_tick","target":100}}),
            "ticks_executed",
            json!(3),
        ),
        (
            Tool::Run,
            json!({"op":"input","inputs":[]}),
            "input_receipts",
            json!([]),
        ),
        (
            Tool::Run,
            json!({"op":"action","action_id":"jump"}),
            "action_receipts",
            json!([]),
        ),
        (
            Tool::Patch,
            json!({"op":"lookup_op","key":{"session_epoch":1,"caller_id":2,"op_id":3}}),
            "status",
            json!("recorded"),
        ),
        (
            Tool::Sync,
            json!({"stage":"presented","paths":["a"]}),
            "output_frame_index",
            json!(10),
        ),
        (
            Tool::Checkpoint,
            json!({"op":"capture","label":"test"}),
            "checkpoint_id",
            json!(8),
        ),
    ] {
        let result = session.call_tool(tool, args, &control);
        assert!(result.ok, "{}", result.value);
        assert_eq!(result.value[key], value);
    }
    let result = session.call_tool(
        Tool::Observe,
        json!({"expected_editor_boot_epoch":1,"view":"bad"}),
        &control,
    );
    assert!(!result.ok);
    assert!(
        result
            .value
            .to_string()
            .contains("Unknown observation view")
    );
}
