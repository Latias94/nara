mod build;
mod transport;
use super::{
    CargoPackage, ProjectTrust,
    diagnostics::{Diagnostic, FailureKind},
    operation::{Execution, Outcome, Report},
};
use crate::dev_session::rebuild::{CandidateRebuildCoordinator, CandidateRebuildRequest};
use crate::workflow::replay::read_recording;
use crate::workflow::{
    DevLaunchMode, DevSession, DevSessionError, DevSessionSpec,
    events::{self, EventChannel, EventLevel, EventSpool, EventStamp},
};
pub use build::build_game;
use nara_cook::cargo::{BuildEvent, BuildRequest, build_interruptible};
use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};
use nara_dev_protocol::rebuild::{RebuildHandoverStatus, ReplayDriveMode, ReplayExecutionMode};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::{fs, io, path::Path, thread, time::Duration};
use transport::{Inbox, ReplyReader, encode, publish_json, reply_limit};

#[derive(Debug, Default)]
pub struct SessionOptions {
    pub action: String,
    pub since: Option<u64>,
    pub limit: Option<usize>,
    pub channels: Vec<EventChannel>,
    pub ticks: Option<u32>,
    pub arguments: serde_json::Value,
}
#[derive(Debug, Default)]
pub enum AssetMode {
    #[default]
    Project,
    Source,
    Cooked,
}
#[derive(Debug, Default)]
pub struct RunOptions {
    pub binary: Option<String>,
    pub features: Vec<String>,
    pub release: bool,
    pub assets: AssetMode,
    pub mode: Option<DevLaunchMode>,
    pub supervised: bool,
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
pub fn control(project: &Path, options: SessionOptions) -> Outcome {
    let layout = ProjectWorkspaceLayout::new(project);
    let action = options.action.as_str();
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
            (!options.channels.is_empty()).then_some(options.channels.as_slice()),
            None,
        ));
    }
    let dir = match SafeDir::open_canonical_root(project)?
        .open_dir(ProjectWorkspaceLayout::STATE_DIR)
        .and_then(|d| d.open_dir(ProjectWorkspaceLayout::RUN_DIR))
        .and_then(|d| d.open_dir(ProjectWorkspaceLayout::SESSION_DIR))
    {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(disconnected(action)),
        Err(e) => return Err(e.into()),
    };
    let lock = match dir.open_file(ProjectWorkspaceLayout::SESSION_LOCK_FILE) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(disconnected(action)),
        Err(e) => return Err(e.into()),
    };
    // Acquire in the same order as startup. The owner cannot change until the reply is consumed.
    let guard = dir.lock_file(ProjectWorkspaceLayout::SESSION_CLIENT_LOCK_FILE)?;
    guard.try_lock().map_err(io::Error::from)?;
    match lock.try_lock_shared() {
        Ok(()) => return Ok(disconnected(action)),
        Err(fs::TryLockError::WouldBlock) => {}
        Err(e) => return Err(e.into()),
    }
    let state: Value = serde_json::from_slice(&nara_core::vfs::read_bounded(
        &mut dir.open_file(ProjectWorkspaceLayout::SESSION_STATE_FILE)?,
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
    let bytes = encode(&request, CONTROL_LIMIT)?;
    let mut stage = RequestStage::Unpublished;
    let mutating = is_mutation(action, &options.arguments);
    if let Err(e) = stage.publish(&dir, &bytes, || dir.sync_entries()) {
        return Ok(stage.failure(action, &nonce, mutating, "nara.session.publish", e));
    }
    let limit = reply_limit(action);
    let mut reader = ReplyReader::default();
    while start.elapsed() < timeout {
        match path.try_exists() {
            Ok(false) => stage = RequestStage::Claimed,
            Ok(true) => {}
            Err(e) => {
                return Ok(stage.failure(action, &nonce, mutating, "nara.session.transport", e));
            }
        }
        let data = match reader.read(&dir, limit, &nonce, epoch) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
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
            Ok(None) => None,
            Err(e) => {
                return Ok(stage.failure(action, &nonce, mutating, "nara.session.transport", e));
            }
        };
        if let Some(data) = data
            && data["nonce"] == nonce
            && data["session_epoch"] == epoch
        {
            if action == "rebuild" && data.get("result").is_some() {
                return Report::from_output(&data["result"])
                    .map(|r| {
                        let switched = r.data["status"] == json!(RebuildHandoverStatus::Switched);
                        r.executed(Execution::known(switched))
                    })
                    .or_else(|e| {
                        Ok(stage.failure(action, &nonce, mutating, "nara.session.reply_decode", e))
                    });
            }
            let mut report =
                Report::new(data.get("result").cloned().unwrap_or_else(|| data.clone()));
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
            if mutating || data.get("execution").is_some_and(|e| !e.is_null()) {
                report.execution = Some(if data["outcome_unknown"] == true {
                    Execution::unknown()
                } else if let Some(value) = data.get("execution").filter(|v| !v.is_null()) {
                    match serde_json::from_value(value.clone()) {
                        Ok(execution) => execution,
                        Err(e) => {
                            return Ok(RequestStage::Claimed.failure(
                                action,
                                &nonce,
                                mutating,
                                "nara.session.reply_decode",
                                e,
                            ));
                        }
                    }
                } else {
                    Execution::known(report.failure.is_none())
                });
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
        let result = staged.publish(ProjectWorkspaceLayout::SESSION_REQUEST_FILE, true);
        self.record_publication(&staged, result)?;
        sync()
    }

    fn record_publication(
        &mut self,
        staged: &nara_core::fs::StagedFile<'_>,
        result: io::Result<()>,
    ) -> io::Result<()> {
        // The supervisor can claim the name before post-rename verification.
        if staged.is_published() {
            *self = Self::Published;
        }
        result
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
        report.execution = mutating.then(|| {
            if unknown {
                Execution::unknown()
            } else {
                Execution::known(false)
            }
        });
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
                json!({"execution":outcome.execution,"result":outcome.value,"ok":outcome.ok,"error_code":outcome.error_code,"error":outcome.message.as_deref().map(transport::summary)}),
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

fn handle_request(
    inbox: &Inbox<'_>,
    epoch: &str,
    owner: &mut CandidateRebuildCoordinator,
    rebuild: impl FnOnce(
        &mut CandidateRebuildCoordinator,
        Value,
        Instant,
    ) -> Result<Value, RebuildError>,
    status: &mut &'static str,
    publish: impl Fn(&str, &DevSession) -> io::Result<Value>,
    shutdown: impl Fn() -> bool,
) -> io::Result<Option<Value>> {
    let Some((data, nonce)) = inbox.claim()? else {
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
                    publish(status, owner.active())?;
                }
                json!({"result":result})
            }
            Err(e) => e.reply(),
        }
    } else {
        let session = owner.active();
        match dispatch_request(session, &data, status, deadline, shutdown) {
            Ok(Some(payload)) => payload,
            Ok(None) => publish(status, session)?,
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
    transport::publish_reply(
        &inbox
            .path
            .with_file_name(ProjectWorkspaceLayout::SESSION_REPLY_FILE),
        &mut reply,
        reply_limit(data["action"].as_str().unwrap_or_default()),
    )?;
    Ok(Some(reply))
}

pub fn supervise(
    project: &Path,
    spec: DevSessionSpec,
    options: &RunOptions,
    stop: impl Fn() -> bool,
) -> Outcome {
    let layout = ProjectWorkspaceLayout::new(project);
    let dir = SafeDir::open_canonical_root(project)?
        .ensure_nested_dir(ProjectWorkspaceLayout::SESSION_COMPONENTS)?;
    let guard = dir.lock_file(ProjectWorkspaceLayout::SESSION_CLIENT_LOCK_FILE)?;
    nara_core::vfs::lock_file_exclusive_with_timeout(&guard, spec.startup_timeout, &stop)?;
    let owner = dir.lock_file(ProjectWorkspaceLayout::SESSION_LOCK_FILE)?;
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
    publish_json(&state, &data, CONTROL_LIMIT)?;
    drop(guard);
    let publish = |status: &str, session: &DevSession| -> io::Result<Value> {
        let mut data = data.clone();
        data["status"] = status.into();
        data["attached"] = (status != "stopped").into();
        data["readiness"] = json!(session.last_readiness());
        publish_json(&state, &data, CONTROL_LIMIT)?;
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
    let mut coordinator =
        CandidateRebuildCoordinator::start_cancellable(spec, spool.clone(), &stop)?;
    let inbox = Inbox {
        dir: &dir,
        path: &request,
        spool: &spool,
    };
    // Always retire the staged generation, including failed state/reply publication.
    let result = (|| -> Outcome {
        let mut status = "running";
        publish(status, coordinator.active())?;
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
            if request.try_exists()? {
                let reply = handle_request(
                    &inbox,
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
                    return Ok(
                        Report::new(reply.unwrap_or_default()).executed(Execution::known(true))
                    );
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
        let state = publish("stopped", coordinator.active())?;
        Ok(Report::new(state).executed(Execution::known(true)))
    })();
    let _ = coordinator.active().drain_events(&spool);
    let cleanup = coordinator.stop_and_cleanup();
    let report = result?;
    cleanup?;
    Ok(report)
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

#[derive(Debug, thiserror::Error)]
enum RebuildError {
    #[error("invalid rebuild arguments: {0}")]
    Arguments(serde_json::Error),
    #[error("cannot read replay: {0}")]
    Replay(io::Error),
    #[error("cannot encode handover: {0}")]
    Encode(serde_json::Error),
}
impl RebuildError {
    fn reply(self) -> Value {
        let code = match self {
            Self::Arguments(_) => "nara.rebuild.invalid_request",
            Self::Replay(_) => "nara.rebuild.replay_read",
            Self::Encode(_) => "nara.rebuild.encode_reply",
        };
        json!({"error":self.to_string(),"error_code":code,"tool":!matches!(self,Self::Arguments(_)),"outcome_unknown":matches!(self,Self::Encode(_))})
    }
}
fn rebuild_session(
    project: &Path,
    initial: &RunOptions,
    owner: &mut CandidateRebuildCoordinator,
    args: Value,
    stop: &impl Fn() -> bool,
) -> Result<Value, RebuildError> {
    let args: RebuildArgs = serde_json::from_value(args).map_err(RebuildError::Arguments)?;
    let replay = args
        .replay
        .map(|p| read_recording(&project.join(p)))
        .transpose()
        .map_err(RebuildError::Replay)?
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
    serde_json::to_value(result).map_err(RebuildError::Encode)
}
#[cfg(test)]
mod tests {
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
                let event = serde_json::from_value(json!({"channel":"runtime","level":"info","message":"final tick","fixed_tick":10})).unwrap();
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
                nara_core::vfs::write_atomic(&request, &serde_json::to_vec(&data).unwrap())
                    .unwrap();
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
}
