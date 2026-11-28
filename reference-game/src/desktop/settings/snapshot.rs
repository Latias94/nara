use nara::{
    input::{GamepadButton, KeyCode},
    prelude::Component,
    reflect::{PackedU16, Schema},
};

use super::{
    Settings,
    controls::{Bindings, CONTROL_COUNT},
    unit_gain,
};

#[derive(Component, Schema)]
#[schema(id = "night-relay.SettingsSnapshot", version = 1)]
pub(super) struct SettingsSnapshot {
    master: f32,
    sfx: f32,
    muted: bool,
    borderless: bool,
    bloom: bool,
    shake: bool,
    rumble: bool,
    callsign: String,
    keyboard: String,
    gamepad: PackedU16,
}

impl From<&Settings> for SettingsSnapshot {
    fn from(settings: &Settings) -> Self {
        Self {
            master: settings.master,
            sfx: settings.sfx,
            muted: settings.muted,
            borderless: settings.borderless,
            bloom: settings.bloom,
            shake: settings.shake,
            rumble: settings.rumble,
            callsign: settings.callsign.clone(),
            keyboard: settings.bindings.keyboard.map(KeyCode::wire_name).join(" "),
            gamepad: PackedU16(settings.bindings.gamepad.map(GamepadButton::code).to_vec()),
        }
    }
}

impl SettingsSnapshot {
    pub(super) fn into_settings(self) -> Settings {
        let defaults = Settings::default();
        let keyboard = decode_keyboard(&self.keyboard).unwrap_or_else(|| {
            eprintln!("Night Relay restored defaults for invalid keyboard bindings");
            Bindings::DEFAULT.keyboard
        });
        let gamepad = decode_gamepad(self.gamepad.as_ref()).unwrap_or_else(|| {
            eprintln!("Night Relay restored defaults for invalid gamepad bindings");
            Bindings::DEFAULT.gamepad
        });
        let mut settings = Settings {
            master: unit_gain(self.master, defaults.master),
            sfx: unit_gain(self.sfx, defaults.sfx),
            muted: self.muted,
            borderless: self.borderless,
            bloom: self.bloom,
            shake: self.shake,
            rumble: self.rumble,
            callsign: String::new(),
            bindings: Bindings { keyboard, gamepad },
        };
        settings.set_callsign(&self.callsign);
        settings
    }
}

fn decode_keyboard(value: &str) -> Option<[KeyCode; CONTROL_COUNT]> {
    let mut names = value.split_ascii_whitespace();
    let mut keys = Bindings::DEFAULT.keyboard;
    for key in &mut keys {
        *key = KeyCode::from_wire_name(names.next()?)?;
    }
    (names.next().is_none() && Bindings::valid_keyboard(&keys)).then_some(keys)
}

fn decode_gamepad(value: &[u16]) -> Option<[GamepadButton; CONTROL_COUNT]> {
    let codes = <&[u16; CONTROL_COUNT]>::try_from(value).ok()?;
    let mut buttons = Bindings::DEFAULT.gamepad;
    for (button, &code) in buttons.iter_mut().zip(codes) {
        *button = GamepadButton::from_code(code)?;
    }
    Bindings::valid_gamepad(&buttons).then_some(buttons)
}

#[cfg(test)]
mod tests {
    use super::super::CALLSIGN_MAX_CHARS;
    use super::*;

    #[test]
    fn invalid_saved_device_bindings_fall_back_independently() {
        let mut snapshot = SettingsSnapshot::from(&Settings::default());
        snapshot.master = 0.42;
        snapshot.callsign = format!("\n{}END", "飞".repeat(CALLSIGN_MAX_CHARS));
        snapshot.keyboard = "KeyJ KeyJ KeyA KeyD KeyR Escape".into();
        snapshot.gamepad.0[0] = GamepadButton::North.code();
        let loaded = snapshot.into_settings();
        assert_eq!(loaded.bindings.keyboard, Bindings::DEFAULT.keyboard);
        assert_eq!(loaded.bindings.gamepad[0], GamepadButton::North);
        assert_eq!(loaded.master, 0.42);
        assert_eq!(loaded.callsign, "飞".repeat(CALLSIGN_MAX_CHARS));

        let mut snapshot = SettingsSnapshot::from(&loaded);
        snapshot.keyboard = "KeyJ KeyS KeyA KeyD KeyR Escape".into();
        snapshot.gamepad.0[0] = GamepadButton::East.code();
        let loaded = snapshot.into_settings();
        assert_eq!(loaded.bindings.keyboard[0], KeyCode::KeyJ);
        assert_eq!(loaded.bindings.gamepad, Bindings::DEFAULT.gamepad);
    }
}
