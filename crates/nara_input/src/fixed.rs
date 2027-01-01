use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    ops::Deref,
    sync::{Arc, Weak},
    time::Duration,
};

use nara_app::FixedTime;
use nara_ecs::{DetectChangesMut, Res, ResMut, Resource, error::BevyError};

use crate::{
    ActionBuffer, ActionContext, ActionEdge, ActionId, ActionMaps, ActionState, ActionValue,
    InputSeatId, MAX_ACTION_BINDINGS, MAX_SEAT_ACTION_MAPS,
};

#[cfg(feature = "replay")]
use crate::replay::FixedInputReplay;

pub const MAX_FIXED_HELD_ACTIONS: usize = MAX_ACTION_BINDINGS * MAX_SEAT_ACTION_MAPS;
pub const MAX_FIXED_EDGES: usize = 2 * MAX_FIXED_HELD_ACTIONS;

/// Clear buffered gestures before processing the current fixed tick's edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedBufferReset<'a> {
    pub all: bool,
    pub seats: &'a [InputSeatId],
}

/// A driver's override may change between publication and fixed commit.
#[cfg(feature = "replay")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum PublishedInput {
    Live { clear: bool },
    LiveOverride { clear: bool },
    HistoricalOverride { clear: bool },
    ReplayLog,
}

#[cfg(feature = "replay")]
impl PublishedInput {
    fn resolve(source: Option<&FixedInputOverride>, replay: Option<&FixedInputReplay>) -> Self {
        let pending = || replay.is_some_and(FixedInputReplay::buffer_clear_pending);
        match source {
            Some(input) => match input.replay_buffer_clear {
                Some(clear) => Self::HistoricalOverride { clear },
                None => Self::LiveOverride { clear: pending() },
            },
            None if replay.is_some_and(|r| !r.accepts_live_input()) => Self::ReplayLog,
            None => Self::Live { clear: pending() },
        }
    }

    pub(crate) fn clear(self) -> bool {
        match self {
            Self::Live { clear }
            | Self::LiveOverride { clear }
            | Self::HistoricalOverride { clear } => clear,
            Self::ReplayLog => false,
        }
    }
}

/// Resolved actions for `FixedUpdate`. Each tick sees the latest held values. Ordered edges,
/// relative motion, and tap pulses accumulate between ticks and are consumed exactly once.
/// Read [`ActionState`] instead for display-frame input in `Update`.
#[derive(Debug, Default, Resource)]
pub struct FixedActionState {
    state: ActionState,
    continuous: Option<Vec<RecordedHeldAction>>,
    #[cfg(feature = "replay")]
    reset_all: bool,
    live_snapshot: Weak<RecordedActions>,
}

impl Deref for FixedActionState {
    type Target = ActionState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl FixedActionState {
    /// A tick-local notification. Replay-stop clears are independent of recorded input.
    pub fn buffer_reset(&self) -> FixedBufferReset<'_> {
        FixedBufferReset {
            #[cfg(feature = "replay")]
            all: self.reset_all,
            #[cfg(not(feature = "replay"))]
            all: false,
            seats: &self.buffer_discards,
        }
    }

    pub fn snapshot(&self) -> RecordedActions {
        let mut snapshot = self.state.recorded();
        snapshot.continuous.clone_from(&self.continuous);
        snapshot
    }

    pub fn restore(&mut self, snapshot: &RecordedActions) {
        #[cfg(feature = "replay")]
        {
            self.reset_all = false;
        }
        self.live_snapshot = Weak::new();
        self.state.load_recorded(snapshot);
        self.continuous.clone_from(&snapshot.continuous);
        if let Some(rows) = &mut self.continuous {
            sort_actions(rows);
        }
    }

    pub(crate) fn capture_live(
        &mut self,
        live: &mut ActionState,
        tick: u64,
    ) -> Result<(), PendingInputLimitExceeded> {
        let actions = live
            .take_fixed_input()
            .ok_or(PendingInputLimitExceeded(tick))?;
        let source = Arc::downgrade(&actions);
        if !self.live_snapshot.ptr_eq(&source) {
            self.restore(&actions);
            self.live_snapshot = source;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct PendingInputLimitExceeded(pub(crate) u64);

impl fmt::Display for PendingInputLimitExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "pending fixed input exceeded its event limit before tick {}",
            self.0
        )
    }
}

impl Error for PendingInputLimitExceeded {}

/// Failure to capture a fixed tick when pending input exceeds its limits.
pub type FixedInputError = PendingInputLimitExceeded;

/// A held action and its seat and context.
pub type RecordedHeldAction = (InputSeatId, ActionId, ActionContext, ActionValue);
/// A hold's completion fraction and its seat and context.
pub type RecordedActionProgress = (InputSeatId, ActionId, ActionContext, f32);

/// A resolved fixed-input snapshot. Scripted headless drivers can construct held values directly.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(all(feature = "serde", feature = "replay"), derive(serde::Serialize))]
pub struct RecordedActions {
    pub(crate) held: Vec<RecordedHeldAction>,
    pub(crate) edges: Vec<ActionEdge>,
    pub(crate) progress: Vec<RecordedActionProgress>,
    // When set, these end-of-tick values exclude relative motion and pulses from `held`.
    pub(crate) continuous: Option<Vec<RecordedHeldAction>>,
    pub(crate) buffer_discards: Vec<InputSeatId>,
}

#[cfg(all(feature = "serde", feature = "replay"))]
impl<'de> serde::Deserialize<'de> for RecordedActions {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "RecordedActions")]
        struct WireActions {
            #[serde(
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>"
            )]
            held: Vec<RecordedHeldAction>,
            #[serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_EDGES>")]
            edges: Vec<ActionEdge>,
            #[serde(
                default,
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>"
            )]
            progress: Vec<RecordedActionProgress>,
            // When set, these end-of-tick values exclude relative motion and pulses from `held`.
            #[serde(default, deserialize_with = "deserialize_continuous")]
            continuous: Option<Vec<RecordedHeldAction>>,
            #[serde(
                default,
                deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_SEAT_ACTION_MAPS>"
            )]
            buffer_discards: Vec<InputSeatId>,
        }

        let WireActions {
            held,
            edges,
            progress,
            continuous,
            buffer_discards,
        } = WireActions::deserialize(d)?;
        let mut snapshot =
            Self::from_parts(held, edges, progress).map_err(serde::de::Error::custom)?;
        if let Some(values) = continuous {
            snapshot = snapshot
                .with_continuous(values)
                .map_err(serde::de::Error::custom)?;
        }
        snapshot
            .with_buffer_discards(buffer_discards)
            .map_err(serde::de::Error::custom)
    }
}
#[cfg(all(feature = "serde", feature = "replay"))]
fn deserialize_continuous<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<RecordedHeldAction>>, D::Error> {
    #[derive(serde::Deserialize)]
    struct Bounded(
        #[serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>")]
        Vec<RecordedHeldAction>,
    );
    use serde::Deserialize;
    Ok(Option::<Bounded>::deserialize(deserializer)?.map(|values| values.0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedActionsError {
    InvalidSnapshot,
    WrongSeat(InputSeatId),
    DuplicateSeat(InputSeatId),
}

impl fmt::Display for RecordedActionsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSnapshot => {
                formatter.write_str("invalid fixed action values, keys, or counts")
            }
            Self::WrongSeat(seat) => write!(
                formatter,
                "snapshot contains input outside seat {}",
                seat.get()
            ),
            Self::DuplicateSeat(seat) => write!(formatter, "snapshot repeats seat {}", seat.get()),
        }
    }
}

impl Error for RecordedActionsError {}

fn sort_actions<T>(rows: &mut [(InputSeatId, ActionId, ActionContext, T)]) {
    fn key<T>(
        r: &(InputSeatId, ActionId, ActionContext, T),
    ) -> crate::actions::RecordedActionKey<&ActionContext, &ActionId> {
        crate::actions::RecordedActionKey {
            seat: r.0,
            context: &r.2,
            action: &r.1,
        }
    }
    rows.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
}

impl RecordedActions {
    /// Constructs a validated snapshot. Held values and progress are ordered by seat, context, then action. Edges preserve the caller's order.
    pub fn from_parts(
        held: impl IntoIterator<Item = RecordedHeldAction>,
        edges: impl IntoIterator<Item = ActionEdge>,
        progress: impl IntoIterator<Item = RecordedActionProgress>,
    ) -> Result<Self, RecordedActionsError> {
        let mut snapshot = Self {
            held: held.into_iter().take(MAX_FIXED_HELD_ACTIONS + 1).collect(),
            edges: edges.into_iter().take(MAX_FIXED_EDGES + 1).collect(),
            progress: progress
                .into_iter()
                .take(MAX_FIXED_HELD_ACTIONS + 1)
                .collect(),
            ..Self::default()
        };
        for (_, _, _, value) in &mut snapshot.held {
            *value = value.canonicalized();
        }
        for edge in &mut snapshot.edges {
            edge.value = edge.value.canonicalized();
        }
        snapshot.validate()?;
        sort_actions(&mut snapshot.held);
        // Zero is the implicit baseline. Validate duplicate keys before omission.
        snapshot.progress.retain(|row| row.3 != 0.0);
        sort_actions(&mut snapshot.progress);
        Ok(snapshot)
    }

    pub fn held(&self) -> &[RecordedHeldAction] {
        &self.held
    }

    /// Values to carry into the next tick. Scripted snapshots retain all held values unless
    /// the caller supplies a separate continuous baseline with [`Self::with_continuous`].
    pub fn continuous(&self) -> &[RecordedHeldAction] {
        self.continuous.as_deref().unwrap_or(&self.held)
    }

    pub fn with_continuous(
        mut self,
        held: impl IntoIterator<Item = RecordedHeldAction>,
    ) -> Result<Self, RecordedActionsError> {
        let mut values: Vec<_> = held.into_iter().take(MAX_FIXED_HELD_ACTIONS + 1).collect();
        for (_, _, _, value) in &mut values {
            *value = value.canonicalized();
        }
        sort_actions(&mut values);
        self.continuous = (values != self.held).then_some(values);
        self.validate()?;
        Ok(self)
    }

    pub fn edges(&self) -> &[ActionEdge] {
        &self.edges
    }

    /// Seats whose buffered gameplay presses are cleared before this tick's new edges.
    pub fn with_buffer_discards(
        mut self,
        seats: impl IntoIterator<Item = InputSeatId>,
    ) -> Result<Self, RecordedActionsError> {
        self.buffer_discards = seats.into_iter().take(MAX_SEAT_ACTION_MAPS + 1).collect();
        self.validate()?;
        Ok(self)
    }

    pub fn buffer_discards(&self) -> &[InputSeatId] {
        &self.buffer_discards
    }

    pub fn progress(&self) -> &[RecordedActionProgress] {
        &self.progress
    }

    pub fn seats(&self) -> impl Iterator<Item = InputSeatId> + '_ {
        self.held
            .iter()
            .map(|entry| entry.0)
            .chain(self.continuous.iter().flatten().map(|entry| entry.0))
            .chain(self.edges.iter().map(|edge| edge.seat))
            .chain(self.progress.iter().map(|entry| entry.0))
            .chain(self.buffer_discards.iter().copied())
    }

    pub fn for_seat(&self, seat: InputSeatId) -> Self {
        let mut snapshot = Self {
            held: self
                .held
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect(),
            edges: self
                .edges
                .iter()
                .filter(|edge| edge.seat == seat)
                .cloned()
                .collect(),
            progress: self
                .progress
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect(),
            buffer_discards: self
                .buffer_discards
                .iter()
                .copied()
                .filter(|&id| id == seat)
                .collect(),
            ..Self::default()
        };
        if let Some(values) = &self.continuous {
            let values: Vec<_> = values
                .iter()
                .filter(|entry| entry.0 == seat)
                .cloned()
                .collect();
            snapshot.continuous = (values != snapshot.held).then_some(values);
        }
        snapshot
    }

    pub fn split_by_seat(&self) -> BTreeMap<InputSeatId, Self> {
        let mut seats = BTreeMap::<_, Self>::new();
        for entry in &self.held {
            seats.entry(entry.0).or_default().held.push(entry.clone());
        }
        for edge in &self.edges {
            seats.entry(edge.seat).or_default().edges.push(edge.clone());
        }
        for entry in &self.progress {
            seats
                .entry(entry.0)
                .or_default()
                .progress
                .push(entry.clone());
        }
        for &seat in &self.buffer_discards {
            seats.entry(seat).or_default().buffer_discards.push(seat);
        }
        if let Some(values) = &self.continuous {
            for entry in values {
                seats
                    .entry(entry.0)
                    .or_default()
                    .continuous
                    .get_or_insert_default()
                    .push(entry.clone());
            }
            for snapshot in seats.values_mut() {
                let values = snapshot.continuous.take().unwrap_or_default();
                snapshot.continuous = (values != snapshot.held).then_some(values);
            }
        }
        seats
    }

    /// Replaces a seat atomically. The replacement's edges stay in order at the first prior
    /// edge for that seat, or at the end if the seat produced no edges before replacement.
    pub fn replace_seat(
        &mut self,
        seat: InputSeatId,
        replacement: &Self,
    ) -> Result<(), RecordedActionsError> {
        if replacement.seats().any(|id| id != seat) {
            return Err(RecordedActionsError::WrongSeat(seat));
        }
        let offset = self
            .edges
            .iter()
            .position(|edge| edge.seat == seat)
            .unwrap_or(self.edges.len());
        let edges = self.edges[..offset]
            .iter()
            .chain(&replacement.edges)
            .chain(self.edges[offset..].iter().filter(|edge| edge.seat != seat));
        let mut next = Self::from_parts(
            self.held
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(&replacement.held)
                .cloned(),
            edges.cloned(),
            self.progress
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(&replacement.progress)
                .cloned(),
        )?
        .with_continuous(
            self.continuous()
                .iter()
                .filter(|entry| entry.0 != seat)
                .chain(replacement.continuous())
                .cloned(),
        )?;
        next.buffer_discards = self
            .buffer_discards
            .iter()
            .copied()
            .filter(|&id| id != seat)
            .chain(replacement.buffer_discards.iter().copied())
            .collect();
        next.buffer_discards.sort_unstable();
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Merges disjoint seat snapshots in ascending seat order, preserving each seat's edge order.
    /// At most [MAX_FIXED_EDGES] snapshots (including empty seats) can be merged.
    /// Each row category also shares a single tick's budget across all seats.
    pub fn merge_seats(
        seats: impl IntoIterator<Item = (InputSeatId, Self)>,
    ) -> Result<Self, RecordedActionsError> {
        let mut ordered = BTreeMap::new();
        let mut remaining = Self::ROW_LIMITS;
        for (index, (seat, snapshot)) in seats.into_iter().enumerate() {
            if index >= MAX_FIXED_EDGES {
                return Err(RecordedActionsError::InvalidSnapshot);
            }
            for (budget, count) in remaining.iter_mut().zip(snapshot.row_counts()) {
                *budget = budget
                    .checked_sub(count)
                    .ok_or(RecordedActionsError::InvalidSnapshot)?;
            }
            if snapshot.seats().any(|id| id != seat) {
                return Err(RecordedActionsError::WrongSeat(seat));
            }
            if ordered.insert(seat, snapshot).is_some() {
                return Err(RecordedActionsError::DuplicateSeat(seat));
            }
        }
        let mut merged = Self::from_parts(
            ordered
                .values()
                .flat_map(|snapshot| snapshot.held.iter().cloned()),
            ordered
                .values()
                .flat_map(|snapshot| snapshot.edges.iter().cloned()),
            ordered
                .values()
                .flat_map(|snapshot| snapshot.progress.iter().cloned()),
        )?
        .with_continuous(
            ordered
                .values()
                .flat_map(|snapshot| snapshot.continuous().iter().cloned()),
        )?;
        merged.buffer_discards = ordered
            .values()
            .flat_map(|snapshot| snapshot.buffer_discards.iter().copied())
            .collect();
        merged.validate()?;
        Ok(merged)
    }

    const ROW_LIMITS: [usize; 5] = [
        MAX_FIXED_HELD_ACTIONS,
        MAX_FIXED_EDGES,
        MAX_FIXED_HELD_ACTIONS,
        MAX_FIXED_HELD_ACTIONS,
        MAX_SEAT_ACTION_MAPS,
    ];

    fn row_counts(&self) -> [usize; 5] {
        [
            self.held.len(),
            self.edges.len(),
            self.progress.len(),
            self.continuous().len(),
            self.buffer_discards.len(),
        ]
    }

    pub(crate) fn within_limits(&self) -> bool {
        self.row_counts()
            .into_iter()
            .zip(Self::ROW_LIMITS)
            .all(|(count, limit)| count <= limit)
    }

    pub fn validate(&self) -> Result<(), RecordedActionsError> {
        let mut progress = BTreeSet::new();
        let valid = self.within_limits()
            && valid_held(&self.held)
            && self
                .continuous
                .as_ref()
                .is_none_or(|values| valid_held(values))
            && self.progress.iter().all(|(seat, action, context, value)| {
                (0.0..=1.0).contains(value) && progress.insert((*seat, action, context))
            })
            && self.edges.iter().all(|edge| valid_value(edge.value));
        if valid
            && self
                .buffer_discards
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        {
            Ok(())
        } else {
            Err(RecordedActionsError::InvalidSnapshot)
        }
    }
}

fn valid_held(values: &[RecordedHeldAction]) -> bool {
    let mut keys = BTreeSet::new();
    values.iter().all(|(seat, action, context, value)| {
        valid_value(*value) && keys.insert((*seat, action, context))
    })
}

pub(crate) fn valid_value(value: ActionValue) -> bool {
    match value {
        ActionValue::Axis2d(value) => {
            value.is_finite() && value.length_squared() <= 1.0 + 4.0 * f32::EPSILON
        }
        _ => true,
    }
}

/// Carries the last held values and hold progress into a tick whose input is unknown.
/// Edges describe changes on their original tick and are consumed only there.
pub fn predict_next_tick_input(previous: &RecordedActions) -> RecordedActions {
    RecordedActions {
        held: previous.continuous().to_vec(),
        progress: previous.progress.clone(),
        ..RecordedActions::default()
    }
}

/// An explicit snapshot for one fixed tick. Its publication takes precedence over recording,
/// playback, and the live accumulator. Remove it when its owning driver leaves fixed simulation.
#[derive(Resource, Debug)]
pub struct FixedInputOverride {
    tick: u64,
    actions: RecordedActions,
    #[cfg(feature = "replay")]
    replay_buffer_clear: Option<bool>,
}

impl FixedInputOverride {
    pub fn new(tick: u64, actions: RecordedActions) -> Result<Self, RecordedActionsError> {
        actions.validate()?;
        Ok(Self {
            tick,
            actions,
            #[cfg(feature = "replay")]
            replay_buffer_clear: None,
        })
    }

    pub const fn tick(&self) -> u64 {
        self.tick
    }

    /// Uses the original tick's replay-stop buffer clear during resimulation. A newly driven
    /// tick consumes the live replay-stop request when this method has not been called.
    #[cfg(feature = "replay")]
    pub const fn with_replay_buffer_clear(mut self, clear: bool) -> Self {
        self.replay_buffer_clear = Some(clear);
        self
    }
}

impl ActionState {
    /// Consumes live accumulated input once to submit a local rollback input. Call this on
    /// the capture path only and feed the returned snapshot back on its assigned tick.
    /// Pass the live buffer to include pending presses on unmapped seats in modal
    /// cancellation. Use `None` when capturing without a buffer.
    pub fn capture_fixed_input(
        &mut self,
        maps: &ActionMaps,
        buffer: Option<&ActionBuffer>,
        elapsed: Duration,
        tick: u64,
    ) -> Result<RecordedActions, FixedInputError> {
        self.advance_fixed(maps, buffer, elapsed);
        self.take_fixed_input()
            .filter(|actions| self.remember_submitted_presses(maps, actions))
            .map(Arc::unwrap_or_clone)
            .ok_or(PendingInputLimitExceeded(tick))
    }
}

#[derive(nara_ecs::SystemParam)]
pub(crate) struct FixedPublication<'w> {
    time: Res<'w, FixedTime>,
    maps: Res<'w, ActionMaps>,
    live: ResMut<'w, ActionState>,
    fixed: ResMut<'w, FixedActionState>,
    buffer: ResMut<'w, ActionBuffer>,
    diagnostics: crate::trace::Diagnostics<'w>,
    source: Option<Res<'w, FixedInputOverride>>,
    #[cfg(feature = "replay")]
    replay: Option<ResMut<'w, FixedInputReplay>>,
}
pub(crate) fn publish_fixed_actions(params: FixedPublication<'_>) -> Result<(), BevyError> {
    let FixedPublication {
        time,
        maps,
        mut live,
        mut fixed,
        mut buffer,
        mut diagnostics,
        source,
        #[cfg(feature = "replay")]
        mut replay,
    } = params;
    let source = source.filter(|source| source.tick == time.tick());
    #[cfg(feature = "replay")]
    let publication = PublishedInput::resolve(source.as_deref(), replay.as_deref());
    #[cfg(feature = "replay")]
    let live_tick = matches!(publication, PublishedInput::Live { .. });
    #[cfg(not(feature = "replay"))]
    let live_tick = source.is_none();
    if let Some(source) = source {
        fixed.restore(&source.actions);
    } else {
        let live = live.bypass_change_detection();
        if live_tick {
            live.advance_fixed(&maps, Some(&buffer), time.elapsed());
        }
        #[cfg(feature = "replay")]
        let captured = match replay.as_deref_mut() {
            Some(replay) => replay.capture_tick(&time, live, &mut fixed),
            None => fixed
                .capture_live(live, time.tick())
                .map_err(BevyError::error),
        };
        #[cfg(not(feature = "replay"))]
        let captured = fixed
            .capture_live(live, time.tick())
            .map_err(BevyError::error);
        if let Err(error) = captured {
            *fixed = FixedActionState::default();
            buffer.clear();
            return Err(error);
        }
    }
    #[cfg(feature = "replay")]
    {
        // Publish even when capture_live reused a steady Arc. A failed tick never
        // reaches the fixed commit hook, so the next attempt sees the same request.
        fixed.reset_all = publication.clear();
        if let Some(replay) = replay.as_deref_mut() {
            replay.publish_input(publication);
        }
        if fixed.reset_all {
            buffer.clear();
        }
    }
    buffer.discard_seats(&fixed.buffer_discards);
    buffer.advance(time.delta(), fixed.edges());
    if live_tick {
        diagnostics.fixed(time.tick(), &fixed, &buffer, &maps);
    }
    Ok(())
}

#[cfg(feature = "replay")]
pub(crate) fn commit_buffer_clear(world: &mut nara_ecs::World) {
    if let Some(mut replay) = world.get_resource_mut::<FixedInputReplay>()
        && replay.buffer_clear_pending()
    {
        replay.commit_live_input();
    }
}

#[cfg(test)]
mod steady_tests {
    use super::*;
    use crate::{
        ActionMapBuilder, AxisDirection, KeyCode, MouseAxis, MouseButton, VirtualActionPulse,
    };

    #[cfg(feature = "replay")]
    #[test]
    fn replay_reset_expires_even_when_the_live_arc_is_reused() {
        use crate::replay::{FixedInputReplayPlugin, ReplayObservation};
        let mut app = nara_app::App::new();
        app.add_plugins((crate::InputPlugin, FixedInputReplayPlugin))
            .unwrap();
        let observe = |_: &nara_ecs::World| Ok(ReplayObservation::digest_only([0; 32]));
        app.world_mut()
            .unwrap()
            .resource_mut::<FixedInputReplay>()
            .start_recording(observe);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        app.world_mut().unwrap().resource_scope(
            |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
                let log = replay.finish_recording().unwrap();
                replay.start_playback(log, observe).unwrap();
                replay.stop(&mut world.resource_mut::<FixedActionState>());
            },
        );
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        let first = fixed.live_snapshot.clone();
        assert!(fixed.buffer_reset().all);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        assert!(first.ptr_eq(&fixed.live_snapshot));
        assert!(!fixed.buffer_reset().all);
    }

    #[test]
    fn reset_exposes_recorded_seats_without_global_clear() {
        let seats = [InputSeatId::PRIMARY];
        let mut fixed = FixedActionState::default();
        fixed.restore(
            &RecordedActions::default()
                .with_buffer_discards(seats)
                .unwrap(),
        );
        assert_eq!(
            fixed.buffer_reset(),
            FixedBufferReset {
                all: false,
                seats: &seats
            }
        );
    }

    #[test]
    fn gameplay_builder_builds_from_owned_and_chained_receivers() -> Result<(), Box<dyn Error>> {
        let map = ActionMapBuilder::gameplay()
            .wasd("move")?
            .bind_key("jump", KeyCode::Space)?
            .bind_mouse("fire", MouseButton::Left)?
            .bind_mouse_motion("aim", MouseAxis::X)?
            .bind_mouse_wheel("zoom", MouseAxis::Y)?
            .bind_key_axis("throttle", KeyCode::ArrowUp, AxisDirection::Positive)?
            .build()?;
        let mut maps = ActionMaps::default();
        assert!(maps.set_primary(map)?.is_some());
        let bindings = maps.primary().unwrap().definition().bindings();
        for action in ["move", "jump", "fire", "aim", "zoom", "throttle"] {
            assert!(
                bindings
                    .iter()
                    .any(|binding| binding.action.as_str() == action)
            );
        }
        assert!(maps.primary_mut().is_some());
        let owned = ActionMapBuilder::gameplay();
        assert!(owned.build()?.definition().bindings().is_empty());
        assert_eq!(ActionValue::pressed().as_bool(), Some(true));
        assert_eq!(
            ActionValue::Axis(crate::AxisValue::POSITIVE).as_axis(),
            Some(crate::AxisValue::POSITIVE)
        );
        assert_eq!(
            ActionValue::axis2d(nara_core::Vec2::X).as_axis_2d(),
            Some(nara_core::Vec2::X)
        );
        Ok(())
    }

    #[test]
    fn steady_fixed_input_reuses_ordered_values_and_invalidates_after_restore_or_pulse() {
        let seat = InputSeatId::PRIMARY;
        let gameplay = ActionContext::gameplay();
        let menu = ActionContext::try_from("menu").unwrap();
        let confirm = ActionId::try_from("confirm").unwrap();
        let wait = ActionId::try_from("wait").unwrap();
        let snapshot = RecordedActions::from_parts(
            [
                (seat, wait.clone(), gameplay.clone(), ActionValue::pressed()),
                (seat, confirm.clone(), menu.clone(), ActionValue::pressed()),
            ],
            [],
            [(seat, wait, gameplay.clone(), 0.5)],
        )
        .unwrap();
        let mut live = ActionState::default();
        live.load_recorded(&snapshot);
        let steady = live.take_fixed_input().unwrap();
        assert_eq!(steady.held()[0].2, gameplay);
        assert_eq!(steady.progress(), snapshot.progress());
        assert!(Arc::ptr_eq(&steady, &live.take_fixed_input().unwrap()));
        assert_eq!(
            live.context_actions(&menu).collect::<Vec<_>>(),
            [(&confirm, ActionValue::pressed())]
        );
        assert!(live.value_in(&menu, "wait").is_none());

        let mut fixed = FixedActionState::default();
        fixed.capture_live(&mut live, 1).unwrap();
        assert_eq!(fixed.snapshot(), *steady);
        fixed.restore(&RecordedActions::default());
        fixed.capture_live(&mut live, 2).unwrap();
        assert_eq!(fixed.snapshot(), *steady);

        let pulse: ActionId = "jump".parse().unwrap();
        assert!(live.pulse(VirtualActionPulse::new(seat, pulse)));
        fixed.capture_live(&mut live, 3).unwrap();
        assert!(fixed.just_pressed("jump"));
        assert_eq!(fixed.snapshot().continuous(), steady.held());
        fixed.capture_live(&mut live, 4).unwrap();
        assert_eq!(fixed.snapshot(), *steady);
        assert!(Arc::ptr_eq(&steady, &live.take_fixed_input().unwrap()));
    }

    #[test]
    fn pending_fixed_input_overflow_preserves_held_actions_and_future_edges() {
        let seat = InputSeatId::PRIMARY;
        let gameplay = ActionContext::gameplay();
        let run = ActionId::try_from("run").unwrap();
        let pulse = ActionId::try_from("dash").unwrap();
        let snapshot = RecordedActions::from_parts(
            [(seat, run.clone(), gameplay.clone(), ActionValue::pressed())],
            [],
            [],
        )
        .unwrap();
        let mut live = ActionState::default();
        live.load_recorded(&snapshot);
        live.track_fixed_input(true);

        for _ in 0..=MAX_FIXED_EDGES {
            assert!(live.pulse(VirtualActionPulse::new(seat, pulse.clone())));
        }

        let mut fixed = FixedActionState::default();
        assert!(matches!(
            fixed.capture_live(&mut live, 1),
            Err(PendingInputLimitExceeded(1))
        ));
        // Live held state and fixed-edge tracking must survive overflow without a full reset.
        assert!(live.value_in(&gameplay, "run").is_some());

        fixed.capture_live(&mut live, 2).unwrap();
        assert!(fixed.pressed("run"));
        assert!(!fixed.just_pressed("dash"));

        assert!(live.pulse(VirtualActionPulse::new(seat, pulse)));
        fixed.capture_live(&mut live, 3).unwrap();
        assert!(fixed.pressed("run"));
        assert!(fixed.just_pressed("dash"));
    }
}
