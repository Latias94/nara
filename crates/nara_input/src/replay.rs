//! Fixed-tick action capture and deterministic replay validation.

mod report;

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

pub use report::{
    REPLAY_REPORT_SCHEMA_VERSION, ReplayDivergence, ReplayDivergenceKind, ReplayVerificationReport,
    ReplayVerificationStatus,
};

pub const NARA_REPLAY_LOG_ENV: &str = "NARA_REPLAY_LOG";
pub const NARA_REPLAY_REPORT_ENV: &str = "NARA_REPLAY_REPORT_OUT";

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

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct RecordedActions {
    pub(crate) held: Vec<(InputSeatId, ActionId, ActionContext, ActionValue)>,
    pub(crate) edges: Vec<ActionEdge>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub(crate) progress: Vec<(InputSeatId, ActionId, ActionContext, f32)>,
}

impl RecordedActions {
    fn within_limits(&self) -> bool {
        self.held.len() <= ReplayLog::MAX_HELD_ACTIONS_PER_TICK
            && self.edges.len() <= ReplayLog::MAX_EDGES_PER_TICK
            && self.progress.len() <= ReplayLog::MAX_HELD_ACTIONS_PER_TICK
    }

    fn valid_progress(&self) -> bool {
        let mut progress = BTreeSet::new();
        self.progress.iter().all(|(seat, action, context, value)| {
            (0.0..=1.0).contains(value) && progress.insert((*seat, action, context))
        })
    }

    fn has_unique_held_keys(&self) -> bool {
        let mut keys = BTreeSet::new();
        self.held
            .iter()
            .all(|(seat, action, context, _)| keys.insert((*seat, action, context)))
    }
}

/// A captured fixed tick with its simulation checksum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RecordedTick {
    pub tick: u64,
    pub delta: Duration,
    pub digest: [u8; 32],
    actions: RecordedActions,
}

/// Game-owned identity of the state and assets used to produce a replay.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct ReplayMetadata {
    pub seed: Option<u64>,
    pub scene_fingerprint: Option<String>,
    pub cook_fingerprint: Option<String>,
}

/// The input and digest sequence for one contiguous stretch of fixed simulation.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ReplayLog {
    ticks: Vec<RecordedTick>,
    metadata: ReplayMetadata,
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ReplayLog {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::Deserialize as _;
        use serde::de::{
            MapAccess, SeqAccess, Visitor,
            value::{MapAccessDeserializer, SeqAccessDeserializer},
        };

        #[derive(serde::Deserialize)]
        struct Log {
            ticks: Vec<RecordedTick>,
            #[serde(default)]
            metadata: ReplayMetadata,
        }

        impl From<Log> for ReplayLog {
            fn from(Log { ticks, metadata }: Log) -> Self {
                Self { ticks, metadata }
            }
        }

        struct ReplayVisitor;
        impl<'de> Visitor<'de> for ReplayVisitor {
            type Value = ReplayLog;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a replay log or a legacy array of fixed ticks")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<ReplayLog, M::Error> {
                Log::deserialize(MapAccessDeserializer::new(map)).map(Into::into)
            }

            fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<ReplayLog, S::Error> {
                let ticks = Vec::deserialize(SeqAccessDeserializer::new(seq))?;
                Ok(ReplayLog {
                    ticks,
                    ..ReplayLog::default()
                })
            }
        }
        if deserializer.is_human_readable() {
            deserializer.deserialize_any(ReplayVisitor)
        } else {
            Log::deserialize(deserializer).map(Into::into)
        }
    }
}

impl ReplayLog {
    /// Maximum number of ticks in one recording or playback session.
    pub const MAX_TICKS: usize = 1_000_000;
    /// Maximum number of held action keys in one tick, across all seats and contexts.
    pub const MAX_HELD_ACTIONS_PER_TICK: usize = MAX_ACTION_BINDINGS * MAX_SEAT_ACTION_MAPS;
    /// Maximum number of ordered action edges in one tick.
    pub const MAX_EDGES_PER_TICK: usize = 2 * Self::MAX_HELD_ACTIONS_PER_TICK;

    #[must_use]
    pub fn ticks(&self) -> &[RecordedTick] {
        &self.ticks
    }

    #[must_use]
    pub const fn metadata(&self) -> &ReplayMetadata {
        &self.metadata
    }

    pub fn set_metadata(&mut self, metadata: ReplayMetadata) {
        self.metadata = metadata;
    }

    #[must_use]
    pub fn with_metadata(mut self, metadata: ReplayMetadata) -> Self {
        self.set_metadata(metadata);
        self
    }

    pub fn validate(&self) -> Result<(), ReplayError> {
        self.validate_ticks().map_err(|_| ReplayError::InvalidLog)
    }

    fn validate_ticks(&self) -> Result<(), Option<u64>> {
        if !(1..=Self::MAX_TICKS).contains(&self.ticks.len()) {
            return Err(None);
        }
        let mut previous: Option<u64> = None;
        for tick in &self.ticks {
            if let Some(previous) = previous
                && previous.checked_add(1) != Some(tick.tick)
            {
                return Err(Some(previous.saturating_add(1).min(tick.tick)));
            }
            if tick.tick == 0
                || tick.delta.is_zero()
                || !tick.actions.within_limits()
                || !tick.actions.has_unique_held_keys()
                || !tick.actions.valid_progress()
            {
                return Err(Some(tick.tick));
            }
            previous = Some(tick.tick);
        }
        Ok(())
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
        self.start_recording_with_metadata(digest, ReplayMetadata::default());
    }

    pub fn start_recording_with_metadata(
        &mut self,
        digest: SimulationDigest,
        metadata: ReplayMetadata,
    ) {
        self.mode = Mode::Recording {
            log: ReplayLog::default().with_metadata(metadata),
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
        log.validate()?;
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
        Some((*cursor, log.ticks.len()))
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
    if let Some(error) = replay.error {
        return Err(BevyError::error(error));
    }
    let tick = time.tick();
    let delta = time.delta();
    let Some(entry) = log.ticks.get(*cursor) else {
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
    let replay = world.resource::<FixedInputReplay>();
    if replay.error.is_some() {
        return Ok(());
    }
    let digest = match replay.mode {
        Mode::Recording { digest, .. } | Mode::Playing { digest, .. } => digest,
        Mode::Live => return Ok(()),
    };
    let actual = digest(world);
    let time = *world.resource::<FixedTime>();
    world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
        match &mut replay.mode {
            Mode::Recording { log, .. } => {
                let actions = world.resource::<FixedInput>().0.recorded(true);
                if log.ticks.len() == ReplayLog::MAX_TICKS || !actions.within_limits() {
                    return Err(
                        replay.fail(ReplayError::RecordingLimitExceeded { tick: time.tick() })
                    );
                }
                log.ticks.push(RecordedTick {
                    tick: time.tick(),
                    delta: time.delta(),
                    digest: actual,
                    actions,
                });
            }
            Mode::Playing { log, cursor, .. } => {
                let Some(entry) = log
                    .ticks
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

    fn sample_log() -> ReplayLog {
        let mut app = fixture();
        edit(&mut app).start_recording_with_metadata(
            digest,
            ReplayMetadata {
                seed: Some(31),
                ..Default::default()
            },
        );
        for _ in 0..4 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        edit(&mut app).finish_recording().unwrap()
    }

    #[test]
    fn comparison_reports_the_first_difference_and_tick_counts() {
        let expected = sample_log();
        let matched = expected.compare(&expected);
        assert_eq!(matched.status, ReplayVerificationStatus::Matched);
        assert_eq!(matched.verified_ticks, 4);
        assert_eq!(matched.expected_metadata.seed, Some(31));
        assert!(matched.divergence.is_none());

        let mut actual = expected.clone();
        actual.ticks[1].digest[31] = 15;
        actual.ticks[3].digest[0] = 42;
        let report = expected.compare(&actual);
        assert_eq!(report.status, ReplayVerificationStatus::Diverged);
        assert_eq!(report.verified_ticks, 1);
        let difference = report.divergence.unwrap();
        assert_eq!(difference.tick, Some(2));
        assert_eq!(difference.kind, ReplayDivergenceKind::Digest);
        assert_eq!(difference.expected_digest.unwrap(), "00".repeat(32));
        assert_eq!(
            difference.actual_digest.unwrap(),
            format!("{}0f", "00".repeat(31))
        );

        actual = expected.clone();
        actual.ticks.truncate(2);
        let report = expected.compare(&actual);
        assert_eq!(report.status, ReplayVerificationStatus::LengthMismatch);
        assert_eq!(
            (report.expected_tick_count, report.actual_tick_count),
            (4, 2)
        );
        assert_eq!(report.divergence.unwrap().tick, Some(3));
    }

    #[test]
    fn comparison_validates_tick_order_and_deltas() {
        let expected = sample_log();
        let mut actual = expected.clone();
        actual.ticks[2].delta = Duration::from_millis(20);
        let report = expected.compare(&actual);
        assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
        let difference = report.divergence.unwrap();
        assert_eq!(difference.kind, ReplayDivergenceKind::Delta);
        assert_eq!(difference.tick, Some(3));
        assert_eq!(difference.actual_delta_ns, Some(20_000_000));

        for tick in &mut actual.ticks {
            tick.tick += 1;
        }
        let report = expected.compare(&actual);
        assert_eq!(report.divergence.unwrap().kind, ReplayDivergenceKind::Tick);
        actual.ticks.remove(1);
        let report = expected.compare(&actual);
        assert_eq!(report.status, ReplayVerificationStatus::InvalidLog);
        assert_eq!(report.divergence.unwrap().tick, Some(3));
        assert_eq!(
            ReplayLog::default().compare(&expected).status,
            ReplayVerificationStatus::InvalidLog
        );
    }

    #[test]
    fn compares_each_provenance_field_independently_of_the_simulation() {
        let mut expected = sample_log();
        expected.set_metadata(ReplayMetadata {
            seed: Some(42),
            scene_fingerprint: Some("scene-a".into()),
            cook_fingerprint: Some("cook-a".into()),
        });
        let metadata = ReplayMetadata {
            seed: Some(21),
            scene_fingerprint: Some("scene-b".into()),
            cook_fingerprint: None,
        };
        let report = expected.compare(&expected.clone().with_metadata(metadata.clone()));
        assert_eq!(report.status, ReplayVerificationStatus::Matched);
        assert_eq!(
            report.metadata_mismatches,
            ["seed", "scene_fingerprint", "cook_fingerprint"]
        );
        assert_eq!(&report.expected_metadata, expected.metadata());
        assert_eq!(report.actual_metadata, metadata);
    }

    #[test]
    fn invalid_baseline_has_no_actual_observations() {
        let mut log = sample_log();
        log.ticks.remove(1);
        let report = ReplayVerificationReport::invalid_expected(&log);
        assert_eq!(report.status, ReplayVerificationStatus::InvalidLog);
        assert_eq!(report.expected_metadata.seed, Some(31));
        assert_eq!(report.actual_metadata, ReplayMetadata::default());
        assert_eq!(report.actual_tick_count, 0);
        assert!(report.metadata_mismatches.is_empty());
        assert_eq!(report.divergence.unwrap().tick, Some(2));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn legacy_json_arrays_and_objects_without_metadata_still_load() {
        let log = sample_log();
        for json in [
            serde_json::json!(log.ticks()),
            serde_json::json!({"ticks": log.ticks()}),
        ] {
            let decoded: ReplayLog = serde_json::from_value(json).unwrap();
            assert_eq!(decoded.ticks(), log.ticks());
            assert_eq!(decoded.metadata(), &ReplayMetadata::default());
        }
    }

    #[test]
    fn playback_reports_incomplete_matched_and_exhausted_sessions() {
        let expected = sample_log();
        let mut app = fixture();
        edit(&mut app)
            .start_playback(expected.clone(), digest)
            .unwrap();
        let report = |app: &App| {
            app.world()
                .resource::<FixedInputReplay>()
                .verification_report(expected.metadata().clone())
                .unwrap()
        };
        assert_eq!(report(&app).status, ReplayVerificationStatus::Incomplete);
        for _ in expected.ticks() {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        assert_eq!(report(&app), expected.compare(&expected));
        assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
        let report = report(&app);
        assert_eq!(report.status, ReplayVerificationStatus::Exhausted);
        assert_eq!(report.divergence.unwrap().tick, Some(5));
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
    fn fixed_replay_restores_native_vectors_and_incomplete_hold_progress() {
        use crate::{ActionMapBuilder, ActionMapLimits, Axis2dBinding, MouseAxis, RadialDeadZone};
        use nara_core::{ByteLimit, Vec2};

        fn replay_app() -> App {
            let mut app = App::new();
            app.add_plugins((InputPlugin, FixedInputReplayPlugin))
                .unwrap();
            app
        }

        fn vector_and_hold_digest(world: &World) -> [u8; 32] {
            let inputs = world.resource::<FixedInput>();
            let vector = inputs.axis_2d("look");
            let mut digest = [0; 32];
            digest[..4].copy_from_slice(&vector.x.to_le_bytes());
            digest[4..8].copy_from_slice(&vector.y.to_le_bytes());
            digest[8..12].copy_from_slice(&inputs.trigger_progress("hold").to_le_bytes());
            digest[12] = u8::from(inputs.just_pressed("hold"));
            digest
        }

        let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
        builder
            .declare_context(ActionContext::gameplay(), true)
            .unwrap();
        builder
            .bind(
                ActionBinding::key(ActionId::new("hold").unwrap(), KeyCode::Space)
                    .with_hold(Duration::from_millis(32)),
            )
            .unwrap();
        builder
            .bind_axis_2d(
                ActionId::new("look").unwrap(),
                Axis2dBinding::MouseMotion {
                    x: MouseAxis::X,
                    y: MouseAxis::Y,
                    dead_zone: RadialDeadZone::NONE,
                },
            )
            .unwrap();
        let map = ActionMap::new(
            builder.compile().unwrap().into_bindings(),
            ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
        )
        .unwrap();
        let mut recorder = replay_app();
        recorder.insert_resource(ActionMaps::new(map)).unwrap();
        edit(&mut recorder).start_recording(vector_and_hold_digest);
        send_space(&mut recorder, ButtonTransitionPhase::Pressed);
        let step = Duration::from_millis(16);
        recorder.step_fixed(step).unwrap();
        recorder
            .world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
                pointer: crate::InputPointerId::PRIMARY,
                delta: Vec2::new(0.75, -0.25),
            }))
            .unwrap();
        recorder.step_fixed(step).unwrap();
        let input = recorder.world().resource::<FixedInput>();
        assert_eq!(input.axis_2d("look"), Vec2::new(0.75, -0.25));
        assert_eq!(input.trigger_progress("hold"), 0.5);
        recorder.step_fixed(step).unwrap();
        let log = edit(&mut recorder).finish_recording().unwrap();
        assert_eq!(log.ticks()[2].digest[12], 1);
        #[cfg(feature = "serde")]
        let log: ReplayLog = serde_json::from_str(&serde_json::to_string(&log).unwrap()).unwrap();

        let mut playback = replay_app();
        edit(&mut playback)
            .start_playback(log, vector_and_hold_digest)
            .unwrap();
        for _ in 0..3 {
            playback.step_fixed(step).unwrap();
        }
        assert_eq!(edit(&mut playback).playback_progress(), Some((3, 3)));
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
        let mut log = ReplayLog {
            ticks: vec![RecordedTick {
                tick: 1,
                delta: FixedTime::DEFAULT_TIMESTEP,
                digest: [0; 32],
                actions: RecordedActions {
                    progress: Vec::new(),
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
            }],
            ..ReplayLog::default()
        };
        let mut replay = FixedInputReplay::default();
        assert_eq!(
            replay.start_playback(ReplayLog::default(), digest),
            Err(ReplayError::InvalidLog)
        );
        replay.start_playback(log.clone(), digest).unwrap();

        log.ticks[0].actions.held.push(key);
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
        let log = ReplayLog {
            ticks: vec![RecordedTick {
                tick: 1,
                delta: FixedTime::DEFAULT_TIMESTEP,
                digest: [0; 32],
                actions: RecordedActions {
                    progress: Vec::new(),
                    held: Vec::new(),
                    edges: vec![edge; ReplayLog::MAX_EDGES_PER_TICK + 1],
                },
            }],
            ..ReplayLog::default()
        };
        assert_eq!(
            FixedInputReplay::default().start_playback(log, digest),
            Err(ReplayError::InvalidLog)
        );
    }
}
