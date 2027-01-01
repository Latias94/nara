use nara_core::{Extent2d, Mat4, Vec3, Vec4, ViewportRect};

/// Current camera geometry used to detect discontinuities in accumulated history.
#[derive(Clone, Copy)]
pub struct ViewTemporalCamera {
    pub world_to_clip: Mat4,
    pub relative_world_to_clip: Mat4,
    pub projection: Option<Mat4>,
    pub position: Vec3,
    pub forward: Vec3,
    pub right: Vec3,
    pub extent: Extent2d,
    pub viewport: ViewportRect,
}

/// Revisions for explicit camera, lighting and reconstruction discontinuities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewTemporalCuts {
    pub geometry: Option<u64>,
    pub lighting: Option<u64>,
    pub upscaler: Option<u64>,
}

fn manual_clip_translation_error(camera: &ViewTemporalCamera) -> Vec4 {
    let clip = camera.world_to_clip;
    let position = camera.position.abs();
    // Bound rounding in the supplied absolute matrix and its translation to camera space.
    (clip.x_axis.abs() * position.x
        + clip.y_axis.abs() * position.y
        + clip.z_axis.abs() * position.z
        + clip.w_axis.abs())
        * (4.0 * f32::EPSILON)
}

impl ViewTemporalCamera {
    /// Detects a lens discontinuity across a world-origin shift, including manual projections.
    #[must_use]
    pub fn projection_changed(&self, current: &Self, origin_delta: [f64; 3]) -> bool {
        match (self.projection, current.projection) {
            (Some(a), Some(b)) => !a.abs_diff_eq(b, 1e-5),
            (None, None) => {
                // For manual ViewMapping3d::new callers without an explicit projection matrix,
                // a changed clip matrix at an unchanged camera pose proves a projection jump (e.g. FOV).
                let previous_position = Vec3::from_array(std::array::from_fn(|index| {
                    (f64::from(self.position[index]) - origin_delta[index]) as f32
                }));
                let same_pose = previous_position.abs_diff_eq(current.position, 1e-5)
                    && self.forward.abs_diff_eq(current.forward, 1e-5)
                    && self.right.abs_diff_eq(current.right, 1e-5);
                if !same_pose {
                    return false;
                }
                let a = self.relative_world_to_clip;
                let b = current.relative_world_to_clip;
                if origin_delta == [0.0; 3] {
                    return !a.abs_diff_eq(b, 1e-4);
                }
                // Rebasing changes only the translation column. A manual mapping reconstructed
                // from an absolute f32 matrix can also have rounding in that column.
                let tolerance = Vec4::splat(1e-4)
                    + manual_clip_translation_error(self)
                    + manual_clip_translation_error(current);
                !a.x_axis.abs_diff_eq(b.x_axis, 1e-4)
                    || !a.y_axis.abs_diff_eq(b.y_axis, 1e-4)
                    || !a.z_axis.abs_diff_eq(b.z_axis, 1e-4)
                    || (a.w_axis - b.w_axis).abs().cmpgt(tolerance).any()
            }
            _ => true,
        }
    }
}
