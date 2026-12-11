use std::ops::Deref;

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_ecs::{
    DetectChangesMut, IntoScheduleConfigs, Res, ResMut, World, bevy_ecs::error::BevyError,
};

use crate::{ActionState, INPUT_PLUGIN_ID};

use super::{
    FixedInput, FixedInputReplay, FixedInputReplayPlugin, Mode, RecordedActions, RecordedTick,
    ReplayError, ReplayLog, ReplayMetadata, ReplayMetadataError, SimulationObserver,
    comparison::bit_exact_difference,
};

impl Deref for FixedInput {
    type Target = ActionState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FixedInputReplay {
    pub(crate) fn accepts_live_input(&self) -> bool {
        matches!(self.mode, Mode::Live | Mode::Recording { .. })
    }

    pub fn start_recording(&mut self, observe: SimulationObserver) {
        self.begin_recording(observe, ReplayLog::default());
    }

    pub fn start_recording_with_metadata(
        &mut self,
        observe: SimulationObserver,
        metadata: ReplayMetadata,
    ) -> Result<(), ReplayMetadataError> {
        self.begin_recording(observe, ReplayLog::default().with_metadata(metadata)?);
        Ok(())
    }

    fn begin_recording(&mut self, observe: SimulationObserver, log: ReplayLog) {
        self.mode = Mode::Recording { log, observe };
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

    /// Validates the log before replacing the current replay session.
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
    /// Pass the [`FixedInput`] resource from the same world as this replay resource.
    pub fn stop(&mut self, input: &mut FixedInput) {
        self.mode = Mode::Live;
        self.error = None;
        self.causal_divergence = None;
        *input = FixedInput::default();
    }

    #[must_use]
    pub const fn error(&self) -> Option<ReplayError> {
        self.error
    }

    fn fail(&mut self, error: ReplayError) -> BevyError {
        self.error = Some(error);
        BevyError::error(error)
    }
}

impl Plugin for FixedInputReplayPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.input.replay"), PluginCategory::Input)
                .requires_plugins(&[INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<FixedInput>()?
            .init_resource::<FixedInputReplay>()?
            .add_systems(
                CoreStage::FixedUpdate,
                capture.before(FixedUpdateSet::Prepare),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                verify.after(FixedUpdateSet::Finalize),
            )?;
        Ok(())
    }
}

fn capture(
    time: Res<FixedTime>,
    mut live: ResMut<ActionState>,
    mut replay: ResMut<FixedInputReplay>,
    mut input: ResMut<FixedInput>,
) -> Result<(), BevyError> {
    let live = live.bypass_change_detection();
    let (Mode::Playing { log, cursor, .. } | Mode::Reproducing { log, cursor, .. }) = &replay.mode
    else {
        let actions = live.take_fixed_input().ok_or_else(|| {
            replay.fail(ReplayError::PendingInputLimitExceeded { tick: time.tick() })
        })?;
        input.0.load_recorded(&actions);
        return Ok(());
    };
    live.track_fixed_input(false);
    if let Some(error) = replay.error {
        return Err(BevyError::error(error));
    }
    let tick = time.tick();
    let delta = time.delta();
    let Some(entry) = log.ticks.get(*cursor) else {
        return Err(replay.fail(ReplayError::Exhausted { tick }));
    };
    if let Err(error) = entry.check_clock(tick, delta) {
        return Err(replay.fail(error));
    }
    input.0.load_recorded(&entry.actions);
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
            Mode::Recording { log, .. } => {
                let actions = world.resource::<FixedInput>().0.recorded();
                let continuation = time.steps_this_frame() > 1 && !log.ticks.is_empty();
                log.push_tick_in_frame(tick, time.delta(), actions, actual, continuation)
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
                    same_frame_continuation: entry.same_frame_continuation,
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
            Mode::Reproducing { log, cursor, .. } => {
                let Some(entry) = log.ticks.get_mut(*cursor) else {
                    return Ok(());
                };
                entry.digest = actual.digest;
                entry.sample = actual.sample;
                *cursor += 1;
            }
            Mode::Live => {}
        }
        Ok(())
    })
}
