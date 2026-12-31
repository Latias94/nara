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
        WgpuRenderError, validate_viewport,
    },
    graph::PassId,
};
use nara_window::WindowId;

use crate::{
    material::AlphaMode,
    msaa_plan::{MSAA_SAMPLES, MsaaPlan2d},
    sprite_render::{
        batching::SpriteBatches,
        presentation::{PresentedPick2d, PresentedTarget2d},
        scene::ExtractedScene2d,
    },
};

use super::super::lighting::{LightingLayers, SOURCE_FORMAT, ShadowGrid};
use super::{
    CapturedTarget2d, Draw, DrawPosition, DrawSource, GeometryQueue, LightingTier,
    MaterialDrawDiagnostics2d, NativeScene, ParticleDevice, SpriteTilePass, ViewLighting,
    canvas::{CanvasComposite, MAX_CANVAS_GROUP_DEPTH},
    draw::{RasterClip, RasterTarget, draw_list},
    pick_key,
    view_msaa::{self, ViewMsaa},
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

mod capture;

impl ViewLighting {
    pub(super) fn gi_diagnostics(
        &self,
        settings: crate::Gi2dSettings,
        frame_tier: LightingTier,
    ) -> crate::Gi2dViewDiagnostics {
        use crate::{Gi2dFallbackReason as Reason, Gi2dSolver, Gi2dViewDiagnostics};
        if let Some(outcome) = self.gi_outcome {
            return outcome;
        }
        let mut outcome = Gi2dViewDiagnostics::default();
        if settings.enabled {
            outcome.status.solver = settings.solver;
            outcome.status.fallback = Some(if settings.solver != Gi2dSolver::RadianceCascades {
                Reason::Disabled
            } else if frame_tier == LightingTier::Unlit {
                Reason::NoCompute
            } else {
                Reason::BudgetExceeded
            });
        }
        outcome
    }
}

impl RenderViewPass for SpriteTilePass {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::RenderViewPassTransfer> {
        Some(|pass| {
            let pass: Box<dyn std::any::Any> = pass;
            pass.downcast::<Self>().expect("registered pass type")
        })
    }

    fn prepare_device(&mut self, gpu: &GpuContext) {
        NativeScene::get(&mut self.native, gpu, self.frame);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.clear_capture();
        self.recorded_picks.clear();
        self.image_producers.clear();
        self.image_producers.extend(
            frames
                .iter()
                .map(|packet| packet.target().logical_id())
                .filter(|target| matches!(target, RenderTarget::Image(_))),
        );
        if let Some(native) = &mut self.native {
            native.gi_pending.clear();
            native.materials.retain(world, frames, complete, self.frame);
            native.tiles.prune_hidden(world);
            self.particle_device.attach(world, &native.gpu);
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(native) = &mut self.native {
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
        if submitted {
            for (&target, capture) in &self.captures {
                if !capture.raster.is_empty() {
                    self.view_diagnostics.retain(|(id, _), _| *id != target);
                    self.view_diagnostics.extend(
                        capture
                            .raster
                            .iter()
                            .map(|&(id, raster)| ((target, id), raster)),
                    );
                }
            }
        } else {
            self.recorded_picks.clear();
        }
        self.clear_capture();
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let key = pick_key(frame);
        let target = key.0;
        self.recorded_picks.remove(&key);
        if self.active_target == Some(target) {
            self.clear_prepared();
        }
        if let Some(capture) = self.captures.get_mut(&target) {
            capture.raster.clear();
        }
        if submitted {
            self.view_diagnostics.retain(|(id, _), _| *id != target);
        } else {
            self.particle_simulation.discard_target(frame);
            if let Some(native) = &mut self.native {
                native.gi_pending.retain(|(id, _), _| *id != target);
            }
            self.lighting.discard_gi(Some(target));
            self.lighting.discard_target(target);
        }
    }

    fn on_removed(&mut self) {
        self.clear_caches();
    }

    fn begin_frame(&mut self, _: &World, _: &[&RenderFramePacket]) {
        self.frame = self.frame.saturating_add(1);
        self.lighting.begin_frame();
        self.msaa_pipelines.begin_frame();
        if let Some(native) = &mut self.native {
            native.frame = self.frame;
            native.pipelines.prune(self.frame);
            native.tiles.prune(self.frame);
            native.meshes.prune(self.frame);
            native.palettes.prune(self.frame);
            native.multi_meshes.prune(self.frame);
            native.textures.prune(self.frame);
            native.uniforms.prune(self.frame);
            if let Some(canvas) = &mut native.canvas {
                canvas.prune(self.frame);
            }
        }
    }

    fn begin_target(&mut self, target: RenderFrameTarget) {
        self.select_capture(target.logical_id());
    }

    fn abort_frame(&mut self) {
        if let Some(native) = &mut self.native {
            native.pipelines.finish_submission();
        }
        self.particle_simulation.finish(false);
        self.clear_capture();
        self.recorded_picks.clear();
        if let Some(native) = &mut self.native {
            native.gi_pending.clear();
        }
        self.lighting.discard_gi(None);
        self.lighting.abort_frame();
    }

    fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
    ) {
        let target = frame.target().logical_id();
        self.select_capture(target);
        self.clear_prepared();
        let scene = world
            .get_resource::<ExtractedScene2d>()
            .unwrap_or(&self.empty_scene);
        let capture = self
            .captures
            .entry(target)
            .or_insert_with(|| self.recycled_captures.pop().unwrap_or_default());
        if !capture.planned {
            capture.capture_geometry(
                world,
                scene,
                frame,
                &self.particle_device,
                &self.empty_sprites,
            );
        }
        capture.planned = false;
        capture.diagnostics = world.get_resource::<MaterialDrawDiagnostics2d>().cloned();
        capture.capture_picks = world.contains_resource::<PresentedSpritePicks2d>();
        capture.particle_time = frame
            .captured_time()
            .map(|captured| captured.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        capture.globals = nara_render_data::GlobalShaderParams::from_environment(
            &scene
                .environment
                .current(capture.particle_time.elapsed_seconds()),
            [0.0; 3],
        );
        if capture.custom_batches.len() < frame.views().len() {
            capture
                .custom_batches
                .resize_with(frame.views().len(), Vec::new);
        }
        for batches in &mut capture.custom_batches {
            batches.clear();
        }
        capture.view_lighting.clear();
        capture
            .view_lighting
            .resize_with(frame.views().len(), ViewLighting::default);
        let gpu = self.native.as_ref().map(|native| &native.gpu);
        let tier = gpu.map_or(LightingTier::Tiled, LightingTier::for_gpu);
        let (hdr, msaa_supported) = gpu.map_or((true, false), view_msaa::hdr_support);
        for ((index, lighting), view) in capture
            .view_lighting
            .iter_mut()
            .enumerate()
            .zip(frame.views())
        {
            let canvas = capture.canvas.get(index);
            lighting.canvas = canvas.is_some();
            lighting.stencil = canvas.filter(|canvas| canvas.stencil).map(|_| {
                super::canvas::stencil_format(|format| gpu.map(|gpu| gpu.format_features(format)))
            });
            lighting.tier = tier;
            lighting.hdr = hdr;
            lighting.msaa = ViewMsaa::select(
                scene.view(view).raster.msaa,
                canvas,
                lighting.lighting_tier(),
                msaa_supported,
            );
        }
        let has_surfaces = capture.sprites.has_any_surfaces();
        let mut owner_offset = 0;
        for (index, batch) in capture.sprites.as_slice().iter().enumerate() {
            let owner_range = owner_offset..owner_offset + batch.instances.len();
            owner_offset = owner_range.end;
            if let Some(view) = frame.local_view_index(batch.view_index)
                && !capture.canvas.runs(index).is_empty()
            {
                let lighting = &mut capture.view_lighting[view];
                if let Some(native) = &self.native {
                    lighting.projections.include(
                        native.tile_projection.for_batch(batch) == super::Projection::TileImmediate,
                    );
                }
                lighting.has_lit |= !batch.unlit;
                lighting.has_unlit |= batch.unlit;
                lighting.has_normal_maps |= batch.normal_candidate();
                lighting.has_additive |=
                    batch.material.alpha_mode == AlphaMode::Blend(nara_asset::BlendMode::Additive);
                if has_surfaces && !lighting.has_receiver_surfaces {
                    lighting.has_receiver_surfaces = capture
                        .sprites
                        .owners
                        .as_deref()
                        .and_then(|owners| owners.get(owner_range))
                        .is_some_and(|owners| {
                            capture
                                .canvas
                                .runs(index)
                                .iter()
                                .flat_map(|run| &owners[run.range.clone()])
                                .any(|owner| {
                                    capture
                                        .sprites
                                        .surface_for(*owner, batch.kind)
                                        .is_some_and(|surface| surface.authored)
                                })
                        });
                }
                if batch.material_extension.is_some() {
                    capture.custom_batches[view].push(index);
                }
            }
        }
        for (index, lighting) in capture.view_lighting.iter_mut().enumerate() {
            for mesh in capture.auxiliary.for_view(index) {
                lighting.projections.include(false);
                lighting.has_lit |= !mesh.unlit;
                lighting.has_unlit |= mesh.unlit;
                lighting.has_additive |=
                    mesh.alpha_mode == AlphaMode::Blend(nara_asset::BlendMode::Additive);
                // A split lit/unlit replay loses destination RGB at this draw.
                lighting.destination_dependent |= mesh.destination_dependent();
                lighting.has_normal_maps |= mesh.normal_candidate;
                lighting.has_receiver_surfaces |= mesh.surface_candidate;
            }
        }
        if capture
            .custom_batches
            .iter()
            .any(|batches| !batches.is_empty())
        {
            capture.draw_owners.capture(&capture.sprites, frame);
        }
        if tier != LightingTier::Unlit
            && capture
                .view_lighting
                .iter()
                .zip(frame.views())
                .any(|(lighting, view)| {
                    lighting.has_lit
                        || lighting.needs_neutral_snapshot()
                        || scene.view(view).gi.enabled
                })
        {
            for (index, (view, lighting)) in frame
                .views()
                .iter()
                .zip(&mut capture.view_lighting)
                .enumerate()
            {
                let settings = scene.view(view);
                let mut snapshot = if lighting.needs_neutral_snapshot() {
                    scene.lights.for_view_or_neutral(view, settings)
                } else if lighting.has_lit || settings.gi.enabled {
                    scene.lights.select_view(view, settings)
                } else {
                    None
                };
                if let (Some(gpu), Some(snapshot)) = (gpu, snapshot.as_mut()) {
                    lighting.tier = LightingTier::for_view(gpu, view, snapshot);
                    super::super::LightPass2d::configure_gi(gpu, view, snapshot, lighting.tier);
                    if snapshot.gi().settings.enabled && !snapshot.gi().active() {
                        lighting.tier = LightingTier::for_view(gpu, view, snapshot);
                    }
                }
                if lighting.tier != tier {
                    lighting.msaa = ViewMsaa::select(
                        settings.raster.msaa,
                        capture.canvas.get(index),
                        lighting.tier,
                        msaa_supported,
                    );
                }
                lighting.set_snapshot(snapshot);
            }
        }
        let device_limits = gpu.map(|g| g.device().limits());
        // Only publish a camera outcome after the corresponding target submits.
        if let Some(native) = &mut self.native {
            for (view, lighting) in frame.views().iter().zip(&capture.view_lighting) {
                if view.mapping_2d().is_none() {
                    continue;
                }
                let outcome = lighting.gi_diagnostics(scene.view(view).gi, tier);
                native.gi_pending.insert((target, view.id), outcome);
            }
        }
        capture.shadow_extent = frame
            .views()
            .iter()
            .zip(&capture.view_lighting)
            .filter_map(|(view, lighting)| {
                lighting
                    .shadow_grid(view, device_limits.as_ref())
                    .map(|grid| grid.extent)
            })
            .reduce(|a, b| Extent2d {
                width: a.width.max(b.width),
                height: a.height.max(b.height),
            });
        capture.collect_2d_mip_demands(frame);
    }

    fn collect_mip_demands(&self, out: &mut Vec<nara_render_core::gpu::ImageMipDemand>) {
        for capture in self.captures.values() {
            out.extend(capture.mip_demands.values().copied());
        }
    }

    fn needs_hdr(&self) -> bool {
        self.active_target
            .and_then(|target| self.captures.get(&target))
            .is_some_and(|capture| {
                capture
                    .view_lighting
                    .iter()
                    .any(|lighting| lighting.hdr && lighting.snapshot.is_some())
            })
    }

    fn requires_linear_scene(&self) -> bool {
        self.needs_hdr()
            || self
                .active_target
                .and_then(|target| self.captures.get(&target))
                .is_some_and(|capture| capture.canvas.needs_linear_scene())
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _: &wgpu::Device,
        _: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if !world
            .get_resource::<SpriteBatches>()
            .is_some_and(|batches| batches.has_frame_images(frame))
            && !GeometryQueue::has_frame_images(world)
        {
            return Ok(());
        }
        let scene = world
            .get_resource::<ExtractedScene2d>()
            .unwrap_or(&self.empty_scene);
        let capture = self
            .captures
            .entry(frame.target().logical_id())
            .or_insert_with(|| self.recycled_captures.pop().unwrap_or_default());
        capture.capture_geometry(
            world,
            scene,
            frame,
            &self.particle_device,
            &self.empty_sprites,
        );
        if let Some(error) = &capture.geometry_error {
            return Err(error.clone());
        }
        capture.planned = true;
        capture.read_frame_images(read);
        capture.auxiliary.read_frame_images(
            |image| self.image_producers.contains(&RenderTarget::Image(image)),
            read,
        );
        Ok(())
    }

    fn prepare_draw_pipelines(&mut self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        let native = NativeScene::get(&mut self.native, gpu, self.frame);
        for (target, index, view, format) in self.planned_pipelines.get_mut().drain(..) {
            self.captures[&target].stage_custom_pipelines(native, index, &view, format)?;
        }
        Ok(())
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let target = self
            .active_target
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D target"))?;
        let capture = self
            .captures
            .get(&target)
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?;
        if let Some(error) = &capture.geometry_error {
            return Err(error.clone());
        }
        let native = self
            .native
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D device"))?;
        let index = graph.pipeline_view_index();
        let lighting = &capture.view_lighting[index];
        if let Some(canvas) = capture.canvas.get(index) {
            canvas.admit(&native.gpu, graph.format(), lighting.stencil)?;
        } else if lighting.composited() {
            crate::gpu::lighting::Pipelines::admit_composite(
                &native.gpu,
                graph.format(),
                lighting.tier,
                lighting.has_additive,
            )?;
        }
        let plan = lighting.plan_color(graph.format(), view.load, graph.is_isolated(), native);
        let msaa = plan.msaa;
        let previous = graph.scene_color();
        let (load, base_color) = if matches!(view.load, ViewLoadOp::ClearViewport(_)) {
            let cleared = graph.next_version(previous);
            // Isolated cameras rejoin the stack at composition. Their own layer
            // can clear outside the viewport instead of loading a transparent seed.
            let reads = (!graph.is_isolated() && graph.view_index() > 0).then_some(previous);
            graph.add_pass(
                PassId("nara.2d.clear_viewport"),
                CLEAR_VIEWPORT,
                reads.as_slice(),
                &[cleared],
            );
            (true, cleared)
        } else {
            (matches!(plan.load, ViewLoadOp::Load), previous)
        };
        let color = graph.next_version(base_color);
        if !capture.custom_batches[index].is_empty()
            || capture.auxiliary.custom_meshes(index).next().is_some()
        {
            self.planned_pipelines
                .borrow_mut()
                .push((target, index, *view, graph.format()));
        }
        let (draw_color, prior) =
            if let Some((descriptor, intent)) = msaa.scratch(graph.extent(), SOURCE_FORMAT) {
                let scratch = graph.transient(texture::MSAA_COLOR, descriptor);
                if let Some(intent) = intent {
                    graph.set_attachment_intent(scratch, intent)?;
                }
                if let Some(id) = msaa.prefill_pass() {
                    graph.add_pass(id, MSAA_PREFILL, &[base_color], &[scratch]);
                    (graph.next_version(scratch), Some(scratch))
                } else {
                    (scratch, None)
                }
            } else {
                (color, load.then_some(base_color))
            };
        let mut shadows = Vec::new();
        if lighting
            .shadow_grid(view, Some(&graph.device().limits()))
            .is_some()
            && let Some(extent) = capture.shadow_extent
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
        if let Some(canvas) = capture.canvas.get(graph.pipeline_view_index()) {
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
            let mut writes = vec![draw_color.with_key(texture::SCENE)];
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
            if let Some(format) = lighting.stencil {
                let stencil = crate::msaa_plan::stencil_descriptor(graph.extent(), format);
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
            if matches!(msaa, MsaaPlan2d::InlineResolve { .. }) {
                writes.push(color);
            }
            writes.extend(shadows);
            graph.add_pass(
                PassId("nara.2d.sprites"),
                SPRITES,
                prior.as_slice(),
                &writes,
            );
        }
        if let Some(id) = msaa.resolve_pass() {
            graph.add_pass(id, MSAA_RESOLVE, &[draw_color], &[color]);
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
            let scene = pass.read(texture::SCENE)?;
            return self.msaa_pipelines.get(ctx).copy_color_with_allocation(
                ctx,
                (scene.target, scene.allocation_id),
                pass.write(texture::MSAA_COLOR)?.target,
                MSAA_SAMPLES,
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
        let target = ctx.frame.target().logical_id();
        let capture = self
            .captures
            .get_mut(&target)
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?;
        let plan = capture.view_lighting[index]
            .color_plan
            .get()
            .ok_or(WgpuRenderError::InvalidTarget("missing 2D color plan"))?;
        let view = &ExtractedView {
            load: plan.load,
            ..*view
        };
        if matches!(step, SPRITES | CANVAS | LIGHTING) {
            let lighting = &capture.view_lighting[index];
            let diagnostic = lighting
                .msaa
                .for_format(ctx.target.format)
                .diagnostic(lighting.lighting_tier());
            capture.raster.push((view.id, diagnostic));
        }
        validate_viewport(view.viewport, ctx.target.extent)?;
        if step == CLEAR_VIEWPORT {
            let ViewLoadOp::ClearViewport(clear_color) = view.load else {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D viewport clear requires ViewLoadOp::ClearViewport",
                ));
            };
            let target = pass.write(texture::SCENE)?.target;
            let preserve_outside = pass.has_read(texture::SCENE);
            return self.msaa_pipelines.get(ctx).clear_viewport_color(
                ctx,
                target,
                view.viewport,
                clear_color,
                preserve_outside,
                self.frame,
            );
        }
        if step == LIGHTING {
            let lighting = &capture.view_lighting[index];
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
        if !self.prepared_ready {
            // Custom pipelines have been staged. Choose completed candidates
            // and assemble each draw's bindings before opening the first sprite render pass.
            self.prepare_draws(ctx)?;
            self.prepared_ready = true;
        }
        let capture = &self.captures[&target];
        if matches!(step, SPRITES | CANVAS) && capture.view_lighting[index].forward() {
            let lighting = &capture.view_lighting[index];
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
                lighting.tier,
                shadow_views(lighting, view, Some(&limits), pass)?,
            )?;
            self.lighting.solve_gi(ctx, view, snapshot, &prepared)?;
            self.bind_draw_lighting(ctx, index, &prepared)?;
        }
        let capture = &self.captures[&target];
        let canvas = capture.canvas.get(index).filter(|_| step == CANVAS);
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
            capture.canvas.build_commands(
                index,
                &view,
                &capture.sprites,
                capture.auxiliary.for_view(index),
                view_draws,
            );
            let native = NativeScene::get(&mut self.native, ctx.gpu_context(), self.frame);
            if !canvas.copies.is_empty() {
                let snapshot = pass.write(texture::BACK_BUFFER)?;
                for draw in view_draws.canvas_commands.color_draws() {
                    let Some(sampler) = capture.canvas.snapshot_sampler(
                        draw.source,
                        &capture.sprites,
                        capture.auxiliary.for_view(index),
                    ) else {
                        continue;
                    };
                    draw.texture = Some(
                        native
                            .textures
                            .bind_view(ctx, snapshot, sampler, self.frame),
                    );
                }
            }
            native
                .canvas
                .get_or_insert_with(|| {
                    CanvasComposite::new(
                        ctx.device,
                        self.frame,
                        &native.textures.layout,
                        native.backend,
                    )
                })
                .record(ctx, pass, &view, canvas, view_draws)?;
        } else {
            let clip = RasterClip {
                scissor: view.viewport.into(),
                stencil: None,
            };
            let native = self
                .native
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget("missing 2D device"))?;
            let msaa = plan.msaa;
            let key = match unlit_layer {
                Some(true) => texture::UNLIT,
                Some(false) => texture::LIT,
                None if msaa == MsaaPlan2d::Off => texture::SCENE,
                None => texture::MSAA_COLOR,
            };
            let resolve = if let MsaaPlan2d::InlineResolve { memoryless } = msaa {
                if memoryless != pass.attachment_eligible_for_memoryless(texture::MSAA_COLOR) {
                    return Err(WgpuRenderError::InvalidTarget(
                        "invalid 2D transient MSAA attachment",
                    ));
                }
                Some(pass.write(texture::SCENE)?.target.view)
            } else {
                None
            };
            draw_list(
                ctx.encoder,
                RasterTarget {
                    color: pass.write(key)?.target.view,
                    resolve,
                    backend: native.backend,
                },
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
        if capture.capture_picks && step != UNLIT_LAYER {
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
                    capture_draw_picks(draws, &capture.sprites, &capture.auxiliary, index, picks);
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
        self.view_diagnostics.clear();
        self.recorded_picks.clear();
        self.clear_capture();
        self.pick_epoch = None;
        self.pending_picks.clear();
        self.native = None;
        self.msaa_pipelines = Default::default();
        self.lighting.clear_caches();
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
