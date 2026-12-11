use ::gilrs::{Axis, Button};

use crate::{GamepadAxis, GamepadButton};

macro_rules! native_controls {
    ($convert:ident, $controls:ident, $control:ident, $native:ident;
     $($variant:ident => $mapped:ident),+ $(,)?) => {
        pub(super) const $controls: &[$native] = &[$($native::$mapped,)+];

        pub(super) fn $convert(value: $native) -> Option<$control> {
            match value {
                $($native::$mapped => Some($control::$variant),)+
                _ => None,
            }
        }
    };
}

native_controls! {
    button_from_native, BUTTONS, GamepadButton, Button;
    South => South,
    East => East,
    West => West,
    North => North,
    LeftShoulder => LeftTrigger,
    RightShoulder => RightTrigger,
    LeftTrigger => LeftTrigger2,
    RightTrigger => RightTrigger2,
    Select => Select,
    Start => Start,
    Mode => Mode,
    LeftThumb => LeftThumb,
    RightThumb => RightThumb,
    DPadUp => DPadUp,
    DPadDown => DPadDown,
    DPadLeft => DPadLeft,
    DPadRight => DPadRight,
    C => C,
    Z => Z,
}

native_controls! {
    axis_from_native, AXES, GamepadAxis, Axis;
    LeftStickX => LeftStickX,
    LeftStickY => LeftStickY,
    RightStickX => RightStickX,
    RightStickY => RightStickY,
    LeftZ => LeftZ,
    RightZ => RightZ,
    DPadX => DPadX,
    DPadY => DPadY,
}
