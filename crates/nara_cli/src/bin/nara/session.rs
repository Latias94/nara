use super::*;
use args::AssetMode;
use nara_cook::process::SupervisedProcess;
use nara_core::{ProjectWorkspaceLayout, fs::SafeDir, vfs::open_and_read_bounded};
use nara_dev_protocol::rebuild::{RebuildHandoverStatus, ReplayDriveMode, ReplayExecutionMode};
use nara_project::dev_session::rebuild::{CandidateRebuildCoordinator, CandidateRebuildRequest};
use nara_project::workflow::replay::{ReplayRunOptions, read_recording};
use nara_project::workflow::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec,
    events::{self, EventChannel, EventLevel, EventSpool, EventStamp},
};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
        let mut r = supervise(project, spec, options, stop)?;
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

// Only the absolute deadline crosses processes. Use monotonic time for local waits.
fn unix_ms() -> io::Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(now.as_millis()).map_err(io::Error::other)
}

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
    let layout = ProjectWorkspaceLayout::new(project);
    let action = options.action.as_str();
    if action == "cancel" {
        // Foreground requests hold the client lock until completion. Only MCP owns
        // a registry of background operation IDs, scoped to the originating session.
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.session.unsupported",
            "nara session cancel cannot cancel foreground requests. Cancel an MCP background operation with nara_session (op=cancel, op_id) in the originating MCP session.",
        ));
    }
    if action == "events" {
        let path = layout.session_events();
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
    let lock = match fs::File::open(layout.session_lock()) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(disconnected(action)),
        Err(e) => return Err(e.into()),
    };
    // Acquire in the same order as startup. The owner cannot change until the reply is consumed.
    let guard = client_lock(&layout)?;
    guard.try_lock().map_err(io::Error::from)?;
    match lock.try_lock_shared() {
        Ok(()) => return Ok(disconnected(action)),
        Err(fs::TryLockError::WouldBlock) => {}
        Err(e) => return Err(e.into()),
    }
    let state: Value = serde_json::from_slice(&open_and_read_bounded(
        &layout.session_state(),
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
        "rebuild"
            | "pause"
            | "resume"
            | "step"
            | "stop"
            | "observe"
            | "run"
            | "patch"
            | "sync"
            | "checkpoint"
    ) {
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.session.unsupported",
            format!("This supervisor does not expose {action}."),
        ));
    }
    let id = std::process::id();
    let path = layout.session_request();
    let response = layout.session_reply();
    let nonce = nara_core::identity::try_uuid_v7()?.to_string();
    let timeout = match action {
        "sync" => Duration::from_millis(options.arguments["timeout_ms"].as_u64().unwrap_or(5000))
            .saturating_add(Duration::from_secs(8)),
        "rebuild" => Duration::from_secs(1800),
        "run" => Duration::from_secs(68),
        _ => Duration::from_secs(8),
    };
    let start = Instant::now();
    let deadline = unix_ms()?
        .checked_add(u64::try_from(timeout.as_millis())?)
        .ok_or("session deadline out of range")?;
    let request = json!({
        "session_epoch":epoch, "pid":id, "nonce":nonce, "deadline_unix_ms":deadline,
        "action":action, "ticks":options.ticks.unwrap_or(1), "arguments":options.arguments
    });
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() > CONTROL_LIMIT {
        return Err("session request too large".into());
    }
    let mut stage = RequestStage::Unpublished;
    let mutating = is_mutation(action, &options.arguments);
    let dir = SafeDir::open_canonical_root(&layout.session_dir())?;
    if let Err(e) = stage.publish(&dir, &bytes, || dir.sync_entries()) {
        return Ok(stage.failure(action, &nonce, mutating, "nara.session.publish", e));
    }
    let limit = if action == "rebuild" {
        64 * 1024 * 1024
    } else {
        REPLY_LIMIT
    };
    while start.elapsed() < timeout {
        if !path.try_exists().unwrap_or(true) {
            stage = RequestStage::Claimed;
        }
        let data = match open_and_read_bounded(&response, limit) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(data) => Some(data),
                Err(e) => {
                    return Ok(stage.failure(
                        action,
                        &nonce,
                        mutating,
                        "nara.session.reply_decode",
                        e,
                    ));
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                return Ok(stage.failure(action, &nonce, mutating, "nara.session.transport", e));
            }
        };
        if let Some(data) = data
            && data["nonce"] == nonce
            && data["session_epoch"] == epoch
        {
            let mut report =
                Report::new(data.get("result").cloned().unwrap_or_else(|| data.clone()));
            if action == "rebuild" && data.get("result").is_some() {
                return Report::from_output(&data["result"]).or_else(|e| {
                    Ok(stage.failure(action, &nonce, mutating, "nara.session.reply_decode", e))
                });
            }
            if data["outcome_unknown"] != true {
                stage = RequestStage::Replied;
            }
            if let Some(message) = data["error"].as_str() {
                if data["tool"] == true && data.get("result").is_none() {
                    return Ok(stage.failure(
                        action,
                        &nonce,
                        mutating,
                        data["error_code"]
                            .as_str()
                            .unwrap_or("nara.session.transport"),
                        message,
                    ));
                }
                let code = data["error_code"]
                    .as_str()
                    .unwrap_or("nara.session.rejected");
                report.failure = Some(if data["tool"] == true {
                    FailureKind::Tool
                } else {
                    FailureKind::Domain
                });
                report
                    .diagnostics
                    .push(Diagnostic::error(code, "session", message));
            }
            return Ok(report);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(timeout_report(&path, action, &nonce, mutating))
}

fn is_mutation(action: &str, args: &Value) -> bool {
    match action {
        "observe" | "sync" => false,
        "patch" => args["op"] != "lookup_op",
        "checkpoint" => args["op"] != "capabilities",
        _ => true,
    }
}

#[derive(Clone, Copy)]
enum RequestStage {
    Unpublished,
    Published,
    Claimed,
    Replied,
}
impl RequestStage {
    fn publish(
        &mut self,
        dir: &SafeDir,
        bytes: &[u8],
        sync: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        use std::io::Write;
        let mut staged = dir.stage_file(false)?;
        staged.file().write_all(bytes)?;
        staged.file().sync_all()?;
        staged.publish(ProjectWorkspaceLayout::SESSION_REQUEST_FILE, true)?;
        *self = Self::Published;
        sync()
    }
    fn failure(
        self,
        action: &str,
        nonce: &str,
        mutating: bool,
        code: &str,
        error: impl std::fmt::Display,
    ) -> Report {
        let mut report = Report::error(FailureKind::Tool, code, error.to_string());
        let unknown = mutating && matches!(self, Self::Published | Self::Claimed);
        report.data = json!({"action":action,"nonce":nonce,"outcome_unknown":unknown});
        report
    }
}
fn timeout_report(path: &Path, action: &str, nonce: &str, mutating: bool) -> Report {
    // Under the client lock only the supervisor can race this withdrawal.
    let (stage, message) = if fs::remove_file(path).is_ok() {
        (
            RequestStage::Unpublished,
            "Request timed out before dispatch and was withdrawn",
        )
    } else {
        (
            RequestStage::Claimed,
            "No supervisor reply. Check session state before retrying.",
        )
    };
    stage.failure(action, nonce, mutating, "nara.session.timeout", message)
}

fn client_lock(layout: &ProjectWorkspaceLayout<'_>) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(layout.session_client_lock())
}

fn dispatch_request(
    session: &mut DevSession,
    data: &Value,
    status: &mut &'static str,
    deadline: Instant,
    shutdown: impl Fn() -> bool,
) -> Result<Option<Value>, DevSessionError> {
    let action = data["action"].as_str().unwrap_or_default();
    match action {
        "pause" => {
            session.set_pause_until(true, deadline, &shutdown)?;
            *status = "paused";
        }
        "resume" => {
            *status = if session.set_pause_until(false, deadline, &shutdown)? {
                "paused"
            } else {
                "running"
            };
        }
        "step" => {
            let ticks = serde_json::from_value(data["ticks"].clone())
                .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
            session.step_fixed_until(
                ticks,
                deadline.min(Instant::now() + Duration::from_secs(5)),
                &shutdown,
            )?;
        }
        "stop" => {
            session.stop()?;
            *status = "stopped";
        }
        "observe" | "run" | "patch" | "sync" | "checkpoint" => {
            let outcome =
                session.command_until(action, data["arguments"].clone(), deadline, shutdown)?;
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
fn publish_json(path: &Path, value: &Value) {
    let bytes = match serde_json::to_vec(value) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("cannot serialize {}: {e}", path.display());
            return;
        }
    };
    for attempt in 0..=5 {
        match nara_core::vfs::write_atomic(path, &bytes) {
            Ok(()) => return,
            Err(e) if attempt == 5 => eprintln!("cannot publish {}: {e}", path.display()),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}
fn handle_request(
    path: &Path,
    epoch: &str,
    owner: &mut CandidateRebuildCoordinator,
    rebuild: impl FnOnce(&mut CandidateRebuildCoordinator, Value, Instant) -> Result<Value, String>,
    status: &mut &'static str,
    publish: impl Fn(&str, &DevSession) -> Value,
    shutdown: impl Fn() -> bool,
) -> io::Result<Option<Value>> {
    // Atomically compete with client withdrawal. Reading then unlinking the shared
    // path could otherwise consume the next client's request after a timeout.
    let claimed = path.with_extension("claimed");
    match fs::rename(path, &claimed) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let bytes = open_and_read_bounded(&claimed, CONTROL_LIMIT);
    fs::remove_file(claimed)?;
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
    let now = Instant::now();
    let wall_ms = unix_ms()?;
    let deadline = data["deadline_unix_ms"]
        .as_u64()
        .and_then(|end| end.checked_sub(wall_ms))
        .and_then(|ms| now.checked_add(Duration::from_millis(ms)))
        .unwrap_or(now);
    let mut reply = if data["session_epoch"] != epoch {
        json!({"error":"stale session epoch"})
    } else if Instant::now() >= deadline {
        json!({"error":"Missing or expired session deadline. Request was not dispatched.",
            "error_code":"nara.session.expired", "tool":true, "outcome_unknown":false})
    } else if data["action"] == "rebuild" {
        match rebuild(owner, data["arguments"].clone(), deadline) {
            Ok(result) => {
                if result["status"] == json!(RebuildHandoverStatus::Switched) {
                    *status = "paused";
                    publish(status, owner.active());
                }
                json!({"result":result})
            }
            Err(e) => json!({"error":e,"error_code":"nara.rebuild.invalid_request"}),
        }
    } else {
        let session = owner.active();
        match dispatch_request(session, &data, status, deadline, shutdown) {
            Ok(Some(payload)) => payload,
            Ok(None) => publish(status, session),
            Err(DevSessionError::RuntimeRejected { code, message }) => {
                json!({"error":message, "error_code":code})
            }
            Err(DevSessionError::Rejected(reason)) => {
                json!({"error":reason, "error_code":"nara.session.rejected"})
            }
            Err(DevSessionError::Cancelled) => {
                json!({"error":"Session request cancelled.","error_code":"nara.session.cancelled","tool":true,"outcome_unknown":session.outcome_unknown()})
            }
            Err(DevSessionError::ControlTimedOut) => {
                json!({"error":"Session request timed out. Check runtime state before retrying.",
                    "error_code":"nara.session.timeout", "tool":true, "outcome_unknown":session.outcome_unknown()})
            }
            Err(e) => {
                json!({"error":e.to_string(),"tool":true, "outcome_unknown":session.outcome_unknown()})
            }
        }
    };
    reply["nonce"] = nonce.into();
    reply["session_epoch"] = epoch.into();
    publish_json(
        &path.with_file_name(ProjectWorkspaceLayout::SESSION_REPLY_FILE),
        &reply,
    );
    Ok(Some(reply))
}

fn supervise(
    project: &Path,
    spec: DevSessionSpec,
    options: &RunOptions,
    stop: impl Fn() -> bool,
) -> Outcome {
    let layout = ProjectWorkspaceLayout::new(project);
    SafeDir::open_root(project)?.ensure_nested_dir(ProjectWorkspaceLayout::SESSION_COMPONENTS)?;
    let guard = client_lock(&layout)?;
    nara_core::vfs::lock_file_exclusive_with_timeout(&guard, spec.startup_timeout, &stop)?;
    let owner = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(layout.session_lock())?;
    owner.try_lock().map_err(io::Error::from)?;
    let spool = EventSpool::with_file(
        layout.session_events(),
        events::DEFAULT_EVENT_SPOOL_CAPACITY,
    )?;
    let request = layout.session_request();
    let state = layout.session_state();
    for path in [&request, &layout.session_reply()] {
        if path.is_file() {
            fs::remove_file(path)?;
        }
    }
    let epoch = nara_core::identity::try_uuid_v7()?.to_string();
    let data = json!({"session_epoch":epoch,"session":std::process::id(),"status":"starting","attached":true});
    nara_core::vfs::write_atomic(&state, &serde_json::to_vec(&data)?)?;
    drop(guard);
    let publish = |status: &str, session: &DevSession| -> Value {
        let mut data = data.clone();
        data["status"] = status.into();
        data["attached"] = (status != "stopped").into();
        data["readiness"] = json!(session.last_readiness());
        publish_json(&state, &data);
        spool.push(
            EventChannel::Lifecycle,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            status,
            None,
        );
        data
    };
    let mut coordinator =
        CandidateRebuildCoordinator::start_cancellable(spec, spool.clone(), &stop)?;
    let mut status = "running";
    publish(status, coordinator.active());
    let mut last_poll = Instant::now();
    while !stop() {
        let session = coordinator.active();
        if let Err(error) = session.drain_events(&spool) {
            if let Some(exit) = session.poll_exit()?
                && exit.success()
            {
                break;
            }
            return Err(error.into());
        }
        if request.is_file() {
            let reply = handle_request(
                &request,
                &epoch,
                &mut coordinator,
                |owner, args, deadline| {
                    rebuild_session(project, options, owner, args, &|| {
                        stop() || Instant::now() >= deadline
                    })
                },
                &mut status,
                publish,
                &stop,
            )?;
            let _ = coordinator.active().drain_events(&spool);
            if status == "stopped" {
                coordinator.stop_and_cleanup()?;
                return Ok(Report::new(reply.unwrap_or_default()));
            }
        }
        if last_poll.elapsed() > Duration::from_secs(1) {
            match coordinator
                .active()
                .readiness_until(Instant::now() + Duration::from_secs(5), &stop)
            {
                Err(DevSessionError::Cancelled) => break,
                Ok(_) => {}
                Err(DevSessionError::ExitedEarly(exit)) if exit.success() => break,
                Err(e) => return Err(e.into()),
            }
            last_poll = Instant::now();
        }
        thread::sleep(Duration::from_millis(30));
    }
    coordinator.active().stop()?;
    let state = publish("stopped", coordinator.active());
    coordinator.stop_and_cleanup()?;
    Ok(Report::new(state))
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RebuildArgs {
    mode: ReplayExecutionMode,
    drive: ReplayDriveMode,
    replay: Option<PathBuf>,
    target_tick: Option<u64>,
    binary: Option<String>,
    release: bool,
}

fn rebuild_session(
    project: &Path,
    initial: &RunOptions,
    owner: &mut CandidateRebuildCoordinator,
    args: Value,
    stop: &impl Fn() -> bool,
) -> Result<Value, String> {
    let args: RebuildArgs = serde_json::from_value(args).map_err(|e| e.to_string())?;
    let replay = args
        .replay
        .map(|p| read_recording(&project.join(p)))
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    let request = CandidateRebuildRequest {
        replay,
        target_tick: args.target_tick,
        mode: args.mode,
        drive_mode: args.drive,
    };
    let result = owner.rebuild(request, &mut || stop(), |ds| {
        build_game(
            project,
            initial,
            args.binary.as_deref(),
            args.release,
            stop,
            ds,
        )
    });
    serde_json::to_value(result).map_err(|e| e.to_string())
}
fn build_game(
    project: &Path,
    initial: &RunOptions,
    binary: Option<&str>,
    release: bool,
    stop: impl Fn() -> bool,
    ds: &mut Vec<Diagnostic>,
) -> Result<PathBuf, String> {
    let package = CargoPackage::read(project).map_err(|e| e.to_string())?;
    let binary = binary
        .or(initial.binary.as_deref())
        .unwrap_or_else(|| package.default_binary());
    let mut features = package.supervised_features(binary);
    features.extend(initial.features.iter().map(String::as_str));
    if matches!(initial.assets, AssetMode::Source) {
        features.extend(
            ["desktop", "source", "hot-reload"]
                .into_iter()
                .filter(|name| package.has_feature(name)),
        );
    }
    features.sort_unstable();
    features.dedup();
    let request = BuildRequest {
        features: &features,
        release: initial.release || release,
        no_default_features: matches!(initial.assets, AssetMode::Source),
        ..BuildRequest::new(project, package.name(), binary)
    };
    let mut output = vec![];
    let result = build_interruptible(&request, ProjectTrust::Trusted, stop, |event| match event {
        BuildEvent::Diagnostic { diagnostic, .. } => collect_build_diagnostics(&diagnostic, ds),
        BuildEvent::Output(line) => output.push(line.text),
    });
    result.map_err(|e| {
        let mut d = Diagnostic::from(&e);
        d.notes.extend(output);
        ds.push(d);
        e.to_string()
    })
}

fn invalid_log(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::UnexpectedEof
    )
}
pub(super) fn resumable(
    project: &Path,
    log: &Path,
    options: ReplayRunOptions,
    flags: args::ReplayFlags,
    g: &Global,
) -> Outcome {
    if !g.trusted {
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.replay.untrusted_project",
            "Replay execution requires --trusted",
        ));
    }
    let recording = match read_recording(log) {
        Err(e) if !invalid_log(&e) => {
            return Ok(Report::error(
                FailureKind::Tool,
                "nara.replay.log_read",
                e.to_string(),
            ));
        }
        Ok(log) => log,
        Err(e) => {
            return Ok(Report::error(
                FailureKind::Domain,
                "nara.replay.invalid_log",
                e.to_string(),
            ));
        }
    };
    let interrupted = watch_interrupt()?;
    let mut ds = vec![];
    let initial = RunOptions {
        binary: options.binary,
        release: options.release,
        features: options.features,
        ..Default::default()
    };
    let executable = match build_game(
        project,
        &initial,
        None,
        false,
        || interrupted.load(Ordering::Relaxed),
        &mut ds,
    ) {
        Ok(path) => path,
        Err(e) => {
            ds.push(Diagnostic::error("nara.replay.build_failed", "replay", e));
            return Ok(Report::new(json!({})).with(ds));
        }
    };
    let mut launch = DevLaunchConfig::new(DevLaunchMode::Headless);
    launch.initially_paused = true;
    let mut session = DevSession::spawn_supervised(
        DevSessionSpec {
            working_dir: std::path::absolute(project)?,
            executable,
            launch,
            args: options.arguments,
            extra_env: vec![],
            startup_timeout: Duration::from_secs(30),
        },
        "nara-replay",
        || interrupted.load(Ordering::Acquire),
    )?;
    let count = flags.continue_ticks.unwrap_or(1);
    let target = recording.last_tick();
    let mut stop = || interrupted.load(Ordering::Relaxed);
    let result = recording.drive(
        &mut session,
        target,
        flags.mode.unwrap_or_default(),
        flags.drive.unwrap_or_default(),
        &mut stop,
    );
    let mut data = match result {
        Ok(r) => json!(r),
        Err(e) => {
            let kind = if matches!(
                e,
                nara_project::dev_session::replay::ReplayDriveError::Session(_)
            ) {
                FailureKind::Tool
            } else {
                FailureKind::Domain
            };
            ds.push(Diagnostic::error(
                "nara.replay.failed",
                "replay",
                e.to_string(),
            ));
            return Ok(Report::new(json!({})).with(ds).failed(kind));
        }
    };
    if count > 1 {
        let epoch = session.observe_state_cancellable(stop)?.stamp.session_epoch;
        for i in 2..=count {
            data["final_state_digest"] = nara_project::dev_session::replay::continue_tick(
                &mut session,
                epoch,
                target + u64::from(i),
                false,
                &mut stop,
            )?
            .into();
        }
    }
    data["continue_ticks"] = count.into();
    data["final_tick"] = (target + u64::from(count)).into();
    session.stop()?;
    Ok(Report::new(data).with(ds))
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
            args::SessionOptions {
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
                "cli::session::tests::session_guest".into(),
            ],
            launch: DevLaunchConfig::new(DevLaunchMode::Headless),
            extra_env: vec![("NARA_CLI_TEST_GUEST".into(), "1".into())],
            startup_timeout: Duration::from_secs(10),
        };
        let start = Instant::now();
        thread::scope(|scope| {
            let owner = scope.spawn(|| {
                supervise(project, spec, &RunOptions::default(), || {
                    start.elapsed() > Duration::from_secs(20)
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
            let startup = client_lock(&layout).unwrap();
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
            let submit = |data: Value| {
                nara_core::vfs::write_atomic(&request, &serde_json::to_vec(&data).unwrap())
                    .unwrap();
                loop {
                    assert!(!owner.is_finished() && start.elapsed() < Duration::from_secs(16));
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
                while request.exists() {
                    assert!(!owner.is_finished() && start.elapsed() < Duration::from_secs(15));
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
            // No manifest in this fixture. The supervisor must report the failed build,
            // preserve the same client epoch, and still service the controls below.
            let failed=control(project,args::SessionOptions{action:"rebuild".into(),arguments:json!({"mode":"reconstruction","drive":"host_frame","target_tick":0,"binary":"game","release":true}),..Default::default()}).unwrap();
            assert_eq!(failed.data["status"], "compile_failed_kept_previous");
            assert_eq!(failed.data["stages"][1]["stage"], "compile");
            assert_eq!(failed.data["drive_mode"], "host_frame");
            assert_eq!(failed.data["replay_mode"], "reconstruction");
            assert!(!failed.diagnostics.is_empty());
            assert_eq!(send("status").data["session_epoch"], epoch);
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
