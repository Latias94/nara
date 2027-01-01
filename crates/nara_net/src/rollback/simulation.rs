//! Reelback owns the input queues, snapshot ring, replay plan and effect journal.
use super::{
    NaraEffect, NaraSnapshot, PortableSetup, RollbackWorldRunner,
    forensics::{
        DesyncForensicsRecorder, ForensicSeatInput, ForensicsConfig, ForensicsEpoch,
        SubsystemDigestBreakdown,
    },
};
use crate::{
    NetError,
    input::{NetworkInput, QuantizedHostMessage, QuantizedInputFrame},
    timeline::before_frame_nara_tick,
};
use nara_app::{AppExit, AppFrameOutcome, FixedEventLog};
use nara_ecs::{Message, Resource, World, bevy_ecs::message::Messages};
use nara_input::{InputSeatId, RecordedActions};
use reelback_core::{
    AdvanceOutcome, BeforeFrame, ChecksumBasis, CompletedTick, DeterministicSession, EntityKey,
    InputPredictor, ReconcileOutcome, RollbackBackend, SimulationPass, StepContext, TelemetrySink,
};
use std::{
    any::{Any, TypeId, type_name},
    cell::Cell,
    collections::BTreeMap,
    marker::PhantomData,
    time::Duration,
};

use crate::participant::EXIT;
/// Step-local scratch. Only successful effectful steps write into Reelback's journal.
#[derive(Resource, Default)]
pub struct StagedEffects {
    entries: BTreeMap<EntityKey, Vec<(&'static str, Vec<u8>)>>,
    failed: bool,
}
impl StagedEffects {
    pub fn emit(
        &mut self,
        key: EntityKey,
        source: &'static str,
        payload: Vec<u8>,
    ) -> Result<(), NetError> {
        let batch = self.entries.entry(key).or_default();
        if crate::participant::is_reserved_effect_source(source)
            || source.is_empty()
            || u16::try_from(batch.len()).is_err()
        {
            self.failed = true;
            return Err(NetError::InvalidConfig(
                "invalid effect source or ordinal overflow",
            ));
        }
        batch.push((source, payload));
        Ok(())
    }
}
impl NaraEffect {
    fn exit(outcome: AppFrameOutcome) -> Result<Self, NetError> {
        let s = outcome.status;
        let payload = postcard::to_stdvec(&(
            outcome.exit == Some(AppExit::Requested),
            s.frame,
            s.real_delta,
            s.virtual_delta,
            s.real_delta_clamped,
            s.simulation_paused,
            s.fixed_steps,
            s.fixed_steps_capped,
            s.fixed_tick,
            s.fixed_elapsed,
            s.fixed_remainder,
            s.fixed_debt,
            s.fixed_discarded,
        ))?;
        Ok(Self {
            source: EXIT,
            settled_nara_tick: s.fixed_tick,
            ordinal: 0,
            payload,
        })
    }
    pub fn exit_outcome(&self) -> Option<AppFrameOutcome> {
        if self.source != EXIT {
            return None;
        }
        let mut out = AppFrameOutcome::default();
        let s = &mut out.status;
        let requested: bool;
        (
            requested,
            s.frame,
            s.real_delta,
            s.virtual_delta,
            s.real_delta_clamped,
            s.simulation_paused,
            s.fixed_steps,
            s.fixed_steps_capped,
            s.fixed_tick,
            s.fixed_elapsed,
            s.fixed_remainder,
            s.fixed_debt,
            s.fixed_discarded,
        ) = postcard::from_bytes(&self.payload).ok()?;
        out.exit = Some(if requested {
            AppExit::Requested
        } else {
            AppExit::Success
        });
        Some(out)
    }
}

type StagedMessage = Box<dyn FnOnce(&mut World)>;
type Decode = fn(&World, &[u8]) -> Result<StagedMessage, NetError>;
pub(super) struct MessageCodec {
    id: TypeId,
    pub(super) key: &'static str,
    pub(super) install: fn(&mut RollbackWorldRunner, u32, &'static str) -> Result<(), NetError>,
    decode: Decode,
    stage_buffer: fn(&mut World) -> StagedMessage,
}
struct MessageSection<M>(&'static str, PhantomData<M>);
impl<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>
    crate::participant::PortableParticipant for MessageSection<M>
{
    fn section_id(&self) -> &'static str {
        self.0
    }
    fn export(&self, w: &World) -> Result<Vec<u8>, NetError> {
        let log = w
            .get_resource::<FixedEventLog<M>>()
            .ok_or_else(unregistered::<M>)?;
        let pending = w
            .get_resource::<Messages<M>>()
            .ok_or_else(unregistered::<M>)?
            .iter_current_update_messages()
            .collect::<Vec<_>>();
        let tick = w.resource::<nara_app::FixedTime>().tick();
        Ok(postcard::to_stdvec(&(log.at(tick), pending))?)
    }
    fn import(&self, w: &mut World, b: &[u8]) -> Result<(), NetError> {
        let ((events, pending), tail) = postcard::take_from_bytes::<(Vec<M>, Vec<M>)>(b)?;
        if !tail.is_empty() {
            return Err(NetError::Malformed("trailing message bytes"));
        }
        FixedEventLog::<M>::install(
            w,
            w.resource::<nara_app::FixedTime>().tick(),
            events,
            pending,
        )?;
        Ok(())
    }
}
fn install_message<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>(
    runner: &mut RollbackWorldRunner,
    tag: u32,
    key: &'static str,
) -> Result<(), NetError> {
    let id = TypeId::of::<M>();
    if !runner.app().rollback_message_types().any(|(t, _)| t == id) {
        return Err(unregistered::<M>());
    }
    if key.is_empty()
        || runner.portable.contains_key(key)
        || runner.portable_covered_keys.contains(key)
        || key.len() > 255
    {
        return Err(NetError::InvalidConfig("message section id"));
    }
    runner.add_digest("fixed message", key, move |app, _, digest| {
        let world = app.world();
        let tick = app.capture_fixed_clock()?.time().tick();
        let log = world
            .get_resource::<FixedEventLog<M>>()
            .ok_or_else(unregistered::<M>)?;
        let messages = world
            .get_resource::<Messages<M>>()
            .ok_or_else(unregistered::<M>)?;
        digest.push_u32(tag);
        digest.push_bytes(&postcard::to_stdvec(log.at(tick))?);
        for m in messages.iter_current_update_messages() {
            digest.push_bytes(&postcard::to_stdvec(m)?)
        }
        Ok(())
    })?;
    runner.messages.insert(id);
    runner.portable_keys.insert(key);
    runner.register_portable(MessageSection::<M>(key, PhantomData))?;
    Ok(())
}
struct Sample<I> {
    frame: BeforeFrame,
    live: Option<RecordedActions>,
    reset: Option<u64>,
    frozen: BTreeMap<(BeforeFrame, Vec<InputSeatId>), I>,
}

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
struct CaptureHistory {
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
struct StepCapture {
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

pub(super) struct Retiring<I> {
    runner: RollbackWorldRunner,
    state: crate::portable::PortableState,
    pending: Vec<QuantizedHostMessage>,
    sample: Option<Sample<I>>,
    installed_checkpoint: bool,
    history: Option<CaptureHistory>,
}
pub struct NaraSimulation<I: NetworkInput> {
    pub(super) runner: RollbackWorldRunner,
    // Keep the original world available only while Reelback owns pre-import rescue slots.
    pub(super) retiring: Option<Retiring<I>>,
    pub(super) setup: Option<PortableSetup>,
    pub(super) generation: u64,
    pub(super) dt: Duration,
    pub(super) codecs: BTreeMap<u32, MessageCodec>,
    pending: Vec<QuantizedHostMessage>,
    sample: Option<Sample<I>>,
    arena: bool,
    input_conflict: bool,
    installed_checkpoint: bool,
    step_capture: Option<Box<StepCapture>>,
    marker: PhantomData<I>,
}
impl<I: NetworkInput> NaraSimulation<I> {
    pub fn new(runner: RollbackWorldRunner) -> Result<Self, NetError> {
        let dt = runner.app().capture_fixed_clock()?.time().timestep();
        Self::with_step(runner, dt)
    }
    pub fn with_step(mut runner: RollbackWorldRunner, dt: Duration) -> Result<Self, NetError> {
        if dt.is_zero() || runner.is_tainted() {
            return Err(NetError::InvalidConfig(
                "invalid simulation step or tainted checkpoint",
            ));
        }
        runner.app_mut().init_resource::<StagedEffects>()?;
        Ok(Self {
            runner,
            dt,
            retiring: None,
            setup: None,
            generation: 0,
            codecs: BTreeMap::new(),
            pending: vec![],
            sample: None,
            arena: false,
            input_conflict: false,
            installed_checkpoint: false,
            step_capture: None,
            marker: PhantomData,
        })
    }
    pub(super) fn install_candidate(
        &mut self,
        runner: RollbackWorldRunner,
        state: crate::portable::PortableState,
    ) {
        let history = self.step_capture.as_mut().map(|capture| {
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
        });
        let old = Retiring {
            runner: std::mem::replace(&mut self.runner, runner),
            state: std::mem::replace(
                &mut self.setup.as_mut().expect("portable enabled").state,
                state,
            ),
            pending: std::mem::take(&mut self.pending),
            sample: self.sample.take(),
            installed_checkpoint: std::mem::replace(&mut self.installed_checkpoint, true),
            history,
        };
        self.retiring = Some(old);
        self.release_retired();
    }
    pub(super) fn release_retired(&mut self) {
        if self
            .retiring
            .as_ref()
            .is_some_and(|old| std::sync::Arc::strong_count(&old.runner.owner) == 1)
        {
            self.retiring = None;
        }
    }
    pub(super) fn validate_manifest(
        &self,
        manifest: &crate::schema::HostManifest,
    ) -> Result<(), NetError> {
        if self.dt.as_nanos() != manifest.fixed_dt_nanos as u128
            || self.runner.app().capture_fixed_clock()?.time().timestep() != self.dt
        {
            return Err(NetError::ManifestMismatch("fixed timestep".into()));
        }
        manifest.verify_input::<I>()
    }
    pub fn runner(&self) -> &RollbackWorldRunner {
        &self.runner
    }
    pub fn runner_mut(&mut self) -> &mut RollbackWorldRunner {
        &mut self.runner
    }
    pub(crate) fn clear_input_conflict(&mut self) {
        self.input_conflict = false;
    }
    pub fn is_tainted(&self) -> bool {
        self.runner.is_tainted()
    }
    pub fn restore_generation(&self) -> u64 {
        self.generation
    }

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

    fn begin_step_capture(&mut self, basis: ChecksumBasis, before: BeforeFrame) -> bool {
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

    fn finish_step_capture(
        &mut self,
        after: BeforeFrame,
        replayed: u64,
        settled: Option<CompletedTick>,
    ) {
        if let Some(capture) = &mut self.step_capture {
            capture.finish(after, replayed, settled);
        }
    }
    pub fn register_message<M: Message + Clone + serde::Serialize + serde::de::DeserializeOwned>(
        &mut self,
        tag: u32,
        key: &'static str,
    ) -> Result<(), NetError> {
        let id = TypeId::of::<M>();
        if !self
            .runner
            .app()
            .rollback_message_types()
            .any(|(t, _)| t == id)
        {
            return Err(unregistered::<M>());
        }
        if self.codecs.contains_key(&tag) || self.codecs.values().any(|codec| codec.id == id) {
            return Err(NetError::InvalidConfig("duplicate fixed message codec"));
        }
        install_message::<M>(&mut self.runner, tag, key)?;
        self.codecs.insert(
            tag,
            MessageCodec {
                id,
                key,
                install: install_message::<M>,
                stage_buffer: |world| {
                    // Messages is not Clone. Keep the original buffer (including its cursor
                    // positions) for abort and stage both generations in delivery order.
                    let mut messages = world.resource_mut::<Messages<M>>();
                    let original = std::mem::take(&mut *messages);
                    let previous = original.len() - original.iter_current_update_messages().len();
                    if previous != 0 {
                        messages.write_batch(
                            original
                                .get_cursor()
                                .read(&original)
                                .take(previous)
                                .cloned(),
                        );
                        messages.update();
                    }
                    messages.write_batch(original.iter_current_update_messages().cloned());
                    Box::new(move |world| world.insert_resource(original))
                },
                decode: |world, b| {
                    let (m, rest) = postcard::take_from_bytes::<M>(b)?;
                    if !rest.is_empty() {
                        return Err(NetError::Malformed("trailing fixed message"));
                    }
                    world
                        .get_resource::<Messages<M>>()
                        .ok_or_else(unregistered::<M>)?;
                    Ok(Box::new(move |w| {
                        w.resource_mut::<Messages<M>>().write(m);
                    }))
                },
            },
        );
        Ok(())
    }
    pub fn queue_fixed_message<M: Message + serde::Serialize>(
        &mut self,
        message: M,
    ) -> Result<(), NetError> {
        let (&type_tag, _) = self
            .codecs
            .iter()
            .find(|(_, codec)| codec.id == TypeId::of::<M>())
            .ok_or_else(unregistered::<M>)?;
        if !self.runner.app().world().contains_resource::<Messages<M>>() {
            return Err(unregistered::<M>());
        }
        let payload = postcard::to_stdvec(&message)?;
        if self.pending.len() >= crate::input::MAX_QUANTIZED_HOST_MESSAGES
            || payload.len() > crate::input::MAX_QUANTIZED_HOST_MESSAGE_BYTES
        {
            return Err(NetError::InvalidConfig("host message capacity"));
        }
        self.pending
            .push(QuantizedHostMessage { type_tag, payload });
        Ok(())
    }
    /// Advance without a session or an effect journal, e.g. during checkpoint catch-up.
    pub fn step_standalone(&mut self, frame: BeforeFrame, inputs: &[I]) -> Result<(), NetError> {
        self.step_internal(frame, inputs, None)
    }
    fn step_internal(
        &mut self,
        frame: BeforeFrame,
        inputs: &[I],
        mut context: Option<&mut StepContext<'_, NaraEffect>>,
    ) -> Result<(), NetError> {
        if self.tick()? != frame {
            return Err(NetError::InvalidConfig("unexpected simulation frame"));
        }
        if !self.runner.app().fixed_tick_admitted() {
            return Err(NetError::FixedTickBlocked);
        }
        let tick = before_frame_nara_tick(frame)?;
        let mut seats = BTreeMap::new();

        for (player, i) in inputs.iter().enumerate() {
            let mut actions = i
                .to_recorded_actions()
                .inspect_err(|_| self.input_conflict = self.arena)?;
            if self.arena
                && let Err(e) = crate::input::validate_arena_actions(&actions, player, inputs.len())
            {
                self.input_conflict = true;
                return Err(e);
            }
            let clear = i.replay_buffer_clear().unwrap_or(false);
            if clear && !self.arena && actions.buffer_discards().is_empty() {
                return Err(NetError::InvalidConfig(
                    "reset requires explicit seat ownership",
                ));
            }
            if clear && self.arena {
                let seat = InputSeatId::new(
                    u32::try_from(player).map_err(|_| NetError::InvalidConfig("invalid seat"))?,
                );
                let mut discards = actions.buffer_discards().to_vec();
                if let Err(index) = discards.binary_search(&seat) {
                    discards.insert(index, seat);
                }
                actions = actions.with_buffer_discards(discards)?;
            }
            for (seat, a) in actions.split_by_seat() {
                if seats.insert(seat, a).is_some() {
                    self.input_conflict = self.arena;
                    return Err(NetError::InvalidConfig("overlapping player seats"));
                }
            }
        }
        let actions = RecordedActions::merge_seats(seats)
            .inspect_err(|_| self.input_conflict = self.arena)?;
        let w = self.runner.app().world();
        let mut writes = Vec::new();
        let mut buffers = BTreeMap::new();
        for msg in inputs.iter().flat_map(NetworkInput::host_messages) {
            let codec = self
                .codecs
                .get(&msg.type_tag)
                .ok_or(NetError::Malformed("unknown host message tag"))?;
            buffers.insert(msg.type_tag, codec.stage_buffer);
            writes.push((codec.decode)(w, &msg.payload)?);
        }
        let result = self
            .runner
            .step_with_inputs(self.dt, actions, false, |world| {
                world.insert_resource(StagedEffects::default());
                let restore: Vec<_> = buffers.into_values().map(|stage| stage(world)).collect();
                for write in writes {
                    write(world);
                }
                move |world: &mut World| {
                    for rollback in restore {
                        rollback(world);
                    }
                }
            });
        // Discard scratch even when a system or the post-step resource check fails.
        let staged = std::mem::take(
            &mut *self
                .runner
                .app_mut()
                .world_mut()?
                .get_resource_mut::<StagedEffects>()
                .ok_or(NetError::InvalidConfig("missing staged effects"))?,
        );
        let outcome = result?;
        if staged.failed {
            return Err(NetError::InvalidConfig("invalid staged effect"));
        }
        if let Some(context) = &mut context {
            let mut order = 0u32;
            let exit_key = EntityKey::try_from_raw(u64::MAX, u32::MAX).expect("nonzero key");
            for (key, entries) in staged.entries {
                if key == exit_key {
                    return Err(NetError::InvalidConfig("reserved effect key"));
                }
                for (ordinal, (source, payload)) in entries.into_iter().enumerate() {
                    context.emit(
                        key,
                        u16::try_from(ordinal)
                            .map_err(|_| NetError::InvalidConfig("effect ordinal overflow"))?,
                        NaraEffect {
                            source,
                            payload,
                            settled_nara_tick: tick,
                            ordinal: order,
                        },
                    );
                    order = order
                        .checked_add(1)
                        .ok_or(NetError::InvalidConfig("effect order overflow"))?;
                }
            }
            if outcome.exit.is_some() {
                context.emit(exit_key, 0, NaraEffect::exit(outcome)?)
            }
        }
        if let Some(capture) = &mut self.step_capture
            && capture.before.is_some()
        {
            let tick = StepTick {
                completed_tick: frame.after_step(),
                nara_tick: tick,
                restore_generation: self.generation,
                pass: context.map_or(SimulationPass::Live, |context| context.pass()),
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
        Ok(())
    }
}
fn unregistered<M>() -> NetError {
    NetError::UnregisteredHostFixedMessage {
        message: type_name::<M>(),
    }
}
impl NaraSimulation<QuantizedInputFrame> {
    /// Freeze the first live sample for this boundary, including all seats, across retries.
    pub fn sample_local(
        &mut self,
        delay: u8,
        seats: &[InputSeatId],
    ) -> Result<QuantizedInputFrame, NetError> {
        let frame = self.tick()?;
        if self.sample.as_ref().is_none_or(|s| s.frame != frame) {
            self.sample = Some(Sample {
                frame,
                frozen: Default::default(),
                live: Some(self.runner.capture_live_input(self.dt)?),
                reset: self.runner.reset_sequence(),
            });
        }
        let sample = self.sample.as_mut().expect("captured");
        let mut seats = seats.to_vec();
        seats.sort_unstable();
        let key = (
            frame
                .checked_add(delay.into())
                .ok_or(NetError::TimelineOverflow("local delay"))?,
            seats,
        );
        if let Some(input) = sample.frozen.get(&key) {
            return Ok(input.clone());
        }
        if sample.live.is_none() {
            sample.live = Some(self.runner.capture_live_input(self.dt)?);
        }
        let live = sample.live.as_ref().expect("captured live input");
        let actions =
            RecordedActions::merge_seats(key.1.iter().map(|&seat| (seat, live.for_seat(seat))))?;
        self.freeze_local(key, actions)
    }
    /// Freeze explicit actions at zero delay, using the primary seat for an empty frame.
    pub fn local_frame(
        &mut self,
        actions: RecordedActions,
    ) -> Result<QuantizedInputFrame, NetError> {
        let frame = self.tick()?;
        let mut seats = actions.seats().collect::<Vec<_>>();
        seats.sort_unstable();
        seats.dedup();
        if seats.is_empty() {
            seats.push(InputSeatId::PRIMARY);
        }
        if self.sample.as_ref().is_none_or(|s| s.frame != frame) {
            self.sample = Some(Sample {
                frame,
                live: None,
                reset: self.runner.reset_sequence(),
                frozen: Default::default(),
            });
        }
        self.freeze_local((frame, seats), actions)
    }
    fn freeze_local(
        &mut self,
        key: (BeforeFrame, Vec<InputSeatId>),
        actions: RecordedActions,
    ) -> Result<QuantizedInputFrame, NetError> {
        let sample = self.sample.as_mut().expect("captured");
        if let Some(input) = sample.frozen.get(&key) {
            return Ok(input.clone());
        }
        if sample.frozen.len() >= nara_input::MAX_SEAT_ACTION_MAPS {
            return Err(NetError::InvalidConfig("too many local seat bundles"));
        }
        let clear = sample.reset.is_some() && !key.1.is_empty();
        let actions = if clear {
            actions.with_buffer_discards(key.1.iter().copied())?
        } else {
            actions
        };
        let mut input =
            QuantizedInputFrame::from_recorded_actions(&actions, clear, self.pending.clone())?;
        if !input.host_messages.is_empty() {
            // Each freeze identifies one queue prefix even if the same bytes are queued
            // again at the same frame, target and seat after confirmation.
            input.receipt = Some(crate::input::LocalMessageReceipt(std::sync::Arc::new(())));
        }
        sample.frozen.insert(key, input.clone());
        Ok(input)
    }
}
impl<I: NetworkInput> NaraSimulation<I> {
    /// Call only once the containing forward transaction has succeeded. For hosts
    /// with multiple frozen bundles use commit_local_at to disambiguate the target.
    pub fn commit_local(&mut self, input: &I) -> Result<(), NetError> {
        let mut keys = self
            .sample
            .iter()
            .flat_map(|s| s.frozen.iter())
            .filter(|(_, value)| input.same_local_sample(value));
        let key = keys
            .next()
            .and_then(|((frame, seats), _)| seats.first().map(|seat| (*seat, *frame)));
        if (input.replay_buffer_clear().unwrap_or(false) || !input.host_messages().is_empty())
            && keys.next().is_some()
        {
            return Err(NetError::InvalidConfig("ambiguous local submission"));
        }
        self.finish_local(input, key)
    }
    pub fn commit_local_at(
        &mut self,
        input: &I,
        seat: InputSeatId,
        target: BeforeFrame,
    ) -> Result<(), NetError> {
        self.finish_local(input, Some((seat, target)))
    }
    fn finish_local(
        &mut self,
        input: &I,
        key: Option<(InputSeatId, BeforeFrame)>,
    ) -> Result<(), NetError> {
        let reset = input.replay_buffer_clear().unwrap_or(false);
        let messages = input.host_messages();
        if reset || !messages.is_empty() {
            let (seat, target) = key.ok_or(NetError::InvalidConfig("missing local target"))?;
            let sample = self
                .sample
                .as_ref()
                .ok_or(NetError::InvalidConfig("missing frozen input"))?;
            let frame = self.tick()?;
            let frozen = sample.frozen.iter().any(|((at, seats), value)| {
                *at == target && seats.contains(&seat) && input.same_local_sample(value)
            });
            // A host may confirm immediately or after the containing step commits.
            if !(frame == sample.frame || Some(frame) == sample.frame.checked_add(1))
                || !frozen
                || !self.pending.starts_with(messages)
            {
                return Err(NetError::InvalidConfig("local submission mismatch"));
            }
            if reset {
                let sequence = sample
                    .reset
                    .ok_or(NetError::InvalidConfig("missing reset sequence"))?;
                self.runner.acknowledge_reset(sequence)?;
            }
            self.pending.drain(..messages.len());
        }
        self.sample = None;
        Ok(())
    }
}
impl<I: NetworkInput> RollbackBackend for NaraSimulation<I> {
    type Error = NetError;
    type Effect = NaraEffect;
    type Snapshot = NaraSnapshot;
    type Input = I;
    fn tick(&self) -> Result<BeforeFrame, NetError> {
        if self.is_tainted() {
            return Err(nara_app::FixedCheckpointError::TaintedWorld.into());
        }
        Ok(BeforeFrame(self.runner.tick()?))
    }
    fn capture(&mut self, slot: &mut Option<NaraSnapshot>) -> Result<(), NetError> {
        let next = self.runner.capture_checkpoint()?;
        self.recycle_slot(slot);
        *slot = Some(next);
        Ok(())
    }
    fn restore(&mut self, s: &NaraSnapshot) -> Result<(), NetError> {
        if let Some(old) = &mut self.retiring
            && std::sync::Arc::ptr_eq(&old.runner.owner, &s.owner)
        {
            old.runner.restore_checkpoint(s)?;
            std::mem::swap(&mut self.runner, &mut old.runner);
            std::mem::swap(
                &mut self.setup.as_mut().expect("portable enabled").state,
                &mut old.state,
            );
            std::mem::swap(&mut self.pending, &mut old.pending);
            std::mem::swap(&mut self.sample, &mut old.sample);
            std::mem::swap(
                &mut self.installed_checkpoint,
                &mut old.installed_checkpoint,
            );
            if let (Some(capture), Some(history)) = (&mut self.step_capture, &mut old.history) {
                std::mem::swap(&mut capture.history, history);
                if capture.history.observer_epoch != capture.observer_epoch {
                    capture.history.unread.clear();
                    capture.history.observer_epoch = capture.observer_epoch;
                }
            }
        } else {
            self.runner.restore_checkpoint(s)?;
        }
        self.generation = self.generation.saturating_add(1);
        let restored_frame = BeforeFrame(self.runner.tick()?);
        if let Some(capture) = &mut self.step_capture {
            if capture.before.is_some() {
                capture.restored(restored_frame);
            } else {
                capture.history.rewrite_from(restored_frame);
            }
        }
        Ok(())
    }
    fn recycle_slot(&mut self, slot: &mut Option<NaraSnapshot>) {
        if let Some(s) = slot.take() {
            if let Some(old) = &mut self.retiring
                && std::sync::Arc::ptr_eq(&old.runner.owner, &s.owner)
            {
                old.runner.recycle_checkpoint(s)
            } else {
                self.runner.recycle_checkpoint(s)
            }
        }
        self.release_retired();
    }
    fn step(
        &mut self,
        frame: BeforeFrame,
        inputs: &[I],
        context: &mut StepContext<'_, NaraEffect>,
    ) -> Result<(), NetError> {
        self.step_internal(frame, inputs, Some(context))
    }
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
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
}

impl<I: NetworkInput> crate::rooms::ArenaBackend for NaraSimulation<I> {
    fn register_host(
        &mut self,
        manifest: &crate::schema::HostManifest,
        settlement: &mut crate::rooms::SettlementCoordinator,
    ) -> Result<(), NetError> {
        self.validate_manifest(manifest)?;
        if self.is_tainted() {
            return Err(nara_app::FixedCheckpointError::TaintedWorld.into());
        }
        self.runner.require_coverage(false)?;
        let tick = self.tick()?;
        if let Some(setup) = &mut self.setup {
            setup.manifest.verify_compatible(manifest)?;
            setup.state.anchor.basis = reelback_core::ChecksumBasis::new(manifest.seed, tick);
        }
        self.arena = manifest.mode == crate::schema::NetMode::Arena;
        for h in std::mem::take(&mut self.runner.hooks).into_values() {
            settlement.register(h)?
        }
        Ok(())
    }
    fn validate_input(i: &I, player: usize, players: usize) -> Result<(), NetError> {
        i.validate_arena_input(player, players)
    }
    fn needs_resync(&self) -> bool {
        self.input_conflict
    }
    fn checkpoint_tainted(&self) -> bool {
        self.is_tainted()
    }
    fn local_committed_at(
        &mut self,
        input: &I,
        seat: usize,
        target: BeforeFrame,
    ) -> Result<(), NetError> {
        self.commit_local_at(input, InputSeatId::new(seat as u32), target)
    }
    fn local_committed(&mut self, input: &I) -> Result<(), NetError> {
        self.commit_local(input)
    }
    fn begin_step_capture(&mut self, basis: ChecksumBasis, frame: BeforeFrame) -> bool {
        self.begin_step_capture(basis, frame)
    }
    fn finish_step_capture(
        &mut self,
        after: BeforeFrame,
        replayed: u64,
        settled: Option<CompletedTick>,
    ) {
        self.finish_step_capture(after, replayed, settled);
    }
    fn update_step_settlement(&mut self, through: Option<CompletedTick>) {
        if let Some(recorder) = self
            .step_capture
            .as_mut()
            .and_then(|capture| capture.history.forensics.as_mut())
        {
            recorder.settle(through);
        }
    }
}
impl<D: reelback_core::TransportDriver, P: reelback_core::InputPredictor<QuantizedInputFrame>>
    crate::rooms::ArenaHost<NaraSimulation<QuantizedInputFrame>, QuantizedInputFrame, D, P>
{
    /// Poll live devices once per fixed boundary. Reelback may freeze a sent sample
    /// during a wait or failed advance, in which case retries must use that exact input.
    pub fn advance_live(
        &mut self,
        seats: &[InputSeatId],
        now: reelback_core::Timestamp,
    ) -> Result<reelback_core::AdvanceOutcome, NetError> {
        let s = self.session();
        let before = s.current_frame();
        let delay = s.input_delay();
        let target = before
            .checked_add(delay.into())
            .ok_or(NetError::TimelineOverflow("local delay"))?;
        let input = match s.local_input(target) {
            Some(f) => f.clone(),
            None => self
                .simulation_mut()
                .ok_or(NetError::InvalidConfig("arena unavailable"))?
                .sample_local(delay, seats)?,
        };
        self.advance(input, now)
    }
}
impl<I: NetworkInput, D: reelback_core::TransportDriver, P: reelback_core::InputPredictor<I>>
    crate::rooms::ArenaHost<NaraSimulation<I>, I, D, P>
{
    pub fn settle_confirmed(
        &mut self,
        publish: impl FnMut(&[NaraEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        let sim = self
            .simulation_mut()
            .ok_or(NetError::InvalidConfig("arena unavailable"))?;
        let generation = sim.restore_generation();

        self.settle(generation, |s| Ok(s.runner.app_mut().world_mut()?), publish)
    }
}
