use nara_reflect::{ComponentCodecError, SchemaValue};

/// Active and maximum render density. Dynamic policies share the host DRS controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderScalePolicy {
    #[default]
    #[schema(discriminant = 0)]
    Native,
    #[schema(discriminant = 1)]
    Fixed(f32),
    #[schema(discriminant = 2)]
    Dynamic { min: f32, max: f32 },
}

impl RenderScalePolicy {
    pub fn bounds(self) -> (f32, f32) {
        match self {
            Self::Native => (1., 1.),
            Self::Fixed(scale) => (scale, scale),
            Self::Dynamic { min, max } => (min, max),
        }
    }

    pub fn validate(self) -> Result<(), ComponentCodecError> {
        let (min, max) = self.bounds();
        if 0.25 <= min && min <= max && max <= 1.0 {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "scale",
                "expected 0.25 <= min <= max <= 1.0",
            ))
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum UpscalerPreference {
    #[schema(discriminant = 0)]
    Spatial,
    #[default]
    #[schema(discriminant = 1)]
    Builtin,
    #[schema(discriminant = 2)]
    External(u64),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AdmissionPolicy {
    #[schema(discriminant = 0)]
    Strict,
    #[default]
    #[schema(discriminant = 1)]
    PreferTemporal,
}

/// Validated, packet-owned request. Read through RenderFramePacket::view_override.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UpscalerRequest {
    scale: RenderScalePolicy,
    pub backend: UpscalerPreference,
    pub admission: AdmissionPolicy,
}
impl UpscalerRequest {
    pub fn new(
        scale: RenderScalePolicy,
        backend: UpscalerPreference,
        admission: AdmissionPolicy,
    ) -> Result<Self, ComponentCodecError> {
        scale.validate()?;
        Ok(Self {
            scale,
            backend,
            admission,
        })
    }
    pub fn scale(self) -> RenderScalePolicy {
        self.scale
    }
}

/// Whether this camera stays in the local basis during a floating-origin shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraOriginExempt(pub bool);

/// Packet-local inputs for joint camera coverage and reconstruction admission.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalCameraRequest {
    pub samples: u32,
    pub taa: Option<bool>,
    pub motion: bool,
    pub jitter: bool,
    pub sharpen_strength: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_require_finite_ordered_scales() {
        for scale in [0.24, 1.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(RenderScalePolicy::Fixed(scale).validate().is_err());
        }
        assert!(
            RenderScalePolicy::Dynamic { min: 0.25, max: 1. }
                .validate()
                .is_ok()
        );
        assert!(
            RenderScalePolicy::Dynamic {
                min: 0.75,
                max: 0.5
            }
            .validate()
            .is_err()
        );
    }
}
