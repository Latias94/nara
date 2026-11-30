use nara::ui::{UiDocument, UiValue};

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
    pub(super) fn from_path(name: &str) -> Option<Self> {
        [
            Self::Master,
            Self::Sfx,
            Self::Muted,
            Self::WindowMode,
            Self::Bloom,
            Self::Shake,
            Self::Rumble,
            Self::Callsign,
        ]
        .into_iter()
        .find(|control| control.path() == name)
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
}

pub(super) const CALLSIGN_PLACEHOLDER: &str = "menu.callsign_placeholder";

pub(super) fn sync(document: &mut UiDocument, settings: &Settings, capture: Option<BindingSlot>) {
    let callsign_focused = document.tree().focused().is_some_and(|node| {
        document.tree().key(node) == Some("callsign") && document.tree().is_text_editing(node)
    });
    let data = document.data_mut();
    for (control, value) in [
        (SettingControl::Master, UiValue::F64(settings.master.into())),
        (SettingControl::Sfx, UiValue::F64(settings.sfx.into())),
        (SettingControl::Muted, UiValue::Bool(settings.muted)),
        (
            SettingControl::WindowMode,
            UiValue::Bool(settings.borderless),
        ),
        (SettingControl::Bloom, UiValue::Bool(settings.bloom)),
        (SettingControl::Shake, UiValue::Bool(settings.shake)),
        (SettingControl::Rumble, UiValue::Bool(settings.rumble)),
        (
            SettingControl::Callsign,
            UiValue::Str(settings.callsign.as_str().into()),
        ),
    ] {
        set(data, control.path(), value);
    }
    for (path, value) in [
        ("settings.master_label", settings.master),
        ("settings.sfx_label", settings.sfx),
    ] {
        set(
            data,
            path,
            UiValue::Str(format!("{:.0}%", value * 100.0).into()),
        );
    }
    set(
        data,
        CALLSIGN_PLACEHOLDER,
        UiValue::Bool(settings.callsign.is_empty() && !callsign_focused),
    );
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
