use super::*;
use crate::workflow::mcp::Call;
use nara_dev_protocol::{
    dev_channel::{
        DevChannelClient, DevControlCommand, DevControlEvent, DevControlRequest, SessionReadiness,
        TOPIC_CONTROL,
    },
    session_rpc::*,
};

#[test]
fn managed_peer() {
    match std::env::var("NARA_MANAGED_PEER").as_deref() {
        Ok(mode @ ("network" | "empty" | "peers")) => {
            use nara_dev_runtime::{
                DevRuntimeBindingsPlugin, ObservedNetworkTelemetry, SimulationRunner,
            };
            let mut app = nara_app::App::new();
            app.add_plugin(DevRuntimeBindingsPlugin).unwrap();
            if mode != "empty" {
                let mut sample = ObservedNetworkTelemetry::default();
                if mode == "peers" {
                    sample.0.peers.resize_with(6, Default::default);
                    for (i, peer) in sample.0.peers.iter_mut().enumerate() {
                        peer.peer_id = i as _;
                    }
                }
                sample.0.local_tick = 360;
                sample.0.settled_tick = Some(355);
                sample.0.physics_wakes = Some(0);
                sample.0.trace_frames_retained = Some(120);
                app.insert_resource(sample).unwrap();
            }
            SimulationRunner::run_app(app).unwrap();
            return;
        }
        Ok("overlay") => {
            use nara_app::{
                App, PauseOwnerId, PauseReason, PauseReasonSet, RuntimeInstance, RuntimeState,
            };
            let mut app = App::new();
            app.add_plugin(nara_dev_runtime::DevRuntimeBindingsPlugin)
                .unwrap();
            let reason = PauseReason::PlatformOverlay;
            let owner = PauseOwnerId(7);
            app.world_mut()
                .unwrap()
                .resource_mut::<PauseReasonSet>()
                .acquire(reason, owner);
            let mut rt = RuntimeInstance::start(app).unwrap();
            let mut host =
                nara_dev_runtime::DevRuntimeHost::connect_from_env(DevLaunchMode::Headless)
                    .unwrap();
            let mut released = false;
            loop {
                host.poll_commands(&mut rt).unwrap();
                if matches!(
                    rt.state(),
                    RuntimeState::Stopped | RuntimeState::CloseIncomplete
                ) {
                    host.flush(Duration::from_secs(1)).unwrap();
                    rt.finish().unwrap();
                    return;
                }
                if !released && Path::new("release").exists() {
                    rt.with_driver_scope(|scope| {
                        scope.with_world_mut(|w| {
                            assert!(w.resource_mut::<PauseReasonSet>().release(reason, owner));
                        })
                    })
                    .unwrap();
                    released = true;
                }
                rt.drive(Duration::ZERO).unwrap();
                thread::yield_now();
            }
        }
        Ok("1") => {}
        _ => return,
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
    let mut idle_since = Instant::now();
    let mut delay = Duration::from_millis(1);
    loop {
        let Some(frame) = peer.try_recv().unwrap() else {
            assert!(
                idle_since.elapsed() < Duration::from_secs(60),
                "managed peer idle"
            );
            thread::park_timeout(delay);
            delay = Duration::from_millis(2);
            continue;
        };
        idle_since = Instant::now();
        delay = Duration::from_millis(1);
        if frame.topic == TOPIC_CONTROL {
            let request = DevControlRequest::from_frame(&frame).unwrap();
            let event = match request.command {
                DevControlCommand::AcquireLease { .. } => {
                    DevControlEvent::LeaseGranted { lease_id: 8 }
                }
                DevControlCommand::Pause => DevControlEvent::Paused,
                DevControlCommand::Resume => DevControlEvent::Running,
                DevControlCommand::Stop => {
                    assert_eq!(request.lease_id, Some(8));
                    DevControlEvent::Stopped
                }
                other => panic!("unexpected control {other:?}"),
            };
            let stop = event == DevControlEvent::Stopped;
            peer.sender()
                .send_frame(event.into_frame(frame.sequence))
                .unwrap();
            if stop {
                if Path::new("hold-stop").exists() {
                    fs::write("retiring", "").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !Path::new("exit").exists() {
                        assert!(Instant::now() < deadline);
                        thread::yield_now();
                    }
                }
                fs::write("stopped", "").unwrap();
                peer.flush(Duration::from_secs(1)).unwrap();
                return;
            }
            continue;
        }
        let response = match wire::decode_request(&frame).unwrap() {
            SessionRpcRequest::Observe(q) if q.filter.causal.is_some() => {
                let c = q.filter.causal.unwrap();
                let rows = vec![
                    json!({"node_id":u64::MAX,"rank":1234,"eligible":true,"rect":[1,2,3,4]});
                    128
                ];
                let section = json!({"available":true,"generations":[1,2,3,4,5],"why":{"target_id":42,"reason":3,"rect":[1,2,3,4],"candidates":rows},"history":rows,
                    "password":SECRETS[0],"ime":{"preedit":SECRETS[1],"commit":SECRETS[2]},"clipboard":SECRETS[3],"key":SECRETS[4],"preview":SECRETS[5],"device":SECRETS[6],"path":SECRETS[7]});
                let data = match c.domain {
                    CausalDomain::Input => json!({"input":section}),
                    CausalDomain::Lifecycle => json!({"lifecycle":section}),
                    _ => section,
                };
                SessionRpcResponse::Observe(ObserveResponse {
                    stamp,
                    view: q.view,
                    truncated: false,
                    total_items: 128,
                    data,
                })
            }
            SessionRpcRequest::Observe(q) if q.view == ObserveView::Status => {
                if Path::new("exit-on-poll").exists() {
                    return;
                }
                fs::write("observing", "").unwrap();
                continue;
            }
            SessionRpcRequest::Observe(q) if q.view == ObserveView::Ai => {
                SessionRpcResponse::Observe(ObserveResponse {
                    stamp,
                    view: q.view,
                    truncated: false,
                    total_items: 1,
                    data: json!(q.filter.ai),
                })
            }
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
            SessionRpcRequest::Run(RunRequest {
                op: RunOp::Action { action_id, .. },
                ..
            }) if action_id == "reject" => SessionRpcResponse::Error {
                code: "invalid_run:spoof".into(),
                message: "fence_mismatch: private runtime details".into(),
            },
            SessionRpcRequest::Run(q) => {
                assert_eq!(q.lease_id, 8);
                if matches!(q.op, RunOp::StepFixed { .. }) {
                    fs::write("waiting", "").unwrap();
                    continue;
                }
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
                if q.paths == ["wait"] {
                    fs::write("waiting", "").unwrap();
                    continue;
                }
                SessionRpcResponse::Sync(ReloadSyncReceipt {
                    request_id: 11,
                    target_stage: q.target_stage,
                    reached_stage: Some(q.target_stage),
                    status: if q.paths.is_empty() {
                        ReloadSyncStatus::TimedOut
                    } else {
                        ReloadSyncStatus::Ok
                    },
                    reason: None,
                    input_generation: 8,
                    products: vec![],
                    consumers: vec![],
                    renderer_generation: Some(9),
                    output_frame_index: Some(10),
                })
            }
            SessionRpcRequest::Checkpoint(CheckpointRequest {
                op:
                    CheckpointOp::Rollback { checkpoint_id: 99 }
                    | CheckpointOp::Drop { checkpoint_id: 99 },
                ..
            })
            | SessionRpcRequest::Patch(PatchRequest {
                op: PatchOp::FieldRevert { .. },
                ..
            }) => {
                fs::write("waiting", "").unwrap();
                continue;
            }
            SessionRpcRequest::Checkpoint(q) => {
                SessionRpcResponse::Checkpoint(CheckpointResponse {
                    stamp,
                    status: if matches!(q.op, CheckpointOp::Rollback { .. }) {
                        CheckpointOutcomeStatus::Rejected
                    } else {
                        CheckpointOutcomeStatus::Captured
                    },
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
                    status: if matches!(q.op,PatchOp::LookupOp{key} if key.op_id==4) {
                        PatchOutcomeStatus::Rejected
                    } else {
                        PatchOutcomeStatus::Recorded
                    },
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
fn ai_query_reaches_managed_play_but_editor_snapshot_is_unsupported() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let mut session = managed(root.path(), &options);
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let filter = json!({"mode":"decision","agent_id":1,"limit":16});
    let mut args = json!({"view":"ai","filter":{"ai":filter}});
    let result = session.call_tool(Tool::Observe, args.clone(), &control);
    assert!(result.ok, "{}", result.value);
    assert_eq!(result.value["view"], "ai");
    assert_eq!(result.value["data"], filter);
    args["expected_editor_boot_epoch"] = json!(1);
    let result = session.call_tool(Tool::Observe, args, &control);
    assert!(!result.ok);
    assert_eq!(result.value["diagnostics"][0]["code"], "unsupported");
}

#[test]
fn managed_tools_prefer_game_unless_editor_is_explicit() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let mut session = managed(root.path(), &options);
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
        json!({"expected_editor_boot_epoch":1,"view":"ai"}),
        &control,
    );
    assert!(!result.ok);
    assert_eq!(result.value["diagnostics"][0]["code"], "unsupported");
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

fn managed<'a>(root: &'a Path, options: &'a McpOptions) -> Session<'a> {
    managed_with_peer(root, options, "1")
}

#[test]
fn network_observe_managed_play_preserves_bounded_telemetry_and_missing_samples() {
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let cancelled = AtomicBool::new(false);
    for mode in ["empty", "network"] {
        let root = tempfile::tempdir().unwrap();
        let mut session = managed_with_peer(root.path(), &options, mode);
        let mut observe = |view: &str| {
            let call = Call::parse(json!({"jsonrpc":"2.0","id": view,"method":"tools/call",
                "params":{"name":"nara_observe","arguments":{"view":view,"max_bytes":4096}}}))
            .ok()
            .unwrap();
            let mut bytes = Vec::new();
            session
                .handle(call, &cancelled, &AtomicBool::new(false), &mut bytes)
                .unwrap();
            assert_eq!(bytes.last(), Some(&10));
            assert!(bytes.len() <= 4096, "{view}: {} bytes", bytes.len());
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["id"], view);
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            let result: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(result["view"], view, "{result}");
            assert_eq!(result["truncated"], false);
            result["data"].clone()
        };
        let perf = observe("perf");
        let status = observe("status");
        let snapshot = observe("snapshot");
        assert_eq!(snapshot["perf"].get("network"), perf.get("network"));
        if mode == "empty" {
            assert_eq!(perf.get("network"), Some(&json!(null)));
            assert!(status.get("network").is_none());
            continue;
        }
        for network in [&perf["network"], &status["network"]] {
            assert_eq!(network["local_tick"], 360);
            assert_eq!(network["settled_tick"], 355);
            assert_eq!(network.get("rtt_ms"), Some(&json!(null)));
            assert!(serde_json::to_vec(network).unwrap().len() <= 1024);
            for key in ["trace", "inputs", "address", "peers", "components"] {
                assert!(network.get(key).is_none());
            }
        }
        assert_eq!(perf["network"]["physics_wakes"], 0);
        assert_eq!(perf["network"]["trace_frames_retained"], 120);
    }
}

fn managed_with_peer<'a>(root: &'a Path, options: &'a McpOptions, peer: &str) -> Session<'a> {
    let mut session = Session::new(root, options, None);
    let mode = DevLaunchMode::Headless;
    let executable = std::env::current_exe().unwrap();
    let mut host = DevSession::spawn(DevSessionSpec {
        executable: executable.clone(),
        args: vec![
            "--exact".into(),
            "workflow::mcp::control::managed_rpc::managed_peer".into(),
        ],
        working_dir: root.to_owned(),
        launch: DevLaunchConfig::new(mode),
        startup_timeout: Duration::from_secs(10),
        extra_env: vec![("NARA_MANAGED_PEER".into(), peer.into())],
    })
    .unwrap();
    host.acquire_mutation_lease("mcp").unwrap();
    let host = Arc::new(std::sync::Mutex::new(host));
    session.spool.bind_session(&host);
    session.managed.generation = Generation::Active(Box::new(Game {
        host,
        spool: session.spool.clone(),
        mode,
        executable,
        artifacts: Arc::new(PlayArtifacts::new_temp().unwrap()),
        paused: false,
        control_gen: 0,
    }));
    session.lifecycle = Lifecycle::Ready;
    session
}

#[test]
fn rejected_tools_keep_receipts_and_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let flag = AtomicBool::new(false);
    let control = ToolControl::new(&flag, TOOL_TIMEOUT);
    for (tool, args, code, field, expected) in [
        (
            Tool::Patch,
            json!({"op":"lookup_op","key":{"session_epoch":1,"caller_id":2,"op_id":4}}),
            "nara.patch.rejected",
            "committed_prefix",
            1,
        ),
        (
            Tool::Checkpoint,
            json!({"op":"rollback","checkpoint_id":8}),
            "nara.checkpoint.rejected",
            "checkpoint_id",
            8,
        ),
        (
            Tool::Sync,
            json!({"stage":"presented"}),
            "nara.sync.timed_out",
            "request_id",
            11,
        ),
    ] {
        let output = session.call_tool(tool, args, &control);
        assert!(
            !output.ok && output.value["ok"] == false,
            "{}",
            output.value
        );
        assert_eq!(output.value[field], expected);
        assert_eq!(output.value["diagnostics"][0]["code"], code);
    }
}

#[test]
fn pending_run_and_sync_serve_fast_controls_and_never_restore_stopped_games() {
    use super::super::{is_fast_control_call, rpc::Call};
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    for (name, args, op, race) in [
        (
            "nara_patch",
            json!({"op":"field_revert","key":{"session_epoch":1,"caller_id":2,"op_id":5},"target_operation":{"session_epoch":1,"caller_id":2,"op_id":4}}),
            "cancel",
            false,
        ),
        (
            "nara_checkpoint",
            json!({"op":"rollback","checkpoint_id":99}),
            "stop",
            false,
        ),
        (
            "nara_checkpoint",
            json!({"op":"drop","checkpoint_id":99}),
            "cancel",
            false,
        ),
        (
            "nara_run",
            json!({"op":"step_fixed","ticks":500}),
            "stop",
            false,
        ),
        (
            "nara_sync",
            json!({"stage":"presented","paths":["wait"],"timeout_ms":60000}),
            "cancel",
            false,
        ),
        (
            "nara_sync",
            json!({"stage":"presented","paths":["a"]}),
            "stop",
            true,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut session = managed(root.path(), &options);
        let call = |name: &str, args: Value| {
            Call::parse(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).ok().unwrap()
        };
        let cancel = Arc::default();
        let shutdown = Arc::default();
        let job = session
            .handle_or_spawn(call(name, args), &cancel, &shutdown, &mut vec![])
            .unwrap()
            .expect("worker");
        let wait_for = |file: &str| {
            let start = Instant::now();
            let mut delay = Duration::from_millis(1);
            while !root.path().join(file).exists() {
                assert!(start.elapsed() < Duration::from_secs(4), "{file}");
                thread::park_timeout(
                    delay.min(Duration::from_secs(4).saturating_sub(start.elapsed())),
                );
                delay = Duration::from_millis(2);
            }
        };
        if !race {
            wait_for("waiting");
        }
        let fast = |session: &mut Session<'_>, name: &str, args| {
            let incoming = Ok(call(name, args));
            assert!(is_fast_control_call(&incoming));
            let mut bytes = vec![];
            session
                .handle(
                    incoming.ok().unwrap(),
                    &AtomicBool::new(false),
                    &shutdown,
                    &mut bytes,
                )
                .unwrap();
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            serde_json::from_str::<Value>(reply["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        };
        let start = Instant::now();
        let ping = Call::parse(json!({"jsonrpc":"2.0","method":"ping","id":2}));
        assert!(is_fast_control_call(&ping));
        let mut bytes = vec![];
        session
            .handle(
                ping.ok().unwrap(),
                &AtomicBool::new(false),
                &shutdown,
                &mut bytes,
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
            json!({})
        );
        assert_eq!(
            fast(&mut session, "nara_session", json!({"op":"status"}))["state"],
            "busy"
        );
        assert!(fast(&mut session, "nara_events", json!({}))["events"].is_array());
        assert!(start.elapsed() < Duration::from_secs(2));
        // Hold the completed response until after the stop call in the racing case.
        let wait = || {
            job.done
                .wait_until(Instant::now() + Duration::from_secs(4))
                .unwrap()
        };
        let queued = race.then(wait);
        assert_eq!(
            fast(&mut session, "nara_session", json!({"op":op}))["state"],
            "stopping"
        );
        assert!(cancel.load(Ordering::Acquire));
        let finished = queued.unwrap_or_else(wait);
        session
            .complete_in_flight(job.meta, finished, &mut vec![])
            .unwrap();
        wait_for("stopped");
        assert!(session.managed.active().is_none());
    }
}

#[test]
fn play_root_is_not_created_while_cleanup_owns_the_guard() {
    let project = tempfile::tempdir().unwrap();
    let _cleaner = CleanupGuard::acquire(project.path()).unwrap();
    let failure = PlayArtifacts::create_in(project.path()).err().unwrap();
    assert_eq!(failure.kind(), io::ErrorKind::TimedOut);
    assert!(
        !nara_core::ProjectWorkspaceLayout::new(project.path())
            .run_dir()
            .exists()
    );
}

#[test]
fn play_artifacts_hold_exclusive_active_lease_until_last_arc_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join(".nara/run");
    assert!(!run_dir.exists());

    let primary = Arc::new(PlayArtifacts::create_in(tmp.path()).unwrap());
    let dir_path = primary.path().to_path_buf();
    let lease_path = dir_path.join(".active");
    assert!(
        dir_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(
                |name| name.starts_with(nara_core::ProjectWorkspaceLayout::MCP_PLAY_DIR_PREFIX)
            )
    );
    assert!(lease_path.is_file());

    // Competing exclusive probe (such as `nara clean --run`) must see WouldBlock.
    let probe = fs::File::open(&lease_path).unwrap();
    assert!(matches!(
        probe.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(probe);

    // Simulating `SessionOp::Restart` reuse: cloning the Arc keeps the lease held after the
    // previous game instance drops.
    let reused = Arc::clone(&primary);
    drop(primary);
    let probe = fs::File::open(&lease_path).unwrap();
    assert!(matches!(
        probe.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(probe);

    // Dropping the final Arc releases `.active` before removing the staging directory.
    drop(reused);
    assert!(!dir_path.exists());
}

const SECRETS: [&str; 8] = [
    "password_113",
    "preedit_113",
    "commit_113",
    "clipboard_113",
    "key_113",
    "debug_113",
    "device_113",
    "path_113",
];
#[test]
fn wave113_causal_wire_and_pre_store_privacy() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions::default();
    let mut session = managed(root.path(), &options);
    let id = "\u{0001}".repeat(256);
    for (view, domain) in [
        ("audio", "audio"),
        ("ui", "ui"),
        ("status", "input"),
        ("status", "lifecycle"),
        ("perf", "input"),
        ("perf", "lifecycle"),
    ] {
        for (detail, limit) in [("summary", 4096), ("focused", 8191)] {
            let call=Call::parse(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"nara_observe","arguments":{"detail":detail,"view":view,"filter":{"causal":{"domain":domain,"mode":"why","target_id":42}}}}})).ok().unwrap();
            let mut bytes = Vec::new();
            session
                .handle(
                    call,
                    &AtomicBool::new(false),
                    &AtomicBool::new(false),
                    &mut bytes,
                )
                .unwrap();
            assert_eq!(bytes.last(), Some(&10));
            assert!(bytes.len() <= limit);
            let wire: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(wire["id"], id);
            let text = wire["result"]["content"][0]["text"].as_str().unwrap();
            let result: Value = serde_json::from_str(text).unwrap();
            assert_eq!(result["truncated"], true, "{result}");
            assert_eq!(result["total_items"], 128);
            let section = result["data"].get(domain).unwrap_or(&result["data"]);
            assert_eq!(section["why"]["reason"], 3);
            assert_eq!(section["why"]["rect"], json!([1, 2, 3, 4]));
            assert_eq!(section["generations"], json!([1, 2, 3, 4, 5]));
            let mut stored = String::new();
            loop {
                let page = session
                    .ops
                    .read_report_page(
                        result["report_id"].as_str().unwrap(),
                        None,
                        stored.len(),
                        4096,
                    )
                    .unwrap();
                stored.push_str(&page.chunk);
                if !page.has_more {
                    break;
                }
            }
            assert!(stored.contains("candidates"));
            for secret in SECRETS {
                assert!(!text.contains(secret) && !stored.contains(secret));
            }
        }
    }
}

#[test]
fn mcp_resume_refreshes_policy_pause_after_overlay_release() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed_with_peer(root.path(), &options, "overlay");
    let mut action = |op: &str| {
        let call = Call::parse(json!({
            "jsonrpc":"2.0", "id":op, "method":"tools/call",
            "params":{"name":"nara_session", "arguments":{"op":op}}
        }))
        .ok()
        .unwrap();
        let mut bytes = Vec::new();
        session
            .handle(
                call,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                &mut bytes,
            )
            .unwrap();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let result: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            result["state"] == "paused",
            session.managed.active().unwrap().paused
        );
        result["state"].clone()
    };
    assert_eq!(action("pause"), "paused");
    assert_eq!(action("resume"), "paused");
    assert_eq!(action("status"), "paused");
    fs::write(root.path().join("release"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while action("status") != "running" {
        assert!(Instant::now() < deadline);
    }
}

#[test]
fn perf_wire_preserves_compact_network_with_max_escaped_id() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed_with_peer(root.path(), &options, "peers");
    let id = "\u{1}".repeat(256);
    let call = Call::parse(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"nara_observe","arguments":{"view":"perf","filter":{"limit":6},"max_bytes":4096}}})).ok().unwrap();
    let mut bytes = Vec::new();
    session
        .handle(
            call,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            &mut bytes,
        )
        .unwrap();
    assert_eq!(bytes.last(), Some(&10));
    assert!(bytes.len() <= 4096);
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["id"], id);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let result: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["truncated"], true, "{result}");
    let network = &result["data"]["network"];
    assert_eq!(network["peer_count"], 6, "{result}");
    assert_eq!(network["local_tick"], 360);
    assert!(network.get("peers").is_none());
    assert!(network.get("components").is_none());
}

#[test]
fn repeated_stop_tracks_the_process_even_after_public_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    fs::write(root.path().join("hold-stop"), "").unwrap();
    let output = session.session_action(json!({"op":"stop"}));
    let id = output.value["op_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("retiring").exists() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let again = session.session_action(json!({"op":"stop"}));
    assert_eq!(again.value["state"], "stopping");
    let status = session.session_action(json!({"op":"status", "op_id":id}));
    assert_eq!(status.value["ops"][0]["state"], "cancel_requested");
    assert_eq!(status.value["state"], "stopping");
    fs::write(root.path().join("exit"), "").unwrap();
    assert!(session.ops.wait_all(Duration::from_secs(4)).unwrap());
    assert!(root.path().join("stopped").exists());
    assert_eq!(
        session.session_action(json!({"op":"status"})).value["state"],
        "inactive"
    );
}

#[test]
fn status_does_not_wait_for_writer_or_runtime_and_shutdown_tracks_editor_poll() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let path = session.spool.file_path().unwrap();
    let lock = fs::File::open(path.with_file_name(format!(
        "{}.lock",
        path.file_name().unwrap().to_str().unwrap()
    )))
    .unwrap();
    lock.try_lock().unwrap();
    let start = Instant::now();
    assert_eq!(
        session.session_action(json!({"op":"status"})).value["state"],
        "running"
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(lock);
    let (release, held) = mpsc::channel();
    session.managed.editor_poll = Some(
        Completion::spawn("editor", move || {
            let _ = held.recv();
            Value::Null
        })
        .unwrap(),
    );
    let result = session.shutdown_until(None, Instant::now() + Duration::from_millis(250));
    release.send(()).unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(session.shutdown.load(Ordering::Acquire));
    assert!(session.ops.wait_all(Duration::from_secs(4)).unwrap());
}

#[test]
fn async_checkpoint_cancellation_cannot_restore_the_dead_generation() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let mut session = managed(root.path(), &options);
    let cancelled = AtomicBool::default();
    let request = session.call_tool(
        Tool::Checkpoint,
        json!({"async":true,"op":"drop","checkpoint_id":99}),
        &ToolControl::new(&cancelled, TOOL_TIMEOUT),
    );
    let id = request.value["op_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !root.path().join("waiting").exists() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    for op in ["start", "restart", "rebuild"] {
        assert!(!session.session_action(json!({"op":op})).ok);
    }
    assert!(session.uses_game(Tool::Observe, &json!({})));
    assert!(!session.uses_game(Tool::Observe, &json!({"expected_editor_boot_epoch":1})));
    let busy = session.call_tool(
        Tool::Observe,
        json!({}),
        &ToolControl::new(&cancelled, TOOL_TIMEOUT),
    );
    assert_eq!(busy.value["diagnostics"][0]["code"], "session_busy");
    let result = session.session_action(json!({"op":"cancel","op_id":id}));
    assert_eq!(result.value["state"], "stopping");
    assert!(session.ops.wait_all(Duration::from_secs(4)).unwrap());
    assert!(root.path().join("stopped").exists());
    assert_eq!(
        session.session_action(json!({"op":"status"})).value["state"],
        "inactive"
    );
}

#[test]
fn protected_rejections_match_the_whole_code_and_keep_the_session_live() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let cancelled = AtomicBool::default();
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let result = session.call_tool(
        Tool::Run,
        json!({"op":"action","action_id":"reject"}),
        &control,
    );
    assert_eq!(result.value["diagnostics"][0]["code"], "request_rejected");
    assert!(!result.value.to_string().contains("private runtime details"));
    assert!(
        session
            .call_tool(Tool::Run, json!({"op":"input","inputs":[]}), &control)
            .ok
    );
}

#[test]
fn late_cancel_cannot_destroy_completed_handoffs() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    for start in [false, true] {
        let id = if start {
            let (tx, candidate) = mpsc::sync_channel(1);
            let game = session.managed.take_active().unwrap();
            let op = session
                .ops
                .spawn("start", move |_| {
                    tx.send(*game).unwrap();
                    Ok(json!({}))
                })
                .unwrap();
            session.managed.generation = Generation::Starting {
                op_id: op.op_id.clone(),
                candidate,
                previous: None,
                cancelled: false,
            };
            op.op_id
        } else {
            session
                .async_checkpoint(json!({"op":"capture","label":"test"}))
                .value["op_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(session.ops.wait_all(Duration::from_secs(5)).unwrap());
        let out = session.session_action(json!({"op":"cancel","op_id":id}));
        assert_eq!(out.value["ops"][0]["state"], "completed");
        session.session_action(json!({"op":"cancel"}));
        session.accept_game();
        assert!(session.managed.active().is_some());
        assert!(!root.path().join("stopped").exists());
    }
}
#[test]
fn stale_poll_cannot_undo_confirmed_controls() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    for (op, paused) in [("pause", true), ("resume", false)] {
        if let Some(poll) = session.managed.runtime_poll.take() {
            poll.wait_until(Instant::now() + Duration::from_secs(5))
                .unwrap();
        }
        let gen_id = session.managed.session_gen;
        let version = session.managed.active().unwrap().control_gen;
        let poll = Completion::spawn("stale", move || (gen_id, version, Some(!paused))).unwrap();
        session.managed.runtime_poll = Some(poll);
        assert!(session.session_action(json!({"op":op})).ok);
        session.refresh_status();
        assert_eq!(session.managed.active().unwrap().paused, paused);
    }
}
#[test]
fn status_poll_exit_is_repeatable_and_retires_the_owner() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    fs::write(root.path().join("exit-on-poll"), "").unwrap();
    session.refresh_status();
    session
        .managed
        .runtime_poll
        .take()
        .unwrap()
        .wait_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while session
        .managed
        .active()
        .unwrap()
        .host()
        .unwrap()
        .poll_exit()
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(
        session
            .managed
            .active()
            .unwrap()
            .host()
            .unwrap()
            .poll_exit()
            .unwrap()
            .is_some()
    );
    session.accept_game();
    assert!(session.managed.active().is_none());
}
#[test]
fn runtime_error_codes_are_exact_and_transport_is_distinct() {
    for code in [
        "unsupported_patch",
        "unsupported_sync",
        "unsupported_patch:private",
    ] {
        let (out, dead) = rpc_error(
            DevSessionError::RuntimeRejected {
                code: code.into(),
                message: "private".into(),
            },
            false,
        );
        assert!(!dead);
        assert_eq!(
            out.value["diagnostics"][0]["code"],
            if code.contains(':') {
                "request_rejected"
            } else {
                code
            }
        );
        assert!(!out.value.to_string().contains("private"));
    }
    for (err, code) in [
        (DevSessionError::ControlTimedOut, "nara.mcp.timeout"),
        (DevSessionError::Closed, "session_closed"),
        (
            DevSessionError::Io(io::Error::other("private")),
            "session_transport",
        ),
    ] {
        let (out, dead) = rpc_error(err, true);
        assert!(dead);
        assert_eq!(out.value["diagnostics"][0]["code"], code);
        assert_eq!(out.value["outcome_unknown"], true);
    }
}
#[test]
fn eof_drains_accepted_foreground_game_rpc() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let (send, rx) = mpsc::sync_channel(2);
    let input = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nara_run","arguments":{"op":"input","inputs":[]}}});
    super::super::read_calls(
        io::Cursor::new(format!("{input}\n")),
        send,
        &AtomicBool::default(),
        &AtomicBool::default(),
        |_, _| panic!(),
    )
    .unwrap();
    let (tx, out) = mpsc::sync_channel(2);
    session.dispatch(rx, &tx, &mut None, &mut None).unwrap();
    let super::super::Reply::Encoded(bytes) = out.recv().unwrap() else {
        panic!()
    };
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(session.managed.active().is_some());
}

#[test]
fn idle_dispatch_retires_previous_game_after_background_restart() {
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(old.path(), &options);
    let mut replacement = managed(new.path(), &options);
    let game = replacement.managed.take_active().unwrap();
    let (tx, candidate) = mpsc::sync_channel(1);
    let (start, ready) = mpsc::channel();
    let op = session
        .ops
        .spawn("restart", move |_| {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            tx.send(*game).unwrap();
            Ok(json!({}))
        })
        .unwrap();
    session.managed.generation = Generation::Starting {
        op_id: op.op_id,
        candidate,
        previous: session.managed.take_active(),
        cancelled: false,
    };
    let (stdin, rx) = mpsc::sync_channel(1);
    let (reply, _out) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        let dispatch = scope.spawn(|| session.dispatch(rx, &reply, &mut None, &mut None));
        start.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !old.path().join("stopped").exists() && Instant::now() < deadline {
            thread::park_timeout(Duration::from_millis(5));
        }
        let retired = old.path().join("stopped").exists();
        drop(stdin);
        dispatch.join().unwrap().unwrap();
        assert!(retired);
    });
    assert!(session.managed.active().is_some());
    assert!(!new.path().join("stopped").exists());
}

#[test]
fn poisoned_game_retires_without_replaying_mutations() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let game = session.managed.active_mut().unwrap();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _host = game.host().unwrap();
        panic!("interrupted request");
    }));
    let (reply, dead) = pause_game(game, true, || false);
    assert!(dead);
    assert_eq!(reply.value["outcome_unknown"], true);
    session.accept_game();
    assert!(session.managed.active().is_none());
    assert!(
        session
            .shutdown_until(None, Instant::now() + Duration::from_secs(5))
            .is_err()
    );
}

#[test]
fn faulted_registry_rejects_status_and_cancel_explicitly() {
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions::default();
    let mut session = Session::new(root.path(), &options, None);
    session.ops.poison_for_test();
    for request in [
        json!({"op":"status"}),
        json!({"op":"cancel","op_id":"existing"}),
        json!({"op":"cancel"}),
    ] {
        let output = session.session_action(request);
        assert!(!output.ok);
        assert_eq!(
            output.value["diagnostics"][0]["code"],
            "nara.mcp.operations_unavailable"
        );
    }
    let unknown = operation_fault(ManagerError::TrackingLost);
    assert_eq!(unknown.value["outcome_unknown"], true);
    assert!(unknown.value.get("finished_ms").is_none());
}

#[test]
fn eof_with_stalled_replies_still_retires_the_supervised_game() {
    use crate::workflow::mcp::{SHUTDOWN_TIMEOUT, read_calls};
    let root = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = managed(root.path(), &options);
    let (send, receive) = mpsc::sync_channel(1);
    let ping = json!({"jsonrpc":"2.0","method":"ping","id":1});
    read_calls(
        io::Cursor::new(format!("{ping}\n")),
        send,
        &session.shutdown,
        &AtomicBool::default(),
        |_, _| panic!("rejected"),
    )
    .unwrap();
    let (reply, _blocked) = mpsc::sync_channel(0);
    let mut deadline = None;
    let mut active = None;
    let start = Instant::now();
    let error = session
        .dispatch(receive, &reply, &mut active, &mut deadline)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    session.shutdown_until(active, deadline.unwrap()).unwrap();
    assert!(start.elapsed() < SHUTDOWN_TIMEOUT);
    assert!(root.path().join("stopped").exists());
}

#[test]
fn cancelled_launch_keeps_play_artifacts_through_bootstrap() {
    let root = tempfile::tempdir().unwrap();
    let artifacts = Arc::new(PlayArtifacts::new_temp().unwrap());
    let path = artifacts.path().join(".active");
    let after_spawn = AtomicBool::default();
    let spec = DevSessionSpec {
        executable: std::env::current_exe().unwrap(),
        args: vec![
            "--exact".into(),
            "workflow::mcp::control::managed_rpc::managed_peer".into(),
        ],
        working_dir: root.path().into(),
        launch: DevLaunchConfig::new(DevLaunchMode::Headless),
        startup_timeout: Duration::from_secs(5),
        extra_env: vec![("NARA_MANAGED_PEER".into(), "1".into())],
    };
    let launch = DevSession::spawn_guarded(
        spec,
        "test",
        || {
            if !after_spawn.swap(true, Ordering::AcqRel) {
                return false;
            }
            assert!(matches!(
                fs::File::open(&path).unwrap().try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            true
        },
        Some(Box::new(artifacts)),
    );
    assert!(matches!(launch, Err(DevSessionError::Cancelled)));
    let until = Instant::now() + Duration::from_secs(5);
    while path.exists() {
        assert!(Instant::now() < until);
        thread::park_timeout(Duration::from_millis(5));
    }
}
