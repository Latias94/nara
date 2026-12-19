use super::*;

impl TerrainUniform {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build(
        view: &RenderFeature3dView<'_>,
        view_uniform: ViewUniform,
        surface: &crate::gpu::Surface<Arc<Terrain3d>>,
        tiles: &VisibleTiles,
        texture_masks: [u32; MAX_LAYERS],
        origin: [f64; 3],
        accumulation: Option<&WorldAccumulationFieldMetadata>,
        settings: SurfaceAccumulation3d,
        overrides: SurfaceAccumulationOverrides3d,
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
        let start = finite(terrain.settings.slope_start, 0.15).clamp(0.0, 1.0);
        let end = finite(terrain.settings.slope_end, 0.45).clamp(start, 1.0);
        let world_from_local = Mat4::from(surface.world_from_local);
        let absolute = std::array::from_fn(|i| origin[i] + f64::from(world_from_local.w_axis[i]));
        let mut relative = world_from_local;
        relative.w_axis -= view.raster_origin().extend(0.0);
        Self {
            view: view_uniform,
            world_from_local: world_from_local.to_cols_array_2d(),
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
                field.height_scale(),
                finite(terrain.settings.skirt_depth, 1.0).max(0.0),
            ],
            slope: [
                slope,
                start,
                end,
                f32::from(field.splat_weights().is_some()),
            ],
            rings: tiles.transforms,
            layers: std::array::from_fn(|i| {
                LayerUniform::new(layers.get(i).unwrap_or(&fallback_layer))
            }),
            texture_masks: std::array::from_fn(|i| texture_masks[i * 4..][..4].try_into().unwrap()),
            material_grid: [
                material_grid[0],
                material_grid[1],
                layers.len().max(1) as u32,
                0,
            ],
            blend: [
                finite(terrain.settings.height_blend_sharpness, 0.0).clamp(0.0, 32.0),
                0.0,
                0.0,
                0.0,
            ],
            accumulation: accumulation.map_or_else(AccumulationUniform::zeroed, |field| {
                AccumulationUniform::new(field, settings, overrides, absolute)
            }),
        }
    }
}

impl LayerUniform {
    fn new(layer: &TerrainLayer3d) -> Self {
        Self {
            color_roughness: rgb(layer.base_color)
                .extend(finite(layer.roughness, 0.85).clamp(0.045, 1.0))
                .to_array(),
            params: [
                finite(layer.metallic, 0.0).clamp(0.0, 1.0),
                finite(layer.uv_scale, 1.0).clamp(0.0, 16_384.0),
                finite(layer.triplanar_blend_sharpness, 4.0).clamp(1.0, 16.0),
                finite(layer.triplanar_slope_threshold, 0.35).clamp(0.0, 1.0),
            ],
            receptivity_bias: [
                finite(layer.snow_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.wetness_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.litter_receptivity, 1.0).clamp(0.0, 1.0),
                finite(layer.height_blend_bias, 0.0).clamp(-1.0, 1.0),
            ],
            projection: [
                finite(layer.triplanar_cliff_weight, 1.0).clamp(0.0, 1.0),
                0.0,
                0.0,
                0.0,
            ],
        }
    }
}

impl AccumulationUniform {
    fn new(
        metadata: &WorldAccumulationFieldMetadata,
        settings: SurfaceAccumulation3d,
        overrides: SurfaceAccumulationOverrides3d,
        origin: [f64; 3],
    ) -> Self {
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
