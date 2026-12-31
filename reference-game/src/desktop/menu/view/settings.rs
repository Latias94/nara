use nara::input::ConfirmConvention;
use nara::render_data::RenderQualityTier;
use nara::ui::{UiValue, data::DataStore};

use crate::desktop::settings::{BindDevice, BindingSlot, Prompts, Settings};

use super::set;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop) enum SettingControl {
    Master,
    Sfx,
    Muted,
    WindowMode,
    Quality,
    Bloom,
    Shake,
    Rumble,
    Intensity,
    ReduceMotion,
    EastConfirm,
    Callsign,
}

impl SettingControl {
    const ALL: [Self; 12] = [
        Self::Master,
        Self::Sfx,
        Self::Muted,
        Self::WindowMode,
        Self::Quality,
        Self::Bloom,
        Self::Shake,
        Self::Rumble,
        Self::Intensity,
        Self::ReduceMotion,
        Self::EastConfirm,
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
            Self::Quality => "settings.quality",
            Self::Bloom => "settings.bloom",
            Self::Shake => "settings.shake",
            Self::Rumble => "settings.rumble",
            Self::Intensity => "settings.intensity",
            Self::ReduceMotion => "settings.reduce_motion",
            Self::EastConfirm => "settings.east_confirm",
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
            Self::Quality => UiValue::I64(settings.quality as i64),
            Self::Bloom => UiValue::Bool(settings.bloom),
            Self::Shake => UiValue::Bool(settings.shake),
            Self::Rumble => UiValue::Bool(settings.rumble),
            Self::Intensity => UiValue::F64(settings.rumble_intensity.into()),
            Self::ReduceMotion => UiValue::Bool(settings.reduce_motion),
            Self::EastConfirm => {
                UiValue::Bool(settings.confirm_convention == ConfirmConvention::EastConfirm)
            }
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
            (Self::Quality, UiValue::I64(index)) => {
                settings.quality = *RenderQualityTier::ALL.get(usize::try_from(*index).ok()?)?
            }
            (Self::Bloom, UiValue::Bool(value)) => settings.bloom = *value,
            (Self::Shake, UiValue::Bool(value)) => settings.shake = *value,
            (Self::Rumble, UiValue::Bool(value)) => settings.rumble = *value,
            (Self::Intensity, value) => settings.rumble_intensity = volume_gain(value)?,
            (Self::ReduceMotion, UiValue::Bool(value)) => settings.reduce_motion = *value,
            (Self::EastConfirm, UiValue::Bool(value)) => {
                settings.confirm_convention = if *value {
                    ConfirmConvention::EastConfirm
                } else {
                    ConfirmConvention::SouthConfirm
                }
            }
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

pub(super) fn sync(
    data: &mut DataStore,
    settings: &Settings,
    capture: Option<BindingSlot>,
    (preview, labels): (String, Vec<(BindingSlot, String)>),
) {
    set(data, "settings.preview", UiValue::Str(preview.into()));
    for control in SettingControl::ALL {
        set(data, control.path(), control.value(settings));
    }
    for (slot, label) in labels {
        let caption = match (capture == Some(slot), slot.device) {
            (true, BindDevice::Keyboard) => "Press a key…".into(),
            (true, BindDevice::Gamepad) => "Press a button…".into(),
            _ => label,
        };
        set(
            data,
            &format!("bindings.{}", slot.key().replace('.', "_")),
            UiValue::Str(caption.into()),
        );
    }
}
pub(super) fn labels(prompts: &Prompts<'_>) -> (String, Vec<(BindingSlot, String)>) {
    (
        prompts.preview(),
        BindingSlot::all()
            .map(|slot| (slot, prompts.binding_label(slot)))
            .collect(),
    )
}
pub(super) fn binding_slot(name: &str) -> Option<BindingSlot> {
    let key = name.strip_prefix("rebind-")?;
    BindingSlot::all().find(|slot| slot.key().replace('.', "-") == key)
}
