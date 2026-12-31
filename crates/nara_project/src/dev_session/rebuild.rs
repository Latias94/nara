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
    pub fn start(spec: DevSessionSpec, spool: EventSpool) -> Result<Self, DevSessionError> {
        Self::start_cancellable(spec, spool, || false)
    }
    pub fn start_cancellable(
        mut spec: DevSessionSpec,
        spool: EventSpool,
        cancel: impl Fn() -> bool,
    ) -> Result<Self, DevSessionError> {
        if cancel() {
            return Err(DevSessionError::Cancelled);
        }
        let (root, generation, slot) =
            staging::stage(&spec.working_dir, 1, &spec.executable, &cancel)?;
        staging::prune(&root, generation, &cancel);
        spec.executable = slot.path.clone();
        let active = (|| -> Result<_, DevSessionError> {
            if cancel() {
                return Err(DevSessionError::Cancelled);
            }
            // Match candidate launches. Staging and verifying the executable can
            // take the entire handshake budget before a runtime even exists.
            let deadline = super::deadline_after(spec.startup_timeout)?;
            #[cfg(windows)]
            staging::check_image(&spec.executable)?;
            let mut pending = DevSession::spawn_process(spec.clone())?;
            pending.0.generation = Some(slot);
            pending.acquire_until("nara-cli", deadline, &cancel)
        })();
        let active = match active {
            Ok(a) => a,
            Err(e) => {
                staging::remove(&root, generation, &cancel);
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
            spool,
            ..
        } = self;
        let result = active.stop();
        // On error exits cleanup itself can initiate the final stop handshake.
        let _ = active.drain_events(&spool);
        drop(active);
        // The executable retains the canonical spelling established at reservation.
        if let Some(root) = spec.executable.parent().and_then(Path::parent) {
            staging::remove(root, generation, &|| false);
        }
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
        // All launch, replay and cutover stages observe the same latched cancellation.
        let cancelled = std::cell::Cell::new(false);
        let cancellation = std::cell::RefCell::new(stop);
        let mut stop = || {
            if !cancelled.get() && cancellation.borrow_mut()() {
                cancelled.set(true);
            }
            cancelled.get()
        };
        let check = |cancelled: bool| {
            if cancelled {
                Err("rebuild cancelled".to_string())
            } else {
                Ok(())
            }
        };
        let result = (|| {
            let stamp = attempt.run(Stage::Prepare, || -> Result<_, DevSessionError> {
                if stop() {
                    return Err(DevSessionError::Cancelled);
                }
                let stamp = self.active.observe_state_cancellable(stop)?.stamp;
                target_tick = request.target_tick.unwrap_or(stamp.fixed_tick);
                request
                    .replay
                    .validate_target(target_tick)
                    .map_err(|e| DevSessionError::InvalidSpec(e.to_string()))?;
                Ok(stamp)
            })?;
            attempt.stamp.session_epoch = Some(stamp.session_epoch);
            attempt.stamp.fixed_tick = Some(stamp.fixed_tick);
            check(stop())?;
            let source = attempt.run(Stage::Compile, || compile(&mut diagnostics))?;
            check(stop())?;
            let minimum = attempt.generation;
            let (dir, n, slot) = attempt.run(Stage::StageBinary, || {
                staging::stage(&self.spec.working_dir, minimum, &source, &stop)
            })?;
            attempt.generation = n;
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
            check(stop())?;
            let deadline =
                super::deadline_after(spec.startup_timeout).map_err(|e| e.to_string())?;
            let pending = attempt.run(Stage::LaunchCandidate, || {
                #[cfg(windows)]
                staging::check_image(&spec.executable)?;
                let mut pending = DevSession::spawn_process(spec)?;
                pending.0.generation = Some(slot);
                Ok::<_, DevSessionError>(pending)
            })?;
            check(stop())?;
            let (mut candidate, epoch) =
                attempt.run(Stage::HandshakeReady, || -> Result<_, DevSessionError> {
                    let mut candidate = pending.acquire_until("nara-cli", deadline, stop)?;
                    let ready = candidate.readiness_until(deadline, stop)?;
                    let start = candidate.observe_state_until(deadline, stop)?.stamp;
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
            check(stop())?;
            let caught = attempt.run(Stage::ReplayCatchup, || {
                request.replay.catch_up(
                    &mut candidate,
                    target_tick,
                    request.mode,
                    request.drive_mode,
                    &mut stop,
                )
            })?;
            check(stop())?;
            let (receipt, mut previous) =
                attempt.run(Stage::Cutover, || -> Result<_, String> {
                    let receipt = caught
                        .continue_once(&mut candidate, &mut stop)
                        .map_err(|e| e.to_string())?;
                    if let Some(exit) = candidate.poll_exit().map_err(|e| e.to_string())? {
                        return Err(format!("candidate exited {exit}"));
                    }
                    check(stop())?;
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
                    staging::prune(&dir, previous_generation, &stop);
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
                    staging::remove(&dir, attempt.generation, &stop)
                }
                let still_running = matches!(self.active.poll_exit(), Ok(None));
                let live = if still_running && !stop() {
                    self.active
                        .observe_state_cancellable(stop)
                        .ok()
                        .map(|o| o.stamp)
                } else {
                    None
                };
                active_epoch = live
                    .map(|stamp| stamp.session_epoch)
                    .or(attempt.stamp.session_epoch.filter(|_| still_running))
                    .map(|e| e.to_string());
                if !still_running {
                    attempt.stamp.fixed_tick = None;
                }
                if let Some(stamp) = live {
                    attempt.stamp.fixed_tick = Some(stamp.fixed_tick);
                    attempt
                        .stamp
                        .session_epoch
                        .get_or_insert(stamp.session_epoch);
                }
                let status = if !still_running || (live.is_none() && !stop()) {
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
