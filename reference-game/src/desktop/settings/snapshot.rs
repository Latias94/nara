use super::{
    Settings,
    controls::{BUTTONS, BindingSlot, Bindings, CONTROL_COUNT, KEYS, menu_control},
    merge_settings_edits, unit_gain,
};
use nara::{
    input::*,
    reflect::{PackedU16, Schema},
};

#[derive(Clone, Schema)]
#[schema(id = "night-relay.SettingsSnapshot", version = 1)]
pub(in crate::desktop) struct SettingsSnapshotV1 {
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

#[cfg(test)]
impl From<&Settings> for SettingsSnapshotV1 {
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
            keyboard: legacy_keyboard(settings).map(KeyCode::wire_name).join(" "),
            gamepad: PackedU16(legacy_gamepad(settings).map(GamepadButton::code).to_vec()),
        }
    }
}

#[cfg(test)]
fn legacy_keyboard(settings: &Settings) -> [KeyCode; CONTROL_COUNT] {
    super::ControlAction::ALL.map(|action| {
        match settings.binding(BindingSlot {
            action,
            device: super::BindDevice::Keyboard,
        }) {
            InputBinding::Key(k) => k,
            _ => unreachable!(),
        }
    })
}
#[cfg(test)]
fn legacy_gamepad(settings: &Settings) -> [GamepadButton; CONTROL_COUNT] {
    super::ControlAction::ALL.map(|action| {
        match settings.binding(BindingSlot {
            action,
            device: super::BindDevice::Gamepad,
        }) {
            InputBinding::GamepadButton(c) => GamepadButton::from_code(c).unwrap(),
            _ => unreachable!(),
        }
    })
}

impl SettingsSnapshotV1 {
    pub(super) fn migrate(self) -> SettingsSnapshot {
        SettingsSnapshot::from(&self.into_settings())
    }
    fn into_settings(self) -> Settings {
        let keyboard = decode_keyboard(&self.keyboard).unwrap_or(KEYS);
        let gamepad = decode_gamepad(&self.gamepad.0).unwrap_or(BUTTONS);
        let records = BindingSlot::all()
            .filter_map(|slot| {
                let i = slot.action as usize;
                let input = match slot.device {
                    super::BindDevice::Keyboard => InputBinding::Key(keyboard[i]),
                    super::BindDevice::Gamepad => InputBinding::GamepadButton(gamepad[i].code()),
                };
                OverrideRecord::new(slot, input)
            })
            .collect();
        SettingsSnapshot {
            master: self.master,
            sfx: self.sfx,
            muted: self.muted,
            borderless: self.borderless,
            bloom: self.bloom,
            shake: self.shake,
            rumble: self.rumble,
            callsign: self.callsign,
            input_override_records: records,
            ..SettingsSnapshot::from(&Settings::default())
        }
        .into_settings()
    }
}
fn distinct<T: Eq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(index, value)| !values[..index].contains(value))
}
fn decode_keyboard(value: &str) -> Option<[KeyCode; CONTROL_COUNT]> {
    let mut names = value.split_ascii_whitespace();
    let mut keys = KEYS;
    for key in &mut keys {
        *key = KeyCode::from_wire_name(names.next()?)?;
    }
    if names.next().is_some() {
        return None;
    }
    if !distinct(&keys) {
        return None;
    }
    let pause = super::ControlAction::Pause as usize;
    if let Some(escape) = keys.iter().position(|&k| k == KeyCode::Escape) {
        keys.swap(pause, escape)
    } else if menu_control(InputBinding::Key(keys[pause])) {
        keys[pause] = KeyCode::Escape;
    }
    Some(keys)
}

fn decode_gamepad(value: &[u16]) -> Option<[GamepadButton; CONTROL_COUNT]> {
    let codes = <&[u16; CONTROL_COUNT]>::try_from(value).ok()?;
    let mut buttons = BUTTONS;
    for (button, &code) in buttons.iter_mut().zip(codes) {
        *button = GamepadButton::from_code(code)?;
    }
    if !distinct(&buttons) || buttons.contains(&GamepadButton::East) {
        return None;
    }
    let pause = super::ControlAction::Pause as usize;
    if menu_control(InputBinding::GamepadButton(buttons[pause].code())) {
        if let Some(start) = buttons.iter().position(|&b| b == GamepadButton::Start) {
            buttons.swap(pause, start)
        } else {
            buttons[pause] = GamepadButton::Start;
        }
    }
    Some(buttons)
}

#[derive(Clone, nara::reflect::SchemaValue)]
struct OverrideRecord {
    id: String,
    key: Option<String>,
    button: Option<u16>,
}
impl OverrideRecord {
    fn new(slot: BindingSlot, input: InputBinding) -> Option<Self> {
        if input == slot.default_input() {
            return None;
        }
        let (key, button) = match input {
            InputBinding::Key(k) => (Some(k.wire_name().to_owned()), None),
            InputBinding::GamepadButton(code) => (None, Some(code)),
            _ => return None,
        };
        Some(Self {
            id: slot.id().as_str().to_owned(),
            key,
            button,
        })
    }
    fn decode(self) -> Result<(BindingId, BindingOverride), RejectedInputSetting> {
        let id = BindingId::new(self.id).map_err(|_| RejectedInputSetting {
            binding_id: None,
            reason: OverrideRejection::InvalidEncoding,
        })?;
        let reject = |reason| RejectedInputSetting {
            binding_id: Some(id.clone()),
            reason,
        };
        let slot = BindingSlot::all()
            .find(|s| s.id() == id)
            .ok_or_else(|| reject(OverrideRejection::UnknownBinding))?;
        let input = match (self.key, self.button) {
            (Some(key), None) => InputBinding::Key(
                KeyCode::from_wire_name(&key)
                    .ok_or_else(|| reject(OverrideRejection::InvalidControl))?,
            ),
            (None, Some(code)) => InputBinding::GamepadButton(code),
            // Every pilot row must retain one primary per device.
            (None, None) => return Err(reject(OverrideRejection::RequiredActionUnbound)),
            _ => return Err(reject(OverrideRejection::InvalidEncoding)),
        };
        slot.validate(input)
            .map_err(|_| reject(OverrideRejection::InvalidControl))?;
        Ok((id, BindingOverride::Input(input)))
    }
}

#[derive(Clone, Schema)]
#[schema(id = "night-relay.SettingsSnapshot", version = 2)]
pub(in crate::desktop) struct SettingsSnapshot {
    master: f32,
    sfx: f32,
    muted: bool,
    borderless: bool,
    bloom: bool,
    shake: bool,
    rumble: bool,
    callsign: String,
    rumble_intensity: f32,
    reduce_motion: bool,
    confirm_convention: u8,
    input_override_records: Vec<OverrideRecord>,
    #[schema(skip)]
    baseline: Option<Settings>,
    #[schema(skip)]
    previous: Option<Settings>,
}
impl From<&Settings> for SettingsSnapshot {
    fn from(s: &Settings) -> Self {
        Self {
            master: s.master,
            sfx: s.sfx,
            muted: s.muted,
            borderless: s.borderless,
            bloom: s.bloom,
            shake: s.shake,
            rumble: s.rumble,
            callsign: s.callsign.clone(),
            rumble_intensity: s.rumble_intensity,
            reduce_motion: s.reduce_motion,
            confirm_convention: u8::from(s.confirm_convention == ConfirmConvention::EastConfirm),
            input_override_records: BindingSlot::all()
                .filter_map(|slot| OverrideRecord::new(slot, s.binding(slot)))
                .collect(),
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

    pub(in crate::desktop) fn into_settings(self) -> Settings {
        let defaults = Settings::default();
        let recovery = recover(self.input_override_records).expect("static pilot defaults");
        let mut s = Settings {
            master: unit_gain(self.master, defaults.master),
            sfx: unit_gain(self.sfx, defaults.sfx),
            muted: self.muted,
            borderless: self.borderless,
            bloom: self.bloom,
            shake: self.shake,
            rumble: self.rumble,
            rumble_intensity: unit_gain(self.rumble_intensity, 1.),
            reduce_motion: self.reduce_motion,
            confirm_convention: if self.confirm_convention == 1 {
                ConfirmConvention::EastConfirm
            } else {
                ConfirmConvention::SouthConfirm
            },
            callsign: String::new(),
            bindings: Bindings::from_model(&recovery.model).expect("validated pilot controls"),
        };
        s.set_callsign(&self.callsign);
        s
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::desktop) fn with_invalid_override(mut self) -> Self {
        self.input_override_records.push(OverrideRecord {
            id: "pilot.left.gamepad".into(),
            key: None,
            button: Some(u16::MAX),
        });
        self
    }
}
fn recover(records: Vec<OverrideRecord>) -> Result<InputSettingsRecovery, ActionMapError> {
    let defaults = Bindings::defaults()?.compile()?;
    let envelope = InputSettingsOverrides {
        seat: InputSeatId::PRIMARY,
        bindings: Default::default(),
        calibration: None,
        calibration_scope: Default::default(),
    };
    InputSettingsModel::recover_entries(
        &defaults,
        envelope,
        records.into_iter().map(OverrideRecord::decode),
    )
}
#[cfg(test)]
mod tests {
    use super::super::CALLSIGN_MAX_CHARS;
    use super::*;

    #[test]
    fn invalid_saved_device_bindings_fall_back_independently() {
        let mut snapshot = SettingsSnapshotV1::from(&Settings::default());
        snapshot.master = 0.42;
        snapshot.callsign = format!("\n{}END", "飞".repeat(CALLSIGN_MAX_CHARS));
        snapshot.keyboard = "KeyJ KeyJ KeyA KeyD KeyR Escape".into();
        snapshot.gamepad.0[0] = GamepadButton::North.code();
        let loaded = snapshot.into_settings();
        assert_eq!(legacy_keyboard(&loaded), KEYS);
        assert_eq!(legacy_gamepad(&loaded)[0], GamepadButton::North);
        assert_eq!(loaded.master, 0.42);
        assert_eq!(loaded.callsign, "飞".repeat(CALLSIGN_MAX_CHARS));

        let mut snapshot = SettingsSnapshotV1::from(&loaded);
        snapshot.keyboard = "KeyJ KeyS KeyA KeyD KeyR Escape".into();
        snapshot.gamepad.0[0] = GamepadButton::East.code();
        let loaded = snapshot.into_settings();
        assert_eq!(legacy_keyboard(&loaded)[0], KeyCode::KeyJ);
        assert_eq!(legacy_gamepad(&loaded), BUTTONS);
    }

    #[test]
    fn saved_pause_conflicts_are_repaired_without_resetting_other_edits() {
        let mut snapshot = SettingsSnapshotV1::from(&Settings::default());
        snapshot.keyboard = "Escape KeyJ KeyA KeyD KeyR Enter".into();
        snapshot.gamepad.0[0] = GamepadButton::Start.code();
        snapshot.gamepad.0[5] = GamepadButton::DPadUp.code();
        snapshot.gamepad.0[4] = GamepadButton::North.code();

        let loaded = snapshot.into_settings();
        assert_eq!(legacy_keyboard(&loaded)[0], KeyCode::Enter);
        assert_eq!(legacy_keyboard(&loaded)[1], KeyCode::KeyJ);
        assert_eq!(legacy_keyboard(&loaded)[5], KeyCode::Escape);
        assert_eq!(legacy_gamepad(&loaded)[0], GamepadButton::DPadUp);
        assert_eq!(legacy_gamepad(&loaded)[4], GamepadButton::North);
        assert_eq!(legacy_gamepad(&loaded)[5], GamepadButton::Start);
    }
}
