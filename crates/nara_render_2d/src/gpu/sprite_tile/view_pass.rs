use std::sync::Arc;

use nara_app::VirtualTime;
use nara_asset::Handle;
use nara_ecs::World;
use nara_render_core::{
    Color, Extent2d, ExtractedView, PresentedSpritePicks2d, RenderFramePacket, RenderFrameTarget,
    RenderImage2d, RenderPresentationStamp, RenderTarget, ViewLoadOp,
    gpu::{
        GpuContext, GraphResourceKey, PooledTextureDescriptor, RenderPassContext,
        RenderPresentationHook, RenderViewPass, ViewGraph, ViewPassResources, ViewStepId,
        WgpuRenderError, multisampled_color_descriptor,
    },
    graph::PassId,
};
use nara_window::WindowId;

use crate::{
    material::AlphaMode,
    sprite_render::{
        batching::SpriteBatches,
        presentation::{PresentedPick2d, PresentedTarget2d},
        scene::ExtractedScene2d,
    },
};

use super::super::lighting::{LightingLayers, SOURCE_FORMAT, ShadowGrid};
use super::{
    Draw, DrawOwners, DrawPosition, DrawSource, GeometryQueue, LightingTier,
    MaterialDrawDiagnostics2d, NativeScene, ParticleDevice, SpriteTilePass, ViewLighting,
    canvas::{CanvasComposite, MAX_CANVAS_GROUP_DEPTH, STENCIL_FORMAT},
    draw::{RasterClip, draw_list},
    pick_key,
    view_msaa::{self, MSAA_SAMPLES, ViewMsaa},
};

const SPRITES: ViewStepId = ViewStepId::new("sprites");
const SPRITE_LAYER: ViewStepId = ViewStepId::new("sprite_layer");
const LIGHTING: ViewStepId = ViewStepId::new("lighting");
const UNLIT_LAYER: ViewStepId = ViewStepId::new("unlit_layer");
const CLEAR_VIEWPORT: ViewStepId = ViewStepId::new("clear_viewport");
const CANVAS: ViewStepId = ViewStepId::new("canvas");
const MSAA_PREFILL: ViewStepId = ViewStepId::new("msaa_prefill");
const MSAA_RESOLVE: ViewStepId = ViewStepId::new("msaa_resolve");

pub(super) mod texture {
    use super::GraphResourceKey;

    pub(in crate::gpu::sprite_tile) const SCENE: GraphResourceKey = GraphResourceKey::SCENE_COLOR;
    pub(in crate::gpu::sprite_tile) const LIT: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "2d.light_layer");
    pub(in crate::gpu::sprite_tile) const UNLIT: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "2d.unlit_layer");
    pub(in crate::gpu::sprite_tile) const CANVAS_GROUP: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "2d.canvas_group");
    pub(in crate::gpu::sprite_tile) const BACK_BUFFER: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "nara.2d.back_buffer");
    pub(in crate::gpu::sprite_tile) const STENCIL: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "2d.clip_stencil");
    pub(super) const MSAA_COLOR: GraphResourceKey =
        GraphResourceKey::new("nara.2d", "2d.msaa_color");
    pub(in crate::gpu::sprite_tile) const SHADOWS: [GraphResourceKey; 2] = [
        GraphResourceKey::new("nara.2d", "2d.shadow_seed_a"),
        GraphResourceKey::new("nara.2d", "2d.shadow_seed_b"),
    ];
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
        self.image_producers.clear();
        self.image_producers.extend(
            frames
                .iter()
                .map(|packet| packet.target().logical_id())
                .filter(|target| matches!(target, RenderTarget::Image(_))),
        );
        if let Some(native) = self.native.get_mut() {
            native.materials.retain(world, frames, complete, self.frame);
            native.tiles.prune_hidden(world);
            self.particle_device.attach(world, &native.gpu);
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(native) = self.native.get_mut() {
            native.pipelines.finish_submission();
            native.staging.finish_frame();
            native.reset_cutoffs();
            native.cutoff_usage.trim_vec(&mut native.cutoff_values);
            native.tiles.finish_frame();
        }
        self.uniform_bytes.clear();
        self.uniform_usage.trim_vec(&mut self.uniform_bytes);
        for view in &mut self.prepared {
            view.draw_usage.trim_vec(&mut view.draws);
        }
        self.particle_simulation.finish(submitted);
        self.captures.clear();
        if !self.auxiliary.particles.is_empty() {
            self.clear_prepared();
            self.auxiliary.particles.clear();
        }
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let target = pick_key(frame).0;
        self.view_diagnostics.retain(|(id, _), _| *id != target);
        if !submitted {
            self.particle_simulation.discard_target(frame);
            self.lighting.discard_target(target);
        }
    }

    fn on_removed(&mut self) {
        self.clear_caches();
    }

    fn begin_frame(&mut self, _: &World, _: &[&RenderFramePacket]) {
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
            native.clear_groups.begin_frame();
            if let Some(canvas) = &mut native.canvas {
                canvas.prune(self.frame);
            }
        }
    }

    fn begin_target(&mut self, target: RenderFrameTarget) {
        self.select_capture(target.logical_id());
    }

    fn abort_frame(&mut self) {
        if let Some(native) = self.native.get_mut() {
            native.pipelines.finish_submission();
        }
        self.particle_simulation.finish(false);
        self.clear_capture();
        self.lighting.abort_frame();
    }

    fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
    ) {
        self.select_capture(frame.target().logical_id());
        self.diagnostics = world
            .get_resource::<MaterialDrawDiagnostics2d>()
            .cloned()
            .unwrap_or_default();
        self.capture_picks = world.contains_resource::<PresentedSpritePicks2d>();
        let fallback = ExtractedScene2d::default();
        let scene = world
            .get_resource::<ExtractedScene2d>()
            .unwrap_or(&fallback);
        let effects = world.get_resource();
        let batches = world.get_resource::<SpriteBatches>();
        self.sprites = batches.map_or_else(SpriteBatches::default, |batches| {
            batches.for_packet(scene, effects, frame)
        });
        self.canvas.capture(scene, effects, frame, &self.sprites);
        self.particle_time = frame
            .captured_time()
            .map(|captured| captured.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.globals = nara_render_data::GlobalShaderParams::from_environment(
            &scene
                .environment
                .current(self.particle_time.elapsed_seconds()),
            [0.0; 3],
        );
        {
            let particles = self.particle_device.prepared();
            self.particle_error = particles
                .as_ref()
                .and_then(|particles| particles.error.clone());
            self.auxiliary.capture(
                world,
                scene,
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
        self.view_lighting.clear();
        self.view_lighting
            .resize_with(frame.views().len(), ViewLighting::default);
        let gpu = self.native.get_mut().as_ref().map(|native| &native.gpu);
        let tier = gpu.map_or(LightingTier::Tiled, LightingTier::for_gpu);
        let (hdr, msaa_supported) = gpu.map_or((true, false), view_msaa::hdr_support);
        for ((index, lighting), view) in
            self.view_lighting.iter_mut().enumerate().zip(frame.views())
        {
            let canvas = self.canvas.get(index);
            lighting.canvas = canvas.is_some();
            lighting.stencil = canvas.is_some_and(|canvas| canvas.stencil);
            lighting.tier = tier;
            lighting.hdr = hdr;
            lighting.msaa = ViewMsaa::select(
                scene.view(view).raster.msaa,
                canvas,
                lighting.lighting_tier(),
                msaa_supported,
            );
        }
        let has_surfaces = self.sprites.has_any_surfaces();
        let mut owner_offset = 0;
        for (index, batch) in self.sprites.as_slice().iter().enumerate() {
            let owner_range = owner_offset..owner_offset + batch.instances.len();
            owner_offset = owner_range.end;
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
                let lighting = &mut self.view_lighting[view];
                lighting.has_lit |= !batch.unlit;
                lighting.has_unlit |= batch.unlit;
                lighting.has_normal_maps |= batch.normal_candidate();
                lighting.has_additive |=
                    batch.material.alpha_mode == AlphaMode::Blend(nara_asset::BlendMode::Additive);
                if has_surfaces && !lighting.has_receiver_surfaces {
                    lighting.has_receiver_surfaces = self
                        .sprites
                        .owners
                        .as_deref()
                        .and_then(|owners| owners.get(owner_range))
                        .is_some_and(|owners| {
                            owners.iter().any(|owner| {
                                self.sprites
                                    .surface_for(*owner, batch.kind)
                                    .is_some_and(|surface| surface.authored)
                            })
                        });
                }
                if batch.material_extension.is_some() {
                    self.custom_batches[view].push(index);
                }
            }
        }
        for (index, lighting) in self.view_lighting.iter_mut().enumerate() {
            for mesh in self.auxiliary.for_view(index) {
                lighting.has_lit |= !mesh.unlit;
                lighting.has_unlit |= mesh.unlit;
                lighting.has_additive |=
                    mesh.alpha_mode == AlphaMode::Blend(nara_asset::BlendMode::Additive);
                lighting.has_normal_maps |= mesh.normal_candidate;
                lighting.has_receiver_surfaces |= mesh.surface_candidate;
            }
        }
        if self
            .custom_batches
            .iter()
            .any(|batches| !batches.is_empty())
        {
            self.draw_owners = DrawOwners::capture(&self.sprites, frame);
        }
        if tier != LightingTier::Unlit
            && self
                .view_lighting
                .iter()
                .any(|lighting| lighting.has_lit || lighting.needs_neutral_snapshot())
        {
            for (index, (view, lighting)) in frame
                .views()
                .iter()
                .zip(&mut self.view_lighting)
                .enumerate()
            {
                let settings = scene.view(view);
                let snapshot = if lighting.needs_neutral_snapshot() {
                    scene.lights.for_view_or_neutral(view, settings)
                } else if lighting.has_lit {
                    scene.lights.select_view(view, settings)
                } else {
                    None
                };
                if let (Some(gpu), Some(snapshot)) = (gpu, snapshot.as_ref()) {
                    lighting.tier = LightingTier::for_view(gpu, view, snapshot);
                }
                if lighting.tier != tier {
                    lighting.msaa = ViewMsaa::select(
                        settings.raster.msaa,
                        self.canvas.get(index),
                        lighting.tier,
                        msaa_supported,
                    );
                }
                lighting.set_snapshot(snapshot.filter(|_| lighting.tier != LightingTier::Unlit));
            }
        }
        let device_limits = gpu.map(|g| g.device().limits());
        self.shadow_extent = frame
            .views()
            .iter()
            .zip(&self.view_lighting)
            .filter_map(|(view, lighting)| {
                lighting
                    .shadow_grid(view, device_limits.as_ref())
                    .map(|grid| grid.extent)
            })
            .reduce(|a, b| Extent2d {
                width: a.width.max(b.width),
                height: a.height.max(b.height),
            });
        self.collect_2d_mip_demands(frame);
        self.clear_prepared();
    }

    fn collect_mip_demands(&self, out: &mut Vec<nara_render_core::gpu::ImageMipDemand>) {
        out.extend(self.mip_demands.iter().copied());
        for capture in self.captures.values() {
            out.extend(capture.mip_demands.iter().copied());
        }
    }

    fn needs_hdr(&self) -> bool {
        self.view_lighting
            .iter()
            .any(|lighting| lighting.hdr && lighting.snapshot.is_some())
    }

    fn requires_linear_scene(&self) -> bool {
        self.needs_hdr() || self.canvas.needs_linear_scene()
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _: &wgpu::Device,
        _: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        let fallback = ExtractedScene2d::default();
        let scene = world
            .get_resource::<ExtractedScene2d>()
            .unwrap_or(&fallback);
        let effects = world.get_resource();
        let batches = world
            .get_resource::<SpriteBatches>()
            .map_or_else(SpriteBatches::default, |batches| {
                batches.for_packet(scene, effects, frame)
            });
        let mut canvas = super::CanvasViews::default();
        canvas.capture(scene, effects, frame, &batches);
        for (index, batch) in batches.as_slice().iter().enumerate() {
            if let Some(view) = frame.local_view_index(batch.view_index)
                && canvas
                    .sprite_runs(
                        view,
                        &batches,
                        DrawPosition(index, 0),
                        batch.instances.len(),
                    )
                    .next()
                    .is_some()
            {
                batch.frame_images().for_each(&mut *read);
            }
        }
        GeometryQueue::read_frame_images(
            world,
            scene,
            frame,
            &batches,
            &mut canvas,
            |image| self.image_producers.contains(&RenderTarget::Image(image)),
            read,
        );
        Ok(())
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
        let lighting = &self.view_lighting[graph.pipeline_view_index()];
        self.stage_custom_pipelines(graph, view, lighting)?;
        let samples = lighting.sample_count(graph.format());
        let (draw_color, prior) = if samples == MSAA_SAMPLES {
            let scratch = graph.transient(
                texture::MSAA_COLOR,
                multisampled_color_descriptor(graph.extent(), SOURCE_FORMAT, samples),
            );
            let (target, prior) = if load {
                graph.add_pass(
                    PassId("nara.2d.msaa_prefill"),
                    MSAA_PREFILL,
                    &[base_color],
                    &[scratch],
                );
                (graph.next_version(scratch), Some(scratch))
            } else {
                (scratch, None)
            };
            (target.with_key(texture::SCENE), prior)
        } else {
            (color, load.then_some(base_color))
        };
        let mut shadows = Vec::new();
        let device_limits = self
            .native
            .borrow()
            .as_ref()
            .map(|native| native.gpu.device().limits());
        if lighting.shadow_grid(view, device_limits.as_ref()).is_some()
            && let Some(extent) = self.shadow_extent
        {
            for (key, descriptor) in texture::SHADOWS
                .into_iter()
                .zip(ShadowGrid::descriptors(extent).into_iter().skip(1))
            {
                let (resource, first) = graph.shared_transient(key.name, key, descriptor)?;
                shadows.push(if first {
                    resource
                } else {
                    graph.next_version(resource)
                });
            }
        }
        if let Some(canvas) = self.canvas.get(graph.pipeline_view_index()) {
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
            let mut writes = vec![draw_color];
            writes
                .extend((0..canvas.depth).map(|layer| {
                    graph.transient(texture::CANVAS_GROUP.indexed(layer), descriptor)
                }));
            if !canvas.copies.is_empty() {
                writes.push(graph.transient(
                    texture::BACK_BUFFER,
                    PooledTextureDescriptor {
                        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                        ..PooledTextureDescriptor::target(view.viewport.extent(), graph.format())
                    },
                ));
            }
            if canvas.stencil {
                let stencil = PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    ..PooledTextureDescriptor::target(graph.extent(), STENCIL_FORMAT)
                };
                writes.push(graph.transient(texture::STENCIL, stencil));
            }
            writes.extend(shadows);
            graph.add_pass(PassId("nara.2d.canvas"), CANVAS, prior.as_slice(), &writes);
        } else if lighting.composited() {
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), SOURCE_FORMAT)
            };
            let layer = graph.transient(texture::LIT, descriptor);
            let mut writes = vec![color];
            writes.extend(shadows);
            graph.add_pass(PassId("nara.2d.sprites"), SPRITE_LAYER, &[], &[layer]);
            let mut reads = vec![layer];
            if lighting.is_mixed() {
                let unlit = graph.transient(texture::UNLIT, descriptor);
                graph.add_pass(PassId("nara.2d.unlit"), UNLIT_LAYER, &[], &[unlit]);
                reads.push(unlit);
            }
            reads.extend(prior);
            graph.add_pass(PassId("nara.2d.lighting"), LIGHTING, &reads, &writes);
        } else {
            let mut writes = vec![draw_color];
            writes.extend(shadows);
            graph.add_pass(
                PassId("nara.2d.sprites"),
                SPRITES,
                prior.as_slice(),
                &writes,
            );
        }
        if samples == MSAA_SAMPLES {
            graph.add_pass(
                PassId("nara.2d.msaa_resolve"),
                MSAA_RESOLVE,
                &[draw_color.with_key(texture::MSAA_COLOR)],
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
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if ctx.target.view.texture().sample_count() != 1 {
            return Err(WgpuRenderError::InvalidTarget(
                "2D views require a single-sampled scene attachment",
            ));
        }
        if step == MSAA_PREFILL {
            return self.msaa_pipelines.prefill(
                ctx,
                pass.read(texture::SCENE)?.target,
                pass.write(texture::MSAA_COLOR)?.target,
                self.frame,
            );
        }
        if step == MSAA_RESOLVE {
            view_msaa::resolve(
                ctx.encoder,
                pass.read(texture::MSAA_COLOR)?.target,
                pass.write(texture::SCENE)?.target,
            );
            return Ok(());
        }
        let index = ctx
            .frame
            .views()
            .iter()
            .position(|candidate| candidate.id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D view does not belong to this frame",
            ))?;
        if matches!(step, SPRITES | CANVAS | LIGHTING) {
            let lighting = &self.view_lighting[index];
            let diagnostic = lighting
                .msaa
                .for_format(ctx.target.format)
                .diagnostic(lighting.lighting_tier());
            self.view_diagnostics
                .insert((ctx.frame.target().logical_id(), view.id), diagnostic);
        }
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
            let target = pass.write(texture::SCENE)?.target;
            let preserve_outside = pass.has_read(texture::SCENE);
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
                .then(|| pass.read(texture::UNLIT))
                .transpose()?;
            let lit = pass.read(texture::LIT)?;
            let mut layers = LightingLayers {
                residency: [lit.allocation_id, unlit.and_then(|read| read.allocation_id)],
                lit: lit.target,
                unlit: unlit.map(|read| read.target),
                separate_alpha: lighting.has_additive,
                shadow: None,
            };
            let limits = ctx.device.limits();
            layers.shadow = shadow_views(lighting, view, Some(&limits), pass)?;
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
        if matches!(step, SPRITES | CANVAS) && self.view_lighting[index].forward() {
            let lighting = &self.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D forward lighting was not captured",
                ))?;
            let limits = ctx.device.limits();
            let prepared = self.lighting.prepare_view(
                ctx,
                view,
                snapshot,
                shadow_views(lighting, view, Some(&limits), pass)?,
            )?;
            self.bind_draw_lighting(ctx, index, &prepared)?;
        }
        let canvas = self.canvas.get(index).filter(|_| step == CANVAS);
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
            if !canvas.copies.is_empty() {
                let snapshot = pass.write(texture::BACK_BUFFER)?.target.view;
                view_draws.canvas_commands.bind_snapshots(0, &mut |draw| {
                    if let DrawSource::Sprite(start) = draw.source
                        && self.canvas.samples_copy(index, &self.sprites, start)
                    {
                        let batch = &self.sprites.as_slice()[start.0];
                        draw.texture = native.textures.bind_view(
                            ctx,
                            snapshot.clone(),
                            batch.material.sampler,
                            self.frame,
                        );
                        if draw.material.is_none() {
                            let lighting = &self.view_lighting[index];
                            let mut key = native.pipeline_key(
                                batch,
                                lighting.draw_target(ctx.target.format),
                                lighting,
                            );
                            key.premultiplied_texture = true;
                            draw.pipeline = native
                                .pipelines
                                .stock(
                                    ctx.device,
                                    ctx.pipeline_cache(),
                                    &native.textures.layout,
                                    key,
                                    self.frame,
                                )?
                                .color;
                        }
                    }
                    Ok(())
                })?;
            }
            native
                .canvas
                .get_or_insert_with(|| {
                    CanvasComposite::new(ctx.device, self.frame, &native.textures.layout)
                })
                .record(ctx, pass, &view, canvas, view_draws)?;
        } else {
            let clip = RasterClip {
                scissor: view.viewport.into(),
                stencil: None,
            };
            draw_list(
                ctx.encoder,
                pass.write(match unlit_layer {
                    Some(true) => texture::UNLIT,
                    Some(false) => texture::LIT,
                    None => texture::SCENE,
                })?
                .target,
                &view,
                view_draws,
                &view_draws.draws,
                unlit_layer,
                clip,
            )?;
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
            if let Some(picks) = target.pick_list(view.id) {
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
        self.pending_picks.clear();
        *self.native.get_mut() = None;
        self.msaa_pipelines = Default::default();
        self.lighting.clear_caches();
    }
}

impl SpriteTilePass {
    fn collect_2d_mip_demands(&mut self, frame: &RenderFramePacket) {
        use nara_asset::image::{FilterMode, MipmapFilterMode};
        use nara_render_core::gpu::ImageMipDemand;
        use std::collections::HashMap;

        self.mip_demands.clear();
        let mut merged: HashMap<nara_asset::image::ImageContentHash, ImageMipDemand> =
            HashMap::new();
        let views = frame.views();
        let mut push_texture = |image: &nara_render_core::image::PreparedImageResource,
                                sampler: crate::material::SamplerDescriptor,
                                screen_px: f32| {
            let hash = image.content_hash();
            // Pin pixel art (`Nearest` / `BaseOnly`) and single-mip textures at full resolution.
            let pinned = sampler.mipmap_filter == MipmapFilterMode::BaseOnly
                || sampler.min_filter == FilterMode::Nearest
                || sampler.mag_filter == FilterMode::Nearest
                || image.mip_level_count() <= 1;
            let demand = if pinned {
                ImageMipDemand::pinned(hash)
            } else {
                let tex_extent = image.extent().width.max(image.extent().height) as f32;
                let lod = (tex_extent / screen_px.max(1.0)).max(1.0).log2().max(0.0);
                ImageMipDemand::from_lod(
                    hash,
                    lod,
                    image.mip_level_count().saturating_sub(1),
                    screen_px.clamp(1.0, 65_535.0) as u32,
                )
            };
            merged
                .entry(hash)
                .and_modify(|existing| *existing = existing.merge(demand))
                .or_insert(demand);
        };
        fn resolve_prepared(
            tex: &crate::sprite_render::batching::PreparedTexture2d,
        ) -> Option<&nara_render_core::image::PreparedImageResource> {
            match tex {
                crate::sprite_render::batching::PreparedTexture2d::Image(snap)
                | crate::sprite_render::batching::PreparedTexture2d::Product(_, snap) => {
                    Some(snap.resource())
                }
                crate::sprite_render::batching::PreparedTexture2d::Inline(res) => Some(res),
                crate::sprite_render::batching::PreparedTexture2d::RenderTarget(_) => None,
            }
        }

        let has_surfaces = self.sprites.has_any_surfaces();
        let owners = self.sprites.owners.as_deref();
        let mut owner_offset = 0usize;
        for batch in self.sprites.as_slice() {
            let owner_range = owner_offset..owner_offset + batch.instances.len();
            owner_offset = owner_range.end;
            let view = frame
                .local_view_index(batch.view_index)
                .and_then(|idx| views.get(idx));
            let viewport_px = view.map_or(1024.0, |v| {
                v.viewport.physical_width.max(v.viewport.physical_height) as f32
            });
            // Estimate largest quad screen footprint across instances (clip space spans [-1, 1]).
            let mut max_screen_px = 0.0f32;
            if let Some(v) = view {
                let vp_w = v.viewport.physical_width as f32 * 0.5;
                let vp_h = v.viewport.physical_height as f32 * 0.5;
                for inst in batch.instances.as_slice() {
                    let sx = (inst.x_axis.x * vp_w).hypot(inst.x_axis.y * vp_h) * 2.0;
                    let sy = (inst.y_axis.x * vp_w).hypot(inst.y_axis.y * vp_h) * 2.0;
                    max_screen_px = max_screen_px.max(sx.max(sy));
                }
            }
            let screen_px = if max_screen_px > 0.0 {
                max_screen_px
            } else {
                viewport_px
            };
            if let Some(image) = batch.image.as_ref().and_then(resolve_prepared) {
                push_texture(image, batch.material.sampler, screen_px);
            }
            if let crate::sprite_render::batching::NormalMapState::Ready(normal) = &batch.normal_map
            {
                push_texture(normal, batch.material.sampler, screen_px);
            }
            if let Some(ext) = &batch.material_extension {
                for (_, tex) in &ext.textures {
                    if let Some(image) = resolve_prepared(tex) {
                        push_texture(image, batch.material.sampler, screen_px);
                    }
                }
            }
            if has_surfaces && let Some(batch_owners) = owners.and_then(|all| all.get(owner_range))
            {
                for owner in batch_owners {
                    if let Some(surface) = self.sprites.surface_for(*owner, batch.kind) {
                        if let Some(crate::sprite_render::batching::NormalMapState::Ready(normal)) =
                            &surface.normal
                        {
                            push_texture(normal, batch.material.sampler, screen_px);
                        }
                        if let Some(spec) = &surface.specular_map {
                            push_texture(spec, batch.material.sampler, screen_px);
                        }
                        if let Some(mask) = &surface.mask_map {
                            push_texture(mask, batch.material.sampler, screen_px);
                        }
                    }
                }
            }
        }
        if has_surfaces && owners.is_none() {
            let max_viewport_px = views
                .iter()
                .map(|v| v.viewport.physical_width.max(v.viewport.physical_height) as f32)
                .fold(1024.0f32, f32::max);
            for surface in self
                .sprites
                .surfaces
                .values()
                .chain(self.sprites.tilemap_surfaces.values())
            {
                if let Some(crate::sprite_render::batching::NormalMapState::Ready(normal)) =
                    &surface.normal
                {
                    push_texture(
                        normal,
                        crate::material::SamplerDescriptor::LINEAR_CLAMP,
                        max_viewport_px,
                    );
                }
                if let Some(spec) = &surface.specular_map {
                    push_texture(
                        spec,
                        crate::material::SamplerDescriptor::LINEAR_CLAMP,
                        max_viewport_px,
                    );
                }
                if let Some(mask) = &surface.mask_map {
                    push_texture(
                        mask,
                        crate::material::SamplerDescriptor::LINEAR_CLAMP,
                        max_viewport_px,
                    );
                }
            }
        }
        self.auxiliary
            .for_each_view_texture(frame, |image, sampler, screen_px| {
                push_texture(image, sampler, screen_px);
            });
        self.mip_demands.extend(merged.into_values());
    }

    fn publish_picks(world: &World, frame: &RenderFramePacket, capture: Option<PresentedTarget2d>) {
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.publish(frame, capture.map(|snapshot| Box::new(snapshot) as _));
        }
    }
}

impl RenderPresentationHook for SpriteTilePass {
    fn on_window_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        if let Some(picks) = self.recorded_picks.remove(&key) {
            self.pending_picks
                .insert((frame.presentation_target(), key.1), picks);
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
        let picks = self
            .pending_picks
            .remove(&(frame.presentation_target(), frame.presentation_stamp()));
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
        if stamp.is_none() {
            self.view_diagnostics.retain(|(id, _), _| *id != target);
        }
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, stamp);
        }
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        let target = RenderTarget::Window(window);
        self.lighting.retire_windows(Some(window));
        self.view_diagnostics.retain(|(id, _), _| *id != target);
        self.pending_picks
            .retain(|(pending, _), _| *pending != target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, None);
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.lighting.retire_windows(None);
        self.clear_capture();
        self.pending_picks.clear();
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.clear();
        }
    }
}

fn shadow_views<'a>(
    lighting: &ViewLighting,
    view: &ExtractedView,
    limits: Option<&wgpu::Limits>,
    pass: ViewPassResources<'a>,
) -> Result<Option<[nara_render_core::gpu::GraphTexture<'a>; 2]>, WgpuRenderError> {
    if lighting.shadow_grid(view, limits).is_none() {
        return Ok(None);
    }
    Ok(Some([
        pass.write(texture::SHADOWS[0])?,
        pass.write(texture::SHADOWS[1])?,
    ]))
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
