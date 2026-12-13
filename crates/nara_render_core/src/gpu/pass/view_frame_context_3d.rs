use nara_core::{LinearRgb, Mat4, Vec2, Vec3, Vec4};

use crate::{Extent2d, ViewportRect};

/// Camera and scene parameters published by a 3D view for later passes in the same submission.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewFrameContext3d {
    /// World-to-clip projection in WGPU's reverse-Z convention.
    pub view_proj: Mat4,
    pub inv_view_proj: Mat4,
    /// Jittered view-space projection. Its Z rows encode the near and far planes,
    /// including orthographic and infinite-far perspective projections.
    pub projection: Mat4,
    /// Current raster jitter from the unjittered projection, in physical pixels (+Y down).
    pub jitter_pixels: Vec2,
    /// Previous raster jitter in physical pixels (+Y down).
    pub previous_jitter_pixels: Vec2,
    /// Reprojects a point in current camera space into the previous raster clip space.
    pub view_to_prev_clip: Mat4,
    /// World-space camera origin, or the near-plane center when the camera origin is unavailable.
    pub camera_position: Vec3,
    /// Physical viewport within the scene attachments.
    pub viewport: ViewportRect,
    pub attachment_extent: Extent2d,
    /// Normalized `[min_u, min_v, max_u, max_v]` inset by half a texel.
    pub scene_color_bounds: Vec4,
    /// World-space direction of light travel from the dominant directional light.
    pub sun_direction: Vec3,
    /// Linear HDR radiance. Zero when there is no dominant directional light.
    pub sun_radiance: LinearRgb,
    pub ambient_color: LinearRgb,
    pub sky_horizon: LinearRgb,
    pub sky_zenith: LinearRgb,
    pub fog_color: LinearRgb,
    /// Base height, height falloff, and either linear start/end or exponential density/start.
    pub fog_params: Vec4,
    /// 0 for disabled, 1 for linear, 2 for exponential, and 3 for exponential squared.
    pub fog_mode: u32,
    pub temporal: super::ViewTemporalContext,
}
