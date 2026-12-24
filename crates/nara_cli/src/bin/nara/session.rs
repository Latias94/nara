use super::*;
use args::AssetMode;
use nara_cook::process::SupervisedProcess;
use nara_core::vfs::open_and_read_bounded;
use nara_project::workflow::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec,
    events::{self, EventChannel, EventLevel, EventSpool, EventStamp},
};
use std::time::Instant;

pub(super) fn run(
    project: &Path,
    options: &RunOptions,
    game_args: &[OsString],
    g: &Global,
) -> Outcome {
    let package = CargoPackage::read(project)?;
    let binary = options
        .binary
        .as_deref()
        .unwrap_or_else(|| package.default_binary());
    let mut features: Vec<_> = package
        .required_features(binary)
        .iter()
        .chain(&options.features)
        .map(String::as_str)
        .collect();
    if matches!(options.assets, AssetMode::Source) {
        if !package.has_feature("source") {
            return Err("nara run --source requires a project with a source Cargo feature".into());
        }
        features.extend(
            ["desktop", "source", "hot-reload"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    }
    let needs_dev_agent = options.supervised
        || matches!(
            options.mode,
            Some(DevLaunchMode::Headless | DevLaunchMode::Offscreen)
        );
    if matches!(options.assets, AssetMode::Cooked) {
        if options.supervised {
            return Err(
                "Supervised mode cannot be combined with --cooked (shipping cooked builds omit dev-agent)"
                    .into(),
            );
        }
        if features
            .iter()
            .any(|f| matches!(*f, "source" | "hot-reload"))
        {
            return Err("The selected binary requires source assets".into());
        }
        features.extend(
            ["desktop", "cooked"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    } else if needs_dev_agent {
        features.extend(package.supervised_features(binary));
    }
    features.sort_unstable();
    features.dedup();
    let request = BuildRequest {
        features: &features,
        release: options.release,
        no_default_features: !matches!(options.assets, AssetMode::Project),
        ..BuildRequest::new(project, package.name(), binary)
    };
    let interrupted = watch_interrupt()?;
    let stop = || interrupted.load(Ordering::Relaxed);
    let console = WorkflowConsole::start(g)?;
    let mut ds = vec![];
    let result = build_interruptible(&request, ProjectTrust::Trusted, stop, |event| {
        if let BuildEvent::Diagnostic { diagnostic, .. } = &event {
            collect_build_diagnostics(diagnostic, &mut ds);
        }
        console.build(event)
    });
    let executable = match result {
        Ok(path) => path,
        Err(e) => {
            console.finish(&interrupted, g);
            ds.push(Diagnostic::from(&e));
            return Ok(Report::new(json!({})).with(ds));
        }
    };
    let launch = DevLaunchConfig::new(options.mode.unwrap_or(DevLaunchMode::Windowed));
    if stop() || !nara_cook::diagnostics::diagnostics_ok_with_policy(&ds, g.deny_warnings) {
        console.finish(&interrupted, g);
        if stop() {
            ds.push(Diagnostic::error(
                "nara.build.interrupted",
                "run",
                "Build interrupted",
            ));
        }
        return Ok(Report::new(json!({})).with(ds));
    }
    let root = std::path::absolute(project)?;
    let executable = root.join(executable);
    if options.supervised {
        console.finish(&interrupted, g);
        let spec = DevSessionSpec {
            executable,
            working_dir: root,
            args: game_args.to_vec(),
            launch,
            startup_timeout: Duration::from_secs(30),
            extra_env: vec![],
        };
        let mut r = supervise(project, spec, stop)?;
        r.diagnostics.extend(ds);
        return Ok(r);
    }
    let encoded = launch.encode_env()?;
    let mut child = if options.mode.is_some() {
        SupervisedProcess::spawn_with_stdin(
            &root,
            &executable,
            game_args,
            &[(
                nara_dev_protocol::dev_channel::DEV_LAUNCH_CONFIG_ENV,
                encoded.as_ref(),
            )],
            |_| Ok(()),
        )?
    } else {
        SupervisedProcess::spawn(&root, &executable, game_args)?
    };
    let status = child.wait(stop, &mut |line| {
        if g.machine() {
            console.stderr(line)
        } else {
            console.game(line)
        }
    })?;
    console.finish(&interrupted, g);
    let mut report =
        Report::new(json!({"binary":binary,"status":status.code(),"mode":launch.mode}))
            .text("")
            .with(ds);
    if !status.success() || stop() {
        report.failure = Some(if stop() || status.code().is_none() {
            FailureKind::Tool
        } else {
            FailureKind::Domain
        });
        report.diagnostics.push(Diagnostic::error(
            "nara.run.exit",
            "run",
            format!("game exited with {status}"),
        ));
    }
    Ok(report)
}

const CONTROL_LIMIT: usize = nara_dev_protocol::session_rpc::MAX_SESSION_RPC_REQUEST_BYTES + 1024;
const REPLY_LIMIT: usize = nara_dev_protocol::session_rpc::MAX_SESSION_RPC_RESPONSE_BYTES + 1024;
const SPOOL: &str = ".nara/session-events.jsonl";
const LOCK: &str = ".nara/session.lock";
fn disconnected(action: &str) -> Report {
    let mut r = Report::new(json!({"action":action,"status":"disconnected","attached":false}));
    if action != "status" {
        r.failure = Some(FailureKind::Tool);
        r.diagnostics.push(Diagnostic::error(
            "nara.session.disconnected",
            "session",
            "No active supervisor. Run nara session start --trusted in another terminal.",
        ));
    }
    r
}
pub(super) fn control(project: &Path, options: args::SessionOptions) -> Outcome {
    let action = options.action.as_str();
    if action == "events" {
        let path = project.join(SPOOL);
        let spool = if path.is_file() {
            EventSpool::read_only_file(path, events::DEFAULT_EVENT_SPOOL_CAPACITY)?
        } else {
            EventSpool::in_memory(1)
        };
        return Report::from_output(&spool.query(
            options.since.unwrap_or(0),
            options.limit.unwrap_or(50),
            options.channel.as_ref().map(std::slice::from_ref),
            None,
        ));
    }
    let lock = match fs::File::open(project.join(LOCK)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(disconnected(action)),
        Err(e) => return Err(e.into()),
    };
    let dir = project.join(".nara");
    // Acquire in the same order as startup. The owner cannot change until the reply is consumed.
    let guard = client_lock(&dir)?;
    guard.try_lock().map_err(io::Error::from)?;
    match lock.try_lock_shared() {
        Ok(()) => return Ok(disconnected(action)),
        Err(fs::TryLockError::WouldBlock) => {}
        Err(e) => return Err(e.into()),
    }
    let state: Value = serde_json::from_slice(&open_and_read_bounded(
        &dir.join("session-state.json"),
        CONTROL_LIMIT,
    )?)?;
    if action == "status" {
        return Ok(Report::new(state));
    }
    let epoch = state["session_epoch"]
        .as_str()
        .ok_or("missing session epoch")?;
    if !matches!(
        action,
        "pause" | "resume" | "step" | "stop" | "observe" | "run" | "patch" | "sync" | "checkpoint"
    ) {
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.session.unsupported",
            format!("This supervisor does not expose {action}."),
        ));
    }
    let id = std::process::id();
    let path = dir.join("session-request.json");
    let response = dir.join("session-reply.json");
    let nonce = nara_core::identity::try_uuid_v7()?.to_string();
    let request = json!({"session_epoch":epoch,"pid":id,"nonce":nonce,"action":action,"ticks":options.ticks.unwrap_or(1),"arguments":options.arguments});
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() > CONTROL_LIMIT {
        return Err("session request too large".into());
    }
    let timeout = match action {
        "sync" => Duration::from_millis(options.arguments["timeout_ms"].as_u64().unwrap_or(5000))
            .saturating_add(Duration::from_secs(8)),
        "run" => Duration::from_secs(68),
        _ => Duration::from_secs(8),
    };
    nara_core::vfs::write_atomic(&path, &bytes)?;
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(bytes) = open_and_read_bounded(&response, REPLY_LIMIT)
            && let Ok(data) = serde_json::from_slice::<Value>(&bytes)
            && data["nonce"] == nonce
            && data["session_epoch"] == epoch
        {
            let mut report =
                Report::new(data.get("result").cloned().unwrap_or_else(|| data.clone()));
            if let Some(message) = data["error"].as_str() {
                let code = data["error_code"]
                    .as_str()
                    .unwrap_or("nara.session.rejected");
                report.failure = Some(FailureKind::Domain);
                report
                    .diagnostics
                    .push(Diagnostic::error(code, "session", message));
            }
            return Ok(report);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(Report::error(
        FailureKind::Tool,
        "nara.session.timeout",
        "No reply from supervisor",
    ))
}
fn client_lock(dir: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("session-client.lock"))
}

fn dispatch_request(
    session: &mut DevSession,
    data: &Value,
    status: &mut &'static str,
) -> Result<Option<Value>, DevSessionError> {
    let action = data["action"].as_str().unwrap_or_default();
    match action {
        "pause" => {
            session.pause()?;
            *status = "paused";
        }
        "resume" => {
            session.resume()?;
            *status = "running";
        }
        "step" => {
            let ticks = serde_json::from_value(data["ticks"].clone())
                .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
            session.step_fixed(ticks)?;
        }
        "stop" => {
            session.stop()?;
            *status = "stopped";
        }
        "observe" | "run" | "patch" | "sync" | "checkpoint" => {
            let outcome = session.command(action, data["arguments"].clone())?;
            return Ok(Some(
                json!({"result":outcome.value,"ok":outcome.ok,"error_code":outcome.error_code,"error":outcome.message}),
            ));
        }
        _ => {
            return Err(DevSessionError::InvalidSpec(
                "invalid session action".into(),
            ));
        }
    }
    Ok(None)
}

// Consume bad files even when bounded reading or decoding fails. Only a parsed nonce
// can identify a client to reply to. A stale epoch must never execute a command.
fn handle_request(
    path: &Path,
    epoch: &str,
    session: &mut DevSession,
    status: &mut &'static str,
    publish: impl Fn(&str, &DevSession) -> io::Result<Value>,
) -> io::Result<Option<Value>> {
    let bytes = open_and_read_bounded(path, CONTROL_LIMIT);
    fs::remove_file(path)?;
    let Ok(data) = bytes.and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
    else {
        return Ok(None);
    };
    let Some(nonce) = data["nonce"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Ok(None);
    };
    let mut reply = if data["session_epoch"] != epoch {
        json!({"error":"stale session epoch"})
    } else {
        match dispatch_request(session, &data, status) {
            Ok(Some(payload)) => payload,
            Ok(None) => publish(status, session)?,
            Err(e) => json!({"error":e.to_string()}),
        }
    };
    reply["nonce"] = nonce.into();
    reply["session_epoch"] = epoch.into();
    nara_core::vfs::write_atomic(
        &path.with_file_name("session-reply.json"),
        &serde_json::to_vec(&reply)?,
    )?;
    Ok(Some(reply))
}

fn supervise(project: &Path, spec: DevSessionSpec, stop: impl Fn() -> bool) -> Outcome {
    let dir = project.join(".nara");
    fs::create_dir_all(&dir)?;
    let guard = client_lock(&dir)?;
    guard.lock()?;
    let owner = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(project.join(LOCK))?;
    owner.try_lock().map_err(io::Error::from)?;
    let spool = EventSpool::with_file(project.join(SPOOL), events::DEFAULT_EVENT_SPOOL_CAPACITY)?;
    let request = dir.join("session-request.json");
    let state = dir.join("session-state.json");
    for path in [&request, &dir.join("session-reply.json")] {
        if path.is_file() {
            fs::remove_file(path)?;
        }
    }
    let epoch = nara_core::identity::try_uuid_v7()?.to_string();
    let data = json!({"session_epoch":epoch,"session":std::process::id(),"status":"starting","attached":true});
    nara_core::vfs::write_atomic(&state, &serde_json::to_vec(&data)?)?;
    drop(guard);
    let publish = |status: &str, session: &DevSession| -> io::Result<Value> {
        let mut data = data.clone();
        data["status"] = status.into();
        data["attached"] = (status != "stopped").into();
        data["readiness"] = json!(session.last_readiness());
        nara_core::vfs::write_atomic(&state, &serde_json::to_vec(&data)?)?;
        spool.push(
            EventChannel::Lifecycle,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            status,
            None,
        );
        Ok(data)
    };
    let mut session = DevSession::spawn(spec)?;
    session.acquire_mutation_lease("nara-cli")?;
    let mut status = "running";
    publish(status, &session)?;
    let mut last_poll = Instant::now();
    while !stop() {
        if let Err(error) = session.drain_events(&spool) {
            if let Some(exit) = session.poll_exit()?
                && exit.success()
            {
                break;
            }
            return Err(error.into());
        }
        if request.is_file() {
            let reply = handle_request(&request, &epoch, &mut session, &mut status, publish)?;
            let _ = session.drain_events(&spool);
            if status == "stopped" {
                return Ok(Report::new(reply.unwrap_or_default()));
            }
        }
        if last_poll.elapsed() > Duration::from_secs(1) {
            match session.readiness() {
                Ok(_) => {}
                Err(DevSessionError::ExitedEarly(exit)) if exit.success() => break,
                Err(e) => return Err(e.into()),
            }
            last_poll = Instant::now();
        }
        thread::sleep(Duration::from_millis(30));
    }
    session.stop()?;
    Ok(Report::new(publish("stopped", &session)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_dev_protocol::dev_channel::{
        DevChannelClient, DevControlCommand as Cmd, DevControlEvent as Event, DevControlRequest,
        SessionReadiness,
    };

    #[test]
    fn session_guest() {
        if env::var_os("NARA_CLI_TEST_GUEST").is_none() {
            return;
        }
        // Hold the readiness handshake until a new client has submitted its first request.
        let wait = Instant::now();
        while !Path::new(".nara/session-request.json").exists() {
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
                        error: Some("rejected".into()),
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
    fn foreground_session_forwards_controls_with_one_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path();
        let dir = project.join(".nara");
        fs::create_dir_all(&dir).unwrap();
        let state = dir.join("session-state.json");
        let request = dir.join("session-request.json");
        let response = dir.join("session-reply.json");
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
                "cli::session::tests::session_guest".into(),
            ],
            launch: DevLaunchConfig::new(DevLaunchMode::Headless),
            extra_env: vec![("NARA_CLI_TEST_GUEST".into(), "1".into())],
            startup_timeout: Duration::from_secs(10),
        };
        let start = Instant::now();
        thread::scope(|scope| {
            let owner = scope.spawn(|| {
                supervise(project, spec, || start.elapsed() > Duration::from_secs(20))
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
            let startup = client_lock(&dir).unwrap();
            startup.lock().unwrap();
            assert!(!request.exists() && !response.exists());
            drop(startup);
            let send = |action: &str| {
                control(
                    project,
                    args::SessionOptions {
                        action: action.into(),
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            let starting = send("status");
            assert_eq!(starting.data["session_epoch"], epoch);
            assert_eq!(starting.data["status"], "starting");
            let first = send("resume");
            assert_eq!(first.data["session_epoch"], epoch);
            assert_eq!(first.data["status"], "running");
            for bytes in [b"{".to_vec(), vec![b'x'; CONTROL_LIMIT + 1]] {
                nara_core::vfs::write_atomic(&request, &bytes).unwrap();
                while request.exists() {
                    assert!(!owner.is_finished() && start.elapsed() < Duration::from_secs(15));
                    thread::sleep(Duration::from_millis(2));
                }
            }
            for data in [
                json!({"session_epoch":"old","nonce":"stale","action":"stop"}),
                json!({"nonce":"invalid","action":"step","ticks":"three","session_epoch":epoch}),
            ] {
                nara_core::vfs::write_atomic(&request, &serde_json::to_vec(&data).unwrap())
                    .unwrap();
                loop {
                    assert!(!owner.is_finished() && start.elapsed() < Duration::from_secs(16));
                    if let Ok(bytes) = fs::read(&response) {
                        let reply: Value = serde_json::from_slice(&bytes).unwrap();
                        if reply["nonce"] == data["nonce"] {
                            assert!(reply["error"].is_string());
                            assert_eq!(reply["session_epoch"], epoch);
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            for (action, arguments, code, key, expected) in [
                (
                    "patch",
                    json!({"op":"lookup_op","key":{"session_epoch":1,"caller_id":2,"op_id":3}}),
                    "nara.patch.rejected",
                    "committed_prefix",
                    2,
                ),
                (
                    "checkpoint",
                    json!({"op":"rollback","checkpoint_id":34}),
                    "nara.checkpoint.rejected",
                    "checkpoint_id",
                    33,
                ),
                (
                    "sync",
                    json!({"stage":"presented","timeout_ms":150}),
                    "nara.sync.timed_out",
                    "request_id",
                    3,
                ),
            ] {
                let report = control(
                    project,
                    args::SessionOptions {
                        action: action.into(),
                        arguments,
                        ..Default::default()
                    },
                )
                .unwrap();
                let mut bytes = vec![];
                let exit = report
                    .emit(
                        &Global {
                            format: args::Format::Json,
                            ..Default::default()
                        },
                        project,
                        &mut bytes,
                        &mut vec![],
                    )
                    .unwrap();
                let output: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(exit, ExitCode::from(1));
                assert_eq!(output["ok"], false);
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
                    args::SessionOptions {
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
            let page = control(
                project,
                args::SessionOptions {
                    action: "events".into(),
                    channel: Some(EventChannel::Runtime),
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
                    args::SessionOptions {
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
        });
    }
}
