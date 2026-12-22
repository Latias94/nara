//! Spatial atmosphere sampling, shared by view publication and explicit gameplay observers.
use nara_core::{Quat, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
#[cfg(feature = "runtime")]
use nara_scene::spatial::Transform;
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub enum VolumeShape {
    #[schema(discriminant = 0)]
    Box { half_extents: Vec3 },
    #[schema(discriminant = 1)]
    Sphere { radius: f32 },
    #[schema(discriminant = 2)]
    Obb { half_extents: Vec3, rotation: Quat },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum VolumeCurve {
    #[schema(discriminant = 0)]
    Linear,
    #[schema(discriminant = 1)]
    Smoothstep,
}
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AtmosphereVolume",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(feature = "runtime", require(Transform))]
pub struct AtmosphereVolume {
    pub shape: VolumeShape,
    pub priority: i32,
    pub blend_distance: f32,
    pub curve: VolumeCurve,
    pub enabled: bool,
}
impl Default for AtmosphereVolume {
    fn default() -> Self {
        Self {
            shape: VolumeShape::Box {
                half_extents: Vec3::ONE,
            },
            priority: 0,
            blend_distance: 1.,
            curve: VolumeCurve::Smoothstep,
            enabled: true,
        }
    }
}
impl AtmosphereVolume {
    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        let size = |v: Vec3| v.is_finite() && v.min_element() > 0.;
        let valid = match self.shape {
            VolumeShape::Box { half_extents } => size(half_extents),
            VolumeShape::Sphere { radius } => radius.is_finite() && radius > 0.,
            VolumeShape::Obb {
                half_extents,
                rotation,
            } => {
                size(half_extents)
                    && rotation.is_finite()
                    && rotation.as_dquat().length_squared() > 0.
            }
        };
        if !valid {
            return Err(ComponentCodecError::invalid_field(
                "shape",
                "positive sizes and finite nonzero rotation",
            ));
        }
        if !self.blend_distance.is_finite() || self.blend_distance < 0. {
            return Err(ComponentCodecError::invalid_field(
                "blend_distance",
                "finite nonnegative distance",
            ));
        }
        Ok(())
    }
}
#[cfg(feature = "runtime")]
mod evaluate;
#[cfg(feature = "runtime")]
pub use evaluate::*;
