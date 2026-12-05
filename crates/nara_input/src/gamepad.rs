use nara_ecs::bevy_ecs::message::Message;

use crate::{AxisValue, ButtonTransitionPhase, InputSeatId, InputWindowId};

macro_rules! standard_controls {
    ($(#[$doc:meta])* $control:ident { $($name:ident = $code:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        #[repr(u16)]
        pub enum $control {
            $($name = $code,)+
        }

        impl $control {
            /// Returns the stable numeric code used in action bindings.
            #[must_use]
            pub const fn code(self) -> u16 {
                self as u16
            }

            /// Resolves a numeric code in the shared standard control set.
            #[must_use]
            pub const fn from_code(code: u16) -> Option<Self> {
                match code {
                    $($code => Some(Self::$name),)+
                    _ => None,
                }
            }
        }
    };
}

standard_controls! {
    /// Standard gamepad button identities.
    GamepadButton {
        South = 0,
        East = 1,
        West = 2,
        North = 3,
        LeftShoulder = 4,
        RightShoulder = 5,
        LeftTrigger = 6,
        RightTrigger = 7,
        Select = 8,
        Start = 9,
        Mode = 10,
        LeftThumb = 11,
        RightThumb = 12,
        DPadUp = 13,
        DPadDown = 14,
        DPadLeft = 15,
        DPadRight = 16,
        C = 17,
        Z = 18,
    }
}

/// Controller family used to choose control labels or glyphs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GamepadLayout {
    Xbox,
    PlayStation,
    Nintendo,
    #[default]
    Generic,
}

impl GamepadLayout {
    /// Uses recognized product names and USB vendor IDs. Browser IDs may embed the vendor ID
    /// in their name (for example, `Vendor: 054c`).
    #[must_use]
    pub fn from_name_and_vendor(name: &str, vendor: Option<u16>) -> Self {
        let name = name.to_ascii_lowercase();
        let has = |markers: &[&str]| markers.iter().any(|marker| name.contains(marker));
        if has(&["playstation", "dualshock", "dualsense", "sixaxis"]) {
            return Self::PlayStation;
        }
        if has(&["nintendo", "joy-con", "joycon", "switch pro"]) {
            return Self::Nintendo;
        }
        if has(&["xbox", "x-box", "xinput"]) {
            return Self::Xbox;
        }
        let vendor = vendor.or_else(|| {
            let (_, suffix) = name.split_once("vendor:")?;
            let hex = suffix.split_ascii_whitespace().next()?;
            u16::from_str_radix(hex, 16).ok()
        });
        match vendor {
            Some(0x045e) => Self::Xbox,
            Some(0x054c) => Self::PlayStation,
            Some(0x057e) => Self::Nintendo,
            _ => Self::Generic,
        }
    }
}

standard_controls! {
    /// Portable normalized gamepad axes. The positive Y direction follows Gilrs mappings.
    /// Trigger axes `LeftZ` and `RightZ` use `0.0` at rest and `1.0` when fully pressed.
    GamepadAxis {
        LeftStickX = 0,
        LeftStickY = 1,
        RightStickX = 2,
        RightStickY = 3,
        LeftZ = 4,
        RightZ = 5,
        DPadX = 6,
        DPadY = 7,
    }
}

/// A connection change or standard gamepad control sample. A producer assigns a fresh
/// connection ID on reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Message)]
pub struct GamepadInput {
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub gamepad: u64,
    pub kind: GamepadInputKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadInputKind {
    Connected,
    Disconnected,
    Button {
        button: GamepadButton,
        phase: ButtonTransitionPhase,
    },
    Axis {
        axis: GamepadAxis,
        value: AxisValue,
    },
}

#[cfg(test)]
mod tests {
    use super::GamepadLayout;

    #[test]
    fn layout_uses_product_names_and_vendor_ids_when_available() {
        use GamepadLayout::{Generic, Nintendo, PlayStation, Xbox};
        for (name, vendor, expected) in [
            ("XBOX Wireless Controller", None, Xbox),
            ("Sony DualSense Wireless Controller", None, PlayStation),
            ("DUALSHOCK 4", None, PlayStation),
            ("Joy-Con (R)", Some(0x1209), Nintendo),
            ("Wireless Controller", Some(0x054c), PlayStation),
            ("HID Gamepad", Some(0x045e), Xbox),
            (
                "Pro Controller (STANDARD GAMEPAD Vendor: 057e Product: 2009)",
                None,
                Nintendo,
            ),
            ("Wireless Controller", None, Generic),
            ("HID Gamepad", Some(0x1209), Generic),
        ] {
            assert_eq!(
                GamepadLayout::from_name_and_vendor(name, vendor),
                expected,
                "{name}"
            );
        }
    }
}
