use std::{collections::BTreeMap, time::Duration};

#[cfg(feature = "serde")]
use crate::{MAX_SEAT_ACTION_MAPS, RecordedActionProgress, RecordedHeldAction};
#[cfg(feature = "serde")]
use std::borrow::Cow;

use crate::{
    ActionContext, ActionEdge, ActionId, ActionState, ActionValue, InputSeatId,
    fixed::{MAX_FIXED_EDGES, MAX_FIXED_HELD_ACTIONS},
};

use super::{
    RecordedActions, RecordedTick, ReplayCausalEvent, ReplayEmptyFrame, ReplayError, ReplayLog,
    ReplayMetadata, ReplayMetadataError, ReplayObservation,
};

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
        Self::from_parts(actions, edges, []).map_err(|_| ReplayError::InvalidLog)
    }

    #[must_use]
    pub fn from_state(state: &ActionState) -> Self {
        state.recorded()
    }

    /// Replaces the given action state with this snapshot.
    pub fn load_input(&self, state: &mut ActionState) {
        state.load_live_snapshot(self);
    }

    pub(super) fn matches(&self, actual: &Self) -> bool {
        self.edges == actual.edges
            && self.buffer_discards == actual.buffer_discards
            && keyed_values_match(&self.held, &actual.held)
            && keyed_values_match(&self.progress, &actual.progress)
    }

    fn is_valid(&self) -> bool {
        self.validate().is_ok()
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

impl RecordedTick {
    /// Replaces the given snapshot with the actions captured for this tick.
    pub fn load_input(&self, state: &mut ActionState) {
        self.actions.load_input(state);
    }

    pub(super) fn check_clock(&self, tick: u64, delta: Duration) -> Result<(), ReplayError> {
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

    pub(super) fn events(&self) -> &[ReplayCausalEvent] {
        self.sample
            .as_ref()
            .map_or(&[], |sample| sample.events.as_slice())
    }
}

/// Replay records the input applied on the tick. The continuous baseline belongs to prediction.
#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename = "RecordedActions")]
struct ReplayTickInput<'a> {
    #[serde(deserialize_with = "decode_tick_values::<_, _, MAX_FIXED_HELD_ACTIONS>")]
    held: Cow<'a, [RecordedHeldAction]>,
    #[serde(deserialize_with = "decode_tick_values::<_, _, MAX_FIXED_EDGES>")]
    edges: Cow<'a, [ActionEdge]>,
    #[serde(
        default,
        deserialize_with = "decode_tick_values::<_, _, MAX_FIXED_HELD_ACTIONS>"
    )]
    progress: Cow<'a, [RecordedActionProgress]>,
    #[serde(
        default,
        deserialize_with = "decode_tick_values::<_, _, MAX_SEAT_ACTION_MAPS>"
    )]
    buffer_discards: Cow<'a, [InputSeatId]>,
}

#[cfg(feature = "serde")]
fn decode_tick_values<'a, 'de, D, T, const MAX: usize>(
    deserializer: D,
) -> Result<Cow<'a, [T]>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Clone,
{
    super::bounded::vec::<_, _, MAX>(deserializer).map(Cow::Owned)
}

#[cfg(feature = "serde")]
pub(super) fn deserialize_tick_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<RecordedActions, D::Error> {
    let input: ReplayTickInput<'_> = serde::Deserialize::deserialize(deserializer)?;
    Ok(RecordedActions {
        held: input.held.into_owned(),
        edges: input.edges.into_owned(),
        progress: input.progress.into_owned(),
        buffer_discards: input.buffer_discards.into_owned(),
        continuous: None,
    })
}

#[cfg(feature = "serde")]
impl serde::Serialize for RecordedTick {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let include_empty_frames =
            !serializer.is_human_readable() || !self.preceding_empty_frames.is_empty();
        let mut tick =
            serializer.serialize_struct("RecordedTick", 6 + usize::from(include_empty_frames))?;
        tick.serialize_field("tick", &self.tick)?;
        tick.serialize_field("delta", &self.delta)?;
        tick.serialize_field("digest", &self.digest)?;
        tick.serialize_field("sample", &self.sample)?;
        tick.serialize_field(
            "actions",
            &ReplayTickInput {
                held: Cow::Borrowed(self.actions.held()),
                edges: Cow::Borrowed(self.actions.edges()),
                progress: Cow::Borrowed(self.actions.progress()),
                buffer_discards: Cow::Borrowed(self.actions.buffer_discards()),
            },
        )?;
        tick.serialize_field("same_frame_continuation", &self.same_frame_continuation)?;
        if include_empty_frames {
            tick.serialize_field("preceding_empty_frames", &self.preceding_empty_frames)?;
        }
        tick.end()
    }
}

pub(super) fn check_version(version: u32) -> Result<(), ReplayError> {
    if version != super::REPLAY_LOG_SCHEMA_VERSION {
        return Err(ReplayError::UnsupportedSchemaVersion(version));
    }
    Ok(())
}

#[cfg(feature = "serde")]
pub(super) fn serialize_version<S: serde::Serializer>(
    version: &u32,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    check_version(*version).map_err(serde::ser::Error::custom)?;
    serializer.serialize_u32(*version)
}

#[cfg(feature = "serde")]
pub(super) fn deserialize_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let version = serde::Deserialize::deserialize(deserializer)?;
    check_version(version).map_err(serde::de::Error::custom)?;
    Ok(version)
}

impl Default for ReplayLog {
    fn default() -> Self {
        Self {
            schema_version: super::REPLAY_LOG_SCHEMA_VERSION,
            ticks: Vec::new(),
            metadata: ReplayMetadata::default(),
        }
    }
}

impl ReplayLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum number of ticks in one recording or playback session.
    pub const MAX_TICKS: usize = 1_000_000;
    /// Maximum total number of zero-step display frames in a session.
    pub const MAX_EMPTY_FRAMES: usize = Self::MAX_TICKS;
    /// Maximum number of held action keys in one tick, across all seats and contexts.
    pub const MAX_HELD_ACTIONS_PER_TICK: usize = MAX_FIXED_HELD_ACTIONS;
    /// Maximum number of ordered action edges in one tick.
    pub const MAX_EDGES_PER_TICK: usize = MAX_FIXED_EDGES;

    #[must_use]
    pub fn ticks(&self) -> &[RecordedTick] {
        &self.ticks
    }

    /// Copies the suffix beginning at `tick`, with its original metadata and frame boundaries.
    /// The first tick's [`RecordedTick::same_frame_continuation`] marks a suffix that must be
    /// resumed from a checkpoint at the preceding tick. The checkpoint retains whether the
    /// active frame is an elapsed frame or an exact-step batch.
    pub fn slice_from_tick(&self, tick: u64) -> Result<Self, ReplayError> {
        self.validate()?;
        let index = self
            .ticks
            .binary_search_by_key(&tick, |entry| entry.tick)
            .map_err(|_| ReplayError::TickNotRecorded { tick })?;
        Ok(Self {
            schema_version: self.schema_version,
            ticks: self.ticks[index..].to_vec(),
            metadata: self.metadata.clone(),
        })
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
        self.push_tick_in_frame(tick, delta, actions, observation, false, Vec::new())
    }

    pub(super) fn push_tick_in_frame(
        &mut self,
        tick: u64,
        delta: Duration,
        actions: RecordedActions,
        observation: ReplayObservation,
        same_frame_continuation: bool,
        preceding_empty_frames: Vec<ReplayEmptyFrame>,
    ) -> Result<(), ReplayError> {
        check_version(self.schema_version)?;
        if self.ticks.len() == Self::MAX_TICKS
            || preceding_empty_frames.len() > Self::MAX_EMPTY_FRAMES
            || !actions.within_limits()
        {
            return Err(ReplayError::RecordingLimitExceeded { tick });
        }
        let previous = self.ticks.last();
        if tick == 0
            || delta.is_zero()
            || !actions.is_valid()
            || previous.is_some_and(|previous| previous.tick.checked_add(1) != Some(tick))
            || same_frame_continuation
                && !valid_continuation(previous, tick, delta, &preceding_empty_frames)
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
            actions: RecordedActions {
                continuous: None,
                ..actions
            },
            same_frame_continuation,
            preceding_empty_frames,
        });
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ReplayError> {
        check_version(self.schema_version)?;
        self.metadata.validate()?;
        self.validate_ticks().map_err(|_| ReplayError::InvalidLog)
    }

    pub(super) fn validate_ticks(&self) -> Result<(), Option<u64>> {
        if check_version(self.schema_version).is_err()
            || !(1..=Self::MAX_TICKS).contains(&self.ticks.len())
        {
            return Err(None);
        }
        let mut previous: Option<&RecordedTick> = None;
        let mut empty_frame_budget = Self::MAX_EMPTY_FRAMES;
        for tick in &self.ticks {
            if let Some(previous) = previous
                && previous.tick.checked_add(1) != Some(tick.tick)
            {
                return Err(Some(previous.tick.saturating_add(1).min(tick.tick)));
            }
            empty_frame_budget = empty_frame_budget
                .checked_sub(tick.preceding_empty_frames.len())
                .ok_or(Some(tick.tick))?;
            if tick.tick == 0
                || tick.delta.is_zero()
                || tick.same_frame_continuation
                    && !valid_continuation(
                        previous,
                        tick.tick,
                        tick.delta,
                        &tick.preceding_empty_frames,
                    )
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

fn valid_continuation(
    previous: Option<&RecordedTick>,
    tick: u64,
    delta: Duration,
    preceding_empty_frames: &[ReplayEmptyFrame],
) -> bool {
    preceding_empty_frames.is_empty()
        && tick > 1
        && previous.is_none_or(|previous| previous.delta == delta)
}
