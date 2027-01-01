use super::*;
use nara_render_data_3d::atmosphere3d::AtmosphereParams;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FogParameters {
    pub(super) clip_to_relative: [[f32; 4]; 4],
    pub(super) relative_to_prev_clip: [[f32; 4]; 4],
    pub(super) viewport: [f32; 4],
    pub(super) grid: [u32; 4],
    pub(super) view_depth_axis: [f32; 4],
    pub(super) prev_depth_axis: [f32; 4],
    pub(super) origin_exposure: [f32; 4],
    pub(super) distance: [f32; 4],
    pub(super) density: [f32; 4],
    pub(super) albedo_phase: [f32; 4],
    pub(super) ambient_sky: [f32; 4],
    pub(super) sky_horizon: [f32; 4],
    pub(super) sky_zenith: [f32; 4],
    pub(super) emissive: [f32; 4],
    pub(super) temporal: [f32; 4],
    pub(super) cloud_bounds: [f32; 4],
    pub(super) cloud_direction: [f32; 4],
    atmosphere: AtmosphereParams,
    aerial: crate::clouds::AerialMedium,
    sky_flags: [f32; 4],
}

impl FogParameters {
    pub(super) fn new(
        view: &RenderFeature3dView<'_>,
        fog: &FogView,
        previous: Option<HistorySample>,
        projection: Option<nara_render_3d::ProjectedLightMask>,
    ) -> Result<Self, WgpuRenderError> {
        let settings = fog.settings;
        let [width, height, slices] = settings.grid_dimensions.0;
        let origin = VolumeView::origin(view);
        let clip = view.raster_relative_world_to_clip;
        let clip_to_relative = clip.inverse();
        if !clip_to_relative.is_finite() {
            return Err(WgpuRenderError::InvalidTarget("invalid froxel projection"));
        }
        let depth_axis = VolumeView::axis(view);
        if depth_axis == nara_core::Vec3::ZERO {
            return Err(WgpuRenderError::InvalidTarget("invalid froxel depth axis"));
        }
        let previous_clip = view.prev_raster_relative_world_to_clip;
        let prev_axis = VolumeView::previous_axis(view);
        // Temporal cameras already share the current local basis after a world rebase.
        let origin_delta = origin.as_dvec3() - view.temporal.prev_origin.as_dvec3();
        let relative_to_prev_clip =
            rebase_previous_raster_clip(previous_clip, origin, view.temporal.prev_origin);
        let previous = previous.filter(|_| {
            VolumeView::usable_projection(relative_to_prev_clip)
                && prev_axis != nara_core::Vec3::ZERO
        });
        let viewport = view.viewport;
        let cloud_bounds = projection.map_or([0.0; 4], |cloud| cloud.relative_to(origin).uniform());
        // Halton base 2 gives a sub-slice position. Wrap the index while retaining the
        // prior sample's exact offset for reprojection across the wrap.
        let jitter = if settings.temporal_blend > 0.0 {
            ((view.temporal.frame_index % 1024 + 1).reverse_bits() >> 21) as f32 / 2048.0
        } else {
            0.5
        };
        let raw_horizon = view
            .lighting
            .sky_horizon
            .to_vec3()
            .map(|value| finite(value, 0.0).max(0.0));
        let raw_zenith = view
            .lighting
            .sky_zenith
            .to_vec3()
            .map(|value| finite(value, 0.0).max(0.0));
        let use_ambient_fallback = fog.has_image_skybox
            && raw_horizon == nara_core::Vec3::ZERO
            && raw_zenith == nara_core::Vec3::ZERO;
        let (sky_horizon, sky_zenith, sky_intensity) = if use_ambient_fallback {
            let ambient = view
                .lighting
                .ambient_color
                .to_vec3()
                .map(|value| finite(value, 0.0).max(0.0));
            (ambient, ambient, 1.0)
        } else {
            (
                raw_horizon,
                raw_zenith,
                finite(fog.environment_intensity, 1.0).max(0.0),
            )
        };
        Ok(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            viewport: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            grid: [width, height, slices, fog.volumes.len() as u32],
            view_depth_axis: depth_axis.extend(0.0).to_array(),
            prev_depth_axis: prev_axis
                .extend(prev_axis.as_dvec3().dot(origin_delta) as f32)
                .to_array(),
            origin_exposure: [0.0, 0.0, 0.0, view.fog_uniform[4][3]],
            distance: fog.range(),
            density: [
                settings.base_density,
                settings.height_falloff,
                (f64::from(settings.base_height)
                    - crate::gpu::effective_temporal(view)
                        .world_position_f64(origin)
                        .y) as f32,
                settings.extinction_scale,
            ],
            albedo_phase: settings
                .albedo
                .to_vec3()
                .extend(settings.anisotropy)
                .to_array(),
            ambient_sky: settings
                .ambient_inscatter
                .to_vec3()
                .extend(settings.sky_coupling)
                .to_array(),
            sky_horizon: sky_horizon.extend(0.0).to_array(),
            sky_zenith: sky_zenith.extend(0.0).to_array(),
            emissive: settings.emissive_color.to_vec3().extend(0.0).to_array(),
            temporal: [
                jitter,
                previous.map_or(0.5, |sample| sample.jitter),
                previous.map_or(0.0, |_| settings.temporal_blend),
                atlas_columns(width, slices) as f32,
            ],
            atmosphere: fog.sky.unwrap_or_else(AtmosphereParams::zeroed),
            aerial: settings.into(),
            sky_flags: [
                f32::from(fog.sky.is_some()),
                f32::from(settings.aerial_perspective.enabled),
                sky_intensity,
                0.,
            ],
            cloud_bounds,
            cloud_direction: projection
                .map_or(Vec4::ZERO, |cloud| cloud.light_direction.extend(0.0))
                .to_array(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct HistorySample {
    pub(super) noise_revision: Option<u64>,
    pub(super) settings: VolumetricFog3d,
    pub(super) layers: RenderLayers,
    pub(super) sequence: u64,
    pub(super) jitter: f32,
}

#[test]
fn fog_parameters_match_all_shader_stages() {
    use std::mem::{align_of, offset_of};
    assert_eq!(size_of::<AtmosphereParams>(), 160);
    assert_eq!(align_of::<FogParameters>(), 16);
    assert_eq!(size_of::<FogParameters>(), 576);
    assert_eq!(offset_of!(FogParameters, atmosphere), 368);
    assert_eq!(offset_of!(FogParameters, aerial), 528);
    assert_eq!(offset_of!(FogParameters, sky_flags), 560);
    for shader in [
        FROXEL_INJECT(),
        FROXEL_LIGHT(),
        FROXEL_TEMPORAL_INTEGRATE(),
        FROXEL_APPLY(),
    ] {
        let module = naga::front::wgsl::parse_str(shader).unwrap();
        let (_,fog) = module.global_variables.iter().find(|(_,v)| {
            v.space==naga::AddressSpace::Uniform && v.binding.is_some_and(|b|b.binding==0) &&
                matches!(&module.types[v.ty].inner,naga::TypeInner::Struct {members,..} if members.last().is_some_and(|m|m.name.as_deref()==Some("sky_flags")))
        }).expect("fog uniform");
        let naga::TypeInner::Struct { members, span } = &module.types[fog.ty].inner else {
            unreachable!()
        };
        assert_eq!(*span, 576);
        assert_eq!(
            members
                .iter()
                .rev()
                .take(3)
                .map(|m| m.offset)
                .collect::<Vec<_>>(),
            [560, 528, 368]
        );
        let naga::TypeInner::Struct { members, span } =
            &module.types[members[members.len() - 2].ty].inner
        else {
            unreachable!()
        };
        assert_eq!((*span, members[1].offset), (32, 16));
    }
}
