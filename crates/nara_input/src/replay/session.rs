use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, FrameCleanup, FrameCleanupSet, Plugin,
    PluginCategory, PluginDeclaration, PluginError, PluginId, RuntimeFrameStatus,
};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, World, error::BevyError};

use crate::{ActionBuffer, ActionState, INPUT_PLUGIN_ID, fixed::PublishedInput};

use super::{
    FixedActionState, FixedInputReplay, FixedInputReplayPlugin, Mode, RecordedActions,
    RecordedTick, ReplayEmptyFrame, ReplayError, ReplayLog, ReplayMetadata, ReplayMetadataError,
    SimulationObserver, comparison::bit_exact_difference,
};

impl FixedInputReplay {
    pub(crate) fn accepts_live_input(&self) -> bool {
        matches!(self.mode, Mode::Live | Mode::Recording { .. })
    }

    /// Start from a post-clear checkpoint. Replay log v1 records seat discards but
    /// does not encode a session boundary's global buffer clear.
    pub fn start_recording(&mut self, observe: SimulationObserver) {
        self.begin_recording(observe, ReplayLog::default());
    }

    /// As with [Self::start_recording], start only from a post-clear checkpoint.
    pub fn start_recording_with_metadata(
        &mut self,
        observe: SimulationObserver,
        metadata: ReplayMetadata,
    ) -> Result<(), ReplayMetadataError> {
        self.begin_recording(observe, ReplayLog::default().with_metadata(metadata)?);
        Ok(())
    }

    fn begin_recording(&mut self, observe: SimulationObserver, log: ReplayLog) {
        self.mode = Mode::Recording {
            log,
            observe,
            empty_frames: Default::default(),
        };
        self.error = None;
        self.causal_divergence = None;
    }

    pub fn finish_recording(&mut self) -> Option<ReplayLog> {
        let Mode::Recording { log, .. } = &mut self.mode else {
            return None;
        };
        let log = std::mem::take(log);
        self.mode = Mode::Live;
        Some(log)
    }

    /// Validates the log before replacing the current replay session. The caller drives frame
    /// boundaries and this session verifies the fixed clock and observations. Use
    /// [`super::run_app_replay`] to reproduce the recorded frame grouping and validate an
    /// in-frame checkpoint before switching modes.
    pub fn start_playback(
        &mut self,
        log: ReplayLog,
        observe: SimulationObserver,
    ) -> Result<(), ReplayError> {
        log.validate()?;
        self.mode = Mode::Playing {
            log,
            observe,
            cursor: 0,
        };
        self.error = None;
        self.causal_divergence = None;
        Ok(())
    }

    /// Returns `(verified, total)` for a playback session. Stop the app or return to live mode
    /// when all ticks have been verified. Further fixed steps otherwise report exhaustion.
    #[must_use]
    pub fn playback_progress(&self) -> Option<(usize, usize)> {
        let (Mode::Playing { log, cursor, .. } | Mode::Reproducing { log, cursor, .. }) =
            &self.mode
        else {
            return None;
        };
        Some((*cursor, log.ticks.len()))
    }

    /// Returns to live mode and immediately clears the supplied fixed input snapshot.
    /// Pass the [`FixedActionState`] resource from the same world as this replay resource.
    pub fn stop(&mut self, input: &mut FixedActionState) {
        self.return_to_live();
        *input = FixedActionState::default();
    }

    fn return_to_live(&mut self) -> Mode {
        let previous = std::mem::take(&mut self.mode);
        if matches!(previous, Mode::Playing { .. } | Mode::Reproducing { .. }) {
            self.reset_sequence = self.reset_sequence.wrapping_add(1);
            self.clear_buffer = true;
            self.published = None;
        }
        self.error = None;
        self.causal_divergence = None;
        previous
    }

    pub(super) fn finish_reproduction(
        world: &mut World,
    ) -> Option<(ReplayLog, usize, Option<ReplayError>)> {
        world
            .try_resource_scope(|world, mut replay: nara_ecs::Mut<Self>| {
                let error = replay.error;
                let previous = replay.return_to_live();
                if let Some(mut input) = world.get_resource_mut::<FixedActionState>() {
                    *input = FixedActionState::default();
                }
                if let Some(mut buffer) = world.get_resource_mut::<ActionBuffer>()
                    && replay.buffer_clear_pending()
                {
                    buffer.clear();
                }
                let Mode::Reproducing { log, cursor, .. } = previous else {
                    return None;
                };
                Some((log, cursor, error))
            })
            .flatten()
    }

    /// Whether the next new fixed tick will clear presses left by playback.
    pub const fn buffer_clear_pending(&self) -> bool {
        self.clear_buffer
    }

    /// Host-local identity frozen alongside a submitted network input. Never replayed.
    pub fn pending_reset_sequence(&self) -> Option<u64> {
        self.clear_buffer.then_some(self.reset_sequence)
    }

    /// A successful delayed submission acknowledges only the stop it sampled.
    pub fn acknowledge_submitted_reset(&mut self, sequence: u64) {
        if self.reset_sequence == sequence {
            self.clear_buffer = false;
        }
    }

    pub(crate) fn publish_input(&mut self, input: PublishedInput) {
        self.published = Some(input);
    }

    /// A later stop invalidates the publication and belongs to the next new tick.
    pub(crate) fn commit_live_input(&mut self) {
        if matches!(
            self.published,
            Some(
                PublishedInput::Live { clear: true } | PublishedInput::LiveOverride { clear: true }
            )
        ) {
            self.clear_buffer = false;
        }
    }

    /// Explicit acknowledgement by a rollback host after its entire forward transaction
    /// commits. The host supplies the clear in its frozen input and owns this decision.
    /// Resimulation alone never acknowledges a pending live request.
    pub fn commit_buffer_clear(&mut self) {
        if self.published.is_some_and(PublishedInput::clear) {
            self.clear_buffer = false;
        }
    }

    #[must_use]
    pub const fn error(&self) -> Option<ReplayError> {
        self.error
    }

    fn fail(&mut self, error: ReplayError) -> BevyError {
        self.error = Some(error);
        BevyError::error(error)
    }

    pub(crate) fn capture_tick(
        &mut self,
        time: &FixedTime,
        live: &mut ActionState,
        input: &mut FixedActionState,
    ) -> Result<(), BevyError> {
        let (Mode::Playing { log, cursor, .. } | Mode::Reproducing { log, cursor, .. }) =
            &self.mode
        else {
            return input.capture_live(live, time.tick()).map_err(|error| {
                self.fail(ReplayError::PendingInputLimitExceeded { tick: error.0 })
            });
        };
        live.track_fixed_input(false);
        if let Some(error) = self.error {
            return Err(BevyError::error(error));
        }
        let tick = time.tick();
        let Some(entry) = log.ticks.get(*cursor) else {
            return Err(self.fail(ReplayError::Exhausted { tick }));
        };
        if let Err(error) = entry.check_clock(tick, time.delta()) {
            return Err(self.fail(error));
        }
        input.restore(&entry.actions);
        Ok(())
    }
}

impl Plugin for FixedInputReplayPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.input.replay"), PluginCategory::Input)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic)
                .requires_plugins(&[INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<FixedInputReplay>()?
            .add_systems(
                CoreStage::FixedUpdate,
                verify.after(FixedUpdateSet::Finalize),
            )?
            .add_systems(
                FrameCleanup,
                record_empty_frame.in_set(FrameCleanupSet::Prepare),
            )?;
        Ok(())
    }
}

fn record_empty_frame(
    status: Res<RuntimeFrameStatus>,
    mut replay: ResMut<FixedInputReplay>,
) -> Result<(), BevyError> {
    if status.fixed_steps != 0 || replay.error.is_some() {
        return Ok(());
    }
    let (Mode::Recording { empty_frames, .. } | Mode::Reproducing { empty_frames, .. }) =
        &mut replay.mode
    else {
        return Ok(());
    };
    if empty_frames.total == ReplayLog::MAX_EMPTY_FRAMES {
        return Err(replay.fail(ReplayError::RecordingLimitExceeded {
            tick: status.fixed_tick.saturating_add(1),
        }));
    }
    empty_frames.total += 1;
    empty_frames.preceding.push(if status.simulation_paused {
        ReplayEmptyFrame::Paused
    } else {
        ReplayEmptyFrame::Active
    });
    Ok(())
}

fn verify(world: &mut World) -> Result<(), BevyError> {
    let replay = world.resource::<FixedInputReplay>();
    if replay.error.is_some() {
        return Ok(());
    }
    let observe = match replay.mode {
        Mode::Recording { observe, .. }
        | Mode::Playing { observe, .. }
        | Mode::Reproducing { observe, .. } => observe,
        Mode::Live => return Ok(()),
    };
    let time = *world.resource::<FixedTime>();
    let tick = time.tick();
    if matches!(
        replay.published,
        Some(PublishedInput::LiveOverride { .. } | PublishedInput::HistoricalOverride { .. })
    ) {
        return Ok(());
    }
    let actual = observe(world).map_err(|source| ReplayError::InvalidSample { tick, source });
    world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
        let actual = actual.map_err(|error| replay.fail(error))?;
        if !matches!(replay.mode, Mode::Recording { .. })
            && let Some(sample) = &actual.sample
        {
            sample
                .validate()
                .map_err(|source| replay.fail(ReplayError::InvalidSample { tick, source }))?;
        }
        match &mut replay.mode {
            Mode::Recording {
                log, empty_frames, ..
            } => {
                let actions = world.resource::<FixedActionState>().snapshot();
                log.push_tick_in_frame(
                    tick,
                    time.delta(),
                    actions,
                    actual,
                    time.steps_this_frame() > 1,
                    std::mem::take(&mut empty_frames.preceding),
                )
                .map_err(|error| replay.fail(error))?;
            }
            Mode::Playing { log, cursor, .. } => {
                let Some(entry) = log.ticks.get(*cursor) else {
                    return Ok(());
                };
                let output = RecordedTick {
                    tick,
                    delta: time.delta(),
                    digest: actual.digest,
                    sample: actual.sample,
                    actions: RecordedActions::default(),
                    same_frame_continuation: time.steps_this_frame() > 1,
                    preceding_empty_frames: Vec::new(),
                };
                if let Some(difference) = bit_exact_difference(entry, &output) {
                    let error = if entry.digest != output.digest {
                        ReplayError::Diverged {
                            tick,
                            expected: entry.digest,
                            actual: output.digest,
                        }
                    } else {
                        replay.causal_divergence = Some(Box::new(difference));
                        ReplayError::CausalMismatch { tick }
                    };
                    return Err(replay.fail(error));
                }
                *cursor += 1;
            }
            Mode::Reproducing {
                log,
                cursor,
                empty_frames,
                ..
            } => {
                let Some(entry) = log.ticks.get_mut(*cursor) else {
                    return Ok(());
                };
                entry.digest = actual.digest;
                entry.sample = actual.sample;
                entry.same_frame_continuation = time.steps_this_frame() > 1;
                entry.preceding_empty_frames = std::mem::take(&mut empty_frames.preceding);
                *cursor += 1;
            }
            Mode::Live => {}
        }
        Ok(())
    })
}
