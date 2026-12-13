use std::{error::Error, fmt, ops::Deref};

use nara_app::FixedTime;
use nara_ecs::{DetectChangesMut, Res, ResMut, Resource, error::BevyError};

use crate::{
    ActionBuffer, ActionContext, ActionEdge, ActionId, ActionMaps, ActionState, ActionValue,
    InputSeatId, MAX_ACTION_BINDINGS, MAX_SEAT_ACTION_MAPS,
};

#[cfg(feature = "replay")]
use crate::replay::FixedInputReplay;

pub(crate) const MAX_FIXED_HELD_ACTIONS: usize = MAX_ACTION_BINDINGS * MAX_SEAT_ACTION_MAPS;
pub(crate) const MAX_FIXED_EDGES: usize = 2 * MAX_FIXED_HELD_ACTIONS;

/// Resolved actions for `FixedUpdate`. Each tick sees the latest held values. Ordered edges,
/// relative motion, and tap pulses accumulate between ticks and are consumed exactly once.
/// Read [`ActionState`] instead for display-frame input in `Update`.
#[derive(Debug, Default, Resource)]
pub struct FixedActionState(pub(crate) ActionState);

impl Deref for FixedActionState {
    type Target = ActionState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FixedActionState {
    pub(crate) fn capture_live(
        &mut self,
        live: &mut ActionState,
        tick: u64,
    ) -> Result<(), PendingInputLimitExceeded> {
        let actions = live
            .take_fixed_input()
            .ok_or(PendingInputLimitExceeded(tick))?;
        self.0.load_recorded(&actions);
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PendingInputLimitExceeded(pub(crate) u64);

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

/// A resolved fixed-input snapshot. Scripted headless drivers can construct held values directly.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(
    all(feature = "serde", feature = "replay"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RecordedActions {
    #[cfg_attr(
        all(feature = "serde", feature = "replay"),
        serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>")
    )]
    pub(crate) held: Vec<(InputSeatId, ActionId, ActionContext, ActionValue)>,
    #[cfg_attr(
        all(feature = "serde", feature = "replay"),
        serde(deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_EDGES>")
    )]
    pub(crate) edges: Vec<ActionEdge>,
    #[cfg_attr(
        all(feature = "serde", feature = "replay"),
        serde(
            default,
            deserialize_with = "crate::replay::bounded::vec::<_, _, MAX_FIXED_HELD_ACTIONS>"
        )
    )]
    pub(crate) progress: Vec<(InputSeatId, ActionId, ActionContext, f32)>,
}

pub(crate) fn publish_fixed_actions(
    time: Res<FixedTime>,
    maps: Res<ActionMaps>,
    mut live: ResMut<ActionState>,
    mut fixed: ResMut<FixedActionState>,
    mut buffer: ResMut<ActionBuffer>,
    #[cfg(feature = "replay")] replay: Option<ResMut<FixedInputReplay>>,
) -> Result<(), BevyError> {
    let live = live.bypass_change_detection();
    live.advance_fixed(&maps, time.elapsed());
    #[cfg(feature = "replay")]
    if let Some(mut replay) = replay {
        if replay.take_clear_buffer() {
            buffer.clear();
        }
        replay.capture_tick(&time, live, &mut fixed)?;
        buffer.advance(time.delta(), fixed.edges());
        return Ok(());
    }
    fixed
        .capture_live(live, time.tick())
        .map_err(BevyError::error)?;
    buffer.advance(time.delta(), fixed.edges());
    Ok(())
}
