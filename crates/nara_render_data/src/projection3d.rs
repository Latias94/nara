use std::f32::consts::FRAC_PI_3;

use nara_reflect::SchemaValue;

/// A right-handed projection looking down local `-Z` with local `+Y` up.
/// The near plane maps to depth one and the far plane to depth zero.
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub enum Projection3d {
    #[schema(discriminant = 0)]
    Perspective {
        /// Vertical field of view in radians, between zero and π.
        fov_y: f32,
        /// Positive distance to the near plane.
        near: f32,
        /// Distance to the far plane. `None` places it at infinity.
        far: Option<f32>,
    },
    #[schema(discriminant = 1)]
    Orthographic {
        /// Full vertical span in world units.
        viewport_height: f32,
        /// Nonnegative distance to the near plane.
        near: f32,
        /// Finite distance to the far plane, greater than `near`.
        far: f32,
    },
}

impl Default for Projection3d {
    fn default() -> Self {
        Self::Perspective {
            fov_y: FRAC_PI_3,
            near: 0.1,
            far: None,
        }
    }
}

impl Projection3d {
    #[must_use]
    pub const fn near(self) -> f32 {
        match self {
            Self::Perspective { near, .. } | Self::Orthographic { near, .. } => near,
        }
    }

    #[must_use]
    pub const fn far(self) -> Option<f32> {
        match self {
            Self::Perspective { far, .. } => far,
            Self::Orthographic { far, .. } => Some(far),
        }
    }
}
