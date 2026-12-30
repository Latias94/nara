use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Weak},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_3d::{RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderViewId,
    gpu::{GpuAllocationId, GpuContext, WgpuRenderError},
};
use nara_render_data_3d::{TerrainMaterialSet3d, TerrainMaterialSplat3d};

use crate::{
    Heightfield3dAsset,
    clipmap::{MAX_RINGS, ring_transforms},
    foliage::{
        BLADE_SIZE, CULL_LANES, FoliageLimits, GROUP_SCAN_SIZE, clump_max_height_mul,
        clump_max_lean, effective_clump_strength, effective_spacing, foliage_envelope,
        species_kind_discriminant,
    },
    gpu::{
        Surface, ViewUniform, buffer_layout, finite, immutable_buffer, padded_mat3, rgb,
        sampler_entry, sampler_layout, texture_entry, texture_layout,
    },
    heightfield::SharedHeightfieldBuffers,
    interactors::interactor_buffer,
    shader::builtin::{
        FOLIAGE_3D, FOLIAGE_CULL_3D, FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE,
        FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE, FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE, dispatch,
    },
};

#[cfg(test)]
use super::trail::trail_compute_layout_entries;
use super::{
    FoliageField3d, TerrainClipmap, TerrainMaterialInfo,
    trail::{TrailSampleBinding, trail_clamp_sampler, trail_motion_layout_entries},
};

const _: () = assert!(
    FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE[0] == FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE[0]
);
const _: () = assert!(FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE[0] == CULL_LANES);
const RESIZE_DELAY: u64 = 60;
const INDIRECT_INITIAL: [u32; 4] = [7, 0, 0, 0];

fn device_limits(limits: &wgpu::Limits) -> FoliageLimits {
    // cs_scan uses one group with a shared u32 per lane. cs_count uses two mask words.
    let scan = FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0];
    let lanes = scan.max(CULL_LANES);
    if limits.max_compute_workgroup_size_x < lanes
        || limits.max_compute_invocations_per_workgroup < lanes
        || limits.max_compute_workgroup_storage_size < (4 * scan).max(8)
    {
        return FoliageLimits::new(0, 0);
    }
    FoliageLimits::new(
        limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size),
        limits.max_compute_workgroups_per_dimension,
    )
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FoliageUniform {
    view: ViewUniform,
    grid_axes: [[f32; 4]; 3],
    height_from_eye: [f32; 4],
    normal_from_local: [[f32; 4]; 3],
    frustum: [[f32; 4]; 6],
    local_from_grid: [[f32; 4]; 2],
    camera_spacing: [f32; 4],
    grid_offsets: [f32; 4],
    cell_origin: [u32; 4],
    cells: [u32; 4],
    field: [u32; 4],
    terrain: [f32; 4],
    splat_grid: [f32; 4],
    clipmap: [u32; 4],
    morph_bands: [f32; 4],
    rings: [[f32; 4]; MAX_RINGS],
    limits: [f32; 4],
    blade: [f32; 4],
    wind: [f32; 4],
    globals: nara_render_data::GlobalShaderParams,
    clump_params: [f32; 4],
    clump_origin: [f32; 4],
    clump_cell_origin: [u32; 4],
    trail_params: [f32; 4],
    terrain_slope: [f32; 4],
    terrain_material_grid: [u32; 4],
    terrain_layer_colors: [[f32; 4]; TerrainMaterialSet3d::MAX_LAYERS],
    species_params: [[f32; 4]; 5],
    species_colors: [[f32; 4]; 5],
    controls: BladeControls,
    phases: [f32; 4],
    colors: [[f32; 4]; 4],
}

// Fill the three previously unused lanes next to the interactor count.
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BladeControls {
    interactor_count: u32,
    pixel_card_mode: u32,
    lighting_bands: u32,
    sway_quantize_steps: f32,
}

impl From<&crate::FoliageSettings3d> for BladeControls {
    fn from(settings: &crate::FoliageSettings3d) -> Self {
        Self {
            interactor_count: 0,
            pixel_card_mode: u32::from(settings.pixel_card_mode),
            // Zero opts out. Quantization needs at least a dark and a lit level.
            lighting_bands: match settings.lighting_bands {
                0 => 0,
                bands => bands.max(2),
            },
            sway_quantize_steps: finite(settings.sway_quantize_steps, 0.0).max(0.0),
        }
    }
}

const _: () = {
    assert!(std::mem::offset_of!(FoliageUniform, view) == 0);
    assert!(size_of::<BladeControls>() == 16);
    assert!(std::mem::offset_of!(FoliageUniform, controls).is_multiple_of(16));
    assert!(size_of::<FoliageUniform>().is_multiple_of(16));
};

fn build_species_tables(settings: &crate::FoliageSettings3d) -> ([[f32; 4]; 5], [[f32; 4]; 5]) {
    let slots = settings.species_mix.as_array();
    let weights: [f32; 5] = slots.map(|slot| finite(slot.weight, 0.0).max(0.0));
    let total: f32 = weights.iter().sum();
    if total <= 0.0 {
        let mut params = [[1.0, 1.0, 1.0, 0.0]; 5];
        let mut colors = [[1.0, 1.0, 1.0, 0.0]; 5];
        params[0] = [1.0, 1.0, 1.0, 0.0];
        colors[0] = [1.0, 1.0, 1.0, 1.0];
        return (params, colors);
    }
    let last_active = weights.iter().rposition(|&w| w > 0.0).unwrap_or(0);
    let mut running = 0.0_f32;
    let mut params = [[0.0; 4]; 5];
    let mut colors = [[0.0; 4]; 5];
    for i in 0..5 {
        let slot = slots[i];
        let w = weights[i];
        running += w;
        let cdf = if i == last_active {
            1.0
        } else {
            (running / total).clamp(0.0, 1.0)
        };
        params[i] = [
            cdf,
            finite(slot.height_scale, 1.0).clamp(0.1, 4.0),
            finite(slot.width_scale, 1.0).clamp(0.1, 4.0),
            species_kind_discriminant(slot.kind) as f32,
        ];
        colors[i] = rgb(slot.accent_color).extend(w).to_array();
    }
    (params, colors)
}

impl FoliageUniform {
    pub(super) fn new(
        surface: &Surface<FoliageField3d>,
        clipmap: Option<&TerrainClipmap>,
        view: &RenderFeature3dView<'_>,
        distance: f32,
        elapsed: f64,
        (limits, wind_field, light_mask, trail_binding): (
            FoliageLimits,
            &nara_render_3d::WindField3d,
            Option<nara_render_3d::ProjectedLightMask>,
            &TrailSampleBinding,
        ),
    ) -> Option<Self> {
        let field = &surface.component;
        let splats = &field.heightfield;
        let terrain = clipmap.map_or(splats, |clipmap| &clipmap.heightfield);
        // Keep the same cell lattice across the main, reflection and shadow passes.
        if limits.blades == 0 {
            return None;
        }
        let spacing = effective_spacing(&field.settings, distance, limits);
        let camera = view.raster_origin();
        let world_camera = crate::gpu::effective_temporal(view).world_position_f64(camera);
        let transform = surface.world_from_local;
        let size = terrain.size();

        // Project onto the plane perpendicular to local Y, including on tilted terrain.
        let up = Vec3::from(transform.matrix3.y_axis).try_normalize()?;
        let axis = if up.x.abs() < 0.9 { Vec3::X } else { Vec3::Z };
        let x = (axis - up * axis.dot(up)).normalize();
        let axes = [x, x.cross(up)];
        let origin = Vec3::from(transform.translation);
        let eye_from_field = camera.as_dvec3() - origin.as_dvec3();
        let padding = super::blade_reach(&field.settings) + 2.0 * spacing;
        let half_pixel = Vec2::new(
            1.0 / view.viewport.physical_width as f32,
            1.0 / view.viewport.physical_height as f32,
        );
        let ranges = footprint(
            view.raster_relative_world_to_clip,
            axes,
            distance,
            padding,
            half_pixel,
        )
        .unwrap_or([[-distance, distance]; 2]);
        let [x, z] = [0, 1].map(|i| {
            let axis = axes[i];
            let axis = axis.as_dvec3();
            let extent = axis
                .dot(Vec3::from(transform.matrix3.x_axis).as_dvec3())
                .abs()
                * f64::from(size.x)
                * 0.5
                + axis
                    .dot(Vec3::from(transform.matrix3.z_axis).as_dvec3())
                    .abs()
                    * f64::from(size.y)
                    * 0.5;
            GridAxis::new(
                axis.dot(world_camera),
                axis.dot(eye_from_field),
                extent,
                f64::from(spacing),
                ranges[i].map(f64::from),
            )
        });
        let (x, z) = (x?, z?);
        let from_grid = axes.map(|axis| {
            let local = surface.local_from_world.transform_vector3(axis);
            [local.x, local.z, 0.0, 0.0]
        });
        let [x_bits, z_bits] =
            [x.count, z.count].map(|count| count.next_power_of_two().trailing_zeros());
        let direction = field
            .settings
            .wind_direction
            .try_normalize()
            .unwrap_or(Vec2::X);
        let frequency = finite(field.settings.wind_gust_scale, 0.42).clamp(0.0, 16.0);
        let gust_direction = direction * 0.63 + Vec2::new(-direction.y, direction.x) * 0.84;
        let spatial_phase = |axis: Vec2| {
            (f64::from(axis.x) * world_camera.x + f64::from(axis.y) * world_camera.z)
                * f64::from(frequency)
        };
        let phase = f64::from(finite(field.settings.wind_speed, 1.8)) * elapsed;
        let rolling = (phase - spatial_phase(direction)).rem_euclid(std::f64::consts::TAU) as f32;
        let gust =
            (phase * 0.61 - spatial_phase(gust_direction)).rem_euclid(std::f64::consts::TAU) as f32;
        let globals = if field.settings.use_world_wind {
            wind_field.globals(world_camera.to_array())
        } else {
            Default::default()
        };
        let minimum_height = finite(field.settings.blade_height_min, 0.38).clamp(0.01, 64.0);

        let [row_x, row_y, row_z, row_w] = view
            .raster_relative_world_to_clip
            .transpose()
            .to_cols_array_2d()
            .map(Vec4::from_array);
        let pixel_x = 2.0 / view.viewport.physical_width as f32;
        let pixel_y = 2.0 / view.viewport.physical_height as f32;
        // The vertex shader widens edges by up to half a pixel. Expanding the clip inequalities
        // before normalizing gives the corresponding world margin in perspective and orthographic views.
        let side_x = row_w * (1.0 + 0.5 * pixel_x);
        let side_y = row_w * (1.0 + 0.5 * pixel_y);
        let frustum = [
            side_x + row_x,
            side_x - row_x,
            side_y + row_y,
            side_y - row_y,
            row_z,
            row_w - row_z,
        ]
        .map(|plane| {
            let length = plane.truncate().length();
            if length > 0.0 {
                (plane / length).to_array()
            } else {
                [0.0; 4]
            }
        });
        let height_from_eye =
            (transform.matrix3.transpose() * up).extend(-up.as_dvec3().dot(eye_from_field) as f32);
        let grid_axes = Mat3::from_cols(axes[0], up, axes[1]);
        let (resolution, ring_count, rings) =
            clipmap.map_or((0, 0, [[0.0; 4]; MAX_RINGS]), |clipmap| {
                (
                    clipmap.resolution,
                    clipmap.rings as u32,
                    ring_transforms(terrain, surface.local_eye(camera), clipmap.rings),
                )
            });

        // Floating-origin-safe Voronoi clump lattice coordinates computed in f64 from world cell origins.
        let clump_scale = finite(field.settings.clump_scale, 0.0).max(0.0);
        let clump_strength = effective_clump_strength(
            clump_scale,
            finite(field.settings.clump_strength, 0.0).clamp(0.0, 1.0),
        );
        let clump_coherence = finite(field.settings.clump_lean_coherence, 0.55).clamp(0.0, 1.0);
        let (clump_step, clump_origin_frac, clump_cell_xy) = if clump_strength > 0.0 {
            let scale = f64::from(clump_scale.max(0.1));
            let cx = (x.first as f64 * f64::from(spacing)) / scale;
            let cz = (z.first as f64 * f64::from(spacing)) / scale;
            let bx = cx.floor();
            let bz = cz.floor();
            (
                (f64::from(spacing) / scale) as f32,
                [(cx - bx) as f32, (cz - bz) as f32],
                [bx as i64 as u32, bz as i64 as u32],
            )
        } else {
            (0.0, [0.0, 0.0], [0, 0])
        };
        let terrain_root_blend = finite(field.settings.terrain_root_blend, 0.0).clamp(0.0, 1.0);
        let terrain_normal_blend =
            finite(field.settings.terrain_normal_blend, 0.36).clamp(0.0, 1.0);
        let envelope = foliage_envelope(&field.settings);
        let (species_params, species_colors) = build_species_tables(&field.settings);

        let (terrain_slope, terrain_material_grid, terrain_layer_colors) =
            if let Some(clipmap) = clipmap {
                let mat = &clipmap.material;
                let grid = if let Some(splat) = &mat.material_splat {
                    [splat.columns, splat.rows, mat.layer_count, 1]
                } else {
                    [
                        clipmap.heightfield.columns() as u32,
                        clipmap.heightfield.rows() as u32,
                        mat.layer_count,
                        0,
                    ]
                };
                (mat.slope, grid, mat.layer_colors)
            } else {
                (
                    [-1.0, 0.15, 0.45, 0.0],
                    [0, 0, 0, 0],
                    [[0.0; 4]; TerrainMaterialSet3d::MAX_LAYERS],
                )
            };

        let trail_active =
            field.settings.trail_enabled && trail_binding.active && trail_binding.extent_m > 0.0;
        let trail_params = if trail_active {
            [
                (trail_binding.origin_world_xz[0] - world_camera.x) as f32,
                (trail_binding.origin_world_xz[1] - world_camera.z) as f32,
                1.0 / trail_binding.extent_m,
                (world_camera.y - trail_binding.trail_ref_y) as f32,
            ]
        } else {
            [0.0; 4]
        };

        Some(Self {
            view: ViewUniform::new(view, view.raster_relative_world_to_clip, light_mask),
            grid_axes: padded_mat3(grid_axes),
            height_from_eye: height_from_eye.to_array(),
            normal_from_local: padded_mat3(
                Mat3::from(surface.local_from_world.matrix3).transpose(),
            ),
            frustum,
            local_from_grid: from_grid,
            camera_spacing: camera.extend(spacing).to_array(),
            grid_offsets: [x.from_eye, z.from_eye, x.from_field, z.from_field],
            // The low bits identify the absolute world cell for the shader's wrapping hash.
            cell_origin: [x.first as u32, z.first as u32, 0, 0],
            cells: [x.count, z.count, x_bits, z_bits],
            field: [
                terrain.columns() as u32,
                terrain.rows() as u32,
                field.settings.seed,
                field.settings.splat_channel.map_or(4, u32::from),
            ],
            terrain: [
                size.x,
                size.y,
                terrain.height_scale(),
                (f64::from(finite(field.settings.min_elevation, 0.35))
                    - crate::gpu::effective_temporal(view).world_origin_offset[1])
                    as f32,
            ],
            splat_grid: [
                splats.columns() as f32,
                splats.rows() as f32,
                splats.size().x,
                splats.size().y,
            ],
            clipmap: [resolution, ring_count, 0, 0],
            // Matches the snap blend and height morph bands in world3d::terrain.
            morph_bands: [0.50, 0.72, 0.75, 1.0],
            rings,
            limits: [
                finite(field.settings.max_slope_cos, 0.78).clamp(0.0, 1.0),
                finite(field.settings.splat_threshold, 0.25).clamp(0.0, 1.0),
                distance,
                finite(field.settings.lod_distance, 35.0).clamp(0.0, distance * 0.99),
            ],
            blade: [
                finite(field.settings.blade_width, 0.07).clamp(0.002, 16.0),
                minimum_height,
                finite(field.settings.blade_height_max, 0.85).clamp(minimum_height, 64.0),
                clipped_capacity(
                    limits.field_capacity(&field.settings, distance, spacing),
                    x.count,
                    z.count,
                )? as f32,
            ],
            wind: [
                direction.x,
                direction.y,
                finite(field.settings.wind_strength, 0.30).clamp(0.0, 1.5),
                frequency,
            ],
            globals,
            clump_params: [clump_scale, clump_strength, clump_coherence, clump_step],
            clump_origin: [
                clump_origin_frac[0],
                clump_origin_frac[1],
                terrain_root_blend,
                terrain_normal_blend,
            ],
            clump_cell_origin: [
                clump_cell_xy[0],
                clump_cell_xy[1],
                u32::from(envelope.has_non_grass_species),
                u32::from(trail_active),
            ],
            trail_params,
            terrain_slope,
            terrain_material_grid,
            terrain_layer_colors,
            species_params,
            species_colors,
            controls: BladeControls::from(&field.settings),
            phases: [rolling, gust, pixel_x, pixel_y],
            colors: [
                field.settings.root_color,
                field.settings.tip_color,
                field.settings.dry_tip_color,
                field.settings.subsurface_color,
            ]
            .map(|color| rgb(color).extend(0.0).to_array()),
        })
    }

    pub(super) fn set_interactor_count(&mut self, count: u32) {
        self.controls.interactor_count = count;
    }

    pub(super) fn has_non_grass_species(&self) -> bool {
        self.clump_cell_origin[2] != 0 && self.controls.pixel_card_mode == 0
    }

    pub(super) fn interactor_margin(&self) -> f32 {
        // Matches the conservative blade reach including active species and macro-clump bounds.
        let effective_strength = if self.clump_params[3] > 0.0 {
            self.clump_params[1]
        } else {
            0.0
        };
        let clump_height_mul = clump_max_height_mul(effective_strength);
        let clump_lean = clump_max_lean(effective_strength, self.clump_params[2]);
        let pixel_card = self.controls.pixel_card_mode != 0;
        let mut max_h = 0.0_f32;
        let mut max_w = 0.0_f32;
        let mut max_bend_mul = 1.0_f32;
        for i in 0..5 {
            if self.species_colors[i][3] <= 0.0 {
                continue;
            }
            let h_scale = self.species_params[i][1];
            let w_scale = self.species_params[i][2];
            let kind = (self.species_params[i][3] + 0.5) as u32;
            let width_reach = if pixel_card {
                1.8
            } else {
                match kind {
                    1 | 2 => 2.3,
                    3 => 2.5,
                    4 => 1.7,
                    _ => 1.0,
                }
            };
            let bend_mul = if pixel_card {
                1.0
            } else {
                match kind {
                    2 => 1.25,
                    3 => 1.35,
                    _ => 1.0,
                }
            };
            max_h = max_h.max(h_scale);
            max_w = max_w.max(w_scale * width_reach);
            max_bend_mul = max_bend_mul.max(bend_mul);
        }
        if max_h == 0.0 {
            max_h = 1.0;
            max_w = if pixel_card { 1.8 } else { 1.0 };
        }
        let height = self.blade[2] * max_h * clump_height_mul;
        let width = self.blade[0] * max_w;
        let maximum_bend = ((self.wind[2] + 0.31 + clump_lean) * max_bend_mul).max(0.97);
        height * (1.0 + maximum_bend) + width * 1.27
    }

    fn workgroups(&self) -> u32 {
        dispatch::dispatch_workgroups_1d(
            1u32 << (self.cells[2] + self.cells[3]),
            FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE,
        )[0]
    }
}

// The input already acts on eye-relative positions, including for the light's cascades.
fn footprint(
    clip: Mat4,
    axes: [Vec3; 2],
    distance: f32,
    padding: f32,
    half_pixel: Vec2,
) -> Option<[[f32; 2]; 2]> {
    let matrix = clip.as_dmat4();
    let determinant = matrix.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let inverse = matrix.inverse();
    if !inverse.is_finite() {
        return None;
    }
    let w = clip.row(3);
    let perspective = w.truncate() != Vec3::ZERO;
    let mut ranges = [[f32::INFINITY, f32::NEG_INFINITY]; 2];
    let mut include = |point: Vec3| {
        for (range, axis) in ranges.iter_mut().zip(axes) {
            let value = axis.dot(point);
            range[0] = range[0].min(value);
            range[1] = range[1].max(value);
        }
    };
    if perspective {
        // A translated perspective center needs a different cone. Fail open for custom projections.
        if clip.w_axis.x != 0.0 || clip.w_axis.y != 0.0 || w.w != 0.0 {
            return None;
        }
        include(Vec3::ZERO);
    }
    let edge = Vec2::ONE + half_pixel;
    // Bound all rays at one common axial depth. Clamping each ray independently
    // can miss edge interiors when a reflection uses an oblique far plane.
    let inverse_w = inverse.row(3);
    // Allow for f32 clip rounding at the far plane, especially for forward-Z where
    // the reciprocal is the difference between nearly equal depth coefficients.
    let far_reciprocal =
        inverse_w.w - inverse_w.x.abs() * f64::from(edge.x) - inverse_w.y.abs() * f64::from(edge.y)
            + inverse_w.z.min(0.0)
            - f64::from(f32::EPSILON) * inverse_w.abs().max_element();
    let ray_depth = if perspective {
        far_reciprocal.max(f64::from(distance * w.truncate().length()).recip())
    } else {
        1.0
    };
    for x in [-edge.x, edge.x] {
        for y in [-edge.y, edge.y] {
            let depths: &[f32] = if perspective { &[1.0] } else { &[0.0, 1.0] };
            for &z in depths {
                let corner = inverse * Vec4::new(x, y, z, 1.0).as_dvec4();
                if !corner.is_finite() {
                    return None;
                }
                let reciprocal = if perspective { ray_depth } else { corner.w };
                let point = (corner.truncate() / reciprocal).as_vec3();
                if reciprocal <= 0.0 || !point.is_finite() {
                    return None;
                }
                include(point);
            }
        }
    }
    if perspective {
        // Tighten against the distance sphere. For an axis outside a side plane,
        // its maximum support is the length of its projection onto that plane.
        for plane in [
            w * edge.x + clip.row(0),
            w * edge.x - clip.row(0),
            w * edge.y + clip.row(1),
            w * edge.y - clip.row(1),
        ] {
            let normal = plane.truncate().try_normalize()?;
            for (range, axis) in ranges.iter_mut().zip(axes) {
                let limit = axis.cross(normal).length() * distance;
                if axis.dot(normal) < 0.0 {
                    range[1] = range[1].min(limit);
                } else {
                    range[0] = range[0].max(-limit);
                }
            }
        }
    }
    let padding = padding + distance * (4.0 * f32::EPSILON);
    Some(ranges.map(|[lo, hi]| [(lo - padding).max(-distance), (hi + padding).min(distance)]))
}

struct GridAxis {
    first: i64,
    count: u32,
    from_eye: f32,
    from_field: f32,
}

impl GridAxis {
    fn new(
        eye: f64,
        eye_from_field: f64,
        extent: f64,
        spacing: f64,
        [minimum, maximum]: [f64; 2],
    ) -> Option<Self> {
        if minimum.max(-extent - eye_from_field) > maximum.min(extent - eye_from_field) {
            return None;
        }
        let center = (eye / spacing).floor();
        if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&center) {
            return None;
        }
        let eye_offset = (-spacing).mul_add(center, eye);
        let field_offset = eye_offset - eye_from_field;
        let first = ((eye_offset + minimum) / spacing)
            .floor()
            .max(((field_offset - extent) / spacing).floor());
        let last = ((eye_offset + maximum) / spacing)
            .floor()
            .min(((field_offset + extent) / spacing).floor());
        if first > last {
            return None;
        }
        let from_eye = spacing.mul_add(first, -eye_offset);
        Some(Self {
            first: (center as i64).checked_add(first as i64)?,
            count: (last - first) as u32 + 1,
            from_eye: from_eye as f32,
            from_field: (from_eye + eye_from_field) as f32,
        })
    }
}

type HeightfieldKey = (usize, usize, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerrainSplatKey {
    Heightfield(HeightfieldKey),
    Indexed(Entity, u64),
}

struct HeightfieldBuffers {
    source: Weak<Heightfield3dAsset>,
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
}

struct IndexedTerrainSplatBuffer {
    source: Arc<TerrainMaterialSplat3d>,
    revision: u64,
    buffer: wgpu::Buffer,
    last_used: u64,
}
fn clipped_capacity(limit: u32, x: u32, z: u32) -> Option<u32> {
    Some(limit.min(x.checked_mul(z)?))
}

// Keep small patches exact. Larger allocations grow in eight tiers per octave;
// the shader still caps output at the exact clipped candidate count.
fn blade_capacity_tier(count: u32, limit: u32) -> u32 {
    if count < 256 {
        return count.min(limit);
    }
    let step = 1 << (count.ilog2() - 3);
    count
        .checked_next_multiple_of(step)
        .unwrap_or(limit)
        .min(limit)
}

struct Slot {
    parameters: wgpu::Buffer,
    blades: nara_render_core::gpu::ResidentBuffer,
    indirect: wgpu::Buffer,
    render: wgpu::BindGroup,
    cull: Option<(([HeightfieldKey; 2], TerrainSplatKey), wgpu::BindGroup)>,
    motion: Option<(MotionGroupKey, usize, wgpu::BindGroup)>,
    needs_coverage: bool,
    last_used: u64,
    lower_demand: Option<(u64, u32)>,
}

impl Slot {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
        submission: u64,
    ) -> Result<Self, WgpuRenderError> {
        let parameters = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_uniform"),
            size: size_of::<FoliageUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blades = blade_buffer(gpu, capacity)?;
        let indirect = immutable_buffer(
            gpu,
            "nara_foliage3d_indirect",
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST,
            bytemuck::bytes_of(&INDIRECT_INITIAL),
        )?;
        let render = bind_buffers(
            gpu.device(),
            "nara_foliage3d_draw",
            layout,
            [
                &parameters,
                blades
                    .buffer()
                    .ok_or(WgpuRenderError::Capacity("foliage blades"))?,
            ],
        );
        Ok(Self {
            parameters,
            blades,
            indirect,
            render,
            cull: None,
            motion: None,
            needs_coverage: false,
            last_used: submission,
            lower_demand: None,
        })
    }

    fn resize_if_needed(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
        submission: u64,
    ) -> Result<(), WgpuRenderError> {
        let resident = (self.blades.capacity_bytes() / BLADE_SIZE) as u32;
        if submission - self.last_used > 1 || capacity > resident / 2 {
            self.lower_demand = None;
        }
        self.last_used = submission;
        let replacement = if capacity > resident {
            Some(capacity)
        } else if capacity <= resident / 2 {
            let (since, peak) = self.lower_demand.get_or_insert((submission, capacity));
            *peak = (*peak).max(capacity);
            (submission - *since >= RESIZE_DELAY).then_some(*peak)
        } else {
            None
        };
        if let Some(replacement) = replacement {
            self.blades = blade_buffer(gpu, replacement)?;
            self.render = bind_buffers(
                gpu.device(),
                "nara_foliage3d_draw",
                layout,
                [
                    &self.parameters,
                    self.blades
                        .buffer()
                        .ok_or(WgpuRenderError::Capacity("foliage blades"))?,
                ],
            );
            self.cull = None;
            self.lower_demand = None;
        }
        Ok(())
    }
}

fn blade_buffer(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    capacity: u32,
) -> Result<nara_render_core::gpu::ResidentBuffer, WgpuRenderError> {
    let mut blades = nara_render_core::gpu::ResidentBuffer::new(
        "nara_foliage3d_blades",
        wgpu::BufferUsages::STORAGE,
    )?
    .with_growth(nara_render_core::gpu::BufferGrowth::Exact);
    let stamp = gpu.frame_packet().presentation_stamp();
    blades.stage_capacity(
        &mut gpu.uploads(),
        stamp,
        u64::from(capacity) * BLADE_SIZE,
        None,
    )?;
    blades.finish_staged(stamp, true, None, |_| {});
    Ok(blades)
}

struct CullScratch {
    workgroups: u32,
    bindings: wgpu::BindGroup,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MotionGroupKey {
    selection: SelectionKey,
    trail_residency: GpuAllocationId,
}

struct MotionBindings {
    noise_residency: GpuAllocationId,
    groups: [Option<wgpu::BindGroup>; 2],
    last_used: u64,
}

type SelectionKey = (bool, nara_render_data::RenderLayers, u32);
type MotionKey = (RenderViewId, bool, SelectionKey);
struct ViewMotion {
    interactors: wgpu::Buffer,
    bindings: HashMap<MotionGroupKey, MotionBindings>,
    last_used: u64,
}

pub(super) struct FoliageGpu {
    compute: [wgpu::ComputePipeline; 3],
    compute_layout: wgpu::BindGroupLayout,
    scratch_layout: wgpu::BindGroupLayout,
    scratch: Option<CullScratch>,
    render_shader: wgpu::ShaderModule,
    render_layout: wgpu::BindGroupLayout,
    motion_layout: wgpu::BindGroupLayout,
    wind_sampler: wgpu::Sampler,
    trail_sampler: wgpu::Sampler,
    // Shadow cascades share a buffer through ordered encoder copies. The camera retains its
    // rows separately because color reuses the depth prepass's blade data.
    motion: HashMap<MotionKey, ViewMotion>,
    pipeline_layout: Option<wgpu::PipelineLayout>,
    depth_layout: wgpu::PipelineLayout,
    pub(super) lighting: crate::gpu::WorldLighting,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: HashMap<(Option<wgpu::TextureFormat>, u32, bool, bool), wgpu::RenderPipeline>,
    heightfield_buffers: SharedHeightfieldBuffers,
    fields: HashMap<HeightfieldKey, HeightfieldBuffers>,
    indexed_splats: HashMap<Entity, IndexedTerrainSplatBuffer>,
    next_splat_revision: u64,
    slots: Vec<Slot>,
    submission: u64,
}

struct FoliageLayoutEntries {
    compute: [wgpu::BindGroupLayoutEntry; 6],
    scratch: [wgpu::BindGroupLayoutEntry; 1],
    render: [wgpu::BindGroupLayoutEntry; 2],
    motion: [wgpu::BindGroupLayoutEntry; 5],
}

fn layout_entries() -> FoliageLayoutEntries {
    use wgpu::BufferBindingType::{Storage, Uniform};
    let read = Storage { read_only: true };
    let write = Storage { read_only: false };
    let vertex = wgpu::ShaderStages::VERTEX;
    let compute_buffers = [Uniform, read, read, write, write, read];
    let [trail_tex, trail_samp] = trail_motion_layout_entries();
    FoliageLayoutEntries {
        compute: std::array::from_fn(|binding| {
            buffer_layout(
                binding as u32,
                wgpu::ShaderStages::COMPUTE,
                compute_buffers[binding],
            )
        }),
        scratch: [buffer_layout(0, wgpu::ShaderStages::COMPUTE, write)],
        render: [
            buffer_layout(0, wgpu::ShaderStages::VERTEX_FRAGMENT, Uniform),
            buffer_layout(1, wgpu::ShaderStages::VERTEX, read),
        ],
        motion: [
            texture_layout(
                0,
                vertex,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2,
            ),
            sampler_layout(1, vertex, wgpu::SamplerBindingType::Filtering),
            buffer_layout(2, vertex, read),
            trail_tex,
            trail_samp,
        ],
    }
}

#[cfg(test)]
#[test]
fn webgpu_core_foliage_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    use nara_render_core::gpu::adapter_matrix::check;
    let e = layout_entries();
    crate::gpu::assert_visibility(FOLIAGE_3D(), 0, &e.render);
    crate::gpu::assert_visibility(FOLIAGE_3D(), 2, &e.motion);
    check(Compute, &[&e.compute, &e.scratch], (6, 0), "Native-6");
    check(
        Compute,
        &[&trail_compute_layout_entries()],
        (1, 1),
        "Restricted-1",
    );
    check(
        crate::gpu::raster_target(0),
        &[
            &e.render,
            &crate::gpu::WorldLighting::layout_entries(true),
            &e.motion,
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        (6, 3),
        "Portable-Core",
    );
    let entries = layout_entries();
    nara_render_3d::assert_webgpu_core_layout(
        "Foliage cull",
        &[&entries.compute, &entries.scratch],
    );
    let trail_entries = trail_compute_layout_entries();
    nara_render_3d::assert_webgpu_core_layout("Foliage trail", &[&trail_entries]);
    nara_render_3d::assert_webgpu_core_layout(
        "Foliage draw and motion",
        &[
            &entries.render,
            &crate::gpu::WorldLighting::layout_entries(true),
            &entries.motion,
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
    );
    nara_render_3d::assert_webgpu_core_layout(
        "Foliage depth and shadow coverage",
        &[&entries.render, &entries.motion],
    );
}

#[cfg(test)]
#[test]
fn repacked_blade_matches_48_byte_stride_and_exact_field_offsets() {
    use crate::shader::builtin::FOLIAGE_TRAIL_3D;

    for (name, source, binding) in [
        ("FOLIAGE_3D", FOLIAGE_3D(), 1u32),
        ("FOLIAGE_CULL_3D", FOLIAGE_CULL_3D(), 3u32),
    ] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, var)| var.binding == Some(naga::ResourceBinding { group: 0, binding }))
            .unwrap();
        let naga::TypeInner::Array { base, stride, .. } = module.types[var.ty].inner else {
            panic!("{name}: expected Blade storage array");
        };
        assert_eq!(
            u64::from(stride),
            BLADE_SIZE,
            "{name}: Blade stride must stay 48 bytes"
        );
        let naga::TypeInner::Struct { members, span } = &module.types[base].inner else {
            panic!("{name}: expected Blade struct");
        };
        assert_eq!(
            u64::from(*span),
            BLADE_SIZE,
            "{name}: Blade span must stay 48 bytes"
        );
        let offsets: Vec<(&str, u32)> = members
            .iter()
            .map(|m| (m.name.as_deref().unwrap_or(""), m.offset))
            .collect();
        assert_eq!(
            offsets,
            vec![
                ("position_from_eye", 0),
                ("height", 12),
                ("facing_sin_cos", 16),
                ("width", 24),
                ("lean", 28),
                ("packed_normal", 32),
                ("packed_ground_species", 36),
                ("packed_variation", 40),
                ("clump_bend_xy", 44),
            ],
            "{name}: Blade field layout drifted"
        );
    }

    // Verify FOLIAGE_TRAIL_3D uniform and interactor buffer layouts match Rust POD structs.
    let trail_module = naga::front::wgsl::parse_str(FOLIAGE_TRAIL_3D()).unwrap();
    let (_, trail_uniform) = trail_module
        .global_variables
        .iter()
        .find(|(_, var)| {
            var.binding
                == Some(naga::ResourceBinding {
                    group: 0,
                    binding: 0,
                })
        })
        .unwrap();
    let naga::TypeInner::Struct { span, .. } = &trail_module.types[trail_uniform.ty].inner else {
        panic!("expected TrailUniform struct");
    };
    assert_eq!(*span as usize, size_of::<super::trail::TrailUniform>());

    let (_, trail_interactors) = trail_module
        .global_variables
        .iter()
        .find(|(_, var)| {
            var.binding
                == Some(naga::ResourceBinding {
                    group: 0,
                    binding: 1,
                })
        })
        .unwrap();
    let naga::TypeInner::Array { stride, .. } = trail_module.types[trail_interactors.ty].inner
    else {
        panic!("expected TrailInteractor array");
    };
    assert_eq!(stride as usize, size_of::<super::trail::TrailInteractor>());
}

impl FoliageGpu {
    pub(super) fn admit_draw(
        &self,
        gpu: &GpuContext,
        view: &RenderFeature3dView<'_>,
        color: bool,
        shadow: bool,
    ) -> Result<(), WgpuRenderError> {
        if self.pipelines.contains_key(&(
            color.then_some(view.color_format),
            view.sample_count,
            shadow,
            false,
        )) {
            return Ok(());
        }
        let entries = layout_entries();
        if color {
            crate::gpu::PipelineKey::from(view).target(0).admit(
                gpu,
                "nara_foliage3d_draw",
                &[
                    &entries.render,
                    &crate::gpu::WorldLighting::layout_entries(true),
                    &entries.motion,
                    &nara_render_3d::scene_lighting_layout_entries(),
                ],
            )
        } else {
            crate::gpu::PipelineKey::depth(view, shadow)
                .target(0)
                .admit(
                    gpu,
                    "nara_foliage3d_depth",
                    &[&entries.render, &[], &entries.motion],
                )
        }
    }
    pub(super) fn new(
        gpu: &GpuContext,
        heightfield_buffers: SharedHeightfieldBuffers,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let entries = layout_entries();
        use nara_render_core::gpu::PipelineTarget;
        for (size, shared) in [
            (FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE, 16),
            (
                FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE,
                4 * FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0],
            ),
            (FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE, 16),
        ] {
            PipelineTarget::admit_compute(
                gpu,
                "nara_foliage3d_cull",
                &[&entries.compute, &entries.scratch],
                size,
                shared,
            )?;
        }
        PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit(
            gpu,
            "nara_foliage3d_depth",
            &[&entries.render, &[], &entries.motion],
        )?;
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_cull"),
            entries: &entries.compute,
        });
        let scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_scan"),
            entries: &entries.scratch,
        });
        let compute_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_foliage3d_cull"),
                bind_group_layouts: &[Some(&compute_layout), Some(&scratch_layout)],
                immediate_size: 0,
            });
        let cull_shader = shader(device, "nara_foliage3d_cull", FOLIAGE_CULL_3D());
        let pipeline_cache = gpu.pipeline_cache();
        let compute = ["cs_count", "cs_scan", "cs_main"].map(|entry| {
            nara_render_core::gpu::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&compute_pipeline_layout),
                    module: &cull_shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: pipeline_cache,
                },
            )
        });
        let render_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_draw"),
            entries: &entries.render,
        });
        let motion_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_motion"),
            entries: &entries.motion,
        });
        let wind_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_foliage3d_wind_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let trail_sampler = trail_clamp_sampler(device);
        let lighting = crate::gpu::WorldLighting::with_directional_cookies(device);
        let depth_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_foliage3d_depth"),
            bind_group_layouts: &[Some(&render_layout), None, Some(&motion_layout)],
            immediate_size: 0,
        });
        Ok(Self {
            compute,
            compute_layout,
            scratch_layout,
            scratch: None,
            render_shader: shader(device, "nara_foliage3d", FOLIAGE_3D()),
            pipeline_layout: None,
            depth_layout,
            lighting,
            render_layout,
            motion_layout,
            wind_sampler,
            trail_sampler,
            motion: HashMap::new(),
            pipeline_cache: pipeline_cache.cloned(),
            pipelines: HashMap::new(),
            heightfield_buffers,
            fields: HashMap::new(),
            indexed_splats: HashMap::new(),
            next_splat_revision: 1,
            slots: Vec::new(),
            submission: 0,
        })
    }

    pub(super) fn prepare_motion_buffers(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: MotionKey,
        source: &wgpu::Buffer,
        range: Range<u64>,
    ) {
        let motion = self.motion.entry(key).or_insert_with(|| ViewMotion {
            interactors: interactor_buffer(gpu, "nara_foliage3d_interactors"),
            bindings: HashMap::new(),
            last_used: self.submission,
        });
        motion.last_used = self.submission;
        if !range.is_empty() {
            gpu.encoder().copy_buffer_to_buffer(
                source,
                range.start,
                &motion.interactors,
                0,
                range.end - range.start,
            );
        }
    }

    pub(super) fn prepare_motion_binding(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        motion_key: MotionKey,
        wind: &nara_render_3d::WindField3d,
        trail: &TrailSampleBinding,
    ) -> (MotionGroupKey, usize, wgpu::BindGroup) {
        let motion = self
            .motion
            .get_mut(&motion_key)
            .expect("view motion buffers prepared");
        motion.last_used = self.submission;
        let key = MotionGroupKey {
            selection: motion_key.2,
            trail_residency: trail.residency,
        };
        let parity = trail.slot_parity & 1;
        let interactors = &motion.interactors;
        let entry = motion
            .bindings
            .entry(key)
            .or_insert_with(|| MotionBindings {
                noise_residency: wind.noise_residency,
                groups: [None, None],
                last_used: self.submission,
            });
        if !entry.noise_residency.is_live() || entry.noise_residency != wind.noise_residency {
            entry.noise_residency = wind.noise_residency;
            entry.groups = [None, None];
        }
        entry.last_used = self.submission;
        let group = entry.groups[parity]
            .get_or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    gpu.device(),
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_foliage3d_motion"),
                        layout: &self.motion_layout,
                        entries: &[
                            texture_entry(0, &wind.noise),
                            sampler_entry(1, &self.wind_sampler),
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: interactors.as_entire_binding(),
                            },
                            texture_entry(3, &trail.view),
                            sampler_entry(4, &self.trail_sampler),
                        ],
                    },
                )
            })
            .clone();
        (key, parity, group)
    }

    pub(super) fn blade_limit(device: &wgpu::Device) -> FoliageLimits {
        device_limits(&device.limits())
    }

    pub(super) fn begin_submission(&mut self) {
        self.submission = self.submission.saturating_add(1);
        let submission = self.submission;
        self.motion.retain(|_, motion| {
            motion
                .bindings
                .retain(|_, cached| submission - cached.last_used <= RESIZE_DELAY);
            submission - motion.last_used <= RESIZE_DELAY
        });
        self.indexed_splats
            .retain(|_, splat| self.submission - splat.last_used <= RESIZE_DELAY);
        // Each submission uses a contiguous prefix, so only its idle suffix can expire.
        while self
            .slots
            .last()
            .is_some_and(|slot| self.submission - slot.last_used > RESIZE_DELAY)
        {
            self.slots.pop();
        }
        if self.slots.is_empty() {
            self.scratch = None;
        }
    }

    pub(super) fn prune_bindings(&mut self) {
        for motion in self.motion.values_mut() {
            motion.bindings.retain(|key, bindings| {
                bindings.noise_residency.is_live() && key.trail_residency.is_live()
            });
        }
        self.fields
            .retain(|_, field| field.source.strong_count() > 0);
        for slot in &mut self.slots {
            slot.motion = None;
            if slot.cull.as_ref().is_some_and(|((keys, splat_key), _)| {
                keys.iter().any(|key| !self.fields.contains_key(key))
                    || match *splat_key {
                        TerrainSplatKey::Heightfield(key) => !self.fields.contains_key(&key),
                        TerrainSplatKey::Indexed(entity, rev) => self
                            .indexed_splats
                            .get(&entity)
                            .is_none_or(|cached| cached.revision != rev),
                    }
            }) {
                slot.cull = None;
            }
        }
    }

    fn cache_heightfield(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        asset: &Arc<Heightfield3dAsset>,
    ) -> Result<HeightfieldKey, WgpuRenderError> {
        let key = (
            Arc::as_ptr(asset) as usize,
            asset.heights().len(),
            asset.generation(),
        );
        let source = Arc::downgrade(asset);
        if !self
            .fields
            .get(&key)
            .is_some_and(|cached| Weak::ptr_eq(&cached.source, &source))
        {
            let (heights, splats) = self.heightfield_buffers.get(gpu, asset)?;
            self.fields.insert(
                key,
                HeightfieldBuffers {
                    source,
                    heights,
                    splats,
                },
            );
        }

        Ok(key)
    }

    fn cache_indexed_terrain_splat(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        splat: &Arc<TerrainMaterialSplat3d>,
    ) -> Result<TerrainSplatKey, WgpuRenderError> {
        if let Some(cached) = self.indexed_splats.get_mut(&entity) {
            cached.last_used = self.submission;
            if Arc::ptr_eq(&cached.source, splat) || *cached.source == **splat {
                cached.source = Arc::clone(splat);
                return Ok(TerrainSplatKey::Indexed(entity, cached.revision));
            }
        }
        let buffer = self.heightfield_buffers.indexed(gpu, entity, splat)?;
        let revision = self.next_splat_revision;
        self.next_splat_revision = self.next_splat_revision.saturating_add(1).max(1);
        self.indexed_splats.insert(
            entity,
            IndexedTerrainSplatBuffer {
                source: Arc::clone(splat),
                revision,
                buffer,
                last_used: self.submission,
            },
        );
        Ok(TerrainSplatKey::Indexed(entity, revision))
    }

    // Depth and color share blade data. Only color sees the final cascade and lighting bindings.
    pub(super) fn refresh_view(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        draws: Range<usize>,
        view: &RenderFeature3dView<'_>,
        light_mask: Option<nara_render_3d::ProjectedLightMask>,
    ) -> Result<(), WgpuRenderError> {
        let uniform = ViewUniform::new(view, view.raster_relative_world_to_clip, light_mask);
        let upload = gpu.upload_buffer(
            "nara_foliage3d_color_view",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&uniform),
        )?;
        for slot in &self.slots[draws] {
            gpu.encoder().copy_buffer_to_buffer(
                &upload,
                0,
                &slot.parameters,
                0,
                size_of::<ViewUniform>() as u64,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_draw(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        index: usize,
        [heights, splats]: [&Arc<Heightfield3dAsset>; 2],
        terrain_material: Option<&TerrainMaterialInfo>,
        needs_coverage: bool,
        motion: (MotionGroupKey, usize, wgpu::BindGroup),
        uniform: &FoliageUniform,
        (upload, offset): (&wgpu::Buffer, u64),
    ) -> Result<(), WgpuRenderError> {
        let capacity = uniform.blade[3] as u32;
        if capacity == 0 {
            return Err(WgpuRenderError::Capacity("nara_foliage3d_blades"));
        }
        let height_key = self.cache_heightfield(gpu, heights)?;
        let splat_key = self.cache_heightfield(gpu, splats)?;
        let keys = [height_key, splat_key];
        let terrain_splat_key = match terrain_material
            .and_then(|mat| mat.material_splat.as_ref().map(|splat| (mat.entity, splat)))
        {
            Some((entity, splat)) => self.cache_indexed_terrain_splat(gpu, entity, splat)?,
            None => TerrainSplatKey::Heightfield(height_key),
        };
        let cache_key = (keys, terrain_splat_key);

        let workgroups = uniform.workgroups();
        let limits = Self::blade_limit(gpu.device());
        let capacity = blade_capacity_tier(capacity, limits.blades);
        let side = limits.square_side();
        let max_workgroups = (side * side).div_ceil(CULL_LANES);
        if workgroups > max_workgroups {
            return Err(WgpuRenderError::Capacity("nara_foliage3d_scan"));
        }
        if self
            .scratch
            .as_ref()
            .is_none_or(|scratch| scratch.workgroups < workgroups)
        {
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_foliage3d_scan"),
                size: u64::from(max_workgroups) * GROUP_SCAN_SIZE,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            });
            self.scratch = Some(CullScratch {
                workgroups: max_workgroups,
                bindings: bind_buffers(
                    gpu.device(),
                    "nara_foliage3d_scan",
                    &self.scratch_layout,
                    [&buffer],
                ),
            });
        }
        if index == self.slots.len() {
            self.slots.push(Slot::new(
                gpu,
                &self.render_layout,
                capacity,
                self.submission,
            )?);
        }
        let slot = &mut self.slots[index];
        slot.needs_coverage = needs_coverage;
        slot.motion = Some(motion);
        slot.resize_if_needed(gpu, &self.render_layout, capacity, self.submission)?;
        gpu.encoder().copy_buffer_to_buffer(
            upload,
            offset,
            &slot.parameters,
            0,
            size_of::<FoliageUniform>() as u64,
        );
        if slot
            .cull
            .as_ref()
            .is_some_and(|(cached, _)| *cached != cache_key)
        {
            slot.cull = None;
        }
        let terrain_splat_buffer = match terrain_splat_key {
            TerrainSplatKey::Heightfield(key) => &self.fields[&key].splats,
            TerrainSplatKey::Indexed(entity, _) => &self.indexed_splats[&entity].buffer,
        };
        let (_, bindings) = slot.cull.get_or_insert_with(|| {
            (
                cache_key,
                bind_buffers(
                    gpu.device(),
                    "nara_foliage3d_cull",
                    &self.compute_layout,
                    [
                        &slot.parameters,
                        &self.fields[&height_key].heights,
                        &self.fields[&splat_key].splats,
                        slot.blades.buffer().expect("allocated blade slot"),
                        &slot.indirect,
                        terrain_splat_buffer,
                    ],
                ),
            )
        });
        let scratch = self.scratch.as_ref().expect("cull scan buffer is resident");
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_foliage3d_cull"),
            timestamp_writes: None,
        });
        pass.set_bind_group(0, &*bindings, &[]);
        pass.set_bind_group(1, &scratch.bindings, &[]);
        for ((pipeline, [x, y, z]), label) in self
            .compute
            .iter()
            .zip([
                [workgroups, 1, 1],
                dispatch::dispatch_workgroups_1d(1, FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE),
                [workgroups, 1, 1],
            ])
            .zip([
                "world.foliage.cull",
                "world.foliage.scan",
                "world.foliage.emit",
            ])
        {
            pass.insert_debug_marker(label);
            pass.set_pipeline(pipeline);
            pass.dispatch_workgroups(x, y, z);
        }
        Ok(())
    }

    pub(super) fn slot_coverage_flags(&self, draws: Range<usize>) -> (bool, bool) {
        let mut any_plain = false;
        let mut any_coverage = false;
        for slot in &self.slots[draws] {
            if slot.needs_coverage {
                any_coverage = true;
            } else {
                any_plain = true;
            }
        }
        (any_plain, any_coverage)
    }

    pub(super) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: &RenderFeature3dView<'_>,
        scene_lighting: Option<&wgpu::BindGroupLayout>,
        shadow: bool,
        coverage_discard: bool,
    ) -> wgpu::RenderPipeline {
        let format = scene_lighting.map(|_| view.color_format);
        let depth_coverage = format.is_none() && coverage_discard;
        let layout = if let Some(scene_lighting) = scene_lighting {
            self.pipeline_layout.get_or_insert_with(|| {
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("nara_foliage3d_draw"),
                    bind_group_layouts: &[
                        Some(&self.render_layout),
                        Some(&self.lighting.layout),
                        Some(&self.motion_layout),
                        Some(scene_lighting),
                    ],
                    immediate_size: 0,
                })
            })
        } else {
            &self.depth_layout
        };
        self.pipelines
            .entry((format, view.sample_count, shadow, depth_coverage))
            .or_insert_with(|| {
                let targets = format.map(|format| wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                });
                let fragment = if format.is_some() {
                    Some(wgpu::FragmentState {
                        module: &self.render_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: std::slice::from_ref(&targets),
                    })
                } else if depth_coverage {
                    Some(wgpu::FragmentState {
                        module: &self.render_shader,
                        entry_point: Some("fs_depth_coverage"),
                        compilation_options: Default::default(),
                        targets: &[],
                    })
                } else {
                    None
                };
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(if depth_coverage {
                            "nara_foliage3d_depth_coverage"
                        } else {
                            "nara_foliage3d"
                        }),
                        layout: Some(layout),
                        vertex: wgpu::VertexState {
                            module: &self.render_shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleStrip,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            depth_write_enabled: Some(true),
                            bias: if shadow {
                                wgpu::DepthBiasState {
                                    constant: -2,
                                    slope_scale: -1.5,
                                    clamp: 0.0,
                                }
                            } else {
                                Default::default()
                            },
                            stencil: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment,
                        multiview_mask: None,
                        cache: self.pipeline_cache.as_ref(),
                    },
                )
            })
            .clone()
    }

    pub(super) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        draws: Range<usize>,
        plain_pipeline: Option<&wgpu::RenderPipeline>,
        coverage_pipeline: Option<&wgpu::RenderPipeline>,
    ) {
        // Color passes provide only `plain_pipeline` (handles both plain and multi-species).
        // Depth/Shadow passes bind plain or coverage-discard pipelines per slot without redundant switches.
        // Group 2 binds each slot's exact trail texture and interactor buffer (live-only vs CPU fallback).
        let mut active_coverage: Option<bool> = None;
        let mut active_motion: Option<(MotionGroupKey, usize)> = None;
        for slot in &self.slots[draws] {
            let use_coverage = coverage_pipeline.is_some() && slot.needs_coverage;
            if active_coverage != Some(use_coverage) {
                let pipeline = if use_coverage {
                    coverage_pipeline.expect("coverage pipeline prepared")
                } else {
                    plain_pipeline.expect("plain pipeline prepared")
                };
                pass.set_pipeline(pipeline);
                active_coverage = Some(use_coverage);
            }
            let (motion_key, motion_parity, motion_group) = slot
                .motion
                .as_ref()
                .expect("prepared foliage slot has motion binding");
            if active_motion != Some((*motion_key, *motion_parity)) {
                pass.set_bind_group(2, motion_group, &[]);
                active_motion = Some((*motion_key, *motion_parity));
            }
            pass.set_bind_group(0, &slot.render, &[]);
            pass.draw_indirect(&slot.indirect, 0);
        }
    }
}

fn shader(device: &wgpu::Device, label: &str, source: &'static str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

fn bind_buffers<const N: usize>(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffers: [&wgpu::Buffer; N],
) -> wgpu::BindGroup {
    let entries: [_; N] = std::array::from_fn(|index| wgpu::BindGroupEntry {
        binding: index as u32,
        resource: buffers[index].as_entire_binding(),
    });
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &entries,
        },
    )
}

#[cfg(test)]
#[test]
fn interactor_margin_matches_unified_clump_height_bound_and_zero_scale_gate() {
    let mut uniform = FoliageUniform::zeroed();
    uniform.blade = [0.07, 0.38, 1.0, 1024.0];
    uniform.wind = [1.0, 0.0, 0.30, 0.42];
    uniform.species_params[0] = [1.0, 1.0, 1.0, 0.0];
    uniform.species_colors[0] = [1.0, 1.0, 1.0, 1.0];

    // Clump disabled when clump_scale == 0 (clump_step == 0).
    uniform.clump_params = [0.0, 0.0, 0.8, 0.0];
    let base_margin = uniform.interactor_margin();
    assert!((base_margin - (1.0 * (1.0 + 0.97) + 0.07 * 1.27)).abs() < 1.0e-5);

    // Intermediate clump_strength = 0.5 uses exact shader supremum 1 + 0.5872 * 0.5 = 1.2936.
    uniform.clump_params = [2.0, 0.5, 0.8, 0.15];
    let mid_margin = uniform.interactor_margin();
    let expected_height = 1.0_f32 * 1.2936;
    let expected_lean = 0.55_f32 * 0.5 * 0.8;
    let expected_bend = (0.30_f32 + 0.31 + expected_lean).max(0.97);
    let expected_margin = expected_height * (1.0 + expected_bend) + 0.07 * 1.27;
    assert!((mid_margin - expected_margin).abs() < 1.0e-5);
}

#[cfg(test)]
#[path = "../../../tests/unit/foliage_grid.rs"]
mod grid_tests;

#[cfg(test)]
#[path = "../../../tests/unit/foliage_controls.rs"]
mod control_tests;
