//! Fixed-tick action capture and deterministic replay validation.

#[cfg(feature = "serde")]
mod bounded;
mod digest;
#[cfg(all(feature = "serde", any(unix, windows)))]
mod files;
mod headless;
mod metadata;
mod policy;
mod report;
mod sample;
#[cfg(test)]
mod verification_tests;

pub use digest::{CanonicalDigest, CanonicalDigestError};
#[cfg(all(feature = "serde", any(unix, windows)))]
pub use files::read_replay_json;
pub use headless::{
    HeadlessReplayError, HeadlessReplayStep, ReplayAppError, run_app_replay, run_headless_replay,
};
pub use metadata::{ReplayMetadata, ReplayMetadataError};
pub use policy::{
    ReplayToleranceError, ReplayTolerancePolicy, ReplayVerification, ReplayVerificationTier,
};
pub use sample::{
    ReplayCausalEvent, ReplayObservation, ReplayQuantity, ReplayQuantityValue, ReplaySample,
    ReplaySampleError,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
    time::Duration,
};

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_ecs::{
    DetectChangesMut, IntoScheduleConfigs, Res, ResMut, Resource, World, bevy_ecs::error::BevyError,
};

use crate::{
    ActionContext, ActionEdge, ActionId, ActionState, ActionValue, INPUT_PLUGIN_ID, InputSeatId,
    MAX_ACTION_BINDINGS, MAX_SEAT_ACTION_MAPS,
};

pub use report::{
    REPLAY_REPORT_SCHEMA_VERSION, ReplayDivergence, ReplayDivergenceDetail, ReplayDivergenceKind,
    ReplayQuantityMismatch, ReplayVerificationReport, ReplayVerificationStatus,
};

pub const MAX_REPLAY_JSON_BYTES: u32 = 64 * 1024 * 1024;

pub const NARA_REPLAY_LOG_ENV: &str = "NARA_REPLAY_LOG";
pub const NARA_REPLAY_REPORT_ENV: &str = "NARA_REPLAY_REPORT_OUT";
pub const NARA_REPLAY_VERIFICATION_ENV: &str = "NARA_REPLAY_VERIFICATION";

/// The resolved actions for this fixed step. Simulation systems can read it in place of
/// `ActionState`. Live input and UI remain available through their normal resources.
/// Each tick samples the latest held actions. Ordered edges and relative axes accumulate between
/// ticks and are consumed once. Relative axes contribute only for the tick that consumes them.
#[derive(Debug, Default, Resource)]
pub struct FixedInput(ActionState);

impl Deref for FixedInput {
    type Target = ActionState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A resolved fixed-input snapshot. Scripted headless drivers can construct held values directly.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RecordedActions {
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_HELD_ACTIONS_PER_TICK }>")
    )]
    pub(crate) held: Vec<(InputSeatId, ActionId, ActionContext, ActionValue)>,
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_EDGES_PER_TICK }>")
    )]
    pub(crate) edges: Vec<ActionEdge>,
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_HELD_ACTIONS_PER_TICK }>"
        )
    )]
    pub(crate) progress: Vec<(InputSeatId, ActionId, ActionContext, f32)>,
}

impl RecordedActions {
    pub fn from_held(
        actions: impl IntoIterator<Item = (InputSeatId, ActionId, ActionContext, ActionValue)>,
    ) -> Result<Self, ReplayError> {
        Self::from_resolved(actions, [])
    }

    /// Builds a fixed input snapshot from held values and ordered action edges.
    pub fn from_resolved(
        actions: impl IntoIterator<Item = (InputSeatId, ActionId, ActionContext, ActionValue)>,
        edges: impl IntoIterator<Item = ActionEdge>,
    ) -> Result<Self, ReplayError> {
        let held = actions
            .into_iter()
            .take(ReplayLog::MAX_HELD_ACTIONS_PER_TICK + 1)
            .collect();
        let snapshot = Self {
            held,
            edges: edges
                .into_iter()
                .take(ReplayLog::MAX_EDGES_PER_TICK + 1)
                .collect(),
            ..Self::default()
        };
        if !snapshot.is_valid() {
            return Err(ReplayError::InvalidLog);
        }
        Ok(snapshot)
    }

    #[must_use]
    pub fn from_state(state: &ActionState) -> Self {
        state.recorded()
    }

    /// Replaces the given action state with this snapshot.
    pub fn load_input(&self, state: &mut ActionState) {
        state.load_recorded(self);
    }

    fn matches(&self, actual: &Self) -> bool {
        self.edges == actual.edges
            && keyed_values_match(&self.held, &actual.held)
            && keyed_values_match(&self.progress, &actual.progress)
    }

    fn is_valid(&self) -> bool {
        self.within_limits()
            && self.has_unique_held_keys()
            && self.valid_progress()
            && self
                .held
                .iter()
                .map(|entry| entry.3)
                .chain(self.edges.iter().map(|edge| edge.value))
                .all(|value| match value {
                    ActionValue::Axis2d(value) => {
                        value.is_finite() && value.length_squared() <= 1.0 + 4.0 * f32::EPSILON
                    }
                    _ => true,
                })
    }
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

fn keyed_values_match<T: PartialEq>(
    expected: &[(InputSeatId, ActionId, ActionContext, T)],
    actual: &[(InputSeatId, ActionId, ActionContext, T)],
) -> bool {
    if expected == actual {
        return true;
    }
    if expected.len() != actual.len() {
        return false;
    }
    let by_key: BTreeMap<_, _> = actual
        .iter()
        .map(|(seat, action, context, value)| ((*seat, action, context), value))
        .collect();
    expected
        .iter()
        .all(|(seat, action, context, value)| by_key.get(&(*seat, action, context)) == Some(&value))
}

/// A captured fixed tick with its simulation checksum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RecordedTick {
    pub tick: u64,
    pub delta: Duration,
    pub digest: [u8; 32],
    #[cfg_attr(feature = "serde", serde(default))]
    pub sample: Option<ReplaySample>,
    actions: RecordedActions,
    /// True when this tick shared a display frame with the previous tick.
    #[cfg_attr(feature = "serde", serde(default))]
    pub same_frame_continuation: bool,
}

impl RecordedTick {
    /// Replaces the given snapshot with the actions captured for this tick.
    pub fn load_input(&self, state: &mut ActionState) {
        self.actions.load_input(state);
    }

    fn check_clock(&self, tick: u64, delta: Duration) -> Result<(), ReplayError> {
        if self.tick != tick || self.delta != delta {
            return Err(ReplayError::TimeMismatch {
                expected: self.tick,
                expected_delta: self.delta,
                tick,
                delta,
            });
        }
        Ok(())
    }

    fn events(&self) -> &[ReplayCausalEvent] {
        self.sample
            .as_ref()
            .map_or(&[], |sample| sample.events.as_slice())
    }
}

/// The input and observation sequence for one contiguous stretch of fixed simulation.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayLog {
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_TICKS }>")
    )]
    ticks: Vec<RecordedTick>,
    #[cfg_attr(feature = "serde", serde(default))]
    metadata: ReplayMetadata,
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

    pub fn set_metadata(&mut self, metadata: ReplayMetadata) -> Result<(), ReplayMetadataError> {
        metadata.validate()?;
        self.metadata = metadata;
        Ok(())
    }

    pub fn with_metadata(mut self, metadata: ReplayMetadata) -> Result<Self, ReplayMetadataError> {
        self.set_metadata(metadata)?;
        Ok(self)
    }

    /// Appends a tick after validating the clock, input and observation. A rejected tick
    /// leaves the log at the previous step.
    pub fn push_tick(
        &mut self,
        tick: u64,
        delta: Duration,
        actions: RecordedActions,
        observation: ReplayObservation,
    ) -> Result<(), ReplayError> {
        self.push_tick_in_frame(tick, delta, actions, observation, false)
    }

    fn push_tick_in_frame(
        &mut self,
        tick: u64,
        delta: Duration,
        actions: RecordedActions,
        observation: ReplayObservation,
        same_frame_continuation: bool,
    ) -> Result<(), ReplayError> {
        if self.ticks.len() == Self::MAX_TICKS || !actions.within_limits() {
            return Err(ReplayError::RecordingLimitExceeded { tick });
        }
        let previous = self.ticks.last();
        if tick == 0
            || delta.is_zero()
            || !actions.is_valid()
            || previous.is_some_and(|previous| previous.tick.checked_add(1) != Some(tick))
            || same_frame_continuation && previous.is_none_or(|previous| previous.delta != delta)
        {
            return Err(ReplayError::InvalidLog);
        }
        if let Some(sample) = &observation.sample {
            sample
                .validate()
                .map_err(|source| ReplayError::InvalidSample { tick, source })?;
        }
        self.ticks.push(RecordedTick {
            tick,
            delta,
            digest: observation.digest,
            sample: observation.sample,
            actions,
            same_frame_continuation,
        });
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ReplayError> {
        self.metadata.validate()?;
        self.validate_ticks().map_err(|_| ReplayError::InvalidLog)
    }

    fn validate_ticks(&self) -> Result<(), Option<u64>> {
        if !(1..=Self::MAX_TICKS).contains(&self.ticks.len()) {
            return Err(None);
        }
        let mut previous: Option<&RecordedTick> = None;
        for tick in &self.ticks {
            if let Some(previous) = previous
                && previous.tick.checked_add(1) != Some(tick.tick)
            {
                return Err(Some(previous.tick.saturating_add(1).min(tick.tick)));
            }
            if tick.tick == 0
                || tick.delta.is_zero()
                || tick.same_frame_continuation
                    && previous.is_none_or(|previous| previous.delta != tick.delta)
                || !tick.actions.is_valid()
                || tick
                    .sample
                    .as_ref()
                    .is_some_and(|sample| sample.validate().is_err())
            {
                return Err(Some(tick.tick));
            }
            previous = Some(tick);
        }
        Ok(())
    }
}

/// Observes the authoritative simulation after finalization. Include gameplay state that
/// affects future ticks and order entity data by stable game identity.
pub type SimulationObserver = fn(&World) -> Result<ReplayObservation, ReplaySampleError>;

/// Switches between live fixed input, recording, and playback. A game supplies its own simulation
/// observer and recreates the initial world state before replaying a recorded sequence.
#[derive(Default, Resource)]
pub struct FixedInputReplay {
    mode: Mode,
    error: Option<ReplayError>,
    causal_divergence: Option<Box<ReplayDivergence>>,
}

#[derive(Default)]
enum Mode {
    #[default]
    Live,
    Recording {
        log: ReplayLog,
        observe: SimulationObserver,
    },
    Playing {
        log: ReplayLog,
        observe: SimulationObserver,
        cursor: usize,
    },
    Reproducing {
        log: ReplayLog,
        observe: SimulationObserver,
        cursor: usize,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayError {
    #[error(transparent)]
    InvalidMetadata(#[from] ReplayMetadataError),
    #[error(
        "a replay log requires contiguous positive ticks, positive deltas, valid frame groups, bounded counts, unique action keys, and valid samples"
    )]
    InvalidLog,
    #[error("invalid replay observation at tick {tick}: {source}")]
    InvalidSample {
        tick: u64,
        source: ReplaySampleError,
    },
    #[error("fixed input replay observed different causal events at tick {tick}")]
    CausalMismatch { tick: u64 },
    #[error("fixed input recording exceeded a log size limit at tick {tick}")]
    RecordingLimitExceeded { tick: u64 },
    #[error("pending fixed input exceeded its event limit before tick {tick}")]
    PendingInputLimitExceeded { tick: u64 },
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
                if let Some(difference) = report::bit_exact_difference(entry, &output) {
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

#[cfg(test)]
mod tests {
    use crate::{
        ActionBinding, ActionMap, ActionMaps, ButtonTransitionPhase, InputEdge, InputEdgeKind,
        InputPlugin, KeyCode,
    };

    use super::*;

    #[derive(Default, Resource)]
    struct Score(u32);

    fn digest(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&world.resource::<Score>().0.to_le_bytes());
        Ok(ReplayObservation::digest_only(bytes))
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
        edit(&mut app)
            .start_recording_with_metadata(
                digest,
                ReplayMetadata {
                    seed: Some(31),
                    ..Default::default()
                },
            )
            .unwrap();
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
        expected
            .set_metadata(ReplayMetadata {
                seed: Some(42),
                scene_fingerprint: Some("scene-a".into()),
                cook_fingerprint: Some("cook-a".into()),
                ..ReplayMetadata::default()
            })
            .unwrap();
        let metadata = ReplayMetadata {
            seed: Some(21),
            scene_fingerprint: Some("scene-b".into()),
            cook_fingerprint: None,
            ..ReplayMetadata::default()
        };
        let report = expected.compare(&expected.clone().with_metadata(metadata.clone()).unwrap());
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
        let report =
            ReplayVerificationReport::invalid_expected(&log, ReplayVerificationTier::BitExact);
        assert_eq!(report.status, ReplayVerificationStatus::InvalidLog);
        assert_eq!(report.expected_metadata.seed, Some(31));
        assert_eq!(report.actual_metadata, ReplayMetadata::default());
        assert_eq!(report.actual_tick_count, 0);
        assert!(report.metadata_mismatches.is_empty());
        assert_eq!(report.divergence.unwrap().tick, Some(2));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn json_object_can_omit_provenance_and_rejects_bare_tick_arrays() {
        let log = sample_log();
        let decoded: ReplayLog =
            serde_json::from_value(serde_json::json!({"ticks": log.ticks()})).unwrap();
        assert_eq!(decoded.ticks(), log.ticks());
        assert_eq!(decoded.metadata(), &ReplayMetadata::default());
        assert!(serde_json::from_value::<ReplayLog>(serde_json::json!(log.ticks())).is_err());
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
    fn app_replay_applies_state_transitions_once_per_recorded_frame() {
        use nara_app::{FrameCleanup, NextState, State};

        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        enum Phase {
            Before,
            After,
        }

        #[derive(Default, Resource)]
        struct Cleanups(u32);

        let app = || {
            let mut app = fixture();
            app.insert_state(Phase::Before).unwrap();
            app.init_resource::<Cleanups>().unwrap();
            app.add_systems(FrameCleanup, |mut cleanups: ResMut<Cleanups>| {
                cleanups.0 += 1
            })
            .unwrap();
            app.add_systems(
                CoreStage::FixedUpdate,
                (|time: Res<FixedTime>,
                  state: Res<State<Phase>>,
                  mut next: ResMut<NextState<Phase>>,
                  mut score: ResMut<Score>| {
                    if time.tick() == 1 {
                        next.set(Phase::After);
                    }
                    score.0 = u32::from(*state.get() == Phase::After);
                })
                .in_set(FixedUpdateSet::Finalize),
            )
            .unwrap();
            app
        };
        let step = FixedTime::DEFAULT_TIMESTEP;
        let mut recorder = app();
        edit(&mut recorder).start_recording(digest);
        assert_eq!(
            recorder
                .update_with_delta(step * 2)
                .unwrap()
                .status
                .fixed_steps,
            2
        );
        recorder.update_with_delta(step).unwrap();
        let expected = edit(&mut recorder).finish_recording().unwrap();
        assert!(
            expected
                .ticks()
                .iter()
                .map(|tick| tick.digest[0])
                .eq([0, 0, 1])
        );
        assert!(
            expected
                .ticks()
                .iter()
                .map(|tick| tick.same_frame_continuation)
                .eq([false, true, false])
        );
        #[cfg(feature = "serde")]
        let expected: ReplayLog =
            serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();

        let mut player = app();
        let observed = run_app_replay(
            &mut player,
            expected.clone(),
            ReplayMetadata::default(),
            digest,
        )
        .unwrap();
        assert_eq!(
            expected.compare(&observed).status,
            ReplayVerificationStatus::Matched
        );
        assert_eq!(player.world().resource::<Cleanups>().0, 2);
    }

    #[test]
    fn app_replay_stops_at_exit_and_returns_only_the_completed_ticks() {
        use nara_app::AppExitRequests;

        let step = FixedTime::DEFAULT_TIMESTEP;
        let mut recorder = fixture();
        edit(&mut recorder).start_recording(digest);
        recorder.update_with_delta(step * 3).unwrap();
        recorder.update_with_delta(step).unwrap();
        let expected = edit(&mut recorder).finish_recording().unwrap();

        let mut playback = fixture();
        playback
            .add_systems(
                CoreStage::FixedUpdate,
                |time: Res<FixedTime>, mut exit: ResMut<AppExitRequests>| {
                    if time.tick() == 2 {
                        exit.request_exit();
                    }
                },
            )
            .unwrap();
        let observed = run_app_replay(
            &mut playback,
            expected.clone(),
            ReplayMetadata::default(),
            digest,
        )
        .unwrap();
        assert_eq!(playback.world().resource::<FixedTime>().tick(), 2);
        assert_eq!(observed.ticks().len(), 2);
        let report = expected.compare(&observed);
        assert_eq!(report.status, ReplayVerificationStatus::LengthMismatch);
        assert_eq!(report.verified_ticks, 2);
    }

    #[test]
    fn digest_only_playback_accepts_a_new_observer_with_causal_events() {
        fn checkpoint(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
            let mut observation = digest(world)?;
            observation.sample = Some(ReplaySample {
                events: vec![ReplayCausalEvent::new("checkpoint")],
                quantities: Vec::new(),
            });
            Ok(observation)
        }

        let expected = sample_log();
        let observed = run_app_replay(
            &mut fixture(),
            expected.clone(),
            ReplayMetadata::default(),
            checkpoint,
        )
        .unwrap();
        let mut playback = fixture();
        edit(&mut playback)
            .start_playback(expected.clone(), checkpoint)
            .unwrap();
        playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            expected.compare(&observed).status,
            ReplayVerificationStatus::Matched
        );

        let mut expected = expected;
        expected.ticks[0].sample = Some(ReplaySample::default());
        let difference = expected.compare(&observed).divergence.unwrap();
        assert_eq!(difference.kind, ReplayDivergenceKind::CausalEvent);
        assert_eq!(difference.tick, Some(1));
    }

    #[test]
    fn live_playback_detects_causal_mismatch_even_when_digests_match() {
        let mut expected = sample_log();
        expected.ticks[1].sample = Some(ReplaySample {
            events: vec![ReplayCausalEvent::new("checkpoint")],
            quantities: Vec::new(),
        });
        let mut app = fixture();
        edit(&mut app).start_playback(expected, digest).unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
        let replay = app.world().resource::<FixedInputReplay>();
        assert_eq!(
            replay.error(),
            Some(ReplayError::CausalMismatch { tick: 2 })
        );
        let report = replay
            .verification_report(ReplayMetadata::default())
            .unwrap();
        assert_eq!(report.verified_ticks, 1);
        let difference = report.divergence.unwrap();
        assert_eq!(difference.kind, ReplayDivergenceKind::CausalEvent);
        assert_eq!(difference.expected_digest, difference.actual_digest);
        assert!(matches!(
            difference.detail,
            Some(ReplayDivergenceDetail::CausalEvent {
                expected: Some(_),
                actual: None,
                ..
            })
        ));
    }

    #[test]
    fn step_failure_reports_keep_the_clock_and_verified_prefix() {
        let step = FixedTime::DEFAULT_TIMESTEP;
        let expected = sample_log();
        let mut live = fixture();
        edit(&mut live)
            .start_playback(expected.clone(), digest)
            .unwrap();
        live.step_fixed(step).unwrap();
        assert!(live.step_fixed(step * 2).is_err());
        let report = edit(&mut live)
            .verification_report(ReplayMetadata::default())
            .unwrap();
        assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
        assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
        let entry = report.divergence.unwrap();
        assert_eq!(entry.kind, ReplayDivergenceKind::Delta);
        assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(2)));
        assert_eq!(entry.expected_delta_ns, Some(step.as_nanos()));
        assert_eq!(entry.actual_delta_ns, Some((step * 2).as_nanos()));

        let mut offset = expected;
        for entry in &mut offset.ticks {
            entry.tick += 1;
        }
        let error = run_app_replay(
            &mut fixture(),
            offset.clone(),
            ReplayMetadata::default(),
            digest,
        )
        .unwrap_err();
        let report = error
            .verification_report(&offset, &ReplayVerification::BitExact)
            .unwrap();
        assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
        assert_eq!((report.verified_ticks, report.actual_tick_count), (0, 1));
        let entry = report.divergence.unwrap();
        assert_eq!(entry.kind, ReplayDivergenceKind::Tick);
        assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(1)));
        assert_eq!(entry.actual_delta_ns, Some(step.as_nanos()));
    }

    #[test]
    fn invalid_observations_report_an_attempted_tick_in_both_app_drivers() {
        fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
            if world.resource::<FixedTime>().tick() == 2 {
                return Err(ReplaySampleError::MissingState("pilot velocity"));
            }
            digest(world)
        }
        let expected = sample_log();
        let mut live = fixture();
        edit(&mut live)
            .start_playback(expected.clone(), observe)
            .unwrap();
        live.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(live.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
        let live_report = edit(&mut live)
            .verification_report(ReplayMetadata::default())
            .unwrap();
        let error = run_app_replay(
            &mut fixture(),
            expected.clone(),
            ReplayMetadata::default(),
            observe,
        )
        .unwrap_err();
        let report = error
            .verification_report(&expected, &ReplayVerification::BitExact)
            .unwrap();
        assert_eq!(report, live_report);
        assert_eq!(report.status, ReplayVerificationStatus::InvalidSample);
        assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
        let entry = report.divergence.unwrap();
        assert_eq!(entry.tick, Some(2));
        assert_eq!(
            entry.detail,
            Some(ReplayDivergenceDetail::InvalidSample {
                reason: "missing simulation state for pilot velocity".into()
            })
        );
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

        fn vector_and_hold_digest(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
            let inputs = world.resource::<FixedInput>();
            let vector = inputs.axis_2d("look");
            let mut digest = [0; 32];
            digest[..4].copy_from_slice(&vector.x.to_le_bytes());
            digest[4..8].copy_from_slice(&vector.y.to_le_bytes());
            digest[8..12].copy_from_slice(&inputs.trigger_progress("hold").to_le_bytes());
            digest[12] = u8::from(inputs.just_pressed("hold"));
            Ok(ReplayObservation::digest_only(digest))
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
                sample: None,
                same_frame_continuation: false,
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
                sample: None,
                same_frame_continuation: false,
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
