//! Absolute world bounds. Flat views inset every edge by the support of their affine footprint.
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub enum CameraBounds {
    #[schema(discriminant = 0)]
    Rect { min: Vec2, max: Vec2 },
    #[schema(discriminant = 1)]
    Obb {
        center: Vec3,
        half_extents: Vec3,
        rotation: Quat,
    },
    #[schema(discriminant = 2)]
    Convex { vertices: Vec<Vec2> },
}
#[derive(Component, Schema, Clone, Debug, PartialEq)]
#[schema(
    id = "nara.CameraConfiner",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct CameraConfiner {
    pub bounds: CameraBounds,
}
impl Default for CameraConfiner {
    fn default() -> Self {
        Self::new(Vec2::NEG_ONE, Vec2::ONE)
    }
}
impl CameraConfiner {
    pub const fn new(min: Vec2, max: Vec2) -> Self {
        Self {
            bounds: CameraBounds::Rect { min, max },
        }
    }
    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if self.is_valid() {
            Ok(())
        } else {
            Err(ComponentCodecError::invalid_field(
                "bounds",
                "finite ordered rectangle, nondegenerate box or 3..64 strictly convex CCW vertices",
            ))
        }
    }
    pub fn is_valid(&self) -> bool {
        match &self.bounds {
            CameraBounds::Rect { min, max } => {
                min.is_finite() && max.is_finite() && min.cmple(*max).all()
            }
            CameraBounds::Obb {
                center,
                half_extents,
                rotation,
            } => {
                center.is_finite()
                    && half_extents.is_finite()
                    && half_extents.min_element() > 0.
                    && rotation.is_finite()
                    && rotation.as_dquat().length_squared() > 0.
            }
            CameraBounds::Convex { vertices: v } => {
                (3..=64).contains(&v.len())
                    && v.iter().all(|p| p.is_finite())
                    && v.iter().enumerate().all(|(i, a)| {
                        let j = (i + 1) % v.len();
                        let a = a.as_dvec2();
                        let edge = v[j].as_dvec2() - a;
                        v.iter()
                            .enumerate()
                            .all(|(k, p)| k == i || k == j || edge.perp_dot(p.as_dvec2() - a) > 0.)
                    })
            }
        }
    }
}
#[cfg(feature = "runtime")]
mod solve;
#[cfg(feature = "runtime")]
pub(crate) use solve::*;
