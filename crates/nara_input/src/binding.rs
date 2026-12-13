//! Typed physical bindings and their action transformations.

use std::time::Duration;

use nara_core::Vec2;

use crate::{
    ActionContext, ActionId, ActionTrigger, ActionValue, AxisDeadZone, AxisValue,
    ButtonTransitionPhase, GamepadAxis, GamepadButton, InputBinding, KeyCode, MouseAxis,
    MouseButton, RadialDeadZone,
};

/// The value domain shared by every binding of an action in one context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ActionValueKind {
    Button,
    Axis,
    Axis2d,
}

/// The signed endpoint contributed while a digital axis binding is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AxisDirection {
    Negative,
    Positive,
}

impl AxisDirection {
    fn endpoint(self, pressed: bool) -> AxisValue {
        match (pressed, self) {
            (false, _) => AxisValue::ZERO,
            (true, Self::Negative) => AxisValue::NEGATIVE,
            (true, Self::Positive) => AxisValue::POSITIVE,
        }
    }
}

/// A source for a native 2D action. Directional buttons map right and up to positive values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Axis2dBinding {
    Digital {
        left: InputBinding,
        right: InputBinding,
        down: InputBinding,
        up: InputBinding,
    },
    Gamepad {
        x: GamepadAxis,
        y: GamepadAxis,
        dead_zone: RadialDeadZone,
    },
    /// Uses the pointer's coordinate convention. Raw motion and cursor movement typically use
    /// positive Y for downward movement.
    MouseMotion {
        x: MouseAxis,
        y: MouseAxis,
        dead_zone: RadialDeadZone,
    },
}

/// Explicit conversion from a physical input to an action value.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum ActionTransform {
    #[default]
    Button,
    AxisButton {
        direction: AxisDirection,
    },
    Axis {
        dead_zone: AxisDeadZone,
        inverted: bool,
    },
    Axis2dButton {
        axis: MouseAxis,
        direction: AxisDirection,
    },
    /// The binding supplies X and `y` supplies Y, sampled from the same device.
    Axis2d {
        y: InputBinding,
        dead_zone: RadialDeadZone,
    },
    /// Use [`ActionBinding::with_trigger`] to attach a trigger to a transformation.
    #[cfg_attr(feature = "serde", serde(skip))]
    Triggered {
        transform: Box<ActionTransform>,
        trigger: ActionTrigger,
    },
}

/// One physical contribution to a typed action in a declared context.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionBinding {
    pub action: ActionId,
    pub input: InputBinding,
    pub context: ActionContext,
    pub transform: ActionTransform,
}

impl ActionBinding {
    pub(crate) fn new(action: ActionId, input: InputBinding, transform: ActionTransform) -> Self {
        Self {
            action,
            input,
            context: ActionContext::default(),
            transform,
        }
    }

    #[must_use]
    pub fn key(action: ActionId, key: KeyCode) -> Self {
        Self::new(action, InputBinding::Key(key), ActionTransform::Button)
    }

    #[must_use]
    pub fn mouse(action: ActionId, button: MouseButton) -> Self {
        Self::new(action, InputBinding::Mouse(button), ActionTransform::Button)
    }

    #[must_use]
    pub fn gamepad_button(action: ActionId, button: GamepadButton) -> Self {
        Self::gamepad_button_raw(action, button.code())
    }

    /// Binds a button using its numeric input code.
    #[must_use]
    pub fn gamepad_button_raw(action: ActionId, button: u16) -> Self {
        Self::new(
            action,
            InputBinding::GamepadButton(button),
            ActionTransform::Button,
        )
    }

    #[must_use]
    pub fn key_axis(action: ActionId, key: KeyCode, direction: AxisDirection) -> Self {
        Self::new(
            action,
            InputBinding::Key(key),
            ActionTransform::AxisButton { direction },
        )
    }

    /// Binds one component of relative mouse movement to a normalized scalar action.
    #[must_use]
    pub fn mouse_motion_axis(action: ActionId, axis: MouseAxis) -> Self {
        Self::analog(
            action,
            InputBinding::MouseMotionAxis(axis),
            AxisDeadZone::NONE,
            false,
        )
    }

    /// Binds one component of scrolling to a normalized scalar action.
    #[must_use]
    pub fn mouse_wheel_axis(action: ActionId, axis: MouseAxis) -> Self {
        Self::analog(
            action,
            InputBinding::MouseWheelAxis(axis),
            AxisDeadZone::NONE,
            false,
        )
    }

    #[must_use]
    pub fn gamepad_axis(
        action: ActionId,
        axis: GamepadAxis,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Self {
        Self::gamepad_axis_raw(action, axis.code(), dead_zone, inverted)
    }

    /// Binds an axis using its numeric input code.
    #[must_use]
    pub fn gamepad_axis_raw(
        action: ActionId,
        axis: u16,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Self {
        Self::analog(action, InputBinding::GamepadAxis(axis), dead_zone, inverted)
    }

    fn analog(
        action: ActionId,
        input: InputBinding,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Self {
        Self::new(
            action,
            input,
            ActionTransform::Axis {
                dead_zone,
                inverted,
            },
        )
    }

    #[must_use]
    pub fn with_context(mut self, context: ActionContext) -> Self {
        self.context = context;
        self
    }

    /// Sets the trigger while preserving the physical binding and its value conversion.
    #[must_use]
    pub fn with_trigger(mut self, trigger: ActionTrigger) -> Self {
        let transform = match self.transform {
            ActionTransform::Triggered { transform, .. } => *transform,
            transform => transform,
        };
        self.transform = if trigger == ActionTrigger::Down {
            transform
        } else {
            ActionTransform::Triggered {
                transform: Box::new(transform),
                trigger,
            }
        };
        self
    }

    #[must_use]
    pub fn with_hold(self, duration: Duration) -> Self {
        self.with_hold_on(duration, crate::TriggerClock::Real)
    }

    #[must_use]
    pub fn with_hold_on(self, duration: Duration, clock: crate::TriggerClock) -> Self {
        self.with_trigger(ActionTrigger::Hold { duration, clock })
    }

    #[must_use]
    pub fn with_tap(self, max_duration: Duration) -> Self {
        self.with_tap_on(max_duration, crate::TriggerClock::Real)
    }

    #[must_use]
    pub fn with_tap_on(self, max_duration: Duration, clock: crate::TriggerClock) -> Self {
        self.with_trigger(ActionTrigger::Tap {
            max_duration,
            clock,
        })
    }

    #[must_use]
    pub fn with_double_tap(self, max_gap: Duration, max_tap_duration: Duration) -> Self {
        self.with_double_tap_on(max_gap, max_tap_duration, crate::TriggerClock::Real)
    }

    #[must_use]
    pub fn with_double_tap_on(
        self,
        max_gap: Duration,
        max_tap_duration: Duration,
        clock: crate::TriggerClock,
    ) -> Self {
        self.with_trigger(ActionTrigger::DoubleTap {
            max_gap,
            max_tap_duration,
            clock,
        })
    }

    #[must_use]
    pub fn with_chord(self, modifiers: &[InputBinding]) -> Self {
        self.with_trigger(ActionTrigger::Chord {
            modifiers: modifiers.to_vec(),
        })
    }

    #[must_use]
    pub fn trigger(&self) -> &ActionTrigger {
        match &self.transform {
            ActionTransform::Triggered { trigger, .. } => trigger,
            _ => &ActionTrigger::Down,
        }
    }

    pub(crate) fn base_transform(&self) -> &ActionTransform {
        match &self.transform {
            ActionTransform::Triggered { transform, .. } => transform,
            transform => transform,
        }
    }

    #[must_use]
    pub fn value_kind(&self) -> ActionValueKind {
        self.transform.value_kind()
    }

    pub(crate) fn inputs(&self) -> impl Iterator<Item = InputBinding> + '_ {
        let y = match self.base_transform() {
            ActionTransform::Axis2d { y, .. } => Some(*y),
            _ => None,
        };
        std::iter::once(self.input)
            .chain(y)
            .chain(self.trigger().modifiers().iter().copied())
    }

    pub(crate) fn is_transform_valid(&self) -> bool {
        match self.base_transform() {
            ActionTransform::Button
            | ActionTransform::AxisButton { .. }
            | ActionTransform::Axis2dButton { .. } => self.input.is_button(),
            ActionTransform::Axis { .. } => {
                matches!(self.input, InputBinding::GamepadAxis(_)) || self.input.is_relative()
            }
            ActionTransform::Axis2d { y, dead_zone } => {
                *y != self.input
                    && dead_zone.is_valid()
                    && matches!(
                        (self.input, *y),
                        (InputBinding::GamepadAxis(_), InputBinding::GamepadAxis(_))
                            | (
                                InputBinding::MouseMotionAxis(_),
                                InputBinding::MouseMotionAxis(_)
                            )
                    )
            }
            ActionTransform::Triggered { .. } => false,
        }
    }

    pub(crate) fn value_for_button(&self, phase: ButtonTransitionPhase) -> Option<ActionValue> {
        if !self.input.is_button() {
            return None;
        }
        let pressed = phase == ButtonTransitionPhase::Pressed;
        match *self.base_transform() {
            ActionTransform::Button => Some(ActionValue::Button(pressed)),
            ActionTransform::AxisButton { direction } => {
                Some(ActionValue::Axis(direction.endpoint(pressed)))
            }
            ActionTransform::Axis2dButton { axis, direction } => {
                let value = direction.endpoint(pressed).get();
                Some(ActionValue::Axis2d(match axis {
                    MouseAxis::X => Vec2::new(value, 0.0),
                    MouseAxis::Y => Vec2::new(0.0, value),
                }))
            }
            _ => None,
        }
    }

    pub(crate) fn value_for_axis(&self, value: AxisValue) -> Option<ActionValue> {
        match (self.input, self.base_transform()) {
            (
                InputBinding::GamepadAxis(_)
                | InputBinding::MouseMotionAxis(_)
                | InputBinding::MouseWheelAxis(_),
                ActionTransform::Axis {
                    dead_zone,
                    inverted,
                },
            ) => {
                let value = dead_zone.apply(value);
                let value = if *inverted {
                    AxisValue::new(-value.get()).ok()?
                } else {
                    value
                };
                Some(ActionValue::Axis(value))
            }
            _ => None,
        }
    }
}

impl ActionTransform {
    fn value_kind(&self) -> ActionValueKind {
        match self {
            ActionTransform::Button => ActionValueKind::Button,
            ActionTransform::AxisButton { .. } | ActionTransform::Axis { .. } => {
                ActionValueKind::Axis
            }
            ActionTransform::Axis2dButton { .. } | ActionTransform::Axis2d { .. } => {
                ActionValueKind::Axis2d
            }
            ActionTransform::Triggered { transform, .. } => transform.value_kind(),
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ActionBinding {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Binding<'a> {
            action: &'a ActionId,
            input: InputBinding,
            context: &'a ActionContext,
            transform: &'a ActionTransform,
            #[serde(skip_serializing_if = "ActionTrigger::is_down")]
            trigger: &'a ActionTrigger,
        }
        Binding {
            action: &self.action,
            input: self.input,
            context: &self.context,
            transform: self.base_transform(),
            trigger: self.trigger(),
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ActionBinding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Binding {
            action: ActionId,
            input: InputBinding,
            context: ActionContext,
            #[serde(default)]
            transform: ActionTransform,
            #[serde(default)]
            trigger: ActionTrigger,
        }
        let Binding {
            action,
            input,
            context,
            transform,
            trigger,
        } = Binding::deserialize(deserializer)?;
        Ok(Self {
            action,
            input,
            context,
            transform,
        }
        .with_trigger(trigger))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_constructors_preserve_button_values_and_reject_axis_samples() {
        let action = ActionId::new("confirm").unwrap();
        for binding in [
            ActionBinding::key(action.clone(), KeyCode::Enter),
            ActionBinding::mouse(action.clone(), MouseButton::Left),
            ActionBinding::gamepad_button_raw(action, u16::MAX),
        ] {
            assert_eq!(binding.transform, ActionTransform::Button);
            assert_eq!(binding.value_kind(), ActionValueKind::Button);
            assert_eq!(
                binding.value_for_button(ButtonTransitionPhase::Pressed),
                Some(ActionValue::pressed())
            );
            assert_eq!(
                binding.value_for_button(ButtonTransitionPhase::Released),
                Some(ActionValue::released())
            );
            assert_eq!(binding.value_for_axis(AxisValue::ZERO), None);
        }
    }

    #[test]
    fn digital_axis_bindings_contribute_signed_endpoints_and_release_to_zero() {
        for (direction, expected) in [
            (AxisDirection::Negative, -1.0),
            (AxisDirection::Positive, 1.0),
        ] {
            for input in [
                InputBinding::Key(KeyCode::ArrowRight),
                InputBinding::Mouse(MouseButton::Other(u16::MAX)),
                InputBinding::GamepadButton(u16::MAX),
            ] {
                let binding = ActionBinding {
                    input,
                    ..ActionBinding::key_axis(
                        ActionId::new("move").unwrap(),
                        KeyCode::ArrowRight,
                        direction,
                    )
                };
                assert_eq!(binding.value_kind(), ActionValueKind::Axis);
                assert_eq!(
                    binding.value_for_button(ButtonTransitionPhase::Pressed),
                    Some(ActionValue::Axis(AxisValue::new(expected).unwrap()))
                );
                assert_eq!(
                    binding.value_for_button(ButtonTransitionPhase::Released),
                    Some(ActionValue::Axis(AxisValue::ZERO))
                );
                assert_eq!(binding.value_for_axis(AxisValue::ZERO), None);
            }
        }
    }

    #[test]
    fn analog_bindings_apply_explicit_dead_zones_and_inversion_to_one_value() {
        for inverted in [false, true] {
            let binding = ActionBinding::gamepad_axis_raw(
                ActionId::new("move").unwrap(),
                u16::MAX,
                AxisDeadZone::new(0.25).unwrap(),
                inverted,
            );
            assert_eq!(binding.value_kind(), ActionValueKind::Axis);
            for (sample, expected) in [
                (-1.0, -1.0),
                (-0.625, -0.5),
                (-0.25, 0.0),
                (0.0, 0.0),
                (0.25, 0.0),
                (0.625, 0.5),
                (1.0, 1.0),
            ] {
                let expected = if inverted { -expected } else { expected };
                assert_eq!(
                    binding.value_for_axis(AxisValue::new(sample).unwrap()),
                    Some(ActionValue::Axis(AxisValue::new(expected).unwrap()))
                );
            }
            for phase in [
                ButtonTransitionPhase::Pressed,
                ButtonTransitionPhase::Released,
            ] {
                assert_eq!(binding.value_for_button(phase), None);
            }
        }
    }

    #[test]
    fn invalid_input_transform_pairs_produce_no_value() {
        let analog = ActionBinding::gamepad_axis(
            ActionId::new("move").unwrap(),
            GamepadAxis::LeftStickX,
            AxisDeadZone::NONE,
            false,
        );
        for binding in [
            ActionBinding {
                input: InputBinding::Key(KeyCode::Space),
                ..analog.clone()
            },
            ActionBinding {
                input: InputBinding::Mouse(MouseButton::Left),
                ..analog.clone()
            },
            ActionBinding {
                input: InputBinding::GamepadButton(0),
                ..analog.clone()
            },
            ActionBinding {
                transform: ActionTransform::Button,
                ..analog.clone()
            },
            ActionBinding {
                transform: ActionTransform::AxisButton {
                    direction: AxisDirection::Positive,
                },
                ..analog
            },
        ] {
            assert_eq!(
                binding.value_for_button(ButtonTransitionPhase::Pressed),
                None
            );
            assert_eq!(
                binding.value_for_button(ButtonTransitionPhase::Released),
                None
            );
            assert_eq!(binding.value_for_axis(AxisValue::new(0.5).unwrap()), None);
        }
    }
}
