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

/// Per-view inputs for custom pipelines. Jitter is in physical pixels (+Y down).
/// Defaults disable jitter, explicit cuts, lighting and fog.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewFrameInputs3d {
    pub jitter_pixels: Vec2,
    pub previous_jitter_pixels: Vec2,
    pub camera_origin_exempt: bool,
    pub cuts: super::ViewTemporalCuts,
    pub sun_direction: Vec3,
    pub sun_radiance: LinearRgb,
    pub ambient_color: LinearRgb,
    pub sky_horizon: LinearRgb,
    pub sky_zenith: LinearRgb,
    pub fog_color: LinearRgb,
    pub fog_params: Vec4,
    pub fog_mode: u32,
}

impl ViewFrameContext3d {
    /// Stages the unjittered camera once per view and derives the current raster and
    /// previous submitted reprojection. Supply the jitter used for the actual draw.
    /// Publish the result via RenderPassContext::publish_view_frame_context_3d for later passes.
    /// Prefer ViewMapping3d::from_camera to retain the exact camera-relative transform.
    pub fn build(
        context: &mut super::RenderPassContext<'_>,
        view: &crate::ExtractedView,
        inputs: ViewFrameInputs3d,
    ) -> Result<Self, crate::gpu::WgpuRenderError> {
        let crate::ViewMapping::ThreeD(mapping) = view.mapping else {
            return Err(crate::gpu::WgpuRenderError::InvalidTarget(
                "expected a 3D view",
            ));
        };
        let plan = context
            .view_plan(view.id)
            .ok_or(crate::gpu::WgpuRenderError::InvalidTarget(
                "invalid view dimensions",
            ))?;
        let r = plan.resolution;
        let mut inputs = inputs;
        if plan.sampling.current.phase_count > 1 {
            inputs.jitter_pixels = plan.sampling.current.jitter_pixels;
            inputs.previous_jitter_pixels = plan
                .sampling
                .previous
                .unwrap_or(plan.sampling.current)
                .jitter_pixels;
        }
        let previous_pixels = inputs.previous_jitter_pixels;
        if let Some(previous) = plan.sampling.previous {
            inputs.previous_jitter_pixels *= r.render_rect.extent().as_vec2()
                / previous.resolution.render_rect.extent().as_vec2();
        }
        let mut result = Self::from_mapping(
            mapping,
            r.render_rect,
            r.render_allocation,
            inputs,
            |mut camera| {
                camera.viewport = r.display_rect;
                camera.extent = r.display_allocation;
                context.prepare_view_temporal(
                    view,
                    view.view_layers,
                    camera,
                    inputs.camera_origin_exempt,
                    inputs.cuts,
                )
            },
        )?;
        if !result.temporal.reset_geometry {
            result.previous_jitter_pixels = previous_pixels;
        }
        Ok(result)
    }

    fn from_mapping(
        mapping: crate::ViewMapping3d,
        viewport: ViewportRect,
        extent: Extent2d,
        inputs: ViewFrameInputs3d,
        prepare: impl FnOnce(super::ViewTemporalCamera) -> super::ViewTemporalContext,
    ) -> Result<Self, crate::gpu::WgpuRenderError> {
        use crate::gpu::WgpuRenderError::InvalidTarget;
        crate::gpu::validate_viewport(viewport, extent)?;
        if !inputs.jitter_pixels.is_finite() || !inputs.previous_jitter_pixels.is_finite() {
            return Err(InvalidTarget("non-finite view jitter"));
        }
        let ray = mapping
            .ray(Vec2::ZERO)
            .ok_or(InvalidTarget("invalid 3D center ray"))?;
        let world_to_clip = mapping.world_to_clip_matrix();
        let inverse = mapping.clip_to_world_matrix();
        let eye = inverse.z_axis;
        let position = mapping.camera_world_position().unwrap_or_else(|| {
            if eye.w != 0.0 {
                eye.truncate() / eye.w
            } else {
                ray.origin()
            }
        });
        let relative = mapping.relative_world_to_clip_matrix().unwrap_or_else(|| {
            let mut relative = world_to_clip;
            relative.w_axis =
                (world_to_clip.as_dmat4() * position.as_dvec3().extend(1.0)).as_vec4();
            relative
        });
        let right = relative.row(0).truncate().normalize_or_zero();
        // A captured normal matrix is the transpose of the camera's linear transform.
        // Manual mappings with only a combined matrix use the center ray as the view axis.
        let view_to_relative = if let Some(normal) = mapping.world_to_view_normal_matrix() {
            Mat4::from_mat3(normal.transpose())
        } else if let Some(projection) = mapping.view_to_clip_matrix() {
            if relative.determinant() == 0.0 {
                return Err(InvalidTarget("singular camera-relative transform"));
            }
            relative.inverse() * projection
        } else {
            Mat4::from_mat3(nara_core::Mat3::from_cols(
                inverse.x_axis.truncate().normalize_or_zero(),
                inverse.y_axis.truncate().normalize_or_zero(),
                -ray.direction(),
            ))
        };
        let stable_projection = mapping
            .view_to_clip_matrix()
            .unwrap_or_else(|| relative * view_to_relative);
        if !relative.is_finite() || !view_to_relative.is_finite() || !stable_projection.is_finite()
        {
            return Err(InvalidTarget("invalid relative camera projection"));
        }
        let temporal = prepare(super::ViewTemporalCamera {
            world_to_clip,
            relative_world_to_clip: relative,
            projection: mapping.view_to_clip_matrix(),
            position,
            forward: ray.direction(),
            right,
            extent,
            viewport,
        });
        let size = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        );
        let origin = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let attachment = Vec2::new(extent.width as f32, extent.height as f32);
        let min = (origin + 0.5) / attachment;
        let max = (origin + size - 0.5) / attachment;
        let shift = |pixels: Vec2| {
            Mat4::from_translation((pixels * Vec2::new(2.0, -2.0) / size).extend(0.0))
        };
        let jitter = shift(inputs.jitter_pixels);
        let projection = jitter * stable_projection;
        let (previous_jitter_pixels, view_to_prev_clip) = if temporal.reset_geometry {
            (inputs.jitter_pixels, projection)
        } else {
            let delta = (position.as_dvec3() - temporal.prev_origin.as_dvec3()).as_vec3();
            let previous = shift(inputs.previous_jitter_pixels)
                * temporal.prev_relative_world_to_clip
                * Mat4::from_translation(delta);
            (inputs.previous_jitter_pixels, previous * view_to_relative)
        };
        Ok(Self {
            view_proj: jitter * world_to_clip,
            inv_view_proj: inverse * shift(-inputs.jitter_pixels),
            projection,
            jitter_pixels: inputs.jitter_pixels,
            previous_jitter_pixels,
            view_to_prev_clip,
            camera_position: position,
            viewport,
            attachment_extent: extent,
            scene_color_bounds: Vec4::new(min.x, min.y, max.x, max.y),
            sun_direction: inputs.sun_direction,
            sun_radiance: inputs.sun_radiance,
            ambient_color: inputs.ambient_color,
            sky_horizon: inputs.sky_horizon,
            sky_zenith: inputs.sky_zenith,
            fog_color: inputs.fog_color,
            fog_params: inputs.fog_params,
            fog_mode: inputs.fog_mode,
            temporal,
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pass/view_frame_context_3d.rs"]
mod tests;
