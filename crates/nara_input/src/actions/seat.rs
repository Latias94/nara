use super::*;
use crate::{MAX_ACTION_IDENTIFIER_BYTES, RadialDeadZone};

impl ActionState {
    #[must_use]
    pub fn button(&self, action: &str) -> bool {
        self.pressed(action)
    }

    #[must_use]
    pub fn pressed(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).pressed(action)
    }

    #[must_use]
    pub fn pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY)
            .pressed_in(context, action)
    }

    #[must_use]
    pub fn axis(&self, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).axis(action)
    }

    #[must_use]
    pub fn axis_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).axis_in(context, action)
    }

    #[must_use]
    pub fn axis_2d(&self, action: &str) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY).axis_2d(action)
    }

    #[must_use]
    pub fn axis_2d_in(&self, context: &ActionContext, action: &str) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY)
            .axis_2d_in(context, action)
    }

    #[must_use]
    pub fn axis_2d_with_deadzone(&self, action: &str, dead_zone: RadialDeadZone) -> Vec2 {
        self.for_seat(InputSeatId::PRIMARY)
            .axis_2d_with_deadzone(action, dead_zone)
    }

    #[must_use]
    pub fn just_pressed(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).just_pressed(action)
    }

    #[must_use]
    pub fn just_pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY)
            .just_pressed_in(context, action)
    }

    #[must_use]
    pub fn just_released(&self, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY).just_released(action)
    }

    #[must_use]
    pub fn just_released_in(&self, context: &ActionContext, action: &str) -> bool {
        self.for_seat(InputSeatId::PRIMARY)
            .just_released_in(context, action)
    }

    #[must_use]
    pub fn value(&self, action: &str) -> Option<ActionValue> {
        self.for_seat(InputSeatId::PRIMARY).value(action)
    }

    #[must_use]
    pub fn value_in(&self, context: &ActionContext, action: &str) -> Option<ActionValue> {
        self.for_seat(InputSeatId::PRIMARY)
            .value_in(context, action)
    }

    /// The furthest hold progress, from zero to one, for this action's primary-seat bindings.
    #[must_use]
    pub fn trigger_progress(&self, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY).trigger_progress(action)
    }

    #[must_use]
    pub fn trigger_progress_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.for_seat(InputSeatId::PRIMARY)
            .trigger_progress_in(context, action)
    }

    #[must_use]
    pub const fn for_seat(&self, seat: InputSeatId) -> ActionSeat<'_> {
        ActionSeat { state: self, seat }
    }

    /// Visible action values for the primary seat, in action identifier order.
    pub fn context_actions<'a>(
        &'a self,
        context: &'a ActionContext,
    ) -> impl Iterator<Item = (&'a ActionId, ActionValue)> + 'a {
        self.for_seat(InputSeatId::PRIMARY).context_actions(context)
    }

    #[must_use]
    pub fn edges(&self) -> &[ActionEdge] {
        &self.edges.frame
    }

    pub(crate) fn clear_edges(&mut self) {
        self.edges.frame.clear();
    }
}

/// Reads actions for a selected seat. Unqualified names use its `gameplay` context.
#[derive(Debug, Clone, Copy)]
pub struct ActionSeat<'a> {
    state: &'a ActionState,
    seat: InputSeatId,
}

impl<'a> ActionSeat<'a> {
    #[must_use]
    pub fn button(&self, action: &str) -> bool {
        self.pressed(action)
    }

    #[must_use]
    pub fn pressed(&self, action: &str) -> bool {
        self.is_pressed(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.is_pressed(context.as_str(), action)
    }

    #[must_use]
    pub fn axis(&self, action: &str) -> f32 {
        self.scalar(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn axis_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.scalar(context.as_str(), action)
    }

    /// Reads a native 2D value with independent `<action>.x` and `<action>.y` scalar fallback.
    #[must_use]
    pub fn axis_2d(&self, action: &str) -> Vec2 {
        self.vector(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn axis_2d_in(&self, context: &ActionContext, action: &str) -> Vec2 {
        self.vector(context.as_str(), action)
    }

    #[must_use]
    pub fn axis_2d_with_deadzone(&self, action: &str, dead_zone: RadialDeadZone) -> Vec2 {
        dead_zone.apply(self.axis_2d(action))
    }

    /// Reports a gameplay action starting in the current frame.
    #[must_use]
    pub fn just_pressed(&self, action: &str) -> bool {
        self.has_edge(ActionContext::GAMEPLAY_NAME, action, ActionPhase::Started)
    }

    #[must_use]
    pub fn just_pressed_in(&self, context: &ActionContext, action: &str) -> bool {
        self.has_edge(context.as_str(), action, ActionPhase::Started)
    }

    /// Reports a gameplay action ending in the current frame.
    #[must_use]
    pub fn just_released(&self, action: &str) -> bool {
        self.has_edge(ActionContext::GAMEPLAY_NAME, action, ActionPhase::Released)
    }

    #[must_use]
    pub fn just_released_in(&self, context: &ActionContext, action: &str) -> bool {
        self.has_edge(context.as_str(), action, ActionPhase::Released)
    }

    #[must_use]
    pub fn trigger_progress(&self, action: &str) -> f32 {
        self.progress(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn trigger_progress_in(&self, context: &ActionContext, action: &str) -> f32 {
        self.progress(context.as_str(), action)
    }

    #[must_use]
    pub fn value(&self, action: &str) -> Option<ActionValue> {
        self.active_value(ActionContext::GAMEPLAY_NAME, action)
    }

    #[must_use]
    pub fn value_in(&self, context: &ActionContext, action: &str) -> Option<ActionValue> {
        self.active_value(context.as_str(), action)
    }

    /// Visible action values in the selected seat and context, in action identifier order.
    pub fn context_actions(
        self,
        context: &'a ActionContext,
    ) -> impl Iterator<Item = (&'a ActionId, ActionValue)> + 'a {
        use std::ops::Bound::{Included, Unbounded};

        let start = (self.seat, context.as_str(), "");
        self.state
            .held
            .range::<dyn ActionAddress, _>((Included(&start as &dyn ActionAddress), Unbounded))
            .take_while(move |(key, _)| key.seat == self.seat && &key.context == context)
            .filter_map(|(key, held)| held.visible.then_some((&key.action, held.value)))
    }

    fn active_value(&self, context: &str, action: &str) -> Option<ActionValue> {
        self.held(context, action)
            .filter(|held| held.visible)
            .map(|held| held.value)
    }

    pub fn edges(&self) -> impl Iterator<Item = &ActionEdge> + '_ {
        self.state
            .edges()
            .iter()
            .filter(|edge| edge.seat == self.seat)
    }

    fn has_edge(&self, context: &str, action: &str, phase: ActionPhase) -> bool {
        self.edges().any(|edge| {
            edge.phase == phase
                && edge.action.as_str() == action
                && edge.context.as_str() == context
        })
    }

    fn is_pressed(&self, context: &str, action: &str) -> bool {
        self.held(context, action)
            .is_some_and(|held| held.value == ActionValue::pressed())
    }

    fn scalar(&self, context: &str, action: &str) -> f32 {
        match self.held(context, action).map(|held| held.value) {
            Some(ActionValue::Axis(value)) => value.get(),
            _ => 0.0,
        }
    }

    fn vector(&self, context: &str, action: &str) -> Vec2 {
        if let Some(ActionValue::Axis2d(value)) = self.held(context, action).map(|held| held.value)
        {
            return value;
        }
        if action.len() > MAX_ACTION_IDENTIFIER_BYTES - 2 {
            return Vec2::ZERO;
        }
        let mut name = [0; MAX_ACTION_IDENTIFIER_BYTES];
        let name = &mut name[..action.len() + 2];
        name[..action.len()].copy_from_slice(action.as_bytes());
        let mut axis = |suffix: &[u8; 2]| {
            name[action.len()..].copy_from_slice(suffix);
            self.scalar(
                context,
                str::from_utf8(name).expect("a name with an ASCII suffix"),
            )
        };
        Vec2::new(axis(b".x"), axis(b".y"))
    }

    fn progress(&self, context: &str, action: &str) -> f32 {
        self.held(context, action).map_or(0.0, |held| held.progress)
    }

    fn held(&self, context: &str, action: &str) -> Option<&HeldAction> {
        self.state
            .held
            .get(&(self.seat, context, action) as &dyn ActionAddress)
    }
}
