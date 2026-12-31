use nara_core::Vec2;
use nara_render_core::{
    CapturedRenderTime, ExtractedView,
    gpu::{GpuContext, RenderPassContext, WgpuRenderError},
};

use crate::sprite_render::batching::{SpriteBatch, SpriteBatchKind};
use crate::sprite_render::surface::{CapturedSurface2d, LightingDraw2d};

use super::super::lighting::PreparedLighting;
use super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawPipelines, DrawPosition, DrawSource,
    MaterialDrawDiagnostics2d, Projection, SpriteTilePass, ViewLighting,
    canvas::{CanvasCommands, CanvasComposite},
    draw::DrawLighting,
    geometry::{BatchGeometry, FrameGeometry, TileBuffers, normal_encoding},
    meshes::MeshBuffers2d,
    multi_mesh::MultiMeshBuffers,
    pipeline::{CutoffMode, Pipelines, UniformBindings, UniformBuffer},
    promotion::{BoundMaterial, LastGoodMaterials},
    skin,
    textures::SpriteTextureCache,
    view_uniform::{VIEW_UNIFORM_BYTES, WgpuTileView, WgpuViewUniform},
};

#[derive(Default)]
pub(super) struct PreparedView {
    pub(super) draws: Vec<Draw>,
    pub(super) draw_usage: crate::sprite_render::capacity::Usage,
    pub(super) canvas_commands: CanvasCommands,
    pub(super) view_binding: Option<wgpu::BindGroup>,
    pub(super) cutoffs: Option<wgpu::Buffer>,
    pub(super) cutoff_mode: CutoffMode,
    pub(super) canvas_uniforms: Option<UniformBuffer>,
    pub(super) lighting_uniforms: Option<UniformBuffer>,
    pub(super) immediates: Option<WgpuTileView>,
}

#[path = "glyphs.rs"]
mod glyphs;

pub(super) struct NativeScene {
    glyphs: glyphs::DeviceGlyphs,
    pub(super) gi_pending: std::collections::HashMap<
        (
            nara_render_core::RenderTarget,
            nara_render_core::RenderViewId,
        ),
        crate::Gi2dViewDiagnostics,
    >,
    pub(super) gpu: GpuContext,
    pub(super) backend: wgpu::Backend,
    pub(super) frame: u64,
    pub(super) textures: SpriteTextureCache,
    pub(super) pipelines: Pipelines,
    pub(super) materials: LastGoodMaterials,
    pub(super) diagnostics: MaterialDrawDiagnostics2d,
    pub(super) tiles: TileBuffers,
    pub(super) staging: FrameGeometry,
    pub(super) cutoff_values: Vec<f32>,
    pub(super) cutoff_mode: CutoffMode,
    pub(super) cutoff_usage: crate::sprite_render::capacity::Usage,
    default_cutoff: wgpu::Buffer,
    pub(super) meshes: MeshBuffers2d,
    pub(super) palettes: skin::PaletteBuffers,
    pub(super) skinning: skin::SkinningLimits,
    pub(super) multi_meshes: MultiMeshBuffers,
    pub(super) tile_projection: Projection,
    pub(super) uniforms: UniformBindings,
    pub(super) canvas: Option<CanvasComposite>,
}

impl super::CapturedTarget2d {
    pub(super) fn stage_custom_pipelines(
        &self,
        native: &mut NativeScene,
        index: usize,
        view: &ExtractedView,
        format: wgpu::TextureFormat,
    ) -> Result<(), WgpuRenderError> {
        let lighting = &self.view_lighting[index];
        let candidates = &self.custom_batches[index];
        let meshes = self.auxiliary.custom_meshes(index);
        let submission = native.frame;
        let target = lighting.draw_target(format);
        for mesh in meshes {
            if let Some(material) = &mesh.material {
                native.pipelines.stage_custom(
                    &native.gpu,
                    &native.textures.layout,
                    mesh.pipeline_key(format, lighting, native.skinning)?,
                    material.generation(),
                    submission,
                    || false,
                );
            }
        }
        for &index in candidates {
            let batch = &self.sprites.as_slice()[index];
            if let Some(material) = &batch.material_extension {
                let draw = native.pipeline_key(batch, target, lighting);
                native.pipelines.stage_custom(
                    &native.gpu,
                    &native.textures.layout,
                    draw,
                    material.binding.generation(),
                    submission,
                    || {
                        self.draw_owners.replaces_active(
                            &native.materials,
                            batch,
                            index,
                            view,
                            draw,
                            &material.binding,
                        )
                    },
                );
            }
        }
        Ok(())
    }
}

impl SpriteTilePass {
    pub(super) fn prepare_draws(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let native = NativeScene::get(&mut self.native, ctx.gpu_context(), self.frame);
        let diagnostics = native.diagnostics.clone();
        let mut geometry = std::mem::take(&mut native.staging);
        let result = self.prepare_with_staging(ctx, &mut geometry);
        geometry.finish_target();
        let native = self.native.as_mut().expect("prepared 2D device");
        native.diagnostics = diagnostics;
        native.staging = geometry;
        result
    }

    fn prepare_with_staging(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        geometry: &mut FrameGeometry,
    ) -> Result<(), WgpuRenderError> {
        let packet = ctx.frame;
        let capture = self
            .captures
            .get_mut(&packet.target().logical_id())
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?;
        let views = packet.views();
        self.particle_simulation.record(
            ctx,
            &capture.auxiliary.particles,
            capture.particle_time,
        )?;
        if self.prepared.len() < views.len() {
            self.prepared
                .resize_with(views.len(), PreparedView::default);
        }
        if capture.auxiliary.is_empty()
            && (0..capture.sprites.len()).all(|i| capture.canvas.runs(i).is_empty())
        {
            return Ok(());
        }
        let submission = self.frame;
        let native = NativeScene::get(&mut self.native, ctx.gpu_context(), submission);
        if let Some(diagnostics) = &capture.diagnostics {
            native.diagnostics = diagnostics.clone();
        }
        let mut selected = Vec::new();
        if capture.custom_batches.iter().all(Vec::is_empty) {
            let batches =
                capture
                    .sprites
                    .as_slice()
                    .iter()
                    .enumerate()
                    .filter_map(|(index, batch)| {
                        Some((
                            packet.local_view_index(batch.view_index)?,
                            DrawPosition(index, 0),
                            batch,
                        ))
                    });
            FrameGeometry::collect_into(
                geometry,
                views,
                batches,
                &capture.view_lighting,
                (&capture.canvas, &capture.sprites),
            )?;
        } else {
            selected = native.select_batches(
                ctx,
                &capture.sprites,
                &capture.view_lighting,
                &capture.draw_owners,
                &capture.canvas,
            )?;
            let batches = selected.iter().map(|selected| {
                let batch = selected.batch.as_ref();
                (selected.view_index, selected.position, batch)
            });
            FrameGeometry::collect_into(
                geometry,
                views,
                batches,
                &capture.view_lighting,
                (&capture.canvas, &capture.sprites),
            )?;
        }

        // Stock batches retain their packet index even when a target filters views.
        // Custom material selection can split one packet batch into multiple runs.
        let batch_for = |draw: &BatchGeometry| match selected.get(draw.source_index) {
            Some(source) => source.batch.as_ref(),
            None => &capture.sprites.as_slice()[draw.position.0],
        };
        let alignment = ctx
            .device
            .limits()
            .min_uniform_buffer_offset_alignment
            .max(4);
        let uniform_bytes = &mut self.uniform_bytes;
        pack_uniforms(
            uniform_bytes,
            geometry,
            batch_for,
            views,
            (packet.captured_time(), capture.globals),
            native.tile_projection,
            alignment,
        )?;
        for (index, (geometry, view)) in geometry.views.iter_mut().zip(views).enumerate() {
            if geometry.uniform_offset.is_none()
                && capture.auxiliary.custom_meshes(index).next().is_some()
            {
                geometry.uniform_offset = Some(append_view_uniform(
                    uniform_bytes,
                    alignment as usize,
                    view,
                    (packet.captured_time(), capture.globals),
                    Vec2::ZERO,
                )?);
            }
        }
        capture
            .auxiliary
            .pack_uniforms(uniform_bytes, alignment as usize)?;
        let lighting_offsets = &mut geometry.lighting_offsets;
        lighting_offsets.clear();
        let default_surface = CapturedSurface2d::default();
        let mut pack_lighting = |record: LightingDraw2d| {
            use std::collections::hash_map::Entry;
            let offset = match lighting_offsets.entry(bytemuck::cast(record)) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let offset = append_uniform(
                        uniform_bytes,
                        alignment as usize,
                        bytemuck::bytes_of(&record),
                    )?;
                    *entry.insert(u32::try_from(offset).map_err(|_| {
                        WgpuRenderError::Capacity("2D lighting uniform offset exceeds WGPU limits")
                    })?)
                }
            };
            Ok(offset)
        };
        for (index, (view, lighting)) in geometry
            .views
            .iter_mut()
            .zip(&capture.view_lighting)
            .enumerate()
        {
            for draw in &mut view.batches {
                let batch = batch_for(draw);
                if lighting.forward() {
                    let (record, _) = view.receiver_query.sprite_record(
                        &capture.sprites,
                        draw.position,
                        &default_surface,
                        batch.unlit,
                    );
                    draw.lighting_offset = Some(pack_lighting(record)?);
                }
            }
            capture.auxiliary.pack_lighting(
                index,
                lighting,
                &view.receiver_query,
                &mut pack_lighting,
            )?;
        }
        capture
            .canvas
            .pack_uniforms(uniform_bytes, alignment as usize)?;
        self.uniform_usage.observe(uniform_bytes.len());
        let uniforms = (!uniform_bytes.is_empty())
            .then(|| {
                ctx.upload_buffer_with_allocation(
                    "nara_scene_uniforms",
                    wgpu::BufferUsages::UNIFORM,
                    uniform_bytes,
                )
                .map(|(buffer, id)| UniformBuffer(buffer, id))
            })
            .transpose()?;
        let dynamic = (!geometry.dynamic.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_sprite_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&geometry.dynamic),
                )
            })
            .transpose()?;
        let normals = (!geometry.normals.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_normal_sprite_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&geometry.normals),
                )
            })
            .transpose()?;
        let trails = (!geometry.trails.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_trail_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&geometry.trails),
                )
            })
            .transpose()?;
        let staging = geometry;

        let mesh_buffers = capture.auxiliary.prepare_transforms(ctx)?;
        native.reset_cutoffs();
        let skipped = capture
            .sprites
            .glyphs()
            .filter(|frame| !frame.pages.is_empty())
            .map(|frame| {
                let pages = staging
                    .views
                    .iter()
                    .flat_map(|view| &view.batches)
                    .filter_map(|draw| batch_for(draw).material.glyph.map(|glyph| glyph.page));
                native.glyphs.record(ctx, frame, pages)
            })
            .unwrap_or_default();
        let mut mesh_instance = 0u32;
        for (index, ((view, geometry), lighting)) in views
            .iter()
            .zip(&staging.views)
            .zip(&capture.view_lighting)
            .enumerate()
        {
            let Some(mapping) = view.mapping_2d() else {
                continue;
            };
            let target = lighting.draw_target(ctx.target.format);
            let prepared = &mut self.prepared[index];
            let mut meshes = capture
                .auxiliary
                .for_view(index)
                .iter()
                .enumerate()
                .peekable();
            // Write directly into the retained draw vector. A sprite-only view has no
            // intermediate draw or merge allocation, even in a frame with meshes elsewhere.
            for draw in &geometry.batches {
                let batch = batch_for(draw);
                if batch
                    .material
                    .glyph
                    .is_some_and(|glyph| skipped.contains(&glyph.page))
                {
                    continue;
                }
                let normal_mapped = lighting.normal_mapped(batch);
                let buffer: &wgpu::Buffer = if let Some(chunk) = &batch.tile_chunk {
                    let encoding = normal_mapped.then(|| normal_encoding(&batch.normal_map));
                    let key = (
                        chunk.entity,
                        chunk.change.coord,
                        chunk.geometry.as_ptr().addr(),
                        encoding,
                    );
                    match staging.chunks.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(native.tiles.prepare(
                                ctx,
                                packet.source_generation(),
                                submission,
                                chunk,
                                encoding,
                            )?)
                        }
                    }
                } else {
                    let buffer = if batch.kind == SpriteBatchKind::Trail {
                        &trails
                    } else if normal_mapped {
                        &normals
                    } else {
                        &dynamic
                    };
                    buffer.as_ref().ok_or(WgpuRenderError::Capacity(
                        "scene instance buffer is missing",
                    ))?
                };
                let run = capture.canvas.run(draw.position);
                let mut key = native.pipeline_key(batch, target, lighting);
                key.premultiplied_texture |= run.samples_snapshot();
                let surface = draw
                    .lighting_offset
                    .and_then(|_| {
                        let (owner, _) = capture
                            .sprites
                            .lighting_identity(draw.position.0, draw.position.1);
                        owner.and_then(|owner| capture.sprites.surface_for(owner, batch.kind))
                    })
                    .unwrap_or(&default_surface);
                let mut sprite = native.prepare_draw(
                    ctx,
                    draw,
                    batch,
                    buffer,
                    uniforms.as_ref().zip(draw.uniform_offset),
                    (
                        key,
                        selected
                            .get(draw.source_index)
                            .and_then(|source| source.material.as_deref()),
                        surface,
                        run.needs_original(),
                    ),
                )?;
                sprite.view_binding = uniforms
                    .as_ref()
                    .zip(draw.shifted_view_offset)
                    .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
                    .transpose()?;
                if sprite.projection == Projection::TileImmediate
                    && let Some(chunk) = &batch.tile_chunk
                    && chunk.world_translation != Vec2::ZERO
                {
                    sprite.immediates = Some(WgpuTileView::projecting_translation(
                        mapping,
                        chunk.world_translation,
                    ));
                }
                let mut start = draw.position;
                let end = DrawPosition(start.0, start.1 + sprite.instances.len());
                while let Some((mesh_index, mesh)) = meshes.next_if(|(_, mesh)| mesh.before < end) {
                    if mesh.before > start {
                        let split = sprite.instances.start + (mesh.before.1 - start.1) as u32;
                        prepared.draws.push(Draw {
                            instances: sprite.instances.start..split,
                            ..sprite.clone()
                        });
                        sprite.instances.start = split;
                        start = mesh.before;
                        sprite.source = DrawSource::Sprite(start);
                    }
                    prepared.draws.push(capture.auxiliary.prepare_draw(
                        native,
                        ctx,
                        (mesh_index, mesh),
                        (&mesh_buffers, uniforms.as_ref(), geometry.uniform_offset),
                        &mut mesh_instance,
                        lighting,
                    )?);
                }
                prepared.draws.push(sprite);
            }
            for (mesh_index, mesh) in meshes {
                prepared.draws.push(capture.auxiliary.prepare_draw(
                    native,
                    ctx,
                    (mesh_index, mesh),
                    (&mesh_buffers, uniforms.as_ref(), geometry.uniform_offset),
                    &mut mesh_instance,
                    lighting,
                )?);
            }
            let view_binding = uniforms
                .as_ref()
                .zip(geometry.uniform_offset)
                .filter(|_| native.pipelines.view_layout.is_some())
                .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
                .transpose()?;
            let immediates = (native.tile_projection == Projection::TileImmediate)
                .then(|| WgpuTileView::from(mapping));
            prepared.view_binding = view_binding;
            if lighting.canvas {
                prepared.canvas_uniforms = uniforms.clone();
            }
            prepared.lighting_uniforms = prepared
                .draws
                .iter()
                .any(|draw| draw.lighting.is_some())
                .then(|| uniforms.clone())
                .flatten();
            prepared.draw_usage.observe(prepared.draws.len());
            prepared.immediates = immediates;
        }
        #[cfg(all(test, not(target_family = "wasm")))]
        if let Some(inspect) = self.inspect_draws {
            inspect(
                &capture.sprites,
                &self.prepared[..views.len()],
                packet,
                native.tile_projection,
            );
        }
        native.cutoff_usage.observe(native.cutoff_values.len());
        let cutoffs = if native.cutoff_values.len() > native.cutoff_mode.span(Projection::Clip) {
            ctx.upload_buffer(
                "nara_2d_mask_cutoffs",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&native.cutoff_values),
            )?
        } else {
            native.default_cutoff.clone()
        };
        for prepared in &mut self.prepared[..views.len()] {
            prepared.cutoffs = Some(cutoffs.clone());
            prepared.cutoff_mode = native.cutoff_mode;
        }
        Ok(())
    }

    pub(super) fn bind_draw_lighting(
        &mut self,
        ctx: &RenderPassContext<'_>,
        index: usize,
        prepared: &PreparedLighting,
    ) -> Result<(), WgpuRenderError> {
        let view = &mut self.prepared[index];
        let Some(buffer) = &view.lighting_uniforms else {
            return Ok(());
        };
        let native = self
            .native
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("missing native 2D scene"))?;
        self.lighting.gi_fallback(
            prepared,
            native
                .textures
                .flat_normal(nara_render_core::image::ImageColorSpace::Linear),
        );
        let layout = native
            .pipelines
            .surface_layout(ctx.device, prepared.tier())
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D surface layout is missing",
            ))?;
        for draw in &mut view.draws {
            if let Some(lighting) = &mut draw.lighting {
                lighting.binding = Some(self.lighting.bind_surface(
                    ctx,
                    prepared,
                    &layout,
                    wgpu::BufferBinding {
                        buffer: &buffer.0,
                        offset: 0,
                        size: wgpu::BufferSize::new(64),
                    },
                    lighting.maps.each_ref(),
                )?);
            }
        }
        Ok(())
    }
}

impl NativeScene {
    pub(super) fn get<'a>(
        scene: &'a mut Option<Self>,
        gpu: &GpuContext,
        frame: u64,
    ) -> &'a mut Self {
        let device = gpu.device();
        if scene
            .as_ref()
            .is_some_and(|native| native.gpu.epoch() != gpu.epoch())
        {
            *scene = None;
        }
        scene.get_or_insert_with(|| {
            let backend = device.adapter_info().backend;
            let cutoff_mode = CutoffMode::for_backend(backend);
            let default_span = cutoff_mode.span(Projection::Clip);
            Self {
                glyphs: Default::default(),
                gi_pending: Default::default(),
                gpu: gpu.clone(),
                backend,
                frame,
                textures: SpriteTextureCache::new(device, gpu.queue()),
                pipelines: Pipelines::default(),
                materials: LastGoodMaterials::default(),
                diagnostics: MaterialDrawDiagnostics2d::default(),
                tiles: TileBuffers::default(),
                staging: FrameGeometry::default(),
                cutoff_mode,
                cutoff_values: vec![0.0; default_span],
                cutoff_usage: Default::default(),
                // WebGPU initializes new buffers to zero. Unmasked frames need no upload.
                default_cutoff: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_2d_default_cutoff"),
                    size: default_span as u64 * 4,
                    usage: wgpu::BufferUsages::VERTEX,
                    mapped_at_creation: false,
                }),
                meshes: MeshBuffers2d::default(),
                palettes: skin::PaletteBuffers::default(),
                skinning: skin::SkinningLimits::new(
                    gpu.adapter().get_downlevel_capabilities().flags,
                    &device.limits(),
                ),
                multi_meshes: MultiMeshBuffers::default(),
                tile_projection: Projection::for_tiles(device),
                uniforms: UniformBindings::default(),
                canvas: None,
            }
        })
    }

    fn bind_view(
        &mut self,
        ctx: &RenderPassContext<'_>,
        buffer: &UniformBuffer,
        offset: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let layout =
            self.pipelines.view_layout.as_ref().ok_or_else(|| {
                WgpuRenderError::Validation("the 2D view layout is missing".into())
            })?;
        Ok(self.uniforms.bind(
            ctx.device,
            layout,
            buffer.binding(offset, VIEW_UNIFORM_BYTES),
            &[],
            self.frame,
        ))
    }

    pub(super) fn pipeline_key(
        &self,
        batch: &SpriteBatch,
        target: (wgpu::TextureFormat, bool, bool),
        lighting: &ViewLighting,
    ) -> DrawPipelineKey {
        let normal_mapped = lighting.normal_mapped(batch);
        let mut key = DrawPipelineKey::new(
            target,
            batch.material.alpha_mode,
            self.tile_projection.for_batch(batch),
            batch.unlit || normal_mapped,
        )
        .with_texture(batch.image.as_ref());
        key.normal_mapped = normal_mapped;
        key.flat_lit = lighting.forward() && !normal_mapped;
        key.use_view_lighting(lighting);
        key.stencil = lighting.stencil;
        key
    }

    // The zero prefix also serves unmasked draws and sprite stencil writers.
    pub(super) fn reset_cutoffs(&mut self) {
        self.cutoff_values
            .truncate(self.cutoff_mode.span(Projection::Clip));
    }

    pub(super) fn push_cutoff(&mut self, key: DrawPipelineKey) -> u64 {
        self.cutoff_mode.push(&mut self.cutoff_values, key)
    }

    fn prepare_draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        geometry: &BatchGeometry,
        batch: &SpriteBatch,
        buffer: &wgpu::Buffer,
        uniform: Option<(&UniformBuffer, u64)>,
        (key, active, surface, original): (
            DrawPipelineKey,
            Option<&BoundMaterial>,
            &CapturedSurface2d,
            bool,
        ),
    ) -> Result<Draw, WgpuRenderError> {
        let (pipelines, texture, material) = if let Some(active) = active {
            let (buffer, offset) = uniform.ok_or_else(|| {
                WgpuRenderError::Validation(
                    "the selected 2D material has no uniform binding".into(),
                )
            })?;
            let size = active.capture.binding.gpu_uniform().len() as u64;
            let material = self.uniforms.bind(
                ctx.device,
                &active.pipelines.layout,
                buffer.binding(offset, size),
                active.views.as_slice(),
                self.frame,
            );
            (
                active.pipelines.draw.clone(),
                active.texture.clone(),
                Some(material),
            )
        } else {
            let pipelines =
                self.pipelines
                    .stock(ctx.gpu_context(), &self.textures.layout, key, self.frame)?;
            let texture = original
                .then(|| {
                    self.textures.bind_texture(
                        ctx,
                        batch.image.as_ref(),
                        batch.material.sampler,
                        self.frame,
                    )
                })
                .transpose()?;
            (pipelines, texture, None)
        };
        let DrawPipelines { color, coverage } = pipelines;
        let draw_lighting = self.prepare_surface(
            ctx,
            key,
            &batch.normal_map,
            surface,
            geometry.lighting_offset,
        )?;
        Ok(Draw {
            cutoff_offset: if let Some(shading) = batch.material.glyph.and_then(|draw| draw.shading)
            {
                // A flat draw constant. Nonnegative values remain ordinary alpha cutoffs.
                // Negative integral tags fit exactly in f32 (16 range bits + 5 flags).
                use nara_asset::image::FilterMode;
                let sampler = batch.material.sampler;
                let bits = (u32::from(shading.range_q6) << 5)
                    | u32::from(shading.channel)
                    | (u32::from(shading.srgb) << 2)
                    | (u32::from(sampler.mag_filter == FilterMode::Nearest) << 3)
                    | (u32::from(sampler.min_filter == FilterMode::Nearest) << 4);
                let start = self.cutoff_values.len();
                self.cutoff_values.resize(
                    start + self.cutoff_mode.span(key.projection),
                    -((bits + 1) as f32),
                );
                start as u64 * 4
            } else {
                self.push_cutoff(key)
            },
            source: DrawSource::Sprite(geometry.position),
            pipeline: color,
            coverage_pipeline: coverage,
            // Normal-mapped color is already lit. Replay its coverage in the ordinary lit
            // layer, just like unlit color, to preserve order under alpha and additive blends.
            unlit: batch.unlit || key.normal_mapped,
            projection: key.projection,
            geometry: DrawGeometry::Quads(buffer.clone()),
            instances: geometry.instances.clone(),
            texture,
            material,
            lighting: draw_lighting,
            view_binding: None,
            view_uniform_offset: None,
            immediates: None,
        })
    }

    pub(super) fn prepare_surface(
        &self,
        ctx: &mut RenderPassContext<'_>,
        key: DrawPipelineKey,
        normal: &crate::sprite_render::NormalMapState,
        surface: &CapturedSurface2d,
        offset: Option<u32>,
    ) -> Result<Option<DrawLighting>, WgpuRenderError> {
        if !key.normal_mapped && !key.flat_lit {
            return Ok(None);
        }
        let offset = offset.ok_or(WgpuRenderError::InvalidTarget(
            "2D surface draw data is missing",
        ))?;
        let normal = if key.normal_mapped {
            normal
        } else {
            &crate::sprite_render::NormalMapState::Absent
        };
        Ok(Some(DrawLighting {
            maps: self.textures.surface_views(ctx, normal, surface)?,
            offset,
            binding: None,
        }))
    }
}

pub(super) fn pack_uniforms<'a>(
    bytes: &mut Vec<u8>,
    geometry: &mut FrameGeometry,
    batch_for: impl Fn(&BatchGeometry) -> &'a SpriteBatch,
    views: &[ExtractedView],
    (time, globals): (
        Option<CapturedRenderTime>,
        nara_render_data::GlobalShaderParams,
    ),
    tile_projection: Projection,
    alignment: u32,
) -> Result<(), WgpuRenderError> {
    let alignment = alignment.max(4) as usize;
    bytes.clear();
    let material_offsets = &mut geometry.material_offsets;
    let shifted_views = &mut geometry.shifted_views;
    let geometry_shifted_usage = &mut geometry.shifted_usage;
    material_offsets.clear();
    for (geometry, view) in geometry.views.iter_mut().zip(views) {
        shifted_views.clear();
        for draw in &mut geometry.batches {
            let batch = batch_for(draw);
            let material = batch.material_extension.as_ref();
            let projection = tile_projection.for_batch(batch);
            if projection.needs_view_uniform(material.is_some()) {
                let translation = batch
                    .tile_chunk
                    .as_ref()
                    .map_or(Vec2::ZERO, |chunk| chunk.world_translation);
                if projection == Projection::TileUniform && translation != Vec2::ZERO {
                    let key = translation.to_array().map(f32::to_bits);
                    let offset = match shifted_views.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            *entry.insert(append_view_uniform(
                                bytes,
                                alignment,
                                view,
                                (time, globals),
                                translation,
                            )?)
                        }
                    };
                    draw.shifted_view_offset = Some(offset);
                } else if geometry.uniform_offset.is_none() {
                    geometry.uniform_offset = Some(append_view_uniform(
                        bytes,
                        alignment,
                        view,
                        (time, globals),
                        Vec2::ZERO,
                    )?);
                }
            }
            let Some(material) = material else {
                continue;
            };
            let offset =
                match material_offsets.entry(std::sync::Arc::as_ptr(material).addr()) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                        append_uniform(bytes, alignment, material.binding.gpu_uniform())?,
                    ),
                };
            draw.uniform_offset = Some(offset);
        }
        geometry_shifted_usage.observe(shifted_views.len());
    }
    Ok(())
}

fn append_view_uniform(
    bytes: &mut Vec<u8>,
    alignment: usize,
    view: &ExtractedView,
    (time, globals): (
        Option<CapturedRenderTime>,
        nara_render_data::GlobalShaderParams,
    ),
    world_translation: Vec2,
) -> Result<u64, WgpuRenderError> {
    let mut uniform = WgpuViewUniform::capture(view, time).ok_or(
        WgpuRenderError::InvalidTarget("a scene batch requires a 2D view"),
    )?;
    uniform.globals = globals;
    if world_translation != Vec2::ZERO
        && let Some(mapping) = view.mapping_2d()
    {
        let translation = mapping.world_to_clip(world_translation);
        uniform.world_to_clip[2][..2].copy_from_slice(&translation.to_array());
    }
    append_uniform(bytes, alignment, bytemuck::bytes_of(&uniform))
}

pub(super) fn append_uniform(
    bytes: &mut Vec<u8>,
    alignment: usize,
    data: &[u8],
) -> Result<u64, WgpuRenderError> {
    let offset = bytes
        .len()
        .checked_next_multiple_of(alignment)
        .ok_or(WgpuRenderError::Capacity("scene uniforms are too large"))?;
    let end = offset
        .checked_add(data.len())
        .ok_or(WgpuRenderError::Capacity("scene uniforms are too large"))?;
    bytes
        .try_reserve(end - bytes.len())
        .map_err(|_| WgpuRenderError::Capacity("scene uniforms are too large"))?;
    bytes.resize(offset, 0);
    bytes.extend_from_slice(data);
    Ok(offset as u64)
}
