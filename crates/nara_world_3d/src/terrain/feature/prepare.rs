use super::*;

fn terrain_pixels_per_local_unit(
    view: &RenderFeature3dView<'_>,
    surface: &crate::gpu::Surface<Arc<Terrain3d>>,
) -> f32 {
    let clip = view
        .view
        .mapping_3d()
        .and_then(nara_render_3d::CameraGeometry3d::new)
        .map_or(view.raster_relative_world_to_clip, |camera| {
            camera.relative_clip(view.raster_origin())
        });
    let row0 = clip.row(0);
    let row1 = clip.row(1);
    let row3 = clip.row(3);
    let sx = Vec3::new(row0.x, row0.y, row0.z).length();
    let sy = Vec3::new(row1.x, row1.y, row1.z).length();
    let display = view.plan.resolution.display_rect;
    let demand = if view.temporal_mip_bias() < 0.0 {
        2.0
    } else {
        1.0
    };
    let vp_w = display.physical_width as f32 * demand;
    let vp_h = display.physical_height as f32 * demand;
    let scale_px = (0.5 * vp_w * sx).max(0.5 * vp_h * sy);
    if !scale_px.is_finite() || scale_px <= 0.0 {
        return f32::INFINITY;
    }
    let world_scale = surface
        .world_from_local
        .matrix3
        .x_axis
        .length()
        .max(surface.world_from_local.matrix3.y_axis.length())
        .max(surface.world_from_local.matrix3.z_axis.length());
    let world_scale = if world_scale.is_finite() && world_scale > 1e-4 {
        world_scale
    } else {
        1.0
    };
    let is_perspective = Vec3::new(row3.x, row3.y, row3.z).length() > 1e-5;
    let w_eff = if let Some(bounds) = terrain_bounds(surface) {
        let eye = surface.local_eye(view.raster_origin());
        let local_eye = Vec3::new(eye[0] as f32, eye[1] as f32, eye[2] as f32);
        let nearest_local = local_eye.clamp(bounds.min(), bounds.max());
        let nearest_world_rel =
            surface.world_from_local.transform_point3(nearest_local) - view.raster_origin();
        let p_clip = clip * nearest_world_rel.extend(1.0);
        if is_perspective {
            nearest_world_rel.length().max(p_clip.w).max(1e-4)
        } else {
            p_clip.w.abs().max(1e-4)
        }
    } else if is_perspective {
        return f32::INFINITY;
    } else {
        row3.w.abs().max(1e-4)
    };
    (scale_px / w_eff) * world_scale
}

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
    let physical = board
        .get::<crate::surface_accumulation::AccumulationDomain>()
        .map_or(metadata, |value| &value.0);
    Ok((Some(field), Some(physical)))
}

impl TerrainFeature3d {
    pub(super) fn draw_surface(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.draws.is_empty() {
            pass.insert_debug_marker("world.terrain");
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                draw.record(pass);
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
        color_pass: bool,
        shading: u32,
    ) -> Result<(), WgpuRenderError> {
        self.clear_draws();
        self.bytes.clear();
        let Some(mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let views = self.views.get_mut().unwrap_or_else(PoisonError::into_inner);
        let surfaces = views.entry(view.view.id).or_default().tiles.get(
            &self.extraction.surfaces,
            mask,
            view.raster_origin(),
            view.raster_relative_world_to_clip,
        );
        if surfaces.is_empty() {
            return Ok(());
        }
        let needs_admit = self.gpu.as_ref().is_none_or(|state| {
            surfaces.iter().any(|(index, _)| {
                let surface = &self.extraction.surfaces[*index];
                if key.is_shadow() && !surface.component.settings.cast_shadows {
                    return false;
                }
                let variant = key
                    .with_lighting(color_pass)
                    .with_depth_coverage(self.geometry[&surface.entity].has_coverage());
                !state.pipeline.resident(variant)
            })
        });
        if needs_admit {
            resources::admit(gpu, key, color_pass)?;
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
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.raster_relative_world_to_clip,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        let scene_lighting = if color_pass {
            self.lighting = Some(state.lighting.prepare(gpu, view, board)?);
            Some(
                gpu.scene_lighting_layout()
                    .cloned()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "TerrainFeature3d requires the scene lighting layout",
                    ))?,
            )
        } else {
            None
        };
        let scene = elevation_field::Scene {
            tiles: &self.extraction.surfaces,
            geometry: &self.geometry,
            snapshots: &self.snapshots,
            visibility: mask,
            view: view.view.id,
            excluded_layers: OnceLock::new(),
        };
        for (index, tiles) in surfaces {
            let index = *index;
            let surface = &self.extraction.surfaces[index];
            if key.is_shadow() && !surface.component.settings.cast_shadows {
                continue;
            }
            let texture_request = color_pass.then(|| {
                (
                    &self.textures[index],
                    surface.component.as_ref(),
                    terrain_pixels_per_local_unit(view, surface),
                )
            });
            let (textures, texture_masks) = state.textures.views(gpu, texture_request)?;
            let geometry = &self.geometry[&surface.entity];
            let (elevation, elevation_uniform) = if color_pass {
                state
                    .elevation
                    .prepare(gpu, &scene, surface, view.raster_origin())?
            } else {
                (
                    state.elevation.fallback(gpu)?,
                    elevation_field::Uniform::default(),
                )
            };
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                tiles,
                texture_masks,
                geometry,
                elevation_uniform,
                AccumulationUniform::new(
                    accumulation,
                    settings,
                    self.overrides[index],
                    geometry.anchor,
                ),
                shading,
            );
            let offset = self.bytes.len().next_multiple_of(alignment);
            self.bytes.resize(offset, 0);
            self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
            let variant = key.with_depth_coverage(self.geometry[&surface.entity].has_coverage());
            self.pending.push(PendingDraw {
                pipeline: state.pipeline.pipeline_with_scene_lighting(
                    gpu.device(),
                    TERRAIN_LABEL,
                    variant,
                    scene_lighting.as_ref(),
                ),
                samples: geometry.samples(&surface.component),
                surface_index: index,
                elevation,
                uniform_offset: u32::try_from(offset)
                    .map_err(|_| WgpuRenderError::Capacity("terrain uniforms"))?,
                quadrants: tiles.quadrants,
                textures,
            });
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let uniforms = state.upload_uniforms(gpu, &self.bytes)?;
        for draw in self.pending.drain(..) {
            let (draw, _) = state.prepare_draw(
                gpu,
                &self.extraction.surfaces[draw.surface_index],
                &self.heightfield_buffers,
                draw,
                &uniforms,
                (&coverage_view, coverage_id),
            )?;
            self.draws.push(draw);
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
        let surfaces = self
            .extraction
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(index, surface)| {
                if !surface.component.settings.cast_shadows
                    || !mask.sees(surface.entity, surface.component.settings.render_layers)
                {
                    return None;
                }
                let local_eye = surface.local_eye(view.raster_origin());
                if !local_eye.into_iter().all(f64::is_finite) {
                    return None;
                }
                let tiles = visible_tiles(surface, local_eye, frustum.as_ref())?;
                Some((index, surface, tiles))
            })
            .collect::<Vec<_>>();
        if surfaces.is_empty() {
            self.local_shadow_tiles.push(draw_start..draw_start);
            return Ok(());
        }
        let needs_admit = self.gpu.as_ref().is_none_or(|state| {
            surfaces.iter().any(|(_, surface, _)| {
                let variant =
                    key.with_depth_coverage(self.geometry[&surface.entity].has_coverage());
                !state.pipeline.resident(variant)
            })
        });
        if needs_admit {
            resources::admit(gpu, key, false)?;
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
        let alignment = gpu.device().limits().min_uniform_buffer_offset_alignment as usize;
        let view_uniform = ViewUniform::new(
            view,
            view.raster_relative_world_to_clip,
            board.get::<nara_render_3d::ProjectedLightMask>().copied(),
        );
        let append_from = self.local_shadow_bytes.len();
        self.pending.clear();
        let elevation = state.elevation.fallback(gpu)?;
        for (index, surface, tiles) in surfaces {
            let (textures, texture_masks) = state.textures.views(gpu, None)?;
            let geometry = &self.geometry[&surface.entity];
            let uniform = TerrainUniform::build(
                view,
                view_uniform,
                surface,
                &tiles,
                texture_masks,
                geometry,
                elevation_field::Uniform::default(),
                AccumulationUniform::new(
                    accumulation,
                    settings,
                    self.overrides[index],
                    geometry.anchor,
                ),
                0,
            );
            let offset = self.local_shadow_bytes.len().next_multiple_of(alignment);
            self.local_shadow_bytes.resize(offset, 0);
            self.local_shadow_bytes
                .extend_from_slice(bytemuck::bytes_of(&uniform));
            let variant = key.with_depth_coverage(self.geometry[&surface.entity].has_coverage());
            self.pending.push(PendingDraw {
                pipeline: state
                    .pipeline
                    .pipeline(gpu.device(), TERRAIN_LABEL, variant),
                samples: geometry.samples(&surface.component),
                surface_index: index,
                elevation: elevation.clone(),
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
        for draw in self.pending.drain(..) {
            let (draw, key) = state.prepare_draw(
                gpu,
                &self.extraction.surfaces[draw.surface_index],
                &self.heightfield_buffers,
                draw,
                &uniforms,
                (&coverage_view, coverage_id),
            )?;
            self.local_shadow_keys.push(key);
            self.local_shadow_draws.push(draw);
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

impl TerrainGpu {
    fn prepare_draw(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        surface: &crate::gpu::Surface<Arc<Terrain3d>>,
        heightfields: &SharedHeightfieldBuffers,
        draw: PendingDraw,
        uniforms: &wgpu::Buffer,
        (coverage_view, coverage_id): (&wgpu::TextureView, Option<GpuAllocationId>),
    ) -> Result<(TerrainDraw, TerrainBindingKey), WgpuRenderError> {
        let terrain = &surface.component;
        if terrain.settings.cutouts().count() > crate::TerrainSettings3d::MAX_CUTOUTS {
            return Err(WgpuRenderError::Capacity("terrain vista cutouts"));
        }
        let grid = self.grid(
            gpu,
            ring_resolution(terrain.settings.ring_grid_resolution),
            terrain.settings.skirt_depth > 0.0,
        )?;
        let index_buffer = grid.indices.clone();
        let total_indices = grid.total_indices;
        let center_indices = grid.center_indices;
        let (heights, mut splats) =
            heightfields.terrain_samples(gpu, &terrain.heightfield, &draw.samples)?;
        if let Some(source) = &terrain.settings.material_splat {
            splats = self.material_splat(gpu, heightfields, surface.entity, terrain, source)?;
        }
        let binding_key = TerrainBindingKey {
            uniforms: uniforms.clone(),
            heights,
            splats,
            textures: draw.textures,
            elevation: draw.elevation,
            coverage: coverage_view.clone(),
            coverage_id,
        };
        let bindings = self.bind(gpu.device(), binding_key.clone());

        Ok((
            TerrainDraw {
                pipeline: draw.pipeline,
                bindings,
                uniform_offset: draw.uniform_offset,
                index: index_buffer,
                total_indices,
                center_indices,
                quadrants: draw.quadrants,
            },
            binding_key,
        ))
    }
}

impl TerrainDraw {
    pub(super) fn record(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bindings, &[self.uniform_offset]);
        pass.set_index_buffer(self.index.slice(..), wgpu::IndexFormat::Uint32);
        self.ranges(|indices, levels| pass.draw_indexed(indices, 0, levels));
    }
}
