use super::*;

impl TerrainUniform {
    pub(super) fn build(
        view: &RenderFeature3dView<'_>,
        view_uniform: ViewUniform,
        surface: &crate::gpu::Surface<Arc<Terrain3d>>,
        tiles: &VisibleTiles,
        texture_masks: [u32; MAX_LAYERS],
        geometry: &apron::TileGeometry,
        accumulation: AccumulationUniform,
    ) -> Self {
        let terrain = &surface.component;
        let field = &terrain.heightfield;
        let resolution = ring_resolution(terrain.settings.ring_grid_resolution);
        let count = tiles.count;
        let layers = terrain.material_layers();
        let material_grid = terrain
            .settings
            .material_splat
            .as_ref()
            .map_or([0; 2], |splat| [splat.columns, splat.rows]);
        let fallback_layer = TerrainLayer3d::default();
        let slope = terrain
            .settings
            .slope_layer
            .filter(|&layer| usize::from(layer) < layers.len())
            .map_or(-1.0, f32::from);
        let start = terrain.settings.slope_start;
        let end = terrain.settings.slope_end;
        let world_from_local = Mat4::from(surface.world_from_local);
        let absolute = geometry.anchor;
        // Shader UVs scale local coordinates; express anchor in local units for scaled tiles.
        let axis_scales = [
            f64::from(surface.world_from_local.matrix3.x_axis.length()),
            f64::from(surface.world_from_local.matrix3.y_axis.length()),
            f64::from(surface.world_from_local.matrix3.z_axis.length()),
        ];
        let phase_anchor = std::array::from_fn(|i| {
            if axis_scales[i].is_finite() && axis_scales[i] > 1e-6 {
                absolute[i] / axis_scales[i]
            } else {
                absolute[i]
            }
        });
        let eye = surface.local_eye(view.raster_origin());
        let edge_camera = [
            ((eye[0] / f64::from(field.size().x) + 0.5) * f64::from((field.columns() - 1) as u32))
                as f32,
            ((eye[2] / f64::from(field.size().y) + 0.5) * f64::from((field.rows() - 1) as u32))
                as f32,
            0.0,
            0.0,
        ];
        let config = &terrain.settings;
        let macro_scale = finite(config.macro_uv_scale, 0.01).max(0.0);
        let start_steep = finite(config.steep_triplanar_start, 1.).clamp(0., 1.);
        let padded = geometry.has_apron;
        let mut relative = world_from_local;
        relative.w_axis -= view.raster_origin().extend(0.0);
        Self {
            view: view_uniform,
            world_from_local: relative.to_cols_array_2d(),
            clip_from_local: (view.raster_relative_world_to_clip * relative).to_cols_array_2d(),
            normal_from_local: padded_mat3(
                Mat3::from(surface.local_from_world.matrix3).transpose(),
            ),
            grid: [
                field.columns() as u32,
                field.rows() as u32,
                resolution,
                count as u32,
            ],
            terrain: [
                field.size().x,
                field.size().y,
                if padded { 1. } else { field.height_scale() },
                terrain.settings.skirt_depth,
            ],
            slope: [
                slope,
                start,
                end,
                f32::from(field.splat_weights().is_some()),
            ],
            projection: [
                start_steep,
                finite(config.steep_triplanar_end, 1.).clamp(start_steep, 1.),
                macro_scale,
                finite(config.macro_blend_strength, 0.).clamp(0., 1.),
            ],
            macro_phase: phase(
                phase_anchor,
                macro_scale,
                finite(config.far_shadow_max_distance, 0.).max(0.),
            ),
            cutout: bytemuck::cast(geometry.coverage),
            edge_steps: geometry.steps,
            edge_half: geometry.half_grids,
            edge_camera,
            rings: tiles.transforms,
            layers: std::array::from_fn(|i| {
                LayerUniform::new(layers.get(i).unwrap_or(&fallback_layer), phase_anchor)
            }),
            texture_masks: std::array::from_fn(|i| texture_masks[i * 4..][..4].try_into().unwrap()),
            material_grid: [
                material_grid[0],
                material_grid[1],
                layers.len().max(1) as u32,
                config.far_shadow_steps.min(64),
            ],
            blend: [
                terrain.settings.height_blend_sharpness,
                f32::from(padded),
                geometry.coverage[1] as f32,
                accumulation.shading as f32,
            ],
            accumulation: accumulation.packed,
        }
    }
}

fn phase(anchor: [f64; 3], scale: f32, w: f32) -> [f32; 4] {
    let [x, y, z] = anchor.map(|p| (p * f64::from(scale)).rem_euclid(1.) as f32);
    [x, y, z, w]
}

impl LayerUniform {
    fn new(layer: &TerrainLayer3d, anchor: [f64; 3]) -> Self {
        let scale = finite(layer.uv_scale, 1.0).max(0.0);
        Self {
            color_roughness: rgb(layer.base_color)
                .extend(finite(layer.roughness, 0.85).clamp(0.045, 1.0))
                .to_array(),
            params: [
                finite(layer.metallic, 0.0).clamp(0.0, 1.0),
                scale,
                finite(layer.triplanar_blend_sharpness, 4.0).clamp(1.0, 16.0),
                finite(layer.triplanar_slope_threshold, 0.35).clamp(0.0, 1.0),
            ],
            receptivity_bias: [
                finite(layer.snow_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.wetness_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.litter_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.height_blend_bias, 0.0).clamp(-1.0, 1.0),
            ],
            phase_cliff: phase(
                anchor,
                scale,
                finite(layer.triplanar_cliff_weight, 1.0).clamp(0.0, 1.0),
            ),
        }
    }
}

// CPU inputs travel together until the final uniform is assembled. The camera
// selector remains valid even when the accumulation texture is unavailable.
pub(super) struct AccumulationUniform {
    packed: PackedAccumulation,
    shading: u32,
}

impl AccumulationUniform {
    pub(super) fn new(
        metadata: Option<&WorldAccumulationFieldMetadata>,
        settings: SurfaceAccumulation3d,
        overrides: TerrainOverrides,
        origin: [f64; 3],
    ) -> Self {
        Self {
            packed: PackedAccumulation::new(metadata, settings, overrides.accumulation, origin),
            shading: overrides.shading,
        }
    }
}

impl PackedAccumulation {
    pub(super) fn new(
        metadata: Option<&WorldAccumulationFieldMetadata>,
        settings: SurfaceAccumulation3d,
        overrides: SurfaceAccumulationOverrides3d,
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

#[test]
fn absolute_phases_match_across_cliff_tiles_and_rebases() {
    let a = [-4096.03125, 12345.0123456, 16384.0123456];
    let delta = [128., -7., 128.];
    let b = std::array::from_fn(|i| a[i] + delta[i]);
    for scale in [0.29, 0.01, 0.17125] {
        let left = phase(a, scale, 0.);
        let right = phase(b, scale, 0.);
        for i in 0..3 {
            assert_eq!(left[i], (a[i] * f64::from(scale)).rem_euclid(1.) as f32);
            let difference = f64::from(right[i]) - f64::from(left[i]) - delta[i] * f64::from(scale);
            assert!((difference - difference.round()).abs() < 1e-7);
        }
    }
}
