use super::*;
use nara_render_3d::WaterCausticsMetadata3d;
use nara_render_data_3d::{SubmersionState3d, atmosphere3d::AtmosphereParams};

const WATER_ANISOTROPY: f32 = 0.72;
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FogParameters {
    pub(super) clip_to_relative: [[f32; 4]; 4],
    pub(super) relative_to_prev_clip: [[f32; 4]; 4],
    pub(super) region: nara_render_core::gpu::RegionUniform,
    pub(super) grid: [u32; 4],
    pub(super) view_depth_axis: [f32; 4],
    pub(super) prev_depth_axis: [f32; 4],
    pub(super) origin_exposure: [f32; 4],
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
    pub(super) medium: AtmosphereLut,
    sky_flags: [f32; 4],
    // Water-2A (offsets 608..944 B)
    pub(super) water_optics: [f32; 4],
    pub(super) caustics_bounds: [f32; 4],
    pub(super) caustics_slices: [f32; 4],
    pub(super) waterline_flags: [f32; 4],
    pub(super) caustics_light_dir: [f32; 4],
    pub(super) waterline_phi: [[f32; 4]; 16],
}

impl FogParameters {
    pub(super) fn new(
        view: &RenderFeature3dView<'_>,
        fog: &FogView,
        previous: Option<HistorySample>,
        projection: Option<nara_render_3d::ProjectedLightMask>,
        caustics: Option<WaterCausticsMetadata3d>,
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

        let absolute_origin = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .to_array();
        let water_sigma = fog
            .waterline
            .optics
            .absorption
            .map(|x| finite(x, 0.0).clamp(0.0, 65504.0));
        let sigma_luma =
            water_sigma.x * LUMA[0] + water_sigma.y * LUMA[1] + water_sigma.z * LUMA[2];
        let sigma_s_water = (sigma_luma * 0.30).clamp(0.012, 0.18);
        let water_y_rel = (fog.waterline.water_y_center - absolute_origin[1]) as f32;
        let camera_depth = match fog.waterline.state {
            SubmersionState3d::FullySubmerged => fog.waterline.camera_depth.max(0.01),
            SubmersionState3d::Straddling => fog.waterline.max_submersion_depth.max(0.01),
            SubmersionState3d::Dry => 0.0,
        };
        let (caustics_bounds, caustics_slices, shaft_strength, refr_xz, caustics_light_dir) =
            if let Some(meta) = caustics.filter(|m| {
                // P1-1: Only apply WATER_CAUSTICS volumetric shafts when the waterline belongs
                // to the same water entity that produced the caustic map.
                fog.waterline
                    .water_entity
                    .is_some_and(|e| e == m.water_entity)
            }) {
                (
                    meta.bounds.camera_relative_uv_params(absolute_origin),
                    meta.slice_depths,
                    finite(meta.shaft_strength, 0.0).clamp(0.0, 2.0),
                    [meta.refracted_light_dir[0], meta.refracted_light_dir[2]],
                    [
                        meta.light_direction[0],
                        meta.light_direction[1],
                        meta.light_direction[2],
                        1.0,
                    ],
                )
            } else {
                let incident = view
                    .lighting
                    .sun_direction
                    .normalize_or(nara_core::Vec3::NEG_Y);
                let eta = 0.75f32;
                (
                    [0.0; 4],
                    crate::caustics::CAUSTIC_SLICE_DEPTHS,
                    0.0,
                    [incident.x * eta, incident.z * eta],
                    [incident.x, incident.y, incident.z, 0.0],
                )
            };
        let bleed_guard_uv = 1.5 / (width.min(height).max(1) as f32);

        Ok(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            region: view.render_region(),
            grid: [width, height, slices, fog.volumes.len() as u32],
            view_depth_axis: depth_axis.extend(0.0).to_array(),
            prev_depth_axis: prev_axis
                .extend(prev_axis.as_dvec3().dot(origin_delta) as f32)
                .to_array(),
            origin_exposure: [
                water_sigma.x,
                water_sigma.y,
                water_sigma.z,
                view.fog_uniform[4][3],
            ],
            density: [
                settings.base_density,
                settings.height_falloff,
                (f64::from(settings.base_height) - absolute_origin[1]) as f32,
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
            medium: fog.medium,
            sky_flags: [
                f32::from(fog.sky.is_some()),
                sky_intensity,
                refr_xz[0],
                refr_xz[1],
            ],
            cloud_bounds,
            cloud_direction: projection
                .map_or(Vec4::ZERO, |cloud| cloud.light_direction.extend(0.0))
                .to_array(),
            water_optics: [
                finite(water_y_rel, 0.0),
                sigma_s_water,
                WATER_ANISOTROPY,
                camera_depth,
            ],
            caustics_bounds,
            caustics_slices,
            waterline_flags: [
                fog.waterline.state.as_u32() as f32,
                shaft_strength,
                bleed_guard_uv,
                f32::from(fog.air_aerial_enabled),
            ],
            caustics_light_dir,
            waterline_phi: fog.waterline.phi_grid,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct HistorySample {
    pub(super) submersion_mode: SubmersionState3d,
    pub(super) water_entity: Option<Entity>,
    pub(super) water_optics_bits: [u32; 9],
    pub(super) noise_revision: Option<u64>,
    pub(super) settings: VolumetricFog3d,
    pub(super) layers: RenderLayers,
    pub(super) sequence: u64,
    pub(super) jitter: f32,
}

pub(super) fn water_optics_bits(optics: nara_render_data_3d::WaterOptics3d) -> [u32; 9] {
    [
        optics.absorption.x.to_bits(),
        optics.absorption.y.to_bits(),
        optics.absorption.z.to_bits(),
        optics.shallow_color.x.to_bits(),
        optics.shallow_color.y.to_bits(),
        optics.shallow_color.z.to_bits(),
        optics.deep_color.x.to_bits(),
        optics.deep_color.y.to_bits(),
        optics.deep_color.z.to_bits(),
    ]
}

#[test]
fn fog_parameters_match_all_shader_stages() {
    use std::mem::{align_of, offset_of};
    assert_eq!(size_of::<AtmosphereParams>(), 160);
    assert_eq!(align_of::<FogParameters>(), 16);
    assert_eq!(size_of::<FogParameters>(), 944);
    assert_eq!(offset_of!(FogParameters, atmosphere), 368);
    assert_eq!(offset_of!(FogParameters, medium), 528);
    assert_eq!(offset_of!(FogParameters, sky_flags), 592);
    assert_eq!(offset_of!(FogParameters, water_optics), 608);
    assert_eq!(offset_of!(FogParameters, caustics_bounds), 624);
    assert_eq!(offset_of!(FogParameters, caustics_slices), 640);
    assert_eq!(offset_of!(FogParameters, waterline_flags), 656);
    assert_eq!(offset_of!(FogParameters, caustics_light_dir), 672);
    assert_eq!(offset_of!(FogParameters, waterline_phi), 688);
    for shader in [
        FROXEL_INJECT(),
        FROXEL_LIGHT(),
        FROXEL_TEMPORAL_INTEGRATE(),
        FROXEL_APPLY(),
    ] {
        let module = naga::front::wgsl::parse_str(shader).unwrap();
        let (_, fog) = module
            .global_variables
            .iter()
            .find(|(_, v)| {
                v.space == naga::AddressSpace::Uniform
                    && v.binding.is_some_and(|b| b.binding == 0)
                    && matches!(
                        &module.types[v.ty].inner,
                        naga::TypeInner::Struct { members, .. }
                            if members
                                .last()
                                .is_some_and(|m| m.name.as_deref() == Some("waterline_phi"))
                    )
            })
            .expect("fog uniform");
        let naga::TypeInner::Struct { members, span } = &module.types[fog.ty].inner else {
            unreachable!()
        };
        assert_eq!(*span, 944);
        assert_eq!(
            members
                .iter()
                .rev()
                .take(9)
                .map(|m| m.offset)
                .collect::<Vec<_>>(),
            [688, 672, 656, 640, 624, 608, 592, 528, 368]
        );
        let medium_member = members
            .iter()
            .find(|m| m.name.as_deref() == Some("medium"))
            .expect("medium member");
        let naga::TypeInner::Struct { members, span } = &module.types[medium_member.ty].inner
        else {
            unreachable!()
        };
        assert_eq!((*span, members[1].offset), (64, 16));
    }
}
