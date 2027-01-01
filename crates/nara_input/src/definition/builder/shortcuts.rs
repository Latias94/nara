//! Device-specific builder shortcuts and atomic multi-direction bindings.

use super::{ActionMapBuilder, ActionMapError};
use crate::{
    ActionBinding, ActionContext, ActionId, ActionTransform, Axis2dBinding, AxisDeadZone,
    AxisDirection, GamepadAxis, GamepadButton, InputBinding, KeyCode, MouseAxis, MouseButton,
    RadialDeadZone,
};

impl ActionMapBuilder {
    /// Binds a keyboard button in the declared `gameplay` context.
    pub fn bind_key<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        key: KeyCode,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_key_in(ActionContext::gameplay(), action, key)
    }

    pub fn bind_key_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        key: KeyCode,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::key(action.try_into()?, key).with_context(context))
    }

    pub fn bind_key_axis<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        key: KeyCode,
        direction: AxisDirection,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::key_axis(action.try_into()?, key, direction))
    }

    pub fn bind_mouse<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        button: MouseButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse(action.try_into()?, button))
    }

    pub fn bind_mouse_motion<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: MouseAxis,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse_motion_axis(action.try_into()?, axis))
    }

    pub fn bind_mouse_wheel<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: MouseAxis,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::mouse_wheel_axis(action.try_into()?, axis))
    }

    /// Binds A/D and S/W to the X and Y components of a gameplay action.
    pub fn wasd<A: TryInto<ActionId>>(&mut self, action: A) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.wasd_in(ActionContext::gameplay(), action)
    }

    pub fn wasd_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_direction_keys(
            context,
            action.try_into()?,
            [KeyCode::KeyA, KeyCode::KeyD, KeyCode::KeyS, KeyCode::KeyW],
        )
    }

    /// Binds the arrow keys to the X and Y components of a gameplay action.
    pub fn arrow_keys<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.arrow_keys_in(ActionContext::gameplay(), action)
    }

    pub fn arrow_keys_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_direction_keys(
            context,
            action.try_into()?,
            [
                KeyCode::ArrowLeft,
                KeyCode::ArrowRight,
                KeyCode::ArrowDown,
                KeyCode::ArrowUp,
            ],
        )
    }

    /// Binds the left stick as a 2D action with the default radial dead zone.
    pub fn gamepad_left_stick<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_left_stick_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_left_stick_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Gamepad {
                x: GamepadAxis::LeftStickX,
                y: GamepadAxis::LeftStickY,
                dead_zone: RadialDeadZone::default(),
            },
        )
    }

    /// Binds the right stick as a 2D action with the default radial dead zone.
    pub fn gamepad_right_stick<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_right_stick_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_right_stick_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Gamepad {
                x: GamepadAxis::RightStickX,
                y: GamepadAxis::RightStickY,
                dead_zone: RadialDeadZone::default(),
            },
        )
    }

    /// Binds standard D-pad buttons as a 2D action, with right and up positive.
    pub fn gamepad_dpad<A: TryInto<ActionId>>(
        &mut self,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.gamepad_dpad_in(ActionContext::gameplay(), action)
    }

    pub fn gamepad_dpad_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        let button = |button: GamepadButton| InputBinding::GamepadButton(button.code());
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Digital {
                left: button(GamepadButton::DPadLeft),
                right: button(GamepadButton::DPadRight),
                down: button(GamepadButton::DPadDown),
                up: button(GamepadButton::DPadUp),
            },
        )
    }

    pub fn bind_gamepad_button<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        button: GamepadButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_gamepad_button_in(ActionContext::gameplay(), action, button)
    }

    pub fn bind_gamepad_button_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        button: GamepadButton,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(ActionBinding::gamepad_button(action.try_into()?, button).with_context(context))
    }

    pub fn bind_gamepad_axis<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        axis: GamepadAxis,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_gamepad_axis_in(ActionContext::gameplay(), action, axis, dead_zone, inverted)
    }

    pub fn bind_gamepad_axis_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        axis: GamepadAxis,
        dead_zone: AxisDeadZone,
        inverted: bool,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind(
            ActionBinding::gamepad_axis(action.try_into()?, axis, dead_zone, inverted)
                .with_context(context),
        )
    }

    fn bind_direction_keys(
        &mut self,
        context: ActionContext,
        action: ActionId,
        [left, right, down, up]: [KeyCode; 4],
    ) -> Result<&mut Self, ActionMapError> {
        self.bind_axis_2d_in(
            context,
            action,
            Axis2dBinding::Digital {
                left: InputBinding::Key(left),
                right: InputBinding::Key(right),
                down: InputBinding::Key(down),
                up: InputBinding::Key(up),
            },
        )
    }

    /// Binds a native 2D source in the declared `gameplay` context.
    pub fn bind_axis_2d<A: TryInto<ActionId>>(
        &mut self,
        action: A,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        self.bind_axis_2d_in(ActionContext::gameplay(), action, source)
    }

    /// Adds a complete 2D source atomically. Digital directions are individually rebindable.
    pub fn bind_axis_2d_in<A: TryInto<ActionId>>(
        &mut self,
        context: ActionContext,
        action: A,
        source: Axis2dBinding,
    ) -> Result<&mut Self, ActionMapError>
    where
        ActionMapError: From<A::Error>,
    {
        let action = action.try_into()?;
        let pair = |x, y, dead_zone| {
            ActionBinding::new(action.clone(), x, ActionTransform::Axis2d { y, dead_zone })
                .with_context(context.clone())
        };
        match source {
            Axis2dBinding::Gamepad { x, y, dead_zone } => self.bind(pair(
                InputBinding::GamepadAxis(x.code()),
                InputBinding::GamepadAxis(y.code()),
                dead_zone,
            )),
            Axis2dBinding::MouseMotion { x, y, dead_zone } => self.bind(pair(
                InputBinding::MouseMotionAxis(x),
                InputBinding::MouseMotionAxis(y),
                dead_zone,
            )),
            Axis2dBinding::Digital {
                left,
                right,
                down,
                up,
            } => {
                let previous = (self.bindings.len(), self.payload_bytes);
                for (input, axis, direction) in [
                    (left, MouseAxis::X, AxisDirection::Negative),
                    (right, MouseAxis::X, AxisDirection::Positive),
                    (down, MouseAxis::Y, AxisDirection::Negative),
                    (up, MouseAxis::Y, AxisDirection::Positive),
                ] {
                    let binding = ActionBinding::new(
                        action.clone(),
                        input,
                        ActionTransform::Axis2dButton { axis, direction },
                    )
                    .with_context(context.clone());
                    if let Err(error) = self.bind(binding) {
                        self.bindings.truncate(previous.0);
                        self.slots.truncate(previous.0);
                        self.payload_bytes = previous.1;
                        return Err(error);
                    }
                }
                Ok(self)
            }
        }
    }
}
