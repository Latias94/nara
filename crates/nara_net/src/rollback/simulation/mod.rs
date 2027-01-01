//! Reelback owns the input queues, snapshot ring, replay plan and effect journal.
mod capture;
mod effects;
mod local_input;
mod messages;
use super::{NaraEffect, NaraSnapshot, PortableSetup, RollbackWorldRunner};
use crate::{
    NetError,
    input::{NetworkInput, QuantizedHostMessage, QuantizedInputFrame},
    timeline::before_frame_nara_tick,
};
use capture::{CaptureHistory, StepCapture};
pub use capture::{StepObservation, StepTick};
pub use effects::StagedEffects;
use local_input::Sample;
pub(super) use messages::MessageCodec;
use nara_input::{InputSeatId, RecordedActions};
use reelback_core::{
    BeforeFrame, ChecksumBasis, CompletedTick, RollbackBackend, SimulationPass, StepContext,
};
use std::{collections::BTreeMap, marker::PhantomData, time::Duration};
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
        let history = self.replace_history(&state);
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
        let messages = self.prepare_messages(inputs)?;
        let result = self.runner.step_with_inputs(
            self.dt,
            actions,
            false,
            |world| messages.preflight(world),
            |world| {
                world.insert_resource(StagedEffects::default());
                messages.publish(world)
            },
        );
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
        staged.publish(tick, outcome, context.as_deref_mut())?;
        self.record_step(
            frame,
            tick,
            inputs,
            context.map_or(SimulationPass::Live, |c| c.pass()),
        );
        Ok(())
    }
    pub(super) fn ensure_mutable_registration(&mut self) -> Result<(), NetError> {
        self.release_retired();
        if self.retiring.is_some() {
            return Err(NetError::InvalidConfig(
                "registration while checkpoints are retained",
            ));
        }
        self.runner.ensure_mutable_registration()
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
                capture.restore_history(history);
            }
        } else {
            self.runner.restore_checkpoint(s)?;
        }
        self.generation = self.generation.saturating_add(1);
        let restored_frame = BeforeFrame(self.runner.tick()?);
        self.capture_restored(restored_frame);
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
        self.capture_digest()
    }
}

impl<I: NetworkInput> crate::rooms::ArenaBackend for NaraSimulation<I> {
    fn register_host(
        &mut self,
        manifest: &crate::schema::HostManifest,
        settlement: &mut crate::rooms::SettlementCoordinator,
    ) -> Result<(), NetError> {
        self.ensure_mutable_registration()?;
        self.validate_manifest(manifest)?;
        if self.is_tainted() {
            return Err(nara_app::FixedCheckpointError::TaintedWorld.into());
        }
        self.runner.require_coverage(false)?;
        let tick = self.tick()?;
        if let Some(setup) = &self.setup {
            setup.manifest.verify_compatible(manifest)?;
        }
        settlement.register_all(&mut self.runner.hooks)?;
        if let Some(setup) = &mut self.setup {
            setup.state.anchor.basis = ChecksumBasis::new(manifest.seed, tick);
        }
        self.arena = manifest.mode == crate::schema::NetMode::Arena;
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
        let seat = u32::try_from(seat).map_err(|_| NetError::InvalidConfig("invalid seat"))?;
        self.commit_local_at(input, InputSeatId::new(seat), target)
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
        self.update_settlement(through);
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
