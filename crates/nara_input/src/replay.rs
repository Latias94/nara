//! Fixed-tick action capture and deterministic replay validation.

use std::{collections::BTreeSet, ops::Deref, time::Duration};

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World, bevy_ecs::error::BevyError};

use crate::{
    ActionContext, ActionEdge, ActionId, ActionState, ActionValue, INPUT_PLUGIN_ID, InputSeatId,
    MAX_ACTION_BINDINGS, MAX_SEAT_ACTION_MAPS,
};

/// The resolved actions for this fixed step. Simulation systems can read it in place of
/// `ActionState`. Live input and UI remain available through their normal resources.
/// Live action edges are delivered on the first fixed step of a frame.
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

impl RecordedActions {
    fn within_limits(&self) -> bool {
        self.held.len() <= ReplayLog::MAX_HELD_ACTIONS_PER_TICK
            && self.edges.len() <= ReplayLog::MAX_EDGES_PER_TICK
    }

    fn has_unique_held_keys(&self) -> bool {
        let mut keys = BTreeSet::new();
        self.held
            .iter()
            .all(|(seat, action, context, _)| keys.insert((*seat, action, context)))
    }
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
    /// Maximum number of ticks in one recording or playback session.
    pub const MAX_TICKS: usize = 1_000_000;
    /// Maximum number of held action keys in one tick, across all seats and contexts.
    pub const MAX_HELD_ACTIONS_PER_TICK: usize = MAX_ACTION_BINDINGS * MAX_SEAT_ACTION_MAPS;
    /// Maximum number of ordered action edges in one tick.
    pub const MAX_EDGES_PER_TICK: usize = 2 * Self::MAX_HELD_ACTIONS_PER_TICK;

    #[must_use]
    pub fn ticks(&self) -> &[RecordedTick] {
        &self.0
    }

    fn is_valid(&self) -> bool {
        (1..=Self::MAX_TICKS).contains(&self.0.len())
            && self
                .0
                .windows(2)
                .all(|pair| pair[0].tick.checked_add(1) == Some(pair[1].tick))
            && self.0.iter().all(|tick| {
                tick.tick != 0
                    && !tick.delta.is_zero()
                    && tick.actions.within_limits()
                    && tick.actions.has_unique_held_keys()
            })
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

    /// Validates the log before replacing the current replay session.
    pub fn start_playback(
        &mut self,
        log: ReplayLog,
        digest: SimulationDigest,
    ) -> Result<(), ReplayError> {
        if !log.is_valid() {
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

    /// Returns to live mode and immediately clears the supplied fixed input snapshot.
    /// Pass the [`FixedInput`] resource from the same world as this replay resource.
    pub fn stop(&mut self, input: &mut FixedInput) {
        self.mode = Mode::Live;
        self.error = None;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayError {
    #[error(
        "a replay log requires contiguous positive ticks, positive deltas, bounded counts, and unique held action keys per tick"
    )]
    InvalidLog,
    #[error("fixed input recording exceeded a log size limit at tick {tick}")]
    RecordingLimitExceeded { tick: u64 },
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
        input
            .0
            .load_recorded(&live.recorded(time.steps_this_frame() == 1));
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
            Mode::Recording { log, .. } => {
                let actions = world.resource::<FixedInput>().0.recorded(true);
                if log.0.len() == ReplayLog::MAX_TICKS || !actions.within_limits() {
                    return Err(
                        replay.fail(ReplayError::RecordingLimitExceeded { tick: time.tick() })
                    );
                }
                log.0.push(RecordedTick {
                    tick: time.tick(),
                    delta: time.delta(),
                    digest: actual,
                    actions,
                });
            }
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

    fn send_space(app: &mut App, phase: ButtonTransitionPhase) {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::Key {
                key: KeyCode::Space,
                phase,
            }))
            .unwrap();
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
                send_space(&mut recorder, phase);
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

    #[test]
    fn catch_up_records_edges_once_per_frame_and_stopping_clears_the_snapshot() {
        let step = FixedTime::DEFAULT_TIMESTEP;
        let mut recorder = fixture();
        edit(&mut recorder).start_recording(digest);
        send_space(&mut recorder, ButtonTransitionPhase::Pressed);
        send_space(&mut recorder, ButtonTransitionPhase::Released);
        send_space(&mut recorder, ButtonTransitionPhase::Pressed);
        recorder.update_with_delta(step * 3).unwrap();
        send_space(&mut recorder, ButtonTransitionPhase::Released);
        recorder.update_with_delta(step * 2).unwrap();
        assert_eq!(recorder.world().resource::<Score>().0, 13);

        let log = edit(&mut recorder).finish_recording().unwrap();
        assert!(
            log.ticks()
                .iter()
                .map(|tick| tick.actions.edges.len())
                .eq([3, 0, 0, 1, 0])
        );

        let mut playback = fixture();
        edit(&mut playback).start_playback(log, digest).unwrap();
        playback.step_fixed(step).unwrap();
        let snapshot = playback.world().resource::<FixedInput>();
        assert!(snapshot.button("fire"));
        assert!(snapshot.just_pressed("fire"));

        playback.world_mut().unwrap().resource_scope(
            |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
                replay.stop(&mut world.resource_mut::<FixedInput>());
            },
        );
        let snapshot = playback.world().resource::<FixedInput>();
        assert!(!snapshot.button("fire"));
        assert!(snapshot.edges().is_empty());
        assert!(
            playback
                .world()
                .resource::<FixedInputReplay>()
                .playback_progress()
                .is_none()
        );
    }

    #[test]
    fn replay_rejects_duplicate_held_keys_without_replacing_the_current_session() {
        let fire = ActionId::new("fire").unwrap();
        let gameplay = ActionContext::gameplay();
        let key = (
            InputSeatId::PRIMARY,
            fire.clone(),
            gameplay.clone(),
            ActionValue::pressed(),
        );
        let mut log = ReplayLog(vec![RecordedTick {
            tick: 1,
            delta: FixedTime::DEFAULT_TIMESTEP,
            digest: [0; 32],
            actions: RecordedActions {
                held: vec![
                    key.clone(),
                    (
                        InputSeatId::new(1),
                        fire.clone(),
                        gameplay,
                        ActionValue::pressed(),
                    ),
                    (
                        InputSeatId::PRIMARY,
                        fire,
                        ActionContext::new("menu").unwrap(),
                        ActionValue::Axis(crate::AxisValue::ZERO),
                    ),
                ],
                edges: Vec::new(),
            },
        }]);
        let mut replay = FixedInputReplay::default();
        assert_eq!(
            replay.start_playback(ReplayLog::default(), digest),
            Err(ReplayError::InvalidLog)
        );
        replay.start_playback(log.clone(), digest).unwrap();

        log.0[0].actions.held.push(key);
        assert_eq!(
            replay.start_playback(log, digest),
            Err(ReplayError::InvalidLog)
        );
        assert_eq!(replay.playback_progress(), Some((0, 1)));
    }

    #[test]
    fn replay_rejects_a_tick_with_more_than_the_edge_limit() {
        let edge = ActionEdge {
            seat: InputSeatId::PRIMARY,
            action: ActionId::new("fire").unwrap(),
            context: ActionContext::gameplay(),
            phase: crate::ActionPhase::Started,
            value: ActionValue::pressed(),
            binding: None,
        };
        let log = ReplayLog(vec![RecordedTick {
            tick: 1,
            delta: FixedTime::DEFAULT_TIMESTEP,
            digest: [0; 32],
            actions: RecordedActions {
                held: Vec::new(),
                edges: vec![edge; ReplayLog::MAX_EDGES_PER_TICK + 1],
            },
        }]);
        assert_eq!(
            FixedInputReplay::default().start_playback(log, digest),
            Err(ReplayError::InvalidLog)
        );
    }
}
