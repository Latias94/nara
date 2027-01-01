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
            recording::sort_actions(rows);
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

mod recording;
pub(crate) use recording::valid_value;
pub use recording::{
    RecordedActionProgress, RecordedActions, RecordedActionsError, RecordedHeldAction,
    predict_next_tick_input,
};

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
mod tests;
