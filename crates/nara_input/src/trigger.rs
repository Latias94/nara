use std::time::Duration;

use crate::{ActionValue, InputBinding};

/// Controls when a binding contributes to its action. Durations use elapsed real frame time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum ActionTrigger {
    #[default]
    Down,
    /// Starts once at the threshold and stays active through release.
    Hold { duration: Duration },
    /// Produces a frame pulse on a release at or before the deadline.
    Tap { max_duration: Duration },
    /// Produces a frame pulse on the second valid release. The gap runs from the first release
    /// to the second press on the same control.
    DoubleTap {
        max_gap: Duration,
        max_tap_duration: Duration,
    },
    /// Requires all specified buttons to be held in the same window and seat.
    Chord { modifiers: Vec<InputBinding> },
}

impl ActionTrigger {
    #[cfg(feature = "serde")]
    pub(crate) fn is_down(&self) -> bool {
        matches!(self, Self::Down)
    }

    pub(crate) fn modifiers(&self) -> &[InputBinding] {
        match self {
            Self::Chord { modifiers } => modifiers,
            _ => &[],
        }
    }

    pub(crate) fn is_timed(&self) -> bool {
        matches!(
            self,
            Self::Hold { .. } | Self::Tap { .. } | Self::DoubleTap { .. }
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct TriggerTiming {
    pressed_at: Option<Duration>,
    first_release: Option<Duration>,
    second_tap: bool,
}

impl TriggerTiming {
    pub(super) fn waiting_for_second_tap(&self) -> bool {
        self.first_release.is_some()
    }

    pub(super) fn sample(
        &mut self,
        trigger: &ActionTrigger,
        now: Duration,
        before: ActionValue,
        input: ActionValue,
    ) -> ActionValue {
        if input.is_active() {
            if self.pressed_at.is_none() {
                self.pressed_at = Some(now);
                self.second_tap = self.first_release.take().is_some_and(|released| {
                    matches!(trigger, ActionTrigger::DoubleTap { max_gap, .. } if now.saturating_sub(released) <= *max_gap)
                });
            }
            return self.held_value(trigger, now, input);
        }

        if let Some(start) = self.pressed_at.take() {
            let elapsed = now.saturating_sub(start);
            match *trigger {
                ActionTrigger::Tap { max_duration } if elapsed <= max_duration => return before,
                ActionTrigger::DoubleTap {
                    max_tap_duration, ..
                } if elapsed <= max_tap_duration => {
                    if self.second_tap {
                        return before;
                    }
                    self.first_release = Some(now);
                }
                _ => {}
            }
        }
        input
    }

    pub(super) fn advance(
        &mut self,
        trigger: &ActionTrigger,
        now: Duration,
        input: ActionValue,
    ) -> ActionValue {
        if let ActionTrigger::DoubleTap { max_gap, .. } = trigger
            && self
                .first_release
                .is_some_and(|released| now.saturating_sub(released) > *max_gap)
        {
            self.first_release = None;
        }
        self.held_value(trigger, now, input)
    }

    fn held_value(
        &self,
        trigger: &ActionTrigger,
        now: Duration,
        input: ActionValue,
    ) -> ActionValue {
        if let ActionTrigger::Hold { duration } = trigger
            && self
                .pressed_at
                .is_some_and(|start| now.saturating_sub(start) >= *duration)
        {
            return input;
        }
        ActionValue::neutral(input.kind())
    }

    pub(super) fn progress(&self, trigger: &ActionTrigger, now: Duration) -> f32 {
        if let (ActionTrigger::Hold { duration }, Some(start)) = (trigger, self.pressed_at) {
            if duration.is_zero() {
                return 1.0;
            }
            return (now.saturating_sub(start).as_secs_f64() / duration.as_secs_f64()).min(1.0)
                as f32;
        }
        0.0
    }
}
