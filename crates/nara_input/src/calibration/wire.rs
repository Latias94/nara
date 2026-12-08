use nara_core::Vec2;
use serde::Deserialize;

use super::{
    CalibrationError, DeadZoneShape, PointerCalibration, StickCalibration, TriggerCalibration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StickFields {
    inner_deadzone: f32,
    outer_deadzone: f32,
    curve: f32,
    shape: DeadZoneShape,
    center_bias: Vec2,
    sensitivity: f32,
    invert_x: bool,
    invert_y: bool,
}

impl TryFrom<StickFields> for StickCalibration {
    type Error = CalibrationError;

    fn try_from(fields: StickFields) -> Result<Self, Self::Error> {
        Self {
            inner_deadzone: fields.inner_deadzone,
            outer_deadzone: fields.outer_deadzone,
            curve: fields.curve,
            shape: fields.shape,
            center_bias: fields.center_bias,
            sensitivity: fields.sensitivity,
            invert_x: fields.invert_x,
            invert_y: fields.invert_y,
        }
        .validated()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TriggerFields {
    threshold: f32,
    ceiling: f32,
    curve: f32,
}

impl TryFrom<TriggerFields> for TriggerCalibration {
    type Error = CalibrationError;

    fn try_from(fields: TriggerFields) -> Result<Self, Self::Error> {
        let settings = Self {
            threshold: fields.threshold,
            ceiling: fields.ceiling,
            curve: fields.curve,
        };
        settings.validate()?;
        Ok(settings)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PointerFields {
    sensitivity: Vec2,
    invert_x: bool,
    invert_y: bool,
    acceleration: f32,
    max_multiplier: f32,
}

impl TryFrom<PointerFields> for PointerCalibration {
    type Error = CalibrationError;

    fn try_from(fields: PointerFields) -> Result<Self, Self::Error> {
        let settings = Self {
            sensitivity: fields.sensitivity,
            invert_x: fields.invert_x,
            invert_y: fields.invert_y,
            acceleration: fields.acceleration,
            max_multiplier: fields.max_multiplier,
        };
        settings.validate()?;
        Ok(settings)
    }
}

pub(super) mod version {
    use serde::{Deserialize, Deserializer, Serializer, de, ser};

    use crate::calibration::check_version;

    pub(crate) fn serialize<S: Serializer>(value: &u16, serializer: S) -> Result<S::Ok, S::Error> {
        check_version(*value).map_err(ser::Error::custom)?;
        serializer.serialize_u16(*value)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
        let value = u16::deserialize(deserializer)?;
        check_version(value).map_err(de::Error::custom)?;
        Ok(value)
    }
}

pub(super) mod profiles {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer, de};

    use crate::{DeviceCalibrationKey, DeviceCalibrationProfile};

    type Profiles = BTreeMap<DeviceCalibrationKey, DeviceCalibrationProfile>;

    pub(crate) fn serialize<S: Serializer>(
        value: &Profiles,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser;

        for key in value.keys() {
            if matches!(key, DeviceCalibrationKey::DeviceToken(_)) {
                return Err(ser::Error::custom(
                    "DeviceToken calibration keys are session-scoped and cannot be persisted",
                ));
            }
        }
        serializer.collect_seq(value)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Profiles, D::Error> {
        let entries =
            Vec::<(DeviceCalibrationKey, DeviceCalibrationProfile)>::deserialize(deserializer)?;
        let mut profiles = BTreeMap::new();
        for (key, profile) in entries {
            if matches!(key, DeviceCalibrationKey::DeviceToken(_)) {
                return Err(de::Error::custom(
                    "DeviceToken calibration keys are session-scoped and cannot be persisted",
                ));
            }
            if profiles.insert(key, profile).is_some() {
                return Err(de::Error::custom(format_args!(
                    "duplicate calibration key {key:?}"
                )));
            }
        }
        Ok(profiles)
    }
}
