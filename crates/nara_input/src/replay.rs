//! Fixed-tick action capture and deterministic replay validation.

use std::{ops::Deref, time::Duration};

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World, bevy_ecs::error::BevyError};

use crate::{
    ActionContext, ActionEdge, ActionId, ActionState, ActionValue, INPUT_PLUGIN_ID, InputSeatId,
};

/// The resolved actions for this fixed step. Simulation systems can read it in place of
/// `ActionState`. Live input and UI remain available through their normal resources.
#[derive(Debug, Default, Resource)]
pub struct FixedInput(ActionState);

impl Deref for FixedInput {
    type Target = ActionState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct RecordedActions {
    pub(crate) held: Vec<(InputSeatId, ActionId, ActionContext, ActionValue)>,
    pub(crate) edges: Vec<ActionEdge>,
}

/// A captured fixed tick with its simulation checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RecordedTick {
    pub tick: u64,
    pub delta: Duration,
    pub digest: [u8; 32],
    actions: RecordedActions,
}

/// The input and digest sequence for one contiguous stretch of fixed simulation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayLog(Vec<RecordedTick>);

impl ReplayLog {
    #[must_use]
    pub fn ticks(&self) -> &[RecordedTick] {
        &self.0
    }
}

/// Computes a deterministic hash of the game's authoritative fixed simulation state. Include
/// gameplay resources that affect future ticks and order entity data by stable game identity.
pub type SimulationDigest = fn(&World) -> [u8; 32];

/// Switches between live fixed input, recording, and playback. A game supplies its own digest
/// function and recreates the initial world state before replaying a recorded sequence.
#[derive(Default, Resource)]
pub struct FixedInputReplay {
    mode: Mode,
    error: Option<ReplayError>,
}

#[derive(Default)]
enum Mode {
    #[default]
    Live,
    Recording {
        log: ReplayLog,
        digest: SimulationDigest,
    },
    Playing {
        log: ReplayLog,
        digest: SimulationDigest,
        cursor: usize,
    },
}

impl FixedInputReplay {
    pub fn start_recording(&mut self, digest: SimulationDigest) {
        self.mode = Mode::Recording {
            log: ReplayLog::default(),
            digest,
        };
        self.error = None;
    }

    pub fn finish_recording(&mut self) -> Option<ReplayLog> {
        let Mode::Recording { log, .. } = &mut self.mode else {
            return None;
        };
        let log = std::mem::take(log);
        self.mode = Mode::Live;
        Some(log)
    }

    pub fn start_playback(
        &mut self,
        log: ReplayLog,
        digest: SimulationDigest,
    ) -> Result<(), ReplayError> {
        if log.0.is_empty()
            || log.0.iter().any(|tick| tick.delta.is_zero())
            || log
                .0
                .windows(2)
                .any(|pair| pair[0].tick.checked_add(1) != Some(pair[1].tick))
        {
            return Err(ReplayError::InvalidLog);
        }
        self.mode = Mode::Playing {
            log,
            digest,
            cursor: 0,
        };
        self.error = None;
        Ok(())
    }

    /// Returns `(verified, total)` for a playback session. Stop the app or return to live mode
    /// when all ticks have been verified. Further fixed steps otherwise report exhaustion.
    #[must_use]
    pub fn playback_progress(&self) -> Option<(usize, usize)> {
        let Mode::Playing { log, cursor, .. } = &self.mode else {
            return None;
        };
        Some((*cursor, log.0.len()))
    }

    pub fn stop(&mut self) {
        self.mode = Mode::Live;
        self.error = None;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayError {
    #[error("a replay log must contain contiguous ticks with positive deltas")]
    InvalidLog,
    #[error("fixed input replay ran past the end of its log at tick {tick}")]
    Exhausted { tick: u64 },
    #[error(
        "fixed input replay expected tick {expected} at {expected_delta:?}, got {tick} at {delta:?}"
    )]
    TimeMismatch {
        expected: u64,
        expected_delta: Duration,
        tick: u64,
        delta: Duration,
    },
    #[error("fixed input replay diverged at tick {tick}: expected {expected:x?}, got {actual:x?}")]
    Diverged {
        tick: u64,
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

/// Captures input before fixed gameplay and checks simulation digests after finalization.
#[derive(Debug, Default)]
pub struct FixedInputReplayPlugin;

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
    live: Res<ActionState>,
    mut replay: ResMut<FixedInputReplay>,
    mut input: ResMut<FixedInput>,
) -> Result<(), BevyError> {
    let Mode::Playing { log, cursor, .. } = &replay.mode else {
        input.0.load_recorded(&live.recorded());
        return Ok(());
    };
    let tick = time.tick();
    let delta = time.delta();
    let Some(entry) = log.0.get(*cursor) else {
        return Err(replay.fail(ReplayError::Exhausted { tick }));
    };
    if entry.tick != tick || entry.delta != delta {
        let error = ReplayError::TimeMismatch {
            expected: entry.tick,
            expected_delta: entry.delta,
            tick,
            delta,
        };
        return Err(replay.fail(error));
    }
    input.0.load_recorded(&entry.actions);
    Ok(())
}

fn verify(world: &mut World) -> Result<(), BevyError> {
    let digest = match world.resource::<FixedInputReplay>().mode {
        Mode::Recording { digest, .. } | Mode::Playing { digest, .. } => digest,
        Mode::Live => return Ok(()),
    };
    let actual = digest(world);
    let time = *world.resource::<FixedTime>();
    world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
        match &mut replay.mode {
            Mode::Recording { log, .. } => log.0.push(RecordedTick {
                tick: time.tick(),
                delta: time.delta(),
                digest: actual,
                actions: world.resource::<FixedInput>().0.recorded(),
            }),
            Mode::Playing { log, cursor, .. } => {
                let Some(entry) = log
                    .0
                    .get(*cursor)
                    .filter(|entry| entry.tick == time.tick() && entry.delta == time.delta())
                else {
                    return Ok(());
                };
                if entry.digest != actual {
                    let error = ReplayError::Diverged {
                        tick: time.tick(),
                        expected: entry.digest,
                        actual,
                    };
                    return Err(replay.fail(error));
                }
                *cursor += 1;
            }
            Mode::Live => {}
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use crate::{
        ActionBinding, ActionMap, ActionMaps, ButtonTransitionPhase, InputEdge, InputEdgeKind,
        InputPlugin, KeyCode,
    };

    use super::*;

    #[derive(Default, Resource)]
    struct Score(u32);

    fn digest(world: &World) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&world.resource::<Score>().0.to_le_bytes());
        bytes
    }

    fn fixture() -> App {
        let mut app = App::new();
        app.add_plugins((InputPlugin, FixedInputReplayPlugin))
            .unwrap();
        app.init_resource::<Score>().unwrap();
        app.insert_resource(ActionMaps::new(
            ActionMap::from_bindings([ActionBinding::key(
                ActionId::new("fire").unwrap(),
                KeyCode::Space,
            )])
            .unwrap(),
        ))
        .unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|input: Res<FixedInput>, mut score: ResMut<Score>| {
                score.0 += u32::from(input.button("fire"));
                score.0 += u32::from(input.just_pressed("fire")) * 10;
            })
            .in_set(FixedUpdateSet::Simulate),
        )
        .unwrap();
        app
    }

    fn edit(app: &mut App) -> nara_ecs::Mut<'_, FixedInputReplay> {
        app.world_mut().unwrap().resource_mut::<FixedInputReplay>()
    }

    #[test]
    fn fixed_replay_reproduces_held_actions_edges_and_checksums() {
        let tick = Duration::from_millis(16);
        let mut recorder = fixture();
        edit(&mut recorder).start_recording(digest);
        for phase in [
            Some(ButtonTransitionPhase::Pressed),
            None,
            Some(ButtonTransitionPhase::Released),
        ] {
            if let Some(phase) = phase {
                recorder
                    .world_mut()
                    .unwrap()
                    .write_message(InputEdge::primary(InputEdgeKind::Key {
                        key: KeyCode::Space,
                        phase,
                    }));
            }
            recorder.step_fixed(tick).unwrap();
        }
        assert_eq!(recorder.world().resource::<Score>().0, 12);
        let log = edit(&mut recorder).finish_recording().unwrap();
        assert_eq!(log.ticks().len(), 3);
        #[cfg(feature = "serde")]
        let log: ReplayLog = serde_json::from_str(&serde_json::to_string(&log).unwrap()).unwrap();

        let mut playback = fixture();
        edit(&mut playback)
            .start_playback(log.clone(), digest)
            .unwrap();
        for _ in 0..3 {
            playback.step_fixed(tick).unwrap();
        }
        assert_eq!(playback.world().resource::<Score>().0, 12);
        assert_eq!(
            playback
                .world()
                .resource::<FixedInputReplay>()
                .playback_progress(),
            Some((3, 3))
        );

        let mut different = fixture();
        different.insert_resource(Score(1)).unwrap();
        edit(&mut different).start_playback(log, digest).unwrap();
        assert!(different.step_fixed(tick).is_err());
        assert!(matches!(
            different.world().resource::<FixedInputReplay>().error(),
            Some(ReplayError::Diverged { tick: 1, .. })
        ));
    }
}
