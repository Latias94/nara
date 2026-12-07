use nara::ui::{UiValue, data::DataStore};

use crate::desktop::settings::{BindDevice, BindingSlot, ControlAction, Settings};

use super::set;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop) enum SettingControl {
    Master,
    Sfx,
    Muted,
    WindowMode,
    Bloom,
    Shake,
    Rumble,
    Callsign,
}

impl SettingControl {
    const ALL: [Self; 8] = [
        Self::Master,
        Self::Sfx,
        Self::Muted,
        Self::WindowMode,
        Self::Bloom,
        Self::Shake,
        Self::Rumble,
        Self::Callsign,
    ];

    pub(super) fn from_path(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|control| control.path() == name)
    }

    pub(super) const fn path(self) -> &'static str {
        match self {
            Self::Master => "settings.master",
            Self::Sfx => "settings.sfx",
            Self::Muted => "settings.muted",
            Self::WindowMode => "settings.window_mode",
            Self::Bloom => "settings.bloom",
            Self::Shake => "settings.shake",
            Self::Rumble => "settings.rumble",
            Self::Callsign => "settings.callsign",
        }
    }

    pub(in crate::desktop::menu) const fn volume(self) -> Option<VolumeSetting> {
        match self {
            Self::Master => Some(VolumeSetting::Master),
            Self::Sfx => Some(VolumeSetting::Sfx),
            _ => None,
        }
    }

    fn value(self, settings: &Settings) -> UiValue {
        match self {
            Self::Master => UiValue::F64(settings.master.into()),
            Self::Sfx => UiValue::F64(settings.sfx.into()),
            Self::Muted => UiValue::Bool(settings.muted),
            Self::WindowMode => UiValue::I64(i64::from(settings.borderless)),
            Self::Bloom => UiValue::Bool(settings.bloom),
            Self::Shake => UiValue::Bool(settings.shake),
            Self::Rumble => UiValue::Bool(settings.rumble),
            Self::Callsign => UiValue::Str(settings.callsign.as_str().into()),
        }
    }

    pub(in crate::desktop::menu) fn apply(
        self,
        settings: &mut Settings,
        value: &UiValue,
    ) -> Option<UiValue> {
        match (self, value) {
            (Self::Master, value) => settings.master = volume_gain(value)?,
            (Self::Sfx, value) => settings.sfx = volume_gain(value)?,
            (Self::Muted, UiValue::Bool(value)) => settings.muted = *value,
            (Self::WindowMode, UiValue::I64(value @ (0 | 1))) => settings.borderless = *value == 1,
            (Self::Bloom, UiValue::Bool(value)) => settings.bloom = *value,
            (Self::Shake, UiValue::Bool(value)) => settings.shake = *value,
            (Self::Rumble, UiValue::Bool(value)) => settings.rumble = *value,
            (Self::Callsign, UiValue::Str(value)) => settings.set_callsign(value),
            _ => return None,
        }
        Some(self.value(settings))
    }
}

#[derive(Clone, Copy)]
pub(in crate::desktop::menu) enum VolumeSetting {
    Master,
    Sfx,
}

impl VolumeSetting {
    pub(in crate::desktop::menu) const ALL: [Self; 2] = [Self::Master, Self::Sfx];

    pub(super) const fn preview_path(self) -> &'static str {
        match self {
            Self::Master => "settings.master_preview",
            Self::Sfx => "settings.sfx_preview",
        }
    }

    pub(in crate::desktop::menu) const fn committed_gain(self, settings: &Settings) -> f32 {
        match self {
            Self::Master => settings.master,
            Self::Sfx => settings.sfx,
        }
    }
}

pub(in crate::desktop::menu) fn volume_gain(value: &UiValue) -> Option<f32> {
    match value {
        UiValue::F64(value) if value.is_finite() => Some(value.clamp(0.0, 1.0) as f32),
        _ => None,
    }
}

pub(super) fn sync(data: &mut DataStore, settings: &Settings, capture: Option<BindingSlot>) {
    for control in SettingControl::ALL {
        set(data, control.path(), control.value(settings));
    }
    for action in ControlAction::ALL {
        for device in [BindDevice::Keyboard, BindDevice::Gamepad] {
            let slot = BindingSlot { action, device };
            let caption = match (capture == Some(slot), device) {
                (true, BindDevice::Keyboard) => "Press a key…".into(),
                (true, BindDevice::Gamepad) => "Press a button…".into(),
                (false, _) => settings.binding_label(slot),
            };
            let path = format!("bindings.{}_{}", action_key(action), device_key(device));
            set(data, &path, UiValue::Str(caption.into()));
        }
    }
}

pub(super) fn binding_slot(name: &str) -> Option<BindingSlot> {
    let (action, device) = name.strip_prefix("rebind-")?.rsplit_once('-')?;
    let action = ControlAction::ALL
        .into_iter()
        .find(|&key| action_key(key) == action)?;
    let device = [BindDevice::Keyboard, BindDevice::Gamepad]
        .into_iter()
        .find(|&key| device_key(key) == device)?;
    Some(BindingSlot { action, device })
}

const fn action_key(action: ControlAction) -> &'static str {
    match action {
        ControlAction::Up => "up",
        ControlAction::Down => "down",
        ControlAction::Left => "left",
        ControlAction::Right => "right",
        ControlAction::Restart => "restart",
        ControlAction::Pause => "pause",
    }
}

const fn device_key(device: BindDevice) -> &'static str {
    match device {
        BindDevice::Keyboard => "keyboard",
        BindDevice::Gamepad => "gamepad",
    }
}
