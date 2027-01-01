use super::{NaraEffect, NaraSimulation, NaraSnapshot, NetError, NetworkInput};
use crate::rollback::forensics::{
    DesyncForensicsRecorder, ForensicSeatInput, ForensicsConfig, ForensicsEpoch,
    SubsystemDigestBreakdown,
};
use nara_ecs::World;
use reelback_core::{
    AdvanceOutcome, BeforeFrame, ChecksumBasis, CompletedTick, DeterministicSession,
    InputPredictor, ReconcileOutcome, RollbackBackend, SimulationPass, TelemetrySink,
};
use std::{
    any::{Any, TypeId},
    cell::Cell,
};
/// The fixed boundary at which a presentation extractor ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepTick {
    pub completed_tick: CompletedTick,
    pub nara_tick: u64,
    pub restore_generation: u64,
    pub pass: SimulationPass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepObservation<T> {
    pub tick: StepTick,
    pub value: T,
}

type ErasedValue = Box<dyn Any>;
type ExtractStep = dyn Fn(&World, StepTick) -> ErasedValue;

struct StepObserver {
    output: TypeId,
    extract: Box<ExtractStep>,
}

struct PendingForensics {
    inputs: Vec<ForensicSeatInput>,
    digest: Option<Result<SubsystemDigestBreakdown, Cell<Option<NetError>>>>,
}

struct CapturedStep {
    tick: StepTick,
    observation: Option<ErasedValue>,
    forensics: Option<PendingForensics>,
}

#[derive(Default)]
pub(super) struct CaptureHistory {
    observer_epoch: u64,
    epoch: Option<ForensicsEpoch>,
    unread: Vec<StepObservation<ErasedValue>>,
    forensics: Option<DesyncForensicsRecorder>,
}

impl CaptureHistory {
    fn set_epoch(&mut self, epoch: ForensicsEpoch) {
        if self.epoch != Some(epoch) {
            self.unread.clear();
            self.epoch = Some(epoch);
        }
        if let Some(recorder) = &mut self.forensics {
            recorder.set_epoch(epoch);
        }
    }

    fn rewrite_from(&mut self, frame: BeforeFrame) {
        self.unread.truncate(
            self.unread
                .partition_point(|step| step.tick.completed_tick < frame.after_step()),
        );
        if let Some(recorder) = &mut self.forensics {
            recorder.replace_from(frame);
        }
    }
}

#[derive(Default)]
pub(super) struct StepCapture {
    observer: Option<StepObserver>,
    observer_epoch: u64,
    history: CaptureHistory,
    pending_epoch: Option<ForensicsEpoch>,
    before: Option<BeforeFrame>,
    replay_from: Option<BeforeFrame>,
    pending: Vec<CapturedStep>,
    input_scratch: Vec<u8>,
}

impl StepCapture {
    fn restored(&mut self, frame: BeforeFrame) {
        if let Some(before) = self.before {
            if frame < before {
                self.replay_from = Some(frame);
            }
            // A live-step rescue restores the frame after the committed replay. Keep the
            // candidate replay until the host can check the actual commit boundary.
            self.pending.truncate(
                self.pending
                    .partition_point(|step| step.tick.completed_tick < frame.after_step()),
            );
        }
    }

    fn finish(&mut self, after: BeforeFrame, replayed: u64, settled: Option<CompletedTick>) {
        let before = self.before.take().expect("active step capture");
        let pending_epoch = self.pending_epoch.take();
        if let Some(epoch) = pending_epoch
            && (self.history.epoch.is_none() || replayed > 0 || after != before)
        {
            self.history.set_epoch(epoch);
        }
        let first = if replayed == 0 {
            before
        } else {
            let from = before
                .checked_sub(replayed)
                .expect("committed replay start");
            debug_assert_eq!(self.replay_from, Some(from));
            self.history.rewrite_from(from);
            from
        };
        for step in self.pending.drain(..) {
            if step.tick.completed_tick < first.after_step()
                || step.tick.completed_tick >= after.after_step()
            {
                continue;
            }
            if let Some(value) = step.observation {
                self.history.unread.push(StepObservation {
                    tick: step.tick,
                    value,
                });
            }
            if let (Some(recorder), Some(record)) = (&mut self.history.forensics, step.forensics) {
                recorder.append(step.tick, record.inputs, record.digest.and_then(Result::ok));
            }
        }
        if let Some(recorder) = &mut self.history.forensics {
            recorder.settle(settled);
        }
    }
}

impl<I: NetworkInput> NaraSimulation<I> {
    pub fn canonical_digest_with_leaves(&self) -> Result<SubsystemDigestBreakdown, NetError> {
        self.runner.canonical_digest_with_leaves()
    }

    /// Extract an owned presentation value while the tick's transient outputs are live.
    /// The extractor must only read the world and build the value. Publish from the drain,
    /// since a later failure can abort the enclosing transaction.
    pub fn set_step_observer<T: 'static>(
        &mut self,
        extract: impl Fn(&World, StepTick) -> T + 'static,
    ) {
        let capture = self.step_capture.get_or_insert_with(Box::default);
        capture.observer_epoch = capture.observer_epoch.wrapping_add(1);
        capture.observer = Some(StepObserver {
            output: TypeId::of::<T>(),
            extract: Box::new(move |world, tick| Box::new(extract(world, tick))),
        });
        capture.history.observer_epoch = capture.observer_epoch;
        capture.history.unread.clear();
        if let Some(history) = self.retiring.as_mut().and_then(|old| old.history.as_mut()) {
            history.observer_epoch = capture.observer_epoch;
            history.unread.clear();
        }
    }

    pub fn clear_step_observer(&mut self) {
        if let Some(capture) = &mut self.step_capture {
            capture.observer_epoch = capture.observer_epoch.wrapping_add(1);
            capture.observer = None;
            capture.history.observer_epoch = capture.observer_epoch;
            capture.history.unread.clear();
            if let Some(history) = self.retiring.as_mut().and_then(|old| old.history.as_mut()) {
                history.observer_epoch = capture.observer_epoch;
                history.unread.clear();
            }
            if capture.history.forensics.is_none() {
                self.step_capture = None;
            }
        }
    }

    /// Drains the latest installed value for each unread tick in chronological order. Use the
    /// extractor's return type for T. A replay replaces unread values for its corrected ticks.
    pub fn drain_step_observations<T: 'static>(
        &mut self,
    ) -> Result<Vec<StepObservation<T>>, NetError> {
        let Some(capture) = &mut self.step_capture else {
            return Ok(Vec::new());
        };
        if capture
            .observer
            .as_ref()
            .is_some_and(|observer| observer.output != TypeId::of::<T>())
            || capture
                .history
                .unread
                .iter()
                .any(|step| !step.value.is::<T>())
        {
            return Err(NetError::InvalidConfig("step observer output type"));
        }
        Ok(capture
            .history
            .unread
            .drain(..)
            .map(|step| StepObservation {
                tick: step.tick,
                value: *step.value.downcast::<T>().expect("validated output type"),
            })
            .collect())
    }

    pub fn enable_forensics(&mut self, config: ForensicsConfig) {
        self.step_capture
            .get_or_insert_with(Box::default)
            .history
            .forensics = Some(DesyncForensicsRecorder::new(config));
    }

    pub fn forensics(&self) -> Option<&DesyncForensicsRecorder> {
        self.step_capture.as_ref()?.history.forensics.as_ref()
    }

    pub fn take_forensics(&mut self) -> Option<DesyncForensicsRecorder> {
        let capture = self.step_capture.as_mut()?;
        let recorder = capture.history.forensics.take();
        if capture.observer.is_none() {
            self.step_capture = None;
        }
        recorder
    }

    /// Drives a standalone tick with observation. For rollback sessions, use
    /// [`Self::advance_session`] and [`Self::reconcile_session`] so the session decides what commits.
    pub fn step_observed(
        &mut self,
        basis: ChecksumBasis,
        frame: BeforeFrame,
        inputs: &[I],
    ) -> Result<(), NetError> {
        let next = frame
            .checked_add(1)
            .ok_or(NetError::TimelineOverflow("observed step"))?;
        let capturing = self.begin_step_capture(basis, frame);
        let result = self.step_standalone(frame, inputs).and_then(|()| {
            if self.tick()? != next {
                return Err(NetError::InvalidConfig(
                    "unexpected simulation frame after step",
                ));
            }
            Ok(())
        });
        if capturing {
            let settled = result.is_ok().then_some(frame.after_step());
            if settled.is_some() {
                let capture = self.step_capture.as_mut().expect("active capture");
                if let Some(epoch) = capture.pending_epoch.take() {
                    capture.history.set_epoch(epoch);
                }
                capture.history.rewrite_from(frame);
            }
            self.finish_step_capture(if settled.is_some() { next } else { frame }, 0, settled);
        }
        result
    }

    /// Advances a raw Reelback session while capturing both committed transactions when present.
    pub fn advance_session(
        &mut self,
        session: &mut DeterministicSession<NaraSnapshot, I, NaraEffect>,
        predictor: &impl InputPredictor<I>,
        telemetry: &mut impl TelemetrySink,
    ) -> Result<AdvanceOutcome, NetError> {
        let capturing = self.begin_step_capture(session.basis(), session.current_frame());
        let prior_replay = session.total_replay_steps();
        let result = session.execute_advance(self, predictor, telemetry);
        if capturing {
            self.finish_step_capture(
                session.current_frame(),
                session.total_replay_steps() - prior_replay,
                session.frontier().committed(),
            );
        }
        result.map_err(|abort| NetError::Rollback(Box::new(abort)))
    }

    /// Corrects a raw Reelback session while capturing every successfully replayed tick.
    pub fn reconcile_session(
        &mut self,
        session: &mut DeterministicSession<NaraSnapshot, I, NaraEffect>,
        predictor: &impl InputPredictor<I>,
        telemetry: &mut impl TelemetrySink,
    ) -> Result<ReconcileOutcome, NetError> {
        let capturing = self.begin_step_capture(session.basis(), session.current_frame());
        let result = session.execute_reconcile(self, predictor, telemetry);
        if capturing {
            let replayed = match result {
                Ok(ReconcileOutcome::Replayed { replayed_steps, .. }) => u64::from(replayed_steps),
                _ => 0,
            };
            self.finish_step_capture(
                session.current_frame(),
                replayed,
                session.frontier().committed(),
            );
        }
        result.map_err(|abort| NetError::Rollback(Box::new(abort)))
    }

    pub(super) fn begin_step_capture(&mut self, basis: ChecksumBasis, before: BeforeFrame) -> bool {
        let Some(capture) = &mut self.step_capture else {
            return false;
        };
        let anchor = self
            .setup
            .as_ref()
            .map(|setup| setup.state.anchor)
            .filter(|anchor| self.installed_checkpoint && anchor.basis == basis);
        capture.pending_epoch = Some(ForensicsEpoch { basis, anchor });
        capture.pending.clear();
        capture.before = Some(before);
        capture.replay_from = None;
        true
    }

    pub(super) fn finish_step_capture(
        &mut self,
        after: BeforeFrame,
        replayed: u64,
        settled: Option<CompletedTick>,
    ) {
        if let Some(capture) = &mut self.step_capture {
            capture.finish(after, replayed, settled);
        }
    }

    pub(super) fn record_step(
        &mut self,
        frame: BeforeFrame,
        tick: u64,
        inputs: &[I],
        pass: SimulationPass,
    ) {
        if let Some(capture) = &mut self.step_capture
            && capture.before.is_some()
        {
            let tick = StepTick {
                completed_tick: frame.after_step(),
                nara_tick: tick,
                restore_generation: self.generation,
                pass,
            };
            let observation = capture
                .observer
                .as_ref()
                .map(|observer| (observer.extract)(self.runner.app().world(), tick));
            let forensics = capture
                .history
                .forensics
                .as_ref()
                .filter(|recorder| recorder.config().max_ticks > 0)
                .map(|recorder| PendingForensics {
                    inputs: recorder.capture_inputs(inputs, &mut capture.input_scratch),
                    digest: recorder.samples(tick.completed_tick).then(|| {
                        self.runner
                            .canonical_digest_with_leaves()
                            .map_err(|error| Cell::new(Some(error)))
                    }),
                });
            capture.pending.push(CapturedStep {
                tick,
                observation,
                forensics,
            });
        }
    }
    pub(super) fn capture_digest(&self) -> Result<[u8; 32], NetError> {
        let current_tick = self.runner.tick()?;
        if let Some(digest) = self
            .step_capture
            .as_ref()
            .filter(|capture| capture.before.is_some())
            .and_then(|capture| capture.pending.last())
            .filter(|step| {
                step.tick.nara_tick == current_tick
                    && step.tick.restore_generation == self.generation
            })
            .and_then(|step| step.forensics.as_ref())
            .and_then(|record| record.digest.as_ref())
        {
            match digest {
                Ok(digest) => return Ok(digest.root),
                Err(error) => {
                    if let Some(err) = error.take() {
                        return Err(err);
                    }
                }
            }
        }
        self.runner.canonical_digest()
    }
    pub(super) fn replace_history(
        &mut self,
        state: &crate::portable::PortableState,
    ) -> Option<CaptureHistory> {
        self.step_capture.as_mut().map(|capture| {
            let mut next = CaptureHistory {
                observer_epoch: capture.observer_epoch,
                forensics: capture
                    .history
                    .forensics
                    .as_ref()
                    .map(|recorder| DesyncForensicsRecorder::new(recorder.config())),
                ..Default::default()
            };
            next.set_epoch(ForensicsEpoch {
                basis: state.anchor.basis,
                anchor: Some(state.anchor),
            });
            std::mem::replace(&mut capture.history, next)
        })
    }
    pub(super) fn capture_restored(&mut self, restored_frame: BeforeFrame) {
        if let Some(capture) = &mut self.step_capture {
            if capture.before.is_some() {
                capture.restored(restored_frame);
            } else {
                capture.history.rewrite_from(restored_frame);
            }
        }
    }
    pub(super) fn update_settlement(&mut self, through: Option<CompletedTick>) {
        if let Some(recorder) = self
            .step_capture
            .as_mut()
            .and_then(|capture| capture.history.forensics.as_mut())
        {
            recorder.settle(through);
        }
    }
}
impl StepCapture {
    pub(super) fn restore_history(&mut self, history: &mut CaptureHistory) {
        std::mem::swap(&mut self.history, history);
        if self.history.observer_epoch != self.observer_epoch {
            self.history.unread.clear();
            self.history.observer_epoch = self.observer_epoch;
        }
    }
}
