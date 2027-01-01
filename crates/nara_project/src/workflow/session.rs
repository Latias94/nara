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
mod tests;
