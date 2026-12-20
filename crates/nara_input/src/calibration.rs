//! Device response profiles between raw input and gameplay bindings.

use std::{collections::BTreeMap, error::Error, fmt};

use nara_core::Vec2;
use nara_ecs::Resource;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::{InputDeviceKind, InputSeatId};

pub(crate) mod pipeline;
mod session;
#[cfg(feature = "serde")]
mod wire;

pub use session::StickCalibrationSession;

const VERSION: u16 = 1;
const MAX_CENTER_BIAS: f32 = 0.4;
const MAX_POINTER_GAIN: f32 = 10_000.0;

/// Geometry of the dead zone in the drift-corrected stick coordinates.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum DeadZoneShape {
    /// Circular dead zone with a direction-preserving magnitude response.
    #[default]
    Radial,
    /// Independent dead zone and response for each signed axis.
    Axial,
    /// Radial response with smooth attenuation close to the cardinal axes.
    ScaledRadial,
    /// Radial response with a cross-shaped zone that suppresses the minor axis.
    CrossAxial { axial_threshold: f32 },
}

/// Calibration for a pair of normalized gamepad axes.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(deny_unknown_fields, try_from = "wire::StickFields")
)]
pub struct StickCalibration {
    pub inner_deadzone: f32,
    pub outer_deadzone: f32,
    pub curve: f32,
    pub shape: DeadZoneShape,
    pub center_bias: Vec2,
    pub sensitivity: f32,
    pub invert_x: bool,
    pub invert_y: bool,
}

impl Default for StickCalibration {
    fn default() -> Self {
        Self {
            inner_deadzone: 0.0,
            outer_deadzone: 1.0,
            curve: 1.0,
            shape: DeadZoneShape::Radial,
            center_bias: Vec2::ZERO,
            sensitivity: 1.0,
            invert_x: false,
            invert_y: false,
        }
    }
}

impl StickCalibration {
    /// Validates the response and clamps each finite center offset to `[-0.4, 0.4]`.
    pub fn validated(mut self) -> Result<Self, CalibrationError> {
        if !valid_range(self.inner_deadzone, self.outer_deadzone) {
            return Err(CalibrationError::InvalidStickRange);
        }
        if !self.center_bias.is_finite() {
            return Err(CalibrationError::InvalidField("center_bias"));
        }
        if let DeadZoneShape::CrossAxial { axial_threshold } = self.shape
            && !(0.0..1.0).contains(&axial_threshold)
        {
            return Err(CalibrationError::InvalidField("axial_threshold"));
        }
        positive(self.curve, "curve")?;
        positive(self.sensitivity, "sensitivity")?;
        self.center_bias = clamp_center(self.center_bias);
        Ok(self)
    }

    /// Applies drift correction, response, and inversion. Invalid settings or nonfinite
    /// samples yield zero. Radial shapes are bounded by the unit circle, axial by the unit square.
    #[must_use]
    pub fn apply(&self, raw: Vec2) -> Vec2 {
        match self.validated() {
            Ok(settings) if raw.is_finite() => settings.apply_validated(raw),
            _ => Vec2::ZERO,
        }
    }

    fn apply_validated(self, raw: Vec2) -> Vec2 {
        let centered = center_stick(raw, self.center_bias);
        let response = |magnitude| {
            (remap(
                magnitude,
                self.inner_deadzone,
                self.outer_deadzone,
                self.curve,
            ) * self.sensitivity)
                .min(1.0)
        };
        let value = if self.shape == DeadZoneShape::Axial {
            Vec2::new(
                response(centered.x.abs()).copysign(centered.x),
                response(centered.y.abs()).copysign(centered.y),
            )
        } else {
            let radius = centered.length();
            if radius <= self.inner_deadzone {
                return Vec2::ZERO;
            }
            let direction = match self.shape {
                DeadZoneShape::Radial | DeadZoneShape::Axial => centered,
                DeadZoneShape::ScaledRadial => {
                    // Fade off-axis components smoothly within a quarter of the dominant axis.
                    let ratio =
                        (centered.abs() * (4.0 / centered.abs().max_element())).min(Vec2::ONE);
                    centered * ratio * ratio * (Vec2::splat(3.0) - 2.0 * ratio)
                }
                DeadZoneShape::CrossAxial { axial_threshold } => {
                    let abs = centered.abs();
                    Vec2::new(
                        (abs.x - axial_threshold * abs.y)
                            .max(0.0)
                            .copysign(centered.x),
                        (abs.y - axial_threshold * abs.x)
                            .max(0.0)
                            .copysign(centered.y),
                    )
                }
            };
            direction.normalize_or_zero() * response(radius)
        };
        Vec2::new(
            inverted(value.x, self.invert_x),
            inverted(value.y, self.invert_y),
        )
    }
}

/// Calibration for a single normalized gamepad trigger.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(deny_unknown_fields, try_from = "wire::TriggerFields")
)]
pub struct TriggerCalibration {
    pub threshold: f32,
    pub ceiling: f32,
    pub curve: f32,
}

impl Default for TriggerCalibration {
    fn default() -> Self {
        Self {
            threshold: 0.0,
            ceiling: 1.0,
            curve: 1.0,
        }
    }
}

impl TriggerCalibration {
    pub fn validate(&self) -> Result<(), CalibrationError> {
        if !valid_range(self.threshold, self.ceiling) {
            return Err(CalibrationError::InvalidTriggerRange);
        }
        positive(self.curve, "curve")
    }

    /// Maps `[threshold, ceiling]` to `[0, 1]`. Invalid settings or nonfinite samples yield zero.
    #[must_use]
    pub fn apply(&self, raw: f32) -> f32 {
        if !raw.is_finite() || self.validate().is_err() {
            return 0.0;
        }
        remap(raw, self.threshold, self.ceiling, self.curve)
    }
}

/// Calibration for relative pointer motion. Sensitivity is measured per axis.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(deny_unknown_fields, try_from = "wire::PointerFields")
)]
pub struct PointerCalibration {
    pub sensitivity: Vec2,
    pub invert_x: bool,
    pub invert_y: bool,
    /// Additional gain per unit of pointer speed (delta units per second).
    pub acceleration: f32,
    /// Caps the acceleration gain before applying sensitivity.
    pub max_multiplier: f32,
}

impl Default for PointerCalibration {
    fn default() -> Self {
        Self {
            sensitivity: Vec2::ONE,
            invert_x: false,
            invert_y: false,
            acceleration: 0.0,
            max_multiplier: 1.0,
        }
    }
}

impl PointerCalibration {
    pub fn validate(&self) -> Result<(), CalibrationError> {
        if !self.sensitivity.is_finite()
            || self.sensitivity.min_element() <= 0.0
            || self.sensitivity.max_element() > MAX_POINTER_GAIN
        {
            return Err(CalibrationError::InvalidField("sensitivity"));
        }
        if !self.acceleration.is_finite() || self.acceleration < 0.0 {
            return Err(CalibrationError::InvalidField("acceleration"));
        }
        if !self.max_multiplier.is_finite()
            || self.max_multiplier < 1.0
            || self.max_multiplier > MAX_POINTER_GAIN
        {
            return Err(CalibrationError::InvalidField("max_multiplier"));
        }
        Ok(())
    }

    /// Scales and optionally accelerates motion. A nonpositive or nonfinite interval uses base
    /// sensitivity. Invalid settings or nonfinite deltas yield zero.
    #[must_use]
    pub fn apply_delta(&self, raw_delta: Vec2, dt_secs: f32) -> Vec2 {
        if !raw_delta.is_finite() || self.validate().is_err() {
            return Vec2::ZERO;
        }
        scale_delta(raw_delta, self.gain(raw_delta, dt_secs))
    }

    fn gain(&self, motion: Vec2, dt_secs: f32) -> [f64; 2] {
        let mut multiplier = 1.0;
        if self.acceleration > 0.0 && dt_secs.is_finite() && dt_secs > 0.0 && motion.is_finite() {
            let speed = f64::from(motion.x).hypot(f64::from(motion.y)) / f64::from(dt_secs);
            multiplier =
                (1.0 + speed * f64::from(self.acceleration)).min(f64::from(self.max_multiplier));
        }
        [
            multiplier * f64::from(inverted(self.sensitivity.x, self.invert_x)),
            multiplier * f64::from(inverted(self.sensitivity.y, self.invert_y)),
        ]
    }
}

fn scale_delta(delta: Vec2, gain: [f64; 2]) -> Vec2 {
    let limit = f64::from(f32::MAX);
    Vec2::new(
        (f64::from(delta.x) * gain[0]).clamp(-limit, limit) as f32,
        (f64::from(delta.y) * gain[1]).clamp(-limit, limit) as f32,
    )
}

/// All device calibration settings in the version-1 format.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct DeviceCalibrationProfile {
    #[cfg_attr(feature = "serde", serde(with = "wire::version"))]
    pub version: u16,
    pub left_stick: StickCalibration,
    pub right_stick: StickCalibration,
    pub left_trigger: TriggerCalibration,
    pub right_trigger: TriggerCalibration,
    pub pointer: PointerCalibration,
}

impl Default for DeviceCalibrationProfile {
    fn default() -> Self {
        Self {
            version: VERSION,
            left_stick: StickCalibration::default(),
            right_stick: StickCalibration::default(),
            left_trigger: TriggerCalibration::default(),
            right_trigger: TriggerCalibration::default(),
            pointer: PointerCalibration::default(),
        }
    }
}

impl DeviceCalibrationProfile {
    /// Validates version and response settings and clamps the stick offsets.
    pub fn validated(mut self) -> Result<Self, CalibrationError> {
        check_version(self.version)?;
        self.left_stick = self.left_stick.validated()?;
        self.right_stick = self.right_stick.validated()?;
        self.left_trigger.validate()?;
        self.right_trigger.validate()?;
        self.pointer.validate()?;
        Ok(self)
    }
}

/// Specificity of an installed device calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum DeviceCalibrationKey {
    /// A gamepad connection ID from [`crate::GamepadInput::gamepad`].
    DeviceToken(u64),
    Seat(InputSeatId),
    DefaultGamepad,
    DefaultPointer,
    SeatPointer(InputSeatId),
    SeatGamepad(InputSeatId),
}

/// Versioned response profiles used by [`crate::InputPlugin`]. Unconfigured devices pass through.
#[derive(Debug, Clone, PartialEq, Resource)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct DeviceCalibrations {
    #[cfg_attr(feature = "serde", serde(with = "wire::version"))]
    version: u16,
    #[cfg_attr(feature = "serde", serde(with = "wire::profiles"))]
    profiles: BTreeMap<DeviceCalibrationKey, DeviceCalibrationProfile>,
}

impl Default for DeviceCalibrations {
    fn default() -> Self {
        Self {
            version: VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

impl DeviceCalibrations {
    /// The exact configured profile, before device and seat fallback.
    pub fn get(&self, key: DeviceCalibrationKey) -> Option<&DeviceCalibrationProfile> {
        self.profiles.get(&key)
    }

    /// Installs a validated profile, returning the previous profile for this key.
    pub fn set(
        &mut self,
        key: DeviceCalibrationKey,
        profile: DeviceCalibrationProfile,
    ) -> Result<Option<DeviceCalibrationProfile>, CalibrationError> {
        Ok(self.profiles.insert(key, profile.validated()?))
    }

    pub fn remove(&mut self, key: DeviceCalibrationKey) -> Option<DeviceCalibrationProfile> {
        self.profiles.remove(&key)
    }

    /// Looks up the gamepad connection ID, then seat, then the default for the device kind.
    /// Pointer slots have seat and default profiles because they are local to a window and seat.
    #[must_use]
    pub fn resolve_for_seat(
        &self,
        seat: InputSeatId,
        device: InputDeviceKind,
    ) -> Option<&DeviceCalibrationProfile> {
        let (specific, fallback) = match device {
            InputDeviceKind::Gamepad(token) => {
                if let Some(profile) = self.profiles.get(&DeviceCalibrationKey::DeviceToken(token))
                {
                    return Some(profile);
                }
                (
                    DeviceCalibrationKey::SeatGamepad(seat),
                    DeviceCalibrationKey::DefaultGamepad,
                )
            }
            InputDeviceKind::KeyboardMouse => (
                DeviceCalibrationKey::SeatPointer(seat),
                DeviceCalibrationKey::DefaultPointer,
            ),
        };
        self.profiles
            .get(&specific)
            .or_else(|| self.get(DeviceCalibrationKey::Seat(seat)))
            .or_else(|| self.profiles.get(&fallback))
    }

    pub fn clear(&mut self) {
        self.profiles.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationError {
    UnsupportedVersion(u16),
    InvalidStickRange,
    InvalidTriggerRange,
    InvalidField(&'static str),
    MissingNeutralSamples,
    MissingRangeSamples,
    InsufficientRange,
}

impl fmt::Display for CalibrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => {
                write!(f, "expected calibration version {VERSION}, got {version}")
            }
            Self::InvalidStickRange => f.write_str(
                "stick dead zones must satisfy 0 <= inner_deadzone < outer_deadzone <= 1",
            ),
            Self::InvalidTriggerRange => {
                f.write_str("trigger limits must satisfy 0 <= threshold < ceiling <= 1")
            }
            Self::InvalidField(field) => write!(f, "invalid calibration field {field}"),
            Self::MissingNeutralSamples => f.write_str("record neutral stick samples first"),
            Self::MissingRangeSamples => f.write_str("record stick range samples first"),
            Self::InsufficientRange => {
                f.write_str("the measured stick range does not exceed neutral jitter")
            }
        }
    }
}

impl Error for CalibrationError {}

fn check_version(version: u16) -> Result<(), CalibrationError> {
    if version == VERSION {
        Ok(())
    } else {
        Err(CalibrationError::UnsupportedVersion(version))
    }
}

fn valid_range(lower: f32, upper: f32) -> bool {
    (0.0..upper).contains(&lower) && upper <= 1.0
}

fn positive(value: f32, field: &'static str) -> Result<(), CalibrationError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(CalibrationError::InvalidField(field))
    }
}

fn remap(value: f32, lower: f32, upper: f32, curve: f32) -> f32 {
    ((value - lower) / (upper - lower))
        .clamp(0.0, 1.0)
        .powf(curve)
}

fn inverted(value: f32, invert: bool) -> f32 {
    if invert { -value } else { value }
}

fn clamp_center(center: Vec2) -> Vec2 {
    center.clamp(Vec2::splat(-MAX_CENTER_BIAS), Vec2::splat(MAX_CENTER_BIAS))
}

fn center_stick(raw: Vec2, center: Vec2) -> Vec2 {
    let offset = raw.clamp(Vec2::NEG_ONE, Vec2::ONE) - center;
    // Rescale the remaining travel independently in each direction to retain both endpoints.
    offset / (Vec2::ONE - center * offset.signum())
}
