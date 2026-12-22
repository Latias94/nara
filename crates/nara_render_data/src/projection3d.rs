use std::f32::consts::{FRAC_PI_3, PI};

use nara_core::{
    Mat4, ViewMapping3d, ViewportRect, camera::rh::proj::directx, orthographic_half_extents,
};
use nara_reflect::SchemaValue;

/// A right-handed projection looking down local `-Z` with local `+Y` up.
/// The near plane maps to depth one and the far plane to depth zero.
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub enum CameraProjection {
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
        height: f32,
        zoom: f32,
        /// Nonnegative distance to the near plane.
        near: f32,
        /// Finite distance to the far plane, greater than `near`.
        far: f32,
    },
}

impl Default for CameraProjection {
    fn default() -> Self {
        Self::Perspective {
            fov_y: FRAC_PI_3,
            near: 0.1,
            far: None,
        }
    }
}

impl CameraProjection {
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

    /// Builds a reverse-Z projection for the viewport's aspect ratio.
    /// Returns `None` for invalid parameters or an empty viewport.
    #[must_use]
    pub fn projection_matrix(self, viewport: ViewportRect) -> Option<Mat4> {
        self.projection_matrix_for_aspect(viewport, None)
    }

    #[must_use]
    pub fn projection_matrix_for_aspect(
        self,
        viewport: ViewportRect,
        fixed_aspect: Option<f32>,
    ) -> Option<Mat4> {
        if viewport.extent().is_empty() {
            return None;
        }
        if fixed_aspect.is_some_and(|aspect| !aspect.is_finite() || aspect <= 0.0) {
            return None;
        }
        let matrix = match self {
            Self::Perspective { fov_y, near, far } => {
                if !(fov_y.is_normal()
                    && 0.0 < fov_y
                    && fov_y < PI
                    && near.is_finite()
                    && near > 0.0)
                {
                    return None;
                }
                let aspect = fixed_aspect
                    .unwrap_or(viewport.physical_width as f32 / viewport.physical_height as f32);
                let mut matrix = directx::perspective_infinite_reverse(fov_y, aspect, near);
                if let Some(far) = far {
                    if !far.is_finite() || far <= near {
                        return None;
                    }
                    // A finite far plane changes only the depth coefficients.
                    let scale = f64::from(near) / (f64::from(far) - f64::from(near));
                    matrix.z_axis.z = scale as f32;
                    matrix.w_axis.z = (f64::from(far) * scale) as f32;
                }
                matrix
            }
            Self::Orthographic {
                height,
                zoom,
                near,
                far,
            } => {
                if !near.is_finite() || near < 0.0 || !far.is_finite() || far <= near {
                    return None;
                }
                if !height.is_finite() || height <= 0. || !zoom.is_finite() || zoom <= 0. {
                    return None;
                }
                let mut half = orthographic_half_extents(height / zoom, viewport)?;
                if let Some(aspect) = fixed_aspect {
                    half.x = half.y * aspect;
                    if half.x <= 0.0 || !half.x.is_finite() {
                        return None;
                    }
                }
                // Swapping the clip distances reverses the depth range.
                directx::orthographic(-half.x, half.x, -half.y, half.y, far, near)
            }
        };
        (matrix.is_finite() && matrix.x_axis.x != 0. && matrix.y_axis.y != 0.).then_some(matrix)
    }

    /// Combines the projection with the completed world transform of a camera.
    #[must_use]
    pub fn view_mapping(
        self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
    ) -> Option<ViewMapping3d> {
        self.view_mapping_for_aspect(world_from_camera, viewport, None)
    }

    #[must_use]
    pub fn view_mapping_for_aspect(
        self,
        world_from_camera: Mat4,
        viewport: ViewportRect,
        fixed_aspect: Option<f32>,
    ) -> Option<ViewMapping3d> {
        ViewMapping3d::from_camera(
            world_from_camera,
            self.projection_matrix_for_aspect(viewport, fixed_aspect)?,
        )
    }
}
