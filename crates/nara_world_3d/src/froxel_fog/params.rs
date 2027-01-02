use super::*;
use crate::caustics::{WaterCausticsFrame3d, refract_world_metric};
use nara_core::{Mat4, Vec3};
use nara_render_3d::WaterCausticsMetadata3d;
use nara_render_data_3d::{SubmersionState3d, atmosphere3d::AtmosphereParams};

const WATER_ANISOTROPY: f32 = 0.72;
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Water-local caustic projection basis bound exclusively to `froxel_light.wesl` (`@binding(6)`).
/// Keeps `FogParameters` ABI unchanged while aligning underwater godrays identically with seabed
/// caustics under rotated/scaled/tilted water and `1e6 m` floating-origin rebases.
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FroxelCausticsBasis {
    /// Linear row 0 of `water_local_from_rel` in `.xyz`, `inv_tile_size_m` in `.w`.
    pub(super) local_x_inv_tile: [f32; 4],
    /// Linear row 1 of `water_local_from_rel` in `.xyz`, `world_meters_per_local_y` in `.w`.
    pub(super) local_y_scale: [f32; 4],
    /// Linear row 2 of `water_local_from_rel` in `.xyz`, `origin_in_local.y` in `.w`.
    pub(super) local_z_origin_y: [f32; 4],
    /// Orthonormal world-space Snell-refracted light direction in `.xyz`,
    /// `1.0 / max(-dot(refr_world, n_world), 0.20)` in `.w`.
    pub(super) refracted_world_inv_cos: [f32; 4],
    /// `f64`-reduced periodic tile phase `[phase_u, phase_v]` in `[0, 1)`,
    /// active water-local basis flag (`1.0` / `0.0`) in `.z`, unused `0.0` in `.w`.
    pub(super) tile_phase_active: [f32; 4],
}

impl FroxelCausticsBasis {
    pub(super) fn new(
        view: &RenderFeature3dView<'_>,
        fog: &FogView,
        caustics: Option<WaterCausticsMetadata3d>,
        frame: Option<WaterCausticsFrame3d>,
    ) -> Self {
        let origin = VolumeView::origin(view);
        let absolute_origin = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .to_array();
        let water_y_rel = finite(
            (fog.waterline.water_y_center - absolute_origin[1]) as f32,
            0.0,
        );
        let matched_meta = caustics.filter(|m| {
            fog.waterline
                .water_entity
                .is_some_and(|e| e == m.water_entity)
        });
        let matched_frame =
            frame.filter(|f| matched_meta.is_some_and(|m| m.water_entity == f.water_entity));
        if let Some(basis) = matched_frame {
            Self::from_water_frame(absolute_origin, basis)
        } else if let Some(meta) = matched_meta {
            let tile_x = f64::from(meta.bounds.extent_xz[0]).max(1e-6);
            let tile_z = f64::from(meta.bounds.extent_xz[1]).max(1e-6);
            let inv_tile = if meta.bounds.extent_xz[0] > 0.0 {
                meta.bounds.extent_xz[0].recip()
            } else {
                0.0
            };
            let phase_u =
                ((absolute_origin[0] - meta.bounds.min_xz[0]).rem_euclid(tile_x) / tile_x) as f32;
            let phase_v =
                ((absolute_origin[2] - meta.bounds.min_xz[1]).rem_euclid(tile_z) / tile_z) as f32;
            let refr = Vec3::from_array(meta.refracted_light_dir).normalize_or(Vec3::NEG_Y);
            let inv_cos = 1.0 / (-refr.y).max(0.20);
            Self {
                local_x_inv_tile: [1.0, 0.0, 0.0, inv_tile],
                local_y_scale: [0.0, 1.0, 0.0, 1.0],
                local_z_origin_y: [0.0, 0.0, 1.0, -water_y_rel],
                refracted_world_inv_cos: [refr.x, refr.y, refr.z, inv_cos],
                tile_phase_active: [phase_u, phase_v, 1.0, 0.0],
            }
        } else {
            let sun_dir = view.lighting.sun_direction.normalize_or(Vec3::NEG_Y);
            let refr = refract_world_metric(sun_dir, Vec3::Y);
            let inv_cos = 1.0 / (-refr.y).max(0.20);
            Self {
                local_x_inv_tile: [1.0, 0.0, 0.0, 0.0],
                local_y_scale: [0.0, 1.0, 0.0, 1.0],
                local_z_origin_y: [0.0, 0.0, 1.0, -water_y_rel],
                refracted_world_inv_cos: [refr.x, refr.y, refr.z, inv_cos],
                tile_phase_active: [0.0, 0.0, 0.0, 0.0],
            }
        }
    }

    pub(super) fn from_water_frame(absolute_origin: [f64; 3], basis: WaterCausticsFrame3d) -> Self {
        let water_offset = if basis.water_origin_exempt {
            [0.0; 3]
        } else {
            basis.global_offset
        };
        let mut origin_in_water_scene = Vec3::ZERO.as_dvec3();
        origin_in_water_scene.x = absolute_origin[0] - water_offset[0];
        origin_in_water_scene.y = absolute_origin[1] - water_offset[1];
        origin_in_water_scene.z = absolute_origin[2] - water_offset[2];
        let inv = Mat4::from(basis.local_from_world).as_dmat4();
        let origin_in_local = inv * origin_in_water_scene.extend(1.0);
        let tile_d = f64::from(basis.tile_size_m).max(1e-6);
        let phase_u = (origin_in_local.x.rem_euclid(tile_d) / tile_d) as f32;
        let phase_v = (origin_in_local.z.rem_euclid(tile_d) / tile_d) as f32;
        let rows = inv.as_mat4().transpose().to_cols_array_2d();
        let inv_tile = if basis.tile_size_m > 0.0 {
            basis.tile_size_m.recip()
        } else {
            0.0
        };
        Self {
            local_x_inv_tile: [rows[0][0], rows[0][1], rows[0][2], inv_tile],
            local_y_scale: [
                rows[1][0],
                rows[1][1],
                rows[1][2],
                basis.world_meters_per_local_y,
            ],
            local_z_origin_y: [
                rows[2][0],
                rows[2][1],
                rows[2][2],
                finite(origin_in_local.y as f32, 0.0),
            ],
            refracted_world_inv_cos: [
                basis.refracted_light_world.x,
                basis.refracted_light_world.y,
                basis.refracted_light_world.z,
                basis.inv_neg_cos_t,
            ],
            tile_phase_active: [phase_u, phase_v, 1.0, 0.0],
        }
    }
}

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
                // Reduce periodic tile offset mod extent in f64 before casting to f32.
                let tile_x = f64::from(meta.bounds.extent_xz[0]).max(1e-6);
                let tile_z = f64::from(meta.bounds.extent_xz[1]).max(1e-6);
                let rel_min_x =
                    -((absolute_origin[0] - meta.bounds.min_xz[0]).rem_euclid(tile_x)) as f32;
                let rel_min_z =
                    -((absolute_origin[2] - meta.bounds.min_xz[1]).rem_euclid(tile_z)) as f32;
                let inv_x = if meta.bounds.extent_xz[0] > 0.0 {
                    meta.bounds.extent_xz[0].recip()
                } else {
                    0.0
                };
                let inv_z = if meta.bounds.extent_xz[1] > 0.0 {
                    meta.bounds.extent_xz[1].recip()
                } else {
                    0.0
                };
                (
                    [rel_min_x, rel_min_z, inv_x, inv_z],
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

    assert_eq!(size_of::<FroxelCausticsBasis>(), 80);
    assert_eq!(align_of::<FroxelCausticsBasis>(), 16);
    assert_eq!(offset_of!(FroxelCausticsBasis, local_y_scale), 16);
    assert_eq!(offset_of!(FroxelCausticsBasis, local_z_origin_y), 32);
    assert_eq!(offset_of!(FroxelCausticsBasis, refracted_world_inv_cos), 48);
    assert_eq!(offset_of!(FroxelCausticsBasis, tile_phase_active), 64);
    let light_module = naga::front::wgsl::parse_str(FROXEL_LIGHT()).unwrap();
    let (_, basis_ty) = light_module
        .types
        .iter()
        .find(|(_, t)| t.name.as_deref() == Some("FroxelCausticsBasis"))
        .expect("FroxelCausticsBasis struct in froxel_light.wesl");
    let naga::TypeInner::Struct { span, .. } = basis_ty.inner else {
        panic!("expected FroxelCausticsBasis struct");
    };
    assert_eq!(span as usize, size_of::<FroxelCausticsBasis>());
}

#[test]
fn froxel_caustics_basis_aligns_rotated_scaled_water_and_1e6_origin_with_seabed_caustics() {
    use nara_core::{Affine3A, Quat};
    // Water rotated 45 deg around Y and non-uniformly scaled (2, 3, 1), camera at 1e6 m.
    let world_from_local = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, 3.0, 1.0),
        Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
        Vec3::ZERO,
    );
    let local_from_world = world_from_local.inverse();
    let (n_world, world_m_per_local_y) =
        crate::caustics::water_surface_normal_and_y_scale(local_from_world).unwrap();
    let sun_dir = Vec3::new(0.4, -0.9, 0.15).normalize();
    let refr_world = refract_world_metric(sun_dir, n_world);
    let inv_neg_cos_t = 1.0 / (-refr_world.dot(n_world)).max(0.20);
    let tile_size_m = 48.0f32;
    let global_offset = [1_000_000.25, 0.0, -1_000_000.75];

    let frame = WaterCausticsFrame3d {
        water_entity: Entity::PLACEHOLDER,
        local_from_world,
        water_origin_exempt: true,
        global_offset,
        tile_size_m,
        world_meters_per_local_y: world_m_per_local_y,
        refracted_light_world: refr_world,
        inv_neg_cos_t,
    };
    let basis = FroxelCausticsBasis::from_water_frame(global_offset, frame);
    let (caustic_rows, caustic_phase) = crate::caustics::relative_to_local_with_tile_phase_f64(
        local_from_world,
        true,
        Vec3::ZERO,
        false,
        global_offset,
        tile_size_m,
    );

    // Evaluate a submerged camera-relative point in both seabed caustics & froxel_light math!
    let rel = Vec3::new(3.5, -4.5, -2.0);
    let froxel_local_y =
        Vec3::from_slice(&basis.local_y_scale).dot(rel) + basis.local_z_origin_y[3];
    let froxel_depth = -froxel_local_y * basis.local_y_scale[3];
    assert!(
        (froxel_depth - 4.5).abs() < 1e-4,
        "world-metric depth must be 4.5 m even under scale.y = 3.0, got {froxel_depth}"
    );
    let froxel_path = froxel_depth * basis.refracted_world_inv_cos[3];
    let froxel_entry = rel - Vec3::from_slice(&basis.refracted_world_inv_cos) * froxel_path;
    let froxel_uv = [
        Vec3::from_slice(&basis.local_x_inv_tile).dot(froxel_entry) * basis.local_x_inv_tile[3]
            + basis.tile_phase_active[0],
        Vec3::from_slice(&basis.local_z_origin_y).dot(froxel_entry) * basis.local_x_inv_tile[3]
            + basis.tile_phase_active[1],
    ];
    let caustic_uv = [
        Vec3::from_slice(&caustic_rows[0]).dot(froxel_entry) / tile_size_m + caustic_phase[0],
        Vec3::from_slice(&caustic_rows[2]).dot(froxel_entry) / tile_size_m + caustic_phase[1],
    ];
    assert!(
        (froxel_uv[0] - caustic_uv[0]).abs() < 1e-5 && (froxel_uv[1] - caustic_uv[1]).abs() < 1e-5,
        "godrays UV {froxel_uv:?} must match seabed caustics UV {caustic_uv:?}"
    );
}
