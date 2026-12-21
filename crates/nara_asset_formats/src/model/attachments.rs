use std::f32::consts::{FRAC_PI_2, PI};

use nara_core::{Affine3A, LinearRgb, Mat3, Quat, Vec3, try_decompose_affine_trs};

use super::ModelAssetError;

/// The attachment's unit directions in the model node's local coordinates.
/// The three axes are mutually perpendicular and may have either handedness.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelLocalAxes {
    pub right: Vec3,
    pub up: Vec3,
    pub forward: Vec3,
}

impl ModelLocalAxes {
    /// Decomposes the unit attachment basis into signed scale, rotation, and zero translation.
    /// Returns `None` if the directions are not unit length or exceed the shared TRS shear tolerance.
    #[must_use]
    pub fn try_decompose_trs(self) -> Option<(Vec3, Quat, Vec3)> {
        let Self { right, up, forward } = self;
        if ![right, up, forward].into_iter().all(Vec3::is_normalized) {
            return None;
        }
        let basis = Mat3::from_cols(right, up, -forward);
        try_decompose_affine_trs(Affine3A::from_mat3(basis))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelCamera {
    pub name: Option<String>,
    pub local_axes: ModelLocalAxes,
    pub projection: ModelCameraProjection,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelCameraProjection {
    Perspective {
        /// Vertical field of view in radians.
        vertical_fov: f32,
        /// A missing aspect ratio is supplied by the view using this camera.
        aspect_ratio: Option<f32>,
        near: f32,
        /// A missing far plane denotes an infinite projection.
        far: Option<f32>,
    },
    Orthographic {
        half_width: f32,
        half_height: f32,
        near: f32,
        far: f32,
    },
}

impl ModelCamera {
    pub(super) fn validate(&self, index: usize) -> Result<(), ModelAssetError> {
        if self.local_axes.try_decompose_trs().is_none() {
            return Err(ModelAssetError::InvalidCameraAxes { index });
        }
        let valid = match self.projection {
            ModelCameraProjection::Perspective {
                vertical_fov,
                aspect_ratio,
                near,
                far,
            } => {
                vertical_fov > 0.0
                    && vertical_fov < PI
                    && aspect_ratio.is_none_or(is_positive)
                    && is_positive(near)
                    && far.is_none_or(|far| far.is_finite() && far > near)
            }
            ModelCameraProjection::Orthographic {
                half_width,
                half_height,
                near,
                far,
            } => {
                is_positive(half_width)
                    && is_positive(half_height)
                    && near.is_finite()
                    && near >= 0.0
                    && far.is_finite()
                    && far > near
            }
        };
        if !valid {
            return Err(ModelAssetError::InvalidCameraProjection { index });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelLight {
    pub name: Option<String>,
    pub local_axes: ModelLocalAxes,
    /// Linear RGB multiplier. Components may exceed one.
    pub color: LinearRgb,
    /// Illuminance in lux for directional lights, luminous intensity in candela otherwise.
    pub intensity: f32,
    pub kind: ModelLightKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelLightKind {
    Directional,
    Point {
        /// A missing range denotes an unbounded light.
        range: Option<f32>,
    },
    Spot {
        range: Option<f32>,
        /// Inner and outer cone half-angles in radians.
        inner_angle: f32,
        outer_angle: f32,
    },
}

impl ModelLight {
    pub(super) fn validate(&self, index: usize) -> Result<(), ModelAssetError> {
        if self.local_axes.try_decompose_trs().is_none() {
            return Err(ModelAssetError::InvalidLightAxes { index });
        }
        if !self.color.is_finite()
            || self.color.to_vec3().min_element() < 0.0
            || !self.intensity.is_finite()
            || self.intensity < 0.0
        {
            return Err(ModelAssetError::InvalidLightEmission { index });
        }
        let valid = match self.kind {
            ModelLightKind::Directional => true,
            ModelLightKind::Point { range } => range.is_none_or(is_positive),
            ModelLightKind::Spot {
                range,
                inner_angle,
                outer_angle,
            } => {
                range.is_none_or(is_positive)
                    && inner_angle >= 0.0
                    && inner_angle <= outer_angle
                    && outer_angle > 0.0
                    && outer_angle <= FRAC_PI_2
            }
        };
        if !valid {
            return Err(ModelAssetError::InvalidLightKind { index });
        }
        Ok(())
    }
}

fn is_positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}
