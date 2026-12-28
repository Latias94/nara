//! Immutable Windows generations. Only the final verified swap touches the live owner.
mod staging;
use super::{
    DevSession, DevSessionError, DevSessionSpec,
    events::{EventChannel, EventLevel, EventSpool, EventStamp},
    replay::{Recording, ResumableReplayReceipt},
};
use nara_cook::diagnostics::Diagnostic;
use nara_dev_protocol::rebuild::{
    RebuildHandoverReport, RebuildHandoverStatus as Status, RebuildStage as Stage, ReplayDriveMode,
    ReplayExecutionMode, StageLatencyTracker, StageTimingMs,
};
use serde_json::json;
pub use staging::CleanupGuard;
pub(super) use staging::Generation;
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Default)]
pub struct CandidateRebuildRequest {
    pub replay: Recording,
    pub target_tick: Option<u64>,
    pub mode: ReplayExecutionMode,
    pub drive_mode: ReplayDriveMode,
}

#[derive(serde::Serialize)]
pub struct HandoverOutcome {
    #[serde(flatten)]
    pub report: RebuildHandoverReport,
    pub diagnostics: Vec<Diagnostic>,
    pub replay: Option<ResumableReplayReceipt>,
}

pub struct CandidateRebuildCoordinator {
    active: DevSession,
    spec: DevSessionSpec,
    generation: u64,
    tracker: StageLatencyTracker,
    spool: EventSpool,
}
impl CandidateRebuildCoordinator {
    /// Always stage A as well. Running Cargo's original executable locks the next Windows link.
    pub fn start(mut spec: DevSessionSpec, spool: EventSpool) -> Result<Self, DevSessionError> {
        let root = staging::root(&spec.working_dir)?;
        let generation = staging::next(&root)?;
        staging::prune(&root, generation);
        let slot = staging::stage(&root, generation, &spec.executable)?;
        spec.executable = slot.path.clone();
        let active = (|| -> Result<_, DevSessionError> {
            #[cfg(windows)]
            staging::check_image(&spec.executable)?;
            let mut pending = DevSession::spawn_process(spec.clone())?;
            pending.0.generation = Some(slot);
            let mut active = pending.wait_ready(spec.startup_timeout)?;
            active.acquire_mutation_lease("nara-cli")?;
            Ok(active)
        })();
        let active = match active {
            Ok(a) => a,
            Err(e) => {
                staging::remove(&root, generation);
                return Err(e);
            }
        };
        Ok(Self {
            active,
            spec,
            generation,
            tracker: Default::default(),
            spool,
        })
    }
    pub fn active(&mut self) -> &mut DevSession {
        &mut self.active
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn executable(&self) -> &Path {
        &self.spec.executable
    }

    pub fn stop_and_cleanup(self) -> Result<(), DevSessionError> {
        let Self {
            mut active,
            generation,
            spec,
            ..
        } = self;
        let result = active.stop();
        drop(active);
        staging::remove(&staging::root(&spec.working_dir)?, generation);
        result.map(drop)
    }
    /// The compiler owns no live process handle. Its diagnostics survive every failure path.
    pub fn rebuild(
        &mut self,
        request: CandidateRebuildRequest,
        stop: &mut dyn FnMut() -> bool,
        compile: impl FnOnce(&mut Vec<Diagnostic>) -> Result<PathBuf, String>,
    ) -> HandoverOutcome {
        let previous_generation = self.generation;
        let mut attempt = Attempt {
            spool: self.spool.clone(),
            generation: self.generation.saturating_add(1),
            stages: vec![],
            stamp: EventStamp::default(),
        };
        let mut diagnostics = vec![];
        let mut candidate_binary = None;
        let mut candidate_binary_digest = None;
        let mut active_epoch = None;
        let mut staged = None;
        let mut target_tick = request.target_tick.unwrap_or_default();
        let mut cancelled = false;
        let mut stop = || {
            cancelled |= stop();
            cancelled
        };
        let check = |stop: &mut dyn FnMut() -> bool| {
            if stop() {
                Err("rebuild cancelled".to_string())
            } else {
                Ok(())
            }
        };
        let result = (|| {
            let (dir, stamp, next) =
                attempt.run(Stage::Prepare, || -> Result<_, DevSessionError> {
                    if stop() {
                        return Err(DevSessionError::Cancelled);
                    }
                    let stamp = self.active.observe_state()?.stamp;
                    target_tick = request.target_tick.unwrap_or(stamp.fixed_tick);
                    request
                        .replay
                        .validate_target(target_tick)
                        .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
                    let dir = staging::root(&self.spec.working_dir)?;
                    let next = staging::next(&dir)?;
                    Ok((dir, stamp, next))
                })?;
            // A scanner can temporarily hold a failed slot open on Windows.
            attempt.generation = attempt.generation.max(next);
            attempt.stamp.session_epoch = Some(stamp.session_epoch);
            attempt.stamp.fixed_tick = Some(stamp.fixed_tick);
            check(&mut stop)?;
            let source = attempt.run(Stage::Compile, || compile(&mut diagnostics))?;
            let n = attempt.generation;
            check(&mut stop)?;
            let slot = attempt.run(Stage::StageBinary, || staging::stage(&dir, n, &source))?;
            let path = slot.path.clone();
            staged = Some(dir.clone());
            candidate_binary = Some(format!(
                "{}/gen-{n}/{}",
                nara_core::ProjectWorkspaceLayout::REBUILD_DIR_REL,
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
            candidate_binary_digest = Some(slot.digest.clone());
            let mut spec = self.spec.clone();
            spec.executable = path.clone();
            spec.launch.initially_paused = true;
            check(&mut stop)?;
            let timeout = spec.startup_timeout;
            let pending = attempt.run(Stage::LaunchCandidate, || {
                #[cfg(windows)]
                staging::check_image(&spec.executable)?;
                let mut pending = DevSession::spawn_process(spec)?;
                pending.0.generation = Some(slot);
                Ok::<_, DevSessionError>(pending)
            })?;
            check(&mut stop)?;
            let (mut candidate, epoch) =
                attempt.run(Stage::HandshakeReady, || -> Result<_, DevSessionError> {
                    let mut candidate = pending.wait_ready_cancellable(timeout, &mut stop)?;
                    candidate.acquire_mutation_lease("nara-cli")?;
                    let ready = candidate.readiness()?;
                    let start = candidate.observe_state()?.stamp;
                    if !ready.is_ready()
                        || !start.paused
                        || start.fixed_tick != 0
                        || start.session_epoch == stamp.session_epoch
                    {
                        return Err(DevSessionError::Rejected(
                            "expected fresh paused candidate at tick zero".into(),
                        ));
                    }
                    Ok((candidate, start.session_epoch))
                })?;
            check(&mut stop)?;
            let caught = attempt.run(Stage::ReplayCatchup, || {
                request.replay.catch_up(
                    &mut candidate,
                    target_tick,
                    request.mode,
                    request.drive_mode,
                    &mut stop,
                )
            })?;
            check(&mut stop)?;
            let (receipt, mut previous) =
                attempt.run(Stage::Cutover, || -> Result<_, String> {
                    let receipt = caught
                        .continue_once(&mut candidate, &mut stop)
                        .map_err(|e| e.to_string())?;
                    if let Some(exit) = candidate.poll_exit().map_err(|e| e.to_string())? {
                        return Err(format!("candidate exited {exit}"));
                    }
                    check(&mut stop)?;
                    let previous = std::mem::replace(&mut self.active, candidate);
                    self.spec.executable = path;
                    self.generation = n;
                    active_epoch = Some(epoch.to_string());
                    Ok((receipt, previous))
                })?;
            let _ = attempt
                .run(Stage::RetirePrevious, || {
                    let stopped = previous.stop();
                    drop(previous);
                    staging::prune(&dir, previous_generation);
                    stopped
                })
                .map_err(|e| {
                    diagnostics.push(Diagnostic::warning("nara.rebuild.retire", "session", e))
                });
            Ok::<_, String>(receipt)
        })();
        let (status, replay) = match result {
            Ok(r) => (Status::Switched, Some(r)),
            Err(e) => {
                // A failed candidate's DevSession has dropped and joined its supervised tree.
                if let Some(dir) = staged {
                    staging::remove(&dir, attempt.generation)
                }
                let live = match self.active.poll_exit() {
                    Ok(None) => self.active.observe_state().ok().map(|o| o.stamp),
                    _ => None,
                };
                active_epoch = live.map(|stamp| stamp.session_epoch.to_string());
                attempt.stamp.fixed_tick = live.map(|stamp| stamp.fixed_tick);
                if let Some(stamp) = live {
                    attempt
                        .stamp
                        .session_epoch
                        .get_or_insert(stamp.session_epoch);
                }
                let status = if live.is_none() {
                    Status::FailedPreviousExited
                } else if stop() {
                    Status::Cancelled
                } else {
                    match attempt.stages.last().map(|s| s.stage) {
                        Some(Stage::Compile) => Status::CompileFailedKeptPrevious,
                        Some(
                            Stage::LaunchCandidate | Stage::HandshakeReady | Stage::StageBinary,
                        ) => Status::LaunchFailedKeptPrevious,
                        Some(Stage::ReplayCatchup | Stage::Cutover) => {
                            Status::ReplayDivergedKeptPrevious
                        }
                        _ => Status::Cancelled,
                    }
                };
                diagnostics.push(Diagnostic::error("nara.rebuild.failed", "session", e));
                (status, None)
            }
        };
        self.tracker.record_all(&attempt.stages);
        let data = json!({"status":status,"generation":self.generation,"active_session_epoch":active_epoch});
        self.spool.push(
            EventChannel::Lifecycle,
            if replay.is_some() {
                EventLevel::Info
            } else {
                EventLevel::Error
            },
            &attempt.stamp,
            Some("nara.rebuild.outcome".into()),
            format!("{status:?}"),
            Some(data.to_string()),
        );
        HandoverOutcome {
            report: RebuildHandoverReport {
                generation: self.generation,
                previous_session_epoch: attempt.stamp.session_epoch.map(|e| e.to_string()),
                active_session_epoch: active_epoch,
                candidate_binary,
                candidate_binary_digest,
                status,
                stages: attempt.stages,
                replay_mode: request.mode,
                drive_mode: request.drive_mode,
                target_tick,
                resumed_tick: replay.as_ref().map_or_else(
                    || attempt.stamp.fixed_tick.unwrap_or_default(),
                    |r| r.continuation_tick,
                ),
                t_plus_one_verified: replay.is_some(),
                diagnostics_count: diagnostics.len(),
                latency_summary: self.tracker.summarize(),
            },
            diagnostics,
            replay,
        }
    }
}
struct Attempt {
    spool: EventSpool,
    generation: u64,
    stages: Vec<StageTimingMs>,
    stamp: EventStamp,
}
impl Attempt {
    fn run<T, E: std::fmt::Display>(
        &mut self,
        stage: Stage,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, String> {
        let event = |phase: &str, duration: Option<u64>| {
            let data = json!({"generation":self.generation,"stage":stage,"phase":phase,"duration_ms":duration});
            self.spool.push(
                EventChannel::BuildStage,
                if phase == "failed" {
                    EventLevel::Error
                } else {
                    EventLevel::Info
                },
                &self.stamp,
                Some("nara.rebuild.stage".into()),
                format!("{stage:?} {phase}"),
                Some(data.to_string()),
            )
        };
        event("started", None);
        let started = Instant::now();
        let result = work();
        let duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        self.stages.push(StageTimingMs { stage, duration_ms });
        event(
            if result.is_ok() {
                "completed"
            } else {
                "failed"
            },
            Some(duration_ms),
        );
        result.map_err(|e| e.to_string())
    }
}
