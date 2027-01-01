use super::*;

#[derive(Clone, Copy)]
pub(in crate::gpu) struct MotionInputs {
    camera: ViewGeometry,
    pub(super) origin: Vec3,
    pub(super) wind_origin: [f64; 3],
    jitter: ViewJitter3d,
    pub(super) temporal: ViewTemporalContext,
    pub(super) wind: ExtractedWind3d,
}

impl MotionInputs {
    pub(in crate::gpu) fn new(
        camera: ViewGeometry,
        settings: Option<&ViewSettings>,
        jitter: ViewJitter3d,
        temporal: ViewTemporalContext,
        wind: ExtractedWind3d,
    ) -> Self {
        let origin = camera.relative_origin(settings.and_then(|settings| settings.camera_position));
        Self {
            camera,
            origin,
            wind_origin: crate::wind::wind_origin(
                &temporal,
                origin,
                settings.is_some_and(|s| s.camera_origin_exempt),
            ),
            jitter,
            temporal,
            wind,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct MotionUniform {
    current_clip: Matrix,
    previous_clip: Matrix,
    sky_from_clip: Matrix,
    surface_from_clip: Matrix,
    previous_material_origin: [f32; 4],
    previous_globals: nara_render_data::GlobalShaderParams,
    previous_clip_to_view_depth: [f32; 4],
    jitter: [f32; 4],
    first_instance_and_reset: [u32; 4],
}

impl MotionUniform {
    pub(super) fn new(
        inputs: MotionInputs,
        previous: Option<&Snapshot>,
        first_instance: u32,
    ) -> Self {
        let temporal = inputs.temporal;
        let clip = inputs.camera.relative_clip(inputs.origin);
        let previous_clip = temporal.prev_relative_world_to_clip;
        let orthographic = inputs.camera.eye.w == 0.0;
        let clip_to_relative = clip.inverse();
        let sky = if orthographic || previous_clip == clip {
            // An orthographic sky uses one direction across the whole view.
            Mat4::IDENTITY
        } else {
            // Reverse-Z far clip reconstructs an eye-relative ray. Project it as a
            // direction (w=0) so movement of the camera origin never moves the sky.
            let mut sky = previous_clip;
            sky.w_axis = Vec4::ZERO;
            sky * clip_to_relative
        };
        let previous_clip_to_view_depth = if orthographic {
            previous_clip.inverse().transpose() * temporal.prev_forward.extend(0.0)
        } else {
            Vec4::ZERO
        };
        let surface = if previous_clip == clip && temporal.prev_origin == inputs.origin {
            Mat4::IDENTITY
        } else {
            let delta = inputs.origin.as_dvec3() - temporal.prev_origin.as_dvec3();
            let translation = (previous_clip.as_dmat4() * delta.extend(1.0)).as_vec4();
            Mat4::from_cols(
                previous_clip.x_axis,
                previous_clip.y_axis,
                previous_clip.z_axis,
                translation,
            ) * clip_to_relative
        };
        Self {
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.to_cols_array_2d(),
            sky_from_clip: sky.to_cols_array_2d(),
            surface_from_clip: surface.to_cols_array_2d(),
            previous_material_origin: previous
                .map_or(inputs.origin, |previous| previous.material_origin)
                .extend(0.0)
                .to_array(),
            previous_globals: previous.map_or_else(
                || {
                    inputs
                        .wind
                        .previous_globals(temporal.delta_seconds, inputs.wind_origin)
                },
                |sample| sample.globals,
            ),
            previous_clip_to_view_depth: previous_clip_to_view_depth.to_array(),
            jitter: inputs.jitter.current_ndc.extend(0.0).extend(0.0).to_array(),
            first_instance_and_reset: [
                first_instance,
                u32::from(temporal.reset_geometry),
                u32::from(orthographic),
                previous
                    .filter(|p| p.displacement.is_some())
                    .map_or(0, |p| p.skin.matrices.len() as u32 + 1),
            ],
        }
    }
}
