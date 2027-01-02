use super::*;
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::foliage::feature) struct FoliageUniform {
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
    edge_steps: [f32; 4],
    edge_half: [f32; 4],
    edge_camera: [f32; 4],
    morph_bands: [f32; 4],
    rings: [[f32; 4]; MAX_RINGS],
    limits: [f32; 4],
    pub(super) blade: [f32; 4],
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
    previous_clip: [[f32; 4]; 4],
    previous_clip_to_view_depth: [f32; 4],
    previous_globals: nara_render_data::GlobalShaderParams,
    previous_wind: [f32; 4],
    jitter: [f32; 4],
    style_params: [f32; 4],
    previous_forward: [f32; 4],
    accumulation: FoliageAccumulationUniform,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::foliage::feature) struct FoliageAccumulationUniform {
    cascades: [[f32; 4]; 3],
    snow: [f32; 4],
    litter: [f32; 4],
    frost: [f32; 4],
    wet: [f32; 4],
    scales: [f32; 4],
}

impl FoliageAccumulationUniform {
    fn new(
        metadata: Option<&nara_render_3d::WorldAccumulationFieldMetadata>,
        settings: nara_render_data_3d::SurfaceAccumulation3d,
        overrides: nara_render_data_3d::SurfaceAccumulationOverrides3d,
        origin: [f64; 3],
    ) -> Self {
        let Some(metadata) = metadata else {
            return Self::zeroed();
        };
        let color =
            |color: nara_core::LinearRgb| color.to_vec3().map(|v| finite(v, 0.0).clamp(0.0, 1.0));
        Self {
            cascades: metadata
                .cascades
                .map(|bounds| bounds.camera_relative_uv_params(origin)),
            snow: color(settings.snow_albedo)
                .extend(finite(settings.snow_roughness, 0.78).clamp(0.045, 1.0))
                .to_array(),
            litter: color(settings.litter_color).extend(0.0).to_array(),
            frost: color(settings.frost_tint).extend(0.0).to_array(),
            wet: [
                finite(settings.wet_darkening, 0.3).clamp(0.0, 1.0),
                finite(settings.wet_roughness_scale, 0.36).clamp(0.045, 1.0),
                metadata.cascade_count as f32,
                0.0,
            ],
            scales: [
                overrides.snow_scale,
                overrides.wetness_scale,
                overrides.litter_scale,
                overrides.frost_scale,
            ]
            .map(|v| finite(v, 1.0).clamp(0.0, 16.0)),
        }
    }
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
    assert!(size_of::<FoliageAccumulationUniform>() == 128);
    assert!(std::mem::offset_of!(FoliageUniform, controls).is_multiple_of(16));
    assert!(size_of::<FoliageUniform>() == 2320);
    assert!(size_of::<FoliageUniform>().is_multiple_of(16));
};

// Geometry must match across passes. Only density needs a nonempty fade interval
// inside the current pass's culling range, which may end before the first morph.
fn lod_distances(settings: &crate::FoliageSettings3d, distance: f32) -> (f32, f32) {
    let requested = settings.lod_distance;
    let geometry = if requested.is_finite() && requested >= 0. {
        requested
    } else {
        crate::foliage::view_distance(settings) * 0.35
    };
    (geometry, geometry.min(distance * 0.99))
}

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
    pub(in crate::foliage::feature) fn new(
        surface: &Surface<FoliageField3d>,
        clipmap: Option<&TerrainClipmap>,
        view: &RenderFeature3dView<'_>,
        (distance, elapsed, is_shadow): (f32, f64, bool),
        (
            limits,
            wind_field,
            light_mask,
            trail_binding,
            accum_metadata,
            accum_settings,
            accum_overrides,
        ): (
            FoliageLimits,
            &nara_render_3d::WindField3d,
            Option<nara_render_3d::ProjectedLightMask>,
            &TrailSampleBinding,
            Option<&nara_render_3d::WorldAccumulationFieldMetadata>,
            nara_render_data_3d::SurfaceAccumulation3d,
            nara_render_data_3d::SurfaceAccumulationOverrides3d,
        ),
    ) -> Option<Self> {
        let field = &surface.component;
        let splats = &field.heightfield;
        let terrain = clipmap.map_or(splats, |clipmap| &clipmap.heightfield);
        // Keep the same cell lattice across the main, reflection and shadow passes.
        if limits.blades == 0 {
            return None;
        }
        let (geometry_lod, density_fade) = lod_distances(&field.settings, distance);
        let spacing = effective_spacing(&field.settings, distance, limits);
        let camera = view.raster_origin();
        let coords = crate::coordinates::WorldCoordResolver::new(
            view.temporal.world_origin_offset,
            surface.origin_exempt,
        );
        let mut world_camera = camera.as_dvec3();
        for i in 0..3 {
            world_camera[i] += coords.offset[i];
        }
        let transform = surface.world_from_local;
        let size = terrain.size();

        // Project onto the plane perpendicular to local Y, including on tilted terrain.
        let up = Vec3::from(transform.matrix3.y_axis).try_normalize()?;
        let axis = if up.x.abs() < 0.9 { Vec3::X } else { Vec3::Z };
        let x = (axis - up * axis.dot(up)).normalize();
        let axes = [x, x.cross(up)];
        let origin = Vec3::from(transform.translation);
        let eye_from_field = camera.as_dvec3() - origin.as_dvec3();
        let padding = super::super::blade_reach(&field.settings) + 2.0 * spacing;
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
        // Blades stay in the current camera basis (honoring `surface.origin_exempt`).
        // Evaluate previous wind at the exact same `f64` `world_camera` origin so
        // `blade.position_from_eye.xz` indexes the previous wind field directly with
        // zero shift and stays immune to `OriginExempt3d` mismatch and origin rebases.
        let delta = view.temporal.delta_seconds;
        let previous_globals = if field.settings.use_world_wind {
            wind_field.previous_globals(delta, world_camera.to_array())
        } else {
            Default::default()
        };
        let origin_delta = camera - view.temporal.prev_origin;
        let orthographic = view.eye.w == 0.0;
        let previous_clip_to_view_depth = if orthographic {
            view.temporal
                .prev_relative_world_to_clip
                .inverse()
                .transpose()
                * view.temporal.prev_forward.extend(0.0)
        } else {
            Vec4::ZERO
        };
        let previous_phase =
            f64::from(finite(field.settings.wind_speed, 1.8)) * (elapsed - f64::from(delta));
        let minimum_height = finite(field.settings.blade_height_min, 0.38).clamp(0.01, 64.0);

        let [row_x, row_y, row_z, row_w] = view
            .raster_relative_world_to_clip
            .transpose()
            .to_cols_array_2d()
            .map(Vec4::from_array);
        let prior = view
            .plan
            .sampling
            .previous
            .map_or(view.viewport, |p| p.resolution.render_rect);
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
        let eye = surface.local_eye(camera);
        let pad = clipmap.map_or(0, |tile| tile.pad);
        let (resolution, ring_count, rings) =
            clipmap.map_or((0, 0, [[0.0; 4]; MAX_RINGS]), |clipmap| {
                (
                    clipmap.resolution,
                    clipmap.rings as u32,
                    ring_transforms(terrain, eye, clipmap.rings),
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
            camera_spacing: origin_delta.extend(spacing).to_array(),
            grid_offsets: [x.from_eye, z.from_eye, x.from_field, z.from_field],
            // The low bits identify the absolute world cell for the shader's wrapping hash.
            // Lane 2 records whether the view projection is orthographic for velocity behind-camera checks.
            // Lane 3 bit 0 disables edge-on view-space tilt in CSM shadow passes.
            cell_origin: [
                x.first as u32,
                z.first as u32,
                u32::from(orthographic),
                u32::from(is_shadow),
            ],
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
                if pad == 0 {
                    terrain.height_scale()
                } else {
                    1.0
                },
                (f64::from(finite(field.settings.min_elevation, 0.35)) - world_camera.y) as f32,
            ],
            splat_grid: [
                splats.columns() as f32,
                splats.rows() as f32,
                splats.size().x,
                splats.size().y,
            ],
            clipmap: [
                resolution,
                ring_count,
                pad,
                clipmap.map_or(0, |tile| tile.holes),
            ],
            edge_steps: clipmap.map_or([0.; 4], |tile| tile.steps),
            edge_half: clipmap.map_or([0.; 4], |tile| tile.half_grids),
            edge_camera: [
                ((eye[0] / f64::from(size.x) + 0.5) * (terrain.columns() - 1) as f64) as f32,
                ((eye[2] / f64::from(size.y) + 0.5) * (terrain.rows() - 1) as f64) as f32,
                geometry_lod,
                0.,
            ],
            // Matches the snap blend and height morph bands in world3d::terrain.
            morph_bands: [0.50, 0.72, 0.75, 1.0],
            rings,
            limits: [
                finite(field.settings.max_slope_cos, 0.78).clamp(0.0, 1.0),
                finite(field.settings.splat_threshold, 0.25).clamp(0.0, 1.0),
                distance,
                density_fade,
            ],
            blade: [
                finite(field.settings.blade_width, 0.085).clamp(0.002, 16.0),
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
            previous_clip: crate::gpu::rebase_previous_raster_clip(
                view.prev_raster_relative_world_to_clip,
                camera,
                view.temporal.prev_origin,
            )
            .to_cols_array_2d(),
            previous_clip_to_view_depth: previous_clip_to_view_depth.to_array(),
            previous_globals,
            previous_wind: [
                (previous_phase - spatial_phase(direction)).rem_euclid(std::f64::consts::TAU)
                    as f32,
                (previous_phase * 0.61 - spatial_phase(gust_direction))
                    .rem_euclid(std::f64::consts::TAU) as f32,
                0.0,
                0.0,
            ],
            jitter: [
                view.jitter_pixels.x * pixel_x,
                -view.jitter_pixels.y * pixel_y,
                view.previous_jitter_pixels.x * (2.0 / prior.physical_width as f32),
                -view.previous_jitter_pixels.y * (2.0 / prior.physical_height as f32),
            ],
            style_params: [
                finite(field.settings.blade_arch, 0.45).clamp(0.0, 1.0),
                finite(field.settings.view_tilt, 0.45).clamp(0.0, 1.0),
                finite(field.settings.width_compensation, 0.85).clamp(0.0, 1.0),
                finite(field.settings.wind_wave_sheen, 0.40).clamp(0.0, 1.0),
            ],
            previous_forward: view.temporal.prev_forward.extend(0.0).to_array(),
            // Preserve the exact f64 terrain tile anchor residual (SpatialAffineOverride &
            // floating-origin rebases) so foliage accumulation UVs match `terrain.wesl` exactly.
            accumulation: FoliageAccumulationUniform::new(
                accum_metadata,
                accum_settings,
                accum_overrides,
                accumulation_camera_origin(
                    world_camera.to_array(),
                    clipmap.map(|t| t.anchor),
                    eye_from_field.to_array(),
                ),
            ),
            colors: [
                field.settings.root_color,
                field.settings.tip_color,
                field.settings.dry_tip_color,
                field.settings.subsurface_color,
            ]
            .map(|color| rgb(color).extend(0.0).to_array()),
        })
    }

    pub(in crate::foliage::feature) fn set_interactor_count(&mut self, count: u32) {
        self.controls.interactor_count = count;
    }

    pub(in crate::foliage::feature) fn has_non_grass_species(&self) -> bool {
        self.clump_cell_origin[2] != 0 && self.controls.pixel_card_mode == 0
    }

    pub(super) fn workgroups(&self) -> u32 {
        dispatch::dispatch_workgroups_1d(
            1u32 << (self.cells[2] + self.cells[3]),
            FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE,
        )[0]
    }
}

fn accumulation_camera_origin(
    world_camera: [f64; 3],
    terrain_anchor: Option<[f64; 3]>,
    eye_from_field: [f64; 3],
) -> [f64; 3] {
    match terrain_anchor {
        Some(anchor) => [
            anchor[0] + eye_from_field[0],
            anchor[1] + eye_from_field[1],
            anchor[2] + eye_from_field[2],
        ],
        None => world_camera,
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

#[cfg(test)]
#[test]
fn interactor_margin_matches_unified_clump_height_bound_and_zero_scale_gate() {
    let mut settings = crate::FoliageSettings3d {
        blade_height_max: 1.,
        blade_width: 0.07,
        wind_strength: 0.30,
        clump_lean_coherence: 0.8,
        clump_scale: 0.,
        clump_strength: 0.5,
        width_compensation: 0.0,
        ..Default::default()
    };
    let base_margin = foliage_envelope(&settings).reach(&settings, 0.97);
    assert!((base_margin - (1.0 * (1.0 + 0.97) + 0.07 * 1.27)).abs() < 1.0e-5);

    // Intermediate clump_strength = 0.5 uses exact shader supremum 1 + 0.5872 * 0.5 = 1.2936,
    // and width_compensation = 0.85 expands max_width_mul to 1 + 1.25 * 0.85 = 2.0625.
    settings.clump_scale = 2.;
    settings.width_compensation = 0.85;
    let mid_margin = foliage_envelope(&settings).reach(&settings, 0.97);
    let expected_height = 1.0_f32 * 1.2936;
    let expected_lean = 0.55_f32 * 0.5 * 0.8;
    let expected_bend = (0.30_f32 + 0.31 + expected_lean).max(0.97);
    let expected_margin = expected_height * (1.0 + expected_bend) + 0.07 * 2.0625 * 1.27;
    assert!((mid_margin - expected_margin).abs() < 1.0e-5);
}

#[cfg(test)]
#[test]
fn linked_terrain_accumulation_uv_matches_terrain_anchor_across_rebases_and_origin_exempt() {
    use nara_render_3d::WorldFieldBounds3d;

    let bounds = WorldFieldBounds3d {
        min_xz: [16320.0, -4160.0],
        extent_xz: [128.0, 128.0],
        height_origin_y: 0.0,
    };
    // High-precision tile anchor (e.g. from SpatialAffineOverride) where f32 loses sub-mm bits.
    let anchor = [16384.123456789_f64, 17.125, -4096.123456789];
    let local_xz = Vec2::new(12.5, -7.25);

    // Reference terrain UV computed directly from `geometry.anchor`.
    let terrain_params = bounds.camera_relative_uv_params(anchor);
    let terrain_uv = Vec2::new(
        (local_xz.x - terrain_params[0]) * terrain_params[2],
        (local_xz.y - terrain_params[1]) * terrain_params[3],
    );

    // Check both normal floating-origin rebase and OriginExempt (offset = [0; 3] for tile).
    for (world_origin_offset, origin_exempt) in [
        ([0.0_f64; 3], false),
        ([16384.0, 0.0, -4096.0], false),
        ([100_000.0, 0.0, -50_000.0], true),
    ] {
        let effective_offset = if origin_exempt {
            [0.0; 3]
        } else {
            world_origin_offset
        };
        let raster_origin_tile = Vec3::new(
            (anchor[0] - effective_offset[0]) as f32,
            (anchor[1] - effective_offset[1]) as f32,
            (anchor[2] - effective_offset[2]) as f32,
        );
        let camera = raster_origin_tile + Vec3::new(3.25, 4.0, -2.75);
        let world_camera = [
            f64::from(camera.x) + effective_offset[0],
            f64::from(camera.y) + effective_offset[1],
            f64::from(camera.z) + effective_offset[2],
        ];
        let eye_from_field = [
            f64::from(camera.x) - f64::from(raster_origin_tile.x),
            f64::from(camera.y) - f64::from(raster_origin_tile.y),
            f64::from(camera.z) - f64::from(raster_origin_tile.z),
        ];
        let accum_origin = accumulation_camera_origin(world_camera, Some(anchor), eye_from_field);
        let foliage_params = bounds.camera_relative_uv_params(accum_origin);
        let root_xz = Vec2::new(
            local_xz.x + raster_origin_tile.x - camera.x,
            local_xz.y + raster_origin_tile.z - camera.z,
        );
        let foliage_uv = Vec2::new(
            (root_xz.x - foliage_params[0]) * foliage_params[2],
            (root_xz.y - foliage_params[1]) * foliage_params[3],
        );
        assert!(
            (foliage_uv - terrain_uv).length() < 1.0e-5,
            "offset={world_origin_offset:?} exempt={origin_exempt}: foliage_uv={foliage_uv:?} vs terrain_uv={terrain_uv:?}"
        );
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/foliage_grid.rs"]
mod grid_tests;

#[cfg(test)]
#[path = "../../../../tests/unit/foliage_controls.rs"]
mod control_tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../../tests/integration/foliage_craft_gpu/indirect.rs"]
mod indirect;
