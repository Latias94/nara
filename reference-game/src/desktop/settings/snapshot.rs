use nara::{
    input::{GamepadButton, KeyCode},
    prelude::Component,
    reflect::{PackedU16, Schema},
};

use super::{
    Settings,
    controls::{Bindings, CONTROL_COUNT},
    merge_settings_edits, unit_gain,
};

#[derive(Clone, Component, Schema)]
#[schema(id = "night-relay.SettingsSnapshot", version = 1)]
pub(in crate::desktop) struct SettingsSnapshot {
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
    #[schema(skip)]
    baseline: Option<Settings>,
    #[schema(skip)]
    previous: Option<Settings>,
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
            baseline: None,
            previous: None,
        }
    }
}

impl SettingsSnapshot {
    pub(super) fn checkpoint(
        edited: &Settings,
        baseline: &Settings,
        previous: Option<&Settings>,
    ) -> Self {
        Self {
            baseline: Some(baseline.clone()),
            previous: previous.cloned(),
            ..Self::from(edited)
        }
    }

    pub(super) fn merge(local: &Self, remote: &Self) -> Self {
        let Some(baseline) = &local.baseline else {
            return local.clone();
        };
        let mut edited = local.clone().into_settings();
        merge_settings_edits(
            &mut edited,
            baseline,
            local.previous.as_ref(),
            &remote.clone().into_settings(),
        );
        Self::from(&edited)
    }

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
    if names.next().is_some() {
        return None;
    }
    Bindings::recover_keyboard(keys)
}

fn decode_gamepad(value: &[u16]) -> Option<[GamepadButton; CONTROL_COUNT]> {
    let codes = <&[u16; CONTROL_COUNT]>::try_from(value).ok()?;
    let mut buttons = Bindings::DEFAULT.gamepad;
    for (button, &code) in buttons.iter_mut().zip(codes) {
        *button = GamepadButton::from_code(code)?;
    }
    Bindings::recover_gamepad(buttons)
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

    #[test]
    fn saved_pause_conflicts_are_repaired_without_resetting_other_edits() {
        let mut snapshot = SettingsSnapshot::from(&Settings::default());
        snapshot.keyboard = "Escape KeyJ KeyA KeyD KeyR Enter".into();
        snapshot.gamepad.0[0] = GamepadButton::Start.code();
        snapshot.gamepad.0[5] = GamepadButton::DPadUp.code();
        snapshot.gamepad.0[4] = GamepadButton::North.code();

        let loaded = snapshot.into_settings();
        assert_eq!(loaded.bindings.keyboard[0], KeyCode::Enter);
        assert_eq!(loaded.bindings.keyboard[1], KeyCode::KeyJ);
        assert_eq!(loaded.bindings.keyboard[5], KeyCode::Escape);
        assert_eq!(loaded.bindings.gamepad[0], GamepadButton::DPadUp);
        assert_eq!(loaded.bindings.gamepad[4], GamepadButton::North);
        assert_eq!(loaded.bindings.gamepad[5], GamepadButton::Start);
    }
}
