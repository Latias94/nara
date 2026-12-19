use super::*;

fn terrain_accumulation<'a>(
    board: &'a ViewBlackboard<'_, '_>,
    mask: RenderLayers,
) -> Result<
    (
        Option<SubmissionFieldTexture<'a>>,
        Option<&'a WorldAccumulationFieldMetadata>,
    ),
    WgpuRenderError,
> {
    let Some(metadata) = board
        .get::<WorldAccumulationFieldMetadata>()
        .filter(|metadata| mask.intersects(metadata.render_layers))
    else {
        return Ok((None, None));
    };
    let Some(field) = board.submission_field(WorldFieldShared::ACCUMULATION)? else {
        return Ok((None, None));
    };
    let layers = field.texture.target.view.texture().depth_or_array_layers();
    if metadata.cascade_count > 3 || metadata.cascade_count > layers {
        return Err(WgpuRenderError::Validation(format!(
            "terrain accumulation has {} cascades for a {layers}-layer texture (maximum 3)",
            metadata.cascade_count,
        )));
    }
    Ok((Some(field), Some(metadata)))
}

impl TerrainFeature3d {
    pub(super) fn draw_surface(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.insert_debug_marker("world.terrain");
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                draw.ranges(|indices, levels| pass.draw_indexed(indices, 0, levels));
            }
        }
        Ok(())
    }

    pub(super) fn clear_gpu_caches(&mut self) {
        self.heightfield_buffers.clear();
        self.clear_draws();
        self.clear_local_shadows();
        self.gpu = None;
    }

    pub(super) fn prepare_surface(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: PipelineKey,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
        shade: bool,
    ) -> Result<(), WgpuRenderError> {
        self.clear_draws();
        self.bytes.clear();
        let Some(mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let frustum =
            SurfaceFrustum::relative(view.raster_relative_world_to_clip, view.raster_origin());
        let mut surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                if !local_eye.into_iter().all(f64::is_finite) {
                    return None;
                }
                let tiles = visible_tiles(surface, local_eye, frustum.as_ref())?;
                Some((index, surface, tiles))
            })
            .peekable();
        if surfaces.peek().is_none() {
            return Ok(());
        }
        let state = self
            .gpu
            .get_or_insert_with(|| TerrainGpu::new(gpu, self.submission));
        let (coverage, accumulation) = terrain_accumulation(board, mask.layers())?;
        let coverage_id = coverage.and_then(|field| field.texture.allocation_id);
        let coverage_view = coverage.map_or_else(
            || state.textures.fallback.clone(),
            |field| field.texture.target.view.clone(),
        );
        let settings = board
            .get::<SurfaceAccumulation3d>()
            .copied()
            .unwrap_or_default();
        let origin = gpu.frame_packet().world_origin_offset();
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.view_proj,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        for (index, surface, tiles) in surfaces {
            let (textures, texture_masks) = state
                .textures
                .views(gpu, shade.then_some(&self.textures[index]))?;
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                &tiles,
                texture_masks,
                origin,
                accumulation,
                settings,
                self.overrides[index],
            );
            let offset = self.bytes.len().next_multiple_of(alignment);
            self.bytes.resize(offset, 0);
            self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
            self.pending.push(PendingDraw {
                surface_index: index,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain uniforms"))?,
                quadrants: tiles.quadrants,
                textures,
            });
        }
        let uniforms = state.upload_uniforms(gpu, &self.bytes)?;
        let scene_lighting = if shade {
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);
            Some(
                gpu.scene_lighting_layout()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "TerrainFeature3d requires the scene lighting layout",
                    ))?,
            )
        } else {
            None
        };
        self.pipeline = Some(state.pipeline.pipeline_with_scene_lighting(
            gpu.device(),
            TERRAIN_LABEL,
            key,
            scene_lighting,
        ));
        for draw in self.pending.drain(..) {
            let surface = &self.extraction.surfaces[draw.surface_index];
            let terrain = &surface.component;
            let grid = state.grid(
                gpu,
                ring_resolution(terrain.settings.ring_grid_resolution),
                terrain.settings.skirt_depth > 0.0,
            )?;
            let index_buffer = grid.indices.clone();
            let total_indices = grid.total_indices;
            let center_indices = grid.center_indices;
            let (heights, mut splats) = self.heightfield_buffers.get(gpu, &terrain.heightfield)?;
            if let Some(source) = &terrain.settings.material_splat {
                splats = state.material_splat(gpu, surface.entity, terrain, source)?;
            }
            let bindings = state.bind(
                gpu.device(),
                TerrainBindingKey {
                    uniforms: uniforms.clone(),
                    heights,
                    splats,
                    textures: draw.textures,
                    coverage: coverage_view.clone(),
                    coverage_id,
                },
            );
            self.draws.push(TerrainDraw {
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                quadrants: draw.quadrants,
            });
        }
        gpu.record_draw_calls(self.draws.iter().map(|draw| draw.ranges(|_, _| {})).sum());
        Ok(())
    }

    pub(super) fn prepare_local_shadow_tile(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: PipelineKey,
        board: &nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let draw_start = self.local_shadow_draws.len();
        let Some(mask) = self.extraction.view_layers.get(&view.view.id) else {
            self.local_shadow_tiles.push(draw_start..draw_start);
            return Ok(());
        };
        let frustum =
            SurfaceFrustum::relative(view.raster_relative_world_to_clip, view.raster_origin());
        let mut surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !mask.sees(surface.entity, surface.component.settings.render_layers) {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                if !local_eye.into_iter().all(f64::is_finite) {
                    return None;
                }
                let tiles = visible_tiles(surface, local_eye, frustum.as_ref())?;
                Some((index, surface, tiles))
            })
            .peekable();
        if surfaces.peek().is_none() {
            self.local_shadow_tiles.push(draw_start..draw_start);
            return Ok(());
        }
        let state = self
            .gpu
            .get_or_insert_with(|| TerrainGpu::new(gpu, self.submission));
        let (coverage, accumulation) = terrain_accumulation(board, mask.layers())?;
        let coverage_id = coverage.and_then(|field| field.texture.allocation_id);
        let coverage_view = coverage.map_or_else(
            || state.textures.fallback.clone(),
            |field| field.texture.target.view.clone(),
        );
        let settings = board
            .get::<SurfaceAccumulation3d>()
            .copied()
            .unwrap_or_default();
        let origin = gpu.frame_packet().world_origin_offset();
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.view_proj,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        let append_from = self.local_shadow_bytes.len();
        self.pending.clear();
        for (index, surface, tiles) in surfaces {
            let (textures, texture_masks) = state.textures.views(gpu, None)?;
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                &tiles,
                texture_masks,
                origin,
                accumulation,
                settings,
                self.overrides[index],
            );
            let offset = self.local_shadow_bytes.len().next_multiple_of(alignment);
            self.local_shadow_bytes.resize(offset, 0);
            self.local_shadow_bytes
                .extend_from_slice(bytemuck::bytes_of(&uniform));
            self.pending.push(PendingDraw {
                surface_index: index,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain local shadow uniforms"))?,
                quadrants: tiles.quadrants,
                textures,
            });
        }
        let (uniforms, reallocated) =
            state.upload_local_shadow_uniforms(gpu, &self.local_shadow_bytes, append_from)?;
        if reallocated {
            for (draw, key) in self
                .local_shadow_draws
                .iter_mut()
                .zip(self.local_shadow_keys.iter_mut())
            {
                key.uniforms = uniforms.clone();
                draw.bindings = state.bind(gpu.device(), key.clone());
            }
        }
        self.local_shadow_pipeline =
            Some(state.pipeline.pipeline(gpu.device(), TERRAIN_LABEL, key));
        for draw in self.pending.drain(..) {
            let surface = &self.extraction.surfaces[draw.surface_index];
            let terrain = &surface.component;
            let grid = state.grid(
                gpu,
                ring_resolution(terrain.settings.ring_grid_resolution),
                terrain.settings.skirt_depth > 0.0,
            )?;
            let index_buffer = grid.indices.clone();
            let total_indices = grid.total_indices;
            let center_indices = grid.center_indices;
            let (heights, mut splats) = self.heightfield_buffers.get(gpu, &terrain.heightfield)?;
            if let Some(source) = &terrain.settings.material_splat {
                splats = state.material_splat(gpu, surface.entity, terrain, source)?;
            }
            let binding_key = TerrainBindingKey {
                uniforms: uniforms.clone(),
                heights,
                splats,
                textures: draw.textures,
                coverage: coverage_view.clone(),
                coverage_id,
            };
            let bindings = state.bind(gpu.device(), binding_key.clone());
            self.local_shadow_keys.push(binding_key);
            self.local_shadow_draws.push(TerrainDraw {
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                quadrants: draw.quadrants,
            });
        }
        let draw_end = self.local_shadow_draws.len();
        gpu.record_draw_calls(
            self.local_shadow_draws[draw_start..draw_end]
                .iter()
                .map(|draw| draw.ranges(|_, _| {}))
                .sum(),
        );
        self.local_shadow_tiles.push(draw_start..draw_end);
        Ok(())
    }
}
