use std::{cell::RefCell, collections::HashMap, ops::Range, sync::Arc};

use nara_app::VirtualTime;
use nara_asset::Handle;
use nara_core::Vec2;
use nara_ecs::World;
use nara_render_core::{
    CapturedRenderTime, Color, Extent2d, ExtractedView, RenderFramePacket, RenderImage2d,
    RenderPresentationStamp, RenderTarget, ViewDimension, ViewLoadOp, ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, GraphPass, PooledTextureDescriptor, RenderPassContext,
        RenderPassRegistry, RenderPipelineCache, RenderPresentationHook, RenderTargetView,
        RenderViewPass, ViewGraph, WgpuRenderError, begin_color_pass, premultiplied_clear_color,
    },
    graph::PassId,
    shader::builtin::MSAA_DEPTH,
};
use nara_window::WindowId;

use crate::{
    gpu::LightPass2d,
    lighting::{LightingSnapshot2d, LightingSources},
    material::AlphaMode2d,
    sprite_render::batching::{NormalMapState, SpriteBatch, SpriteBatchKind, SpriteBatches},
    sprite_render::clip::Scissor,
    sprite_render::presentation::{
        DrawPosition, PickLiveness, PresentedPick2d, PresentedSpritePicks2d, PresentedTarget2d,
    },
    sprite_render::subtrees::ExtractedMultiMesh2d,
};

use super::lighting::{LightingLayers, PreparedLighting, SOURCE_FORMAT, ShadowGrid, ShadowViews};
pub use canvas::MAX_CANVAS_GROUP_DEPTH;
use canvas::{CanvasCommands, CanvasComposite, CanvasViews, STENCIL_FORMAT};
use geometry::{BatchGeometry, FrameGeometry, TileBuffers};
use meshes::{GeometryQueue, Indices, MeshBuffers2d};
use multi_mesh::MultiMeshBuffers;
pub use particles::GpuParticleEmitterState2d;
pub(crate) use particles::install as install_gpu_particles;
use particles::{ParticleDevice, SimulationFrame};
use pipeline::{DrawPipelineKey, DrawPipelines, Pipelines, Projection, UniformBindings};
use promotion::{BoundMaterial, DrawOwners, LastGoodMaterials};
pub use promotion::{MaterialDrawDiagnostic2d, MaterialDrawDiagnostics2d, MaterialDrawStage2d};
use textures::SpriteTextureCache;
use view_uniform::{VIEW_UNIFORM_BYTES, WgpuTileView, WgpuViewUniform};

mod canvas;
mod geometry;
mod meshes;
mod multi_mesh;
mod particles;
mod pipeline;
mod promotion;
mod skin;
mod textures;
mod view_uniform;

pub(crate) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

const SPRITES: u8 = 0;
const SPRITE_LAYER: u8 = 1;
const LIGHTING: u8 = 2;
const UNLIT_LAYER: u8 = 3;
const CLEAR_VIEWPORT: u8 = 4;
const CANVAS: u8 = 5;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: RefCell<Option<NativeScene>>,
    lighting: LightPass2d,
    frame: u64,
    sprites: SpriteBatches,
    auxiliary: GeometryQueue,
    particle_device: ParticleDevice,
    particle_simulation: SimulationFrame,
    particle_time: VirtualTime,
    particle_error: Option<WgpuRenderError>,
    canvas: CanvasViews,
    uniform_bytes: Vec<u8>,
    custom_batches: Vec<Vec<usize>>,
    draw_owners: DrawOwners,
    view_lighting: Vec<ViewLighting>,
    planning: bool,
    planned_lighting: HashMap<(RenderTarget, RenderPresentationStamp), Vec<ViewLighting>>,
    prepared: Vec<PreparedView>,
    prepared_ready: bool,
    capture_picks: bool,
    shadow_extent: Option<Extent2d>,
    diagnostics: MaterialDrawDiagnostics2d,
    pick_epoch: Option<(GpuEpoch, Arc<PickLiveness>)>,
    recorded_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
    pending_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(ViewDimension::TwoD, Self::default())
    }

    fn clear_capture(&mut self) {
        self.clear_prepared();
        self.sprites = SpriteBatches::default();
        self.auxiliary.clear();
        self.canvas.clear();
        self.custom_batches.clear();
        self.draw_owners = DrawOwners::default();
        self.view_lighting.clear();
        self.recorded_picks.clear();
    }

    fn clear_prepared(&mut self) {
        self.prepared_ready = false;
        for view in &mut self.prepared {
            view.draws.clear();
            view.canvas_commands.clear();
            view.view_binding = None;
            view.canvas_uniforms = None;
            view.immediates = None;
            view.lighting = None;
        }
    }

    fn publish_picks(world: &World, frame: &RenderFramePacket, capture: Option<PresentedTarget2d>) {
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.publish(frame, capture);
        }
    }

    fn stage_custom_pipelines(
        &self,
        graph: &ViewGraph<'_>,
        view: &ExtractedView,
        lighting: &ViewLighting,
    ) {
        let candidates = &self.custom_batches[graph.view_index()];
        if candidates.is_empty() {
            return;
        }
        let mut scene = self.native.borrow_mut();
        let submission = self.frame.saturating_add(1);
        let Some(native) = scene.as_mut() else { return };
        let target = lighting.draw_target(graph.format());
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
    }

    fn prepare_draws(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let packet = ctx.frame;
        let views = packet.views();
        self.particle_simulation
            .record(ctx, &self.auxiliary.particles, self.particle_time)?;
        if self.prepared.len() < views.len() {
            self.prepared
                .resize_with(views.len(), PreparedView::default);
        }
        if self.auxiliary.is_empty()
            && self
                .sprites
                .as_slice()
                .iter()
                .enumerate()
                .all(|(index, batch)| {
                    packet
                        .local_view_index(batch.view_index)
                        .is_none_or(|view| {
                            self.canvas
                                .sprite_runs(
                                    view,
                                    &self.sprites,
                                    DrawPosition(index, 0),
                                    batch.instances.len(),
                                )
                                .next()
                                .is_none()
                        })
                })
        {
            return Ok(());
        }
        let submission = self.frame;
        let native = NativeScene::get(self.native.get_mut(), ctx.gpu_context(), submission);
        native.diagnostics = self.diagnostics.clone();
        let mut custom = HashMap::new();
        let selected;
        let mut geometry = if self.custom_batches.iter().all(Vec::is_empty) {
            let batches =
                self.sprites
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
            FrameGeometry::collect(
                views,
                batches,
                &self.view_lighting,
                (&self.canvas, &self.sprites),
            )?
        } else {
            selected = native.select_batches(
                ctx,
                &self.sprites,
                &self.view_lighting,
                &self.draw_owners,
                &self.canvas,
            )?;
            let batches = selected.iter().map(|selected| {
                let batch = selected.batch.as_ref();
                if let Some(material) = selected.material.as_deref() {
                    custom.insert(std::ptr::from_ref(batch), material);
                }
                (selected.view_index, selected.position, batch)
            });
            FrameGeometry::collect(
                views,
                batches,
                &self.view_lighting,
                (&self.canvas, &self.sprites),
            )?
        };

        let alignment = ctx
            .device
            .limits()
            .min_uniform_buffer_offset_alignment
            .max(4);
        let uniform_bytes = &mut self.uniform_bytes;
        pack_uniforms(
            uniform_bytes,
            &mut geometry,
            views,
            packet.captured_time(),
            native.tile_projection,
            alignment,
        )?;
        self.auxiliary
            .pack_uniforms(uniform_bytes, alignment as usize)?;
        self.canvas
            .pack_uniforms(uniform_bytes, alignment as usize)?;
        let uniforms = (!uniform_bytes.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_scene_uniforms",
                    wgpu::BufferUsages::UNIFORM,
                    uniform_bytes,
                )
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
        let mut chunks = HashMap::new();

        let mesh_transforms = self.auxiliary.prepare_transforms(ctx)?;
        let mut mesh_instance = 0u32;
        for (index, ((view, geometry), lighting)) in views
            .iter()
            .zip(geometry.views)
            .zip(&self.view_lighting)
            .enumerate()
        {
            let Some(mapping) = view.mapping_2d() else {
                continue;
            };
            let target = lighting.draw_target(ctx.target.format);
            let prepared = &mut self.prepared[index];
            let mut meshes = self.auxiliary.for_view(index).iter().enumerate().peekable();
            // Write directly into the retained draw vector. A sprite-only view has no
            // intermediate draw or merge allocation, even in a frame with meshes elsewhere.
            for draw in geometry.batches {
                let normal_mapped = lighting.normal_mapped(draw.batch);
                let buffer: &wgpu::Buffer = if let Some(chunk) = &draw.batch.tile_chunk {
                    let key = (chunk.entity, chunk.change.coord, chunk.geometry.as_ptr());
                    match chunks.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(native.tiles.prepare(
                                ctx,
                                packet.source_generation(),
                                submission,
                                chunk,
                            )?)
                        }
                    }
                } else {
                    let buffer = if draw.batch.kind == SpriteBatchKind::Trail {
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
                let key = native.pipeline_key(draw.batch, target, lighting);
                let mut sprite = native.prepare_draw(
                    ctx,
                    &draw,
                    buffer,
                    uniforms.as_ref().zip(draw.uniform_offset),
                    (key, custom.get(&std::ptr::from_ref(draw.batch)).copied()),
                )?;
                sprite.view_binding = uniforms
                    .as_ref()
                    .zip(draw.shifted_view_offset)
                    .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
                    .transpose()?;
                if sprite.projection == Projection::TileImmediate
                    && let Some(chunk) = &draw.batch.tile_chunk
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
                    prepared.draws.push(self.auxiliary.prepare_draw(
                        native,
                        ctx,
                        (mesh_index, mesh),
                        (mesh_transforms.as_ref(), uniforms.as_ref()),
                        &mut mesh_instance,
                        lighting,
                    )?);
                }
                prepared.draws.push(sprite);
            }
            for (mesh_index, mesh) in meshes {
                prepared.draws.push(self.auxiliary.prepare_draw(
                    native,
                    ctx,
                    (mesh_index, mesh),
                    (mesh_transforms.as_ref(), uniforms.as_ref()),
                    &mut mesh_instance,
                    lighting,
                )?);
            }
            let view_binding = uniforms
                .as_ref()
                .zip(geometry.uniform_offset)
                .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
                .transpose()?;
            let immediates = (native.tile_projection == Projection::TileImmediate)
                .then(|| WgpuTileView::from(mapping));
            prepared.view_binding = view_binding;
            if lighting.canvas {
                prepared.canvas_uniforms = uniforms.clone();
            }
            prepared.immediates = immediates;
        }
        Ok(())
    }
}

impl RenderViewPass for SpriteTilePass {
    fn prepare_device(&mut self, gpu: &GpuContext) {
        NativeScene::get(self.native.get_mut(), gpu, self.frame);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.planning = true;
        self.planned_lighting.clear();
        if let Some(native) = self.native.get_mut() {
            native.materials.retain(world, frames, complete, self.frame);
            native.tiles.prune_hidden(world);
            self.particle_device.attach(world, &native.gpu);
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.particle_simulation.finish(submitted);
        if !self.auxiliary.particles.is_empty() {
            self.clear_prepared();
            self.auxiliary.particles.clear();
        }
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if !submitted {
            self.particle_simulation.discard_target(frame);
        }
    }

    fn on_removed(&mut self) {
        self.clear_caches();
    }

    fn begin_frame(&mut self) {
        self.planning = false;
        self.frame = self.frame.saturating_add(1);
        self.lighting.begin_frame();
        self.clear_capture();
        if let Some(native) = self.native.get_mut() {
            native.frame = self.frame;
            native.pipelines.prune(self.frame);
            native.tiles.prune(self.frame);
            native.meshes.prune(self.frame);
            native.palettes.prune(self.frame);
            native.multi_meshes.prune(self.frame);
            native.multi_mesh_uniforms.prune(self.frame);
            native.textures.prune(self.frame);
            native.uniforms.prune(self.frame);
            if let Some(canvas) = &mut native.canvas {
                canvas.prune(self.frame);
            }
        }
    }

    fn abort_frame(&mut self) {
        self.particle_simulation.finish(false);
        self.clear_capture();
        self.planned_lighting.clear();
        self.lighting.abort_frame();
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.diagnostics = world
            .get_resource::<MaterialDrawDiagnostics2d>()
            .cloned()
            .unwrap_or_default();
        self.capture_picks = world.contains_resource::<PresentedSpritePicks2d>();
        let batches = world.get_resource::<SpriteBatches>();
        self.sprites = batches.map_or_else(SpriteBatches::default, |batches| {
            batches.for_packet(world, frame)
        });
        self.canvas.capture(world, frame, &self.sprites);
        self.particle_time = frame
            .captured_time()
            .map(|captured| captured.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        {
            let particles = self.particle_device.prepared();
            self.particle_error = particles
                .as_ref()
                .and_then(|particles| particles.error.clone());
            self.auxiliary.capture(
                world,
                frame,
                &self.sprites,
                &mut self.canvas,
                particles
                    .as_ref()
                    .map_or(&[], |particles| particles.emitters.as_slice()),
            );
        }
        self.custom_batches.clear();
        self.custom_batches
            .resize_with(frame.views().len(), Vec::new);
        let stamp = frame.presentation_stamp();
        let key = (frame.target().logical_id(), stamp.extracted());
        let frozen = (!self.planning)
            .then(|| self.planned_lighting.remove(&key))
            .flatten();
        let capture_lighting = frozen.is_none();
        self.view_lighting =
            frozen.unwrap_or_else(|| vec![ViewLighting::default(); frame.views().len()]);
        for (index, lighting) in self.view_lighting.iter_mut().enumerate() {
            let canvas = self.canvas.get(index);
            lighting.canvas = canvas.is_some();
            lighting.stencil = canvas.is_some_and(|canvas| canvas.stencil);
        }
        for (index, batch) in self.sprites.as_slice().iter().enumerate() {
            if let Some(view) = frame.local_view_index(batch.view_index)
                && self
                    .canvas
                    .sprite_runs(
                        view,
                        &self.sprites,
                        DrawPosition(index, 0),
                        batch.instances.len(),
                    )
                    .next()
                    .is_some()
            {
                if capture_lighting {
                    let lighting = &mut self.view_lighting[view];
                    lighting.has_lit |= !batch.unlit;
                    lighting.has_unlit |= batch.unlit;
                    lighting.has_normal_maps |= batch.normal_candidate();
                    lighting.has_additive |= batch.material.alpha_mode == AlphaMode2d::Additive;
                }
                if batch.material_extension.is_some() {
                    self.custom_batches[view].push(index);
                }
            }
        }
        if capture_lighting {
            for (index, lighting) in self.view_lighting.iter_mut().enumerate() {
                for mesh in self.auxiliary.for_view(index) {
                    lighting.has_lit |= !mesh.unlit;
                    lighting.has_unlit |= mesh.unlit;
                    lighting.has_additive |= mesh.alpha_mode == AlphaMode2d::Additive;
                    lighting.has_normal_maps |= mesh.normal_candidate;
                }
            }
        }
        if (self.planning || stamp.submission_id.is_some())
            && self
                .custom_batches
                .iter()
                .any(|batches| !batches.is_empty())
        {
            self.draw_owners = DrawOwners::capture(&self.sprites, frame);
        }
        if capture_lighting && self.view_lighting.iter().any(|lighting| lighting.has_lit) {
            let sources = LightingSources::capture(world);
            for (view, lighting) in frame.views().iter().zip(&mut self.view_lighting) {
                if lighting.has_lit {
                    lighting.snapshot = sources.for_view(world, view);
                }
            }
        }
        self.shadow_extent = frame
            .views()
            .iter()
            .zip(&self.view_lighting)
            .filter_map(|(view, lighting)| lighting.shadow_grid(view).map(|grid| grid.extent))
            .reduce(|a, b| Extent2d {
                width: a.width.max(b.width),
                height: a.height.max(b.height),
            });
        if self.planning {
            self.planned_lighting
                .insert(key, self.view_lighting.clone());
        }
        self.clear_prepared();
    }

    fn needs_hdr(&self) -> bool {
        self.view_lighting
            .iter()
            .any(|lighting| lighting.snapshot.is_some())
    }

    fn requires_linear_scene(&self) -> bool {
        self.needs_hdr() || self.canvas.has_groups()
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        if let Some(error) = &self.particle_error {
            return Err(error.clone());
        }
        let previous = graph.scene_color();
        let seed_prior = matches!(view.load, ViewLoadOp::Load)
            || (matches!(view.load, ViewLoadOp::ClearViewport(_)) && graph.view_index() > 0);
        let (load, base_color) = if matches!(view.load, ViewLoadOp::ClearViewport(_)) {
            let cleared = graph.next_version(previous);
            let reads = seed_prior.then_some(previous);
            graph.add_pass(
                PassId("nara.2d.clear_viewport"),
                CLEAR_VIEWPORT,
                reads.as_slice(),
                &[cleared],
            );
            (true, cleared)
        } else {
            (matches!(view.load, ViewLoadOp::Load), previous)
        };
        let color = graph.next_version(base_color);
        let lighting = &self.view_lighting[graph.view_index()];
        self.stage_custom_pipelines(graph, view, lighting);
        let mut shadows = Vec::new();
        if lighting.shadow_grid(view).is_some()
            && let Some(extent) = self.shadow_extent
        {
            let names = ["2d.shadow_distance", "2d.shadow_seed_a", "2d.shadow_seed_b"];
            for (name, descriptor) in names.into_iter().zip(ShadowGrid::descriptors(extent)) {
                let (resource, first) = graph.shared_transient(name, descriptor)?;
                shadows.push(if first {
                    resource
                } else {
                    graph.next_version(resource)
                });
            }
        }
        if let Some(canvas) = self.canvas.get(graph.view_index()) {
            if canvas.depth > MAX_CANVAS_GROUP_DEPTH {
                return Err(WgpuRenderError::Capacity(
                    "2D canvas subtree exceeds the offscreen depth limit",
                ));
            }
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), graph.format())
            };
            let mut writes = vec![color];
            writes
                .extend((0..canvas.depth).map(|_| graph.transient("2d.canvas_group", descriptor)));
            if canvas.stencil {
                let stencil = PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    ..PooledTextureDescriptor::target(graph.extent(), STENCIL_FORMAT)
                };
                writes.push(graph.transient("2d.clip_stencil", stencil));
            }
            writes.extend(shadows);
            let prior = load.then_some(base_color);
            graph.add_pass(PassId("nara.2d.canvas"), CANVAS, prior.as_slice(), &writes);
        } else if lighting.snapshot.is_some() {
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), SOURCE_FORMAT)
            };
            let layer = graph.transient("2d.light_layer", descriptor);
            let mut sprite_writes = vec![layer];
            let mut writes = vec![color];
            // With normal maps the first sprite step builds the lighting field, and the
            // pre-lit color replay and final composite both consume the same distance texture.
            let shadow_read = if lighting.has_normal_maps {
                sprite_writes.extend_from_slice(&shadows);
                &shadows[..shadows.len().min(1)]
            } else {
                writes.extend_from_slice(&shadows);
                &[]
            };
            graph.add_pass(PassId("nara.2d.sprites"), SPRITE_LAYER, &[], &sprite_writes);
            let mut reads = vec![layer];
            if lighting.is_mixed() {
                let unlit = graph.transient("2d.unlit_layer", descriptor);
                graph.add_pass(PassId("nara.2d.unlit"), UNLIT_LAYER, shadow_read, &[unlit]);
                reads.push(unlit);
            }
            if load {
                reads.push(base_color);
            }
            reads.extend_from_slice(shadow_read);
            graph.add_pass(PassId("nara.2d.lighting"), LIGHTING, &reads, &writes);
        } else {
            let prior = load.then_some(base_color);
            graph.add_pass(
                PassId("nara.2d.sprites"),
                SPRITES,
                prior.as_slice(),
                &[color],
            );
        }
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if ctx.target.view.texture().sample_count() != 1 {
            return Err(WgpuRenderError::InvalidTarget(
                "2D views require a single-sampled scene attachment",
            ));
        }
        let index = ctx
            .frame
            .views()
            .iter()
            .position(|candidate| candidate.id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D view does not belong to this frame",
            ))?;
        if step == CLEAR_VIEWPORT {
            let ViewLoadOp::ClearViewport(clear_color) = view.load else {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D viewport clear requires ViewLoadOp::ClearViewport",
                ));
            };
            let viewport = view.viewport;
            if viewport.extent().is_empty()
                || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
                    > u64::from(ctx.target.extent.width)
                || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
                    > u64::from(ctx.target.extent.height)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "scene viewport is outside its attachment",
                ));
            }
            let target = pass.write(0)?.target;
            let preserve_outside = index > 0;
            let mut scene = self.native.borrow_mut();
            let native = NativeScene::get(&mut scene, ctx.gpu_context(), self.frame);
            return native.clear_viewport_color(
                ctx,
                target,
                viewport,
                clear_color,
                preserve_outside,
            );
        }
        if step == LIGHTING {
            let lighting = &self.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D lighting was not captured",
                ))?;
            let unlit = lighting
                .is_mixed()
                .then(|| pass.read(1).map(|read| read.target))
                .transpose()?;
            let mut layers = LightingLayers {
                lit: pass.read(0)?.target,
                unlit,
                separate_alpha: lighting.has_additive,
                shadow: None,
            };
            if lighting.has_normal_maps {
                let prepared = self.prepared[index].lighting.as_ref().ok_or(
                    WgpuRenderError::InvalidTarget("2D normal lighting was not prepared"),
                )?;
                return self
                    .lighting
                    .composite_prepared(ctx, view, &layers, prepared);
            }
            layers.shadow = shadow_views(lighting, view, pass, 1)?;
            return self.lighting.execute_layers(ctx, view, layers, snapshot);
        }
        let unlit_layer = match step {
            SPRITES | CANVAS => None,
            SPRITE_LAYER => Some(false),
            UNLIT_LAYER => Some(true),
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "unknown 2D render graph step",
                ));
            }
        };
        let viewport = view.viewport;
        if viewport.extent().is_empty()
            || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
                > u64::from(ctx.target.extent.width)
            || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
                > u64::from(ctx.target.extent.height)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "scene viewport is outside its attachment",
            ));
        }
        if !self.prepared_ready {
            // Custom pipeline creation already ran during planning. Choose completed candidates
            // and assemble each draw's bindings before opening the first sprite render pass.
            self.prepare_draws(ctx)?;
            self.prepared_ready = true;
        }
        let canvas = self.canvas.get(index).filter(|_| step == CANVAS);
        if (step == SPRITE_LAYER && self.view_lighting[index].has_normal_maps)
            || (step == CANVAS && self.view_lighting[index].forward())
        {
            let lighting = &self.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D normal lighting was not captured",
                ))?;
            let prepared = self.lighting.prepare_view(
                ctx,
                view,
                snapshot,
                shadow_views(
                    lighting,
                    view,
                    pass,
                    1 + canvas.map_or(0, |canvas| canvas.depth + usize::from(canvas.stencil)),
                )?,
            )?;
            let view_draws = &mut self.prepared[index];
            if let Some(native) = self.native.get_mut().as_ref()
                && let Some(layout) = native.pipelines.normal_layout.as_ref()
            {
                let flat = native
                    .textures
                    .flat_normal(nara_render_core::image::ImageColorSpace::Linear);
                for draw in &mut view_draws.draws {
                    if let Some(map) = &draw.normal_map {
                        draw.normal_binding = Some(
                            self.lighting
                                .bind_normal(ctx, &prepared, layout, map, flat)?,
                        );
                    }
                }
            }
            view_draws.lighting = Some(prepared);
        }
        let view_draws = self
            .prepared
            .get_mut(index)
            .ok_or(WgpuRenderError::InvalidTarget("2D view was not prepared"))?;
        let view = if unlit_layer.is_some() {
            ExtractedView {
                load: ViewLoadOp::Clear(Color::TRANSPARENT),
                ..*view
            }
        } else {
            *view
        };
        if let Some(canvas) = canvas {
            self.canvas.build_commands(
                index,
                &view,
                &self.sprites,
                self.auxiliary.for_view(index),
                view_draws,
            );
            let native = NativeScene::get(self.native.get_mut(), ctx.gpu_context(), self.frame);
            native
                .canvas
                .get_or_insert_with(|| CanvasComposite::new(ctx.device, self.frame))
                .record(ctx, pass, &view, canvas, view_draws)?;
        } else {
            let clip = RasterClip {
                scissor: view.viewport.into(),
                stencil: None,
            };
            draw_list(
                ctx.encoder,
                pass.write(0)?.target,
                &view,
                view_draws,
                &view_draws.draws,
                unlit_layer,
                clip,
            );
            ctx.record_draw_calls(view_draws.draws.len());
            ctx.record_world_instances(
                view_draws
                    .draws
                    .iter()
                    .map(|draw| draw.instances.len())
                    .sum(),
            );
        }
        if self.capture_picks && step != UNLIT_LAYER {
            if self
                .pick_epoch
                .as_ref()
                .is_none_or(|(epoch, _)| *epoch != ctx.epoch)
            {
                let gpu = ctx.gpu_context().clone();
                self.pick_epoch = Some((ctx.epoch, Arc::new(move || !gpu.is_lost())));
            }
            let (_, live) = self
                .pick_epoch
                .as_ref()
                .expect("recording has a pick epoch");
            let target = self
                .recorded_picks
                .entry(pick_key(ctx.frame))
                .or_insert_with(|| {
                    let mut target = PresentedTarget2d::capture(ctx.frame);
                    target.set_producer_live(Arc::downgrade(live));
                    target
                });
            if let Some(picks) = target.pick_list(view.id, self.auxiliary.layers(index)) {
                let append = |draws: &[Draw], picks: &mut Vec<PresentedPick2d>| {
                    capture_draw_picks(draws, &self.sprites, &self.auxiliary, index, picks);
                };
                if let Some(canvas) = canvas {
                    view_draws
                        .canvas_commands
                        .visit_draws(0, &mut |clip, draws| {
                            let start = picks.geometry.len();
                            append(draws, &mut picks.geometry);
                            if start != picks.geometry.len() {
                                picks.clipped_runs.push((start..picks.geometry.len(), clip));
                            }
                        });
                    if picks
                        .clipped_runs
                        .iter()
                        .any(|(_, clip)| clip.mask.is_some())
                    {
                        picks.masks.extend_from_slice(&canvas.masks);
                    }
                } else {
                    append(&view_draws.draws, &mut picks.geometry);
                }
            }
        }
        Ok(())
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.particle_simulation.finish(false);
        self.particle_device = ParticleDevice::default();
        self.particle_error = None;
        self.clear_capture();
        self.pick_epoch = None;
        self.planned_lighting.clear();
        self.pending_picks.clear();
        *self.native.get_mut() = None;
        self.lighting.clear_caches();
    }
}

fn pick_key(frame: &RenderFramePacket) -> (RenderTarget, RenderPresentationStamp) {
    (frame.target().logical_id(), frame.presentation_stamp())
}

impl RenderPresentationHook for SpriteTilePass {
    fn on_window_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        if let Some(picks) = self.recorded_picks.remove(&key) {
            self.pending_picks.insert(key, picks);
        }
    }

    fn on_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        self.pending_picks
            .remove(&(RenderTarget::Window(window), stamp));
    }

    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let picks = self.pending_picks.remove(&pick_key(frame));
        Self::publish_picks(world, frame, picks);
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        let picks = self.recorded_picks.remove(&key);
        Self::publish_picks(world, frame, picks);
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.lighting.retire_target(target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, stamp);
        }
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        let target = RenderTarget::Window(window);
        self.lighting.retire_target(target);
        self.pending_picks
            .retain(|(pending, _), _| *pending != target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, None);
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.clear_capture();
        self.pending_picks.clear();
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.clear();
        }
    }
}

#[derive(Clone, Default)]
struct ViewLighting {
    has_lit: bool,
    has_unlit: bool,
    has_additive: bool,
    has_normal_maps: bool,
    snapshot: Option<LightingSnapshot2d>,
    canvas: bool,
    stencil: bool,
}

impl ViewLighting {
    fn is_mixed(&self) -> bool {
        self.snapshot.is_some() && (self.has_unlit || self.has_additive || self.has_normal_maps)
    }

    fn normal_mapped(&self, batch: &SpriteBatch) -> bool {
        self.snapshot.is_some() && batch.normal_candidate()
    }

    fn normal_mapped_multi(&self, mesh: &ExtractedMultiMesh2d) -> bool {
        self.snapshot.is_some() && !matches!(mesh.normal, NormalMapState::Absent)
    }

    fn forward(&self) -> bool {
        self.canvas && self.snapshot.is_some()
    }

    fn shadow_grid(&self, view: &ExtractedView) -> Option<ShadowGrid> {
        ShadowGrid::for_view(view, self.snapshot.as_ref()?)
    }

    fn draw_target(&self, scene_format: wgpu::TextureFormat) -> (wgpu::TextureFormat, bool, bool) {
        if self.canvas {
            return (scene_format, false, false);
        }
        (
            if self.snapshot.is_some() {
                SOURCE_FORMAT
            } else {
                scene_format
            },
            self.is_mixed(),
            self.snapshot.is_some() && self.has_additive,
        )
    }
}

fn shadow_views(
    lighting: &ViewLighting,
    view: &ExtractedView,
    pass: GraphPass<'_>,
    start: usize,
) -> Result<Option<ShadowViews>, WgpuRenderError> {
    if lighting.shadow_grid(view).is_none() {
        return Ok(None);
    }
    Ok(Some(ShadowViews {
        distance: pass.write(start)?.target.view.clone(),
        seeds: [
            pass.write(start + 1)?.target.view.clone(),
            pass.write(start + 2)?.target.view.clone(),
        ],
    }))
}

impl SpriteBatch {
    fn normal_candidate(&self) -> bool {
        !self.unlit
            && self.kind == SpriteBatchKind::Sprite
            && self.tile_chunk.is_none()
            && !matches!(self.normal_map, NormalMapState::Absent)
    }
}

fn capture_draw_picks(
    draws: &[Draw],
    sprites: &SpriteBatches,
    meshes: &GeometryQueue,
    view: usize,
    picks: &mut Vec<PresentedPick2d>,
) {
    let mut quads = sprites.picks.as_ref();
    for draw in draws {
        match draw.source {
            DrawSource::Sprite(start) => {
                let end = DrawPosition(start.0, start.1 + draw.instances.len());
                quads = &quads[quads.partition_point(|quad| quad.position < start)..];
                let (visible, rest) =
                    quads.split_at(quads.partition_point(|quad| quad.position < end));
                picks.extend(visible.iter().cloned().map(PresentedPick2d::Quad));
                quads = rest;
            }
            DrawSource::Aux(index) => {
                if let Some(mesh) = meshes.pick(view, index) {
                    picks.push(PresentedPick2d::Mesh(mesh));
                }
            }
        }
    }
}

#[derive(Default)]
struct PreparedView {
    draws: Vec<Draw>,
    canvas_commands: CanvasCommands,
    view_binding: Option<wgpu::BindGroup>,
    canvas_uniforms: Option<wgpu::Buffer>,
    immediates: Option<WgpuTileView>,
    lighting: Option<PreparedLighting>,
}

struct NativeScene {
    gpu: GpuContext,
    frame: u64,
    textures: SpriteTextureCache,
    pipelines: Pipelines,
    materials: LastGoodMaterials,
    diagnostics: MaterialDrawDiagnostics2d,
    tiles: TileBuffers,
    meshes: MeshBuffers2d,
    palettes: skin::PaletteBuffers,
    multi_meshes: MultiMeshBuffers,
    multi_mesh_uniforms: UniformBindings,
    tile_projection: Projection,
    uniforms: UniformBindings,
    canvas: Option<CanvasComposite>,
    clear_shader: Option<wgpu::ShaderModule>,
    clear_pipelines: RenderPipelineCache<wgpu::TextureFormat>,
}

impl NativeScene {
    fn get<'a>(scene: &'a mut Option<Self>, gpu: &GpuContext, frame: u64) -> &'a mut Self {
        let device = gpu.device();
        if scene
            .as_ref()
            .is_some_and(|native| native.gpu.epoch() != gpu.epoch())
        {
            *scene = None;
        }
        scene.get_or_insert_with(|| Self {
            gpu: gpu.clone(),
            frame,
            textures: SpriteTextureCache::new(device, gpu.queue()),
            pipelines: Pipelines::default(),
            materials: LastGoodMaterials::default(),
            diagnostics: MaterialDrawDiagnostics2d::default(),
            tiles: TileBuffers::default(),
            meshes: MeshBuffers2d::default(),
            palettes: skin::PaletteBuffers::default(),
            multi_meshes: MultiMeshBuffers::default(),
            multi_mesh_uniforms: UniformBindings::default(),
            tile_projection: Projection::for_tiles(device),
            uniforms: UniformBindings::default(),
            canvas: None,
            clear_shader: None,
            clear_pipelines: RenderPipelineCache::new(device, 8),
        })
    }

    fn clear_viewport_color(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
        color: Color,
        preserve_outside: bool,
    ) -> Result<(), WgpuRenderError> {
        let shader = self.clear_shader.get_or_insert_with(|| {
            ctx.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_2d_viewport_clear"),
                    source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
                })
        });
        let (pipeline, ()) =
            self.clear_pipelines
                .get_or_try_create(target.format, self.frame, |device| {
                    let target_state = Some(wgpu::ColorTargetState {
                        format: target.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    });
                    Ok((
                        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                            label: Some("nara_2d_viewport_clear_color"),
                            layout: None,
                            vertex: wgpu::VertexState {
                                module: shader,
                                entry_point: Some("vs_fullscreen"),
                                compilation_options: Default::default(),
                                buffers: &[],
                            },
                            fragment: Some(wgpu::FragmentState {
                                module: shader,
                                entry_point: Some("fs_clear_color"),
                                compilation_options: Default::default(),
                                targets: &[target_state],
                            }),
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: Default::default(),
                            multiview_mask: None,
                            cache: None,
                        }),
                        (),
                    ))
                })?;
        let linear = premultiplied_clear_color(color);
        let rgba = [
            linear.r as f32,
            linear.g as f32,
            linear.b as f32,
            linear.a as f32,
        ];
        let uniform = ctx.upload_buffer(
            "nara_2d_viewport_clear_color",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let binding = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_2d_viewport_clear_color"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 2,
                resource: uniform.as_entire_binding(),
            }],
        });
        let load = if preserve_outside {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass = begin_color_pass(ctx.encoder, target.view, "nara_2d_clear_viewport", load);
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            viewport.physical_x,
            viewport.physical_y,
            viewport.physical_width,
            viewport.physical_height,
        );
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        ctx.record_draw_calls(1);
        Ok(())
    }

    fn bind_view(
        &mut self,
        ctx: &RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
        offset: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let layout =
            self.pipelines.view_layout.as_ref().ok_or_else(|| {
                WgpuRenderError::Validation("the 2D view layout is missing".into())
            })?;
        Ok(self.uniforms.bind(
            ctx.device,
            layout,
            wgpu::BufferBinding {
                buffer,
                offset,
                size: wgpu::BufferSize::new(VIEW_UNIFORM_BYTES),
            },
            Vec::new(),
            self.frame,
        ))
    }

    fn pipeline_key(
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
        );
        key.normal_mapped = normal_mapped;
        key.flat_lit = lighting.forward() && !batch.unlit && !normal_mapped;
        key.stencil = lighting.stencil;
        key
    }

    fn prepare_draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        geometry: &BatchGeometry<'_>,
        buffer: &wgpu::Buffer,
        uniform: Option<(&wgpu::Buffer, u64)>,
        (key, active): (DrawPipelineKey, Option<&BoundMaterial>),
    ) -> Result<Draw, WgpuRenderError> {
        let batch = geometry.batch;
        let (pipelines, texture, material) = if let Some(active) = active {
            let (buffer, offset) = uniform.ok_or_else(|| {
                WgpuRenderError::Validation(
                    "the selected 2D material has no uniform binding".into(),
                )
            })?;
            let size = active.capture.binding.uniform_bytes().len() as u64;
            let material = self.uniforms.bind(
                ctx.device,
                &active.pipelines.layout,
                wgpu::BufferBinding {
                    buffer,
                    offset,
                    size: wgpu::BufferSize::new(size),
                },
                active.views.clone(),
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
                    .stock(ctx.device, &self.textures.layout, key, self.frame)?;
            let texture = self.textures.bind(
                ctx,
                batch.image.as_ref(),
                batch.material.sampler,
                self.frame,
            )?;
            (pipelines, texture, None)
        };
        let DrawPipelines { color, coverage } = pipelines;
        let normal_map = (key.normal_mapped || key.flat_lit)
            .then(|| self.textures.normal_view(ctx, &batch.normal_map))
            .transpose()?;
        Ok(Draw {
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
            normal_map,
            normal_binding: None,
            view_binding: None,
            view_uniform_offset: None,
            immediates: None,
        })
    }
}

fn pack_uniforms(
    bytes: &mut Vec<u8>,
    geometry: &mut FrameGeometry<'_>,
    views: &[ExtractedView],
    time: Option<CapturedRenderTime>,
    tile_projection: Projection,
    alignment: u32,
) -> Result<(), WgpuRenderError> {
    let alignment = alignment.max(4) as usize;
    bytes.clear();
    let mut material_offsets = HashMap::new();
    for (geometry, view) in geometry.views.iter_mut().zip(views) {
        let mut shifted_views = HashMap::new();
        for draw in &mut geometry.batches {
            let material = draw.batch.material_extension.as_ref();
            let projection = tile_projection.for_batch(draw.batch);
            if projection.needs_view_uniform(material.is_some()) {
                let translation = draw
                    .batch
                    .tile_chunk
                    .as_ref()
                    .map_or(Vec2::ZERO, |chunk| chunk.world_translation);
                if projection == Projection::TileUniform && translation != Vec2::ZERO {
                    let key = translation.to_array().map(f32::to_bits);
                    let offset = match shifted_views.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                            append_view_uniform(bytes, alignment, view, time, translation)?,
                        ),
                    };
                    draw.shifted_view_offset = Some(offset);
                } else if geometry.uniform_offset.is_none() {
                    geometry.uniform_offset = Some(append_view_uniform(
                        bytes,
                        alignment,
                        view,
                        time,
                        Vec2::ZERO,
                    )?);
                }
            }
            let Some(material) = material else {
                continue;
            };
            let offset =
                match material_offsets.entry(std::sync::Arc::as_ptr(material)) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                        append_uniform(bytes, alignment, material.binding.uniform_bytes())?,
                    ),
                };
            draw.uniform_offset = Some(offset);
        }
    }
    Ok(())
}

fn append_view_uniform(
    bytes: &mut Vec<u8>,
    alignment: usize,
    view: &ExtractedView,
    time: Option<CapturedRenderTime>,
    world_translation: Vec2,
) -> Result<u64, WgpuRenderError> {
    let mut uniform = WgpuViewUniform::capture(view, time).ok_or(
        WgpuRenderError::InvalidTarget("a scene batch requires a 2D view"),
    )?;
    if world_translation != Vec2::ZERO
        && let Some(mapping) = view.mapping_2d()
    {
        let translation = mapping.world_to_clip(world_translation);
        uniform.world_to_clip[2][..2].copy_from_slice(&translation.to_array());
    }
    append_uniform(bytes, alignment, bytemuck::bytes_of(&uniform))
}

fn append_uniform(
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

#[derive(Clone, Copy)]
enum DrawSource {
    Sprite(DrawPosition),
    Aux(usize),
}

#[derive(Clone)]
enum DrawGeometry {
    Quads(wgpu::Buffer),
    Indexed {
        vertices: wgpu::Buffer,
        indices: Indices,
    },
    Indirect {
        args: wgpu::Buffer,
        binding: wgpu::BindGroup,
    },
}

#[derive(Clone)]
struct Draw {
    source: DrawSource,
    pipeline: wgpu::RenderPipeline,
    coverage_pipeline: Option<wgpu::RenderPipeline>,
    unlit: bool,
    projection: Projection,
    geometry: DrawGeometry,
    instances: Range<u32>,
    texture: wgpu::BindGroup,
    material: Option<wgpu::BindGroup>,
    normal_map: Option<wgpu::TextureView>,
    normal_binding: Option<wgpu::BindGroup>,
    view_binding: Option<wgpu::BindGroup>,
    view_uniform_offset: Option<u32>,
    immediates: Option<WgpuTileView>,
}

#[derive(Clone, Copy)]
struct RasterClip<'a> {
    scissor: Scissor,
    stencil: Option<&'a wgpu::TextureView>,
}

fn draw_list(
    encoder: &mut wgpu::CommandEncoder,
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
    clip: RasterClip<'_>,
) {
    if draws.is_empty() && view.load == ViewLoadOp::Load {
        return;
    }
    let mut load = view.load;
    let mut remaining = draws;
    loop {
        // The current WGPU DX12 encoder carries dirty immediate values across pipeline
        // layouts in one pass. Keep immediate and ordinary layouts in separate passes.
        let count = remaining.first().map_or(0, |first| {
            let immediate = first.projection == Projection::TileImmediate;
            remaining
                .iter()
                .take_while(|draw| (draw.projection == Projection::TileImmediate) == immediate)
                .count()
        });
        let (run, next) = remaining.split_at(count);
        draw_run(
            encoder,
            target.view,
            &ExtractedView { load, ..*view },
            prepared,
            run,
            unlit_layer,
            clip,
        );
        if next.is_empty() {
            break;
        }
        load = ViewLoadOp::Load;
        remaining = next;
    }
}

fn draw_run(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    view: &ExtractedView,
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
    clip: RasterClip<'_>,
) {
    let load = match view.load {
        ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
        ViewLoadOp::Load | ViewLoadOp::ClearViewport(_) => wgpu::LoadOp::Load,
    };
    let mut pass = if let Some(stencil) = clip.stencil {
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nara_2d_masked_sprite_tile"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: None,
            }),
            ..Default::default()
        })
    } else {
        begin_color_pass(encoder, target, "nara_sprite_tile", load)
    };
    let ViewportRect {
        physical_x,
        physical_y,
        physical_width,
        physical_height,
    } = view.viewport;
    pass.set_viewport(
        physical_x as f32,
        physical_y as f32,
        physical_width as f32,
        physical_height as f32,
        0.0,
        1.0,
    );
    clip.scissor.apply(&mut pass);
    if clip.stencil.is_some() {
        pass.set_stencil_reference(1);
    }
    let mut pipeline = None;
    let mut immediates = None;
    for draw in draws {
        let selected = draw
            .coverage_pipeline
            .as_ref()
            .filter(|_| unlit_layer.is_some_and(|unlit| unlit != draw.unlit))
            .unwrap_or(&draw.pipeline);
        if pipeline != Some(selected) {
            pass.set_pipeline(selected);
            // A change in lower slots can invalidate Vulkan's higher descriptor sets even
            // when the next draw uses the same normal group. Force WGPU to bind it again.
            if draw.normal_binding.is_some() {
                pass.set_bind_group(3, None, &[]);
            }
            pipeline = Some(selected);
            immediates = None;
        }
        if draw.projection == Projection::TileImmediate {
            let tile_view = draw.immediates.as_ref().or(prepared.immediates.as_ref());
            if tile_view != immediates
                && let Some(tile_view) = tile_view
            {
                pass.set_immediates(0, bytemuck::bytes_of(tile_view));
                immediates = Some(tile_view);
            }
        }
        pass.set_bind_group(0, &draw.texture, &[]);
        if let Some(material) = &draw.material {
            pass.set_bind_group(1, material, &[]);
        }
        if let DrawGeometry::Indirect { binding, .. } = &draw.geometry {
            pass.set_bind_group(1, binding, &[]);
        }
        if draw.projection.needs_view_uniform(draw.material.is_some())
            && let Some(view) = draw
                .view_binding
                .as_ref()
                .or(prepared.view_binding.as_ref())
        {
            pass.set_bind_group(2, view, draw.view_uniform_offset.as_slice());
        }
        if let Some(normal) = &draw.normal_binding {
            pass.set_bind_group(3, normal, &[]);
        }
        match &draw.geometry {
            DrawGeometry::Quads(buffer) => {
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..6, draw.instances.clone());
            }
            DrawGeometry::Indexed { vertices, indices } => {
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.set_vertex_buffer(1, indices.transforms.slice(..));
                pass.set_index_buffer(indices.buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..indices.count, 0, draw.instances.clone());
            }
            DrawGeometry::Indirect { args, .. } => pass.draw_indirect(args, 0),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/sprite_tile/tests/mod.rs"]
mod tests;
