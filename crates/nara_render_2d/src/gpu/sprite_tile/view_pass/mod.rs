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
mod execute;
mod plan;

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
        self.active_capture()
            .is_some_and(CapturedTarget2d::needs_hdr)
    }

    fn requires_linear_scene(&self) -> bool {
        self.active_capture()
            .is_some_and(|capture| capture.needs_hdr() || capture.canvas.needs_linear_scene())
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
            self.captures
                .get(&target)
                .ok_or(WgpuRenderError::InvalidTarget("missing 2D capture"))?
                .stage_custom_pipelines(native, index, &view, format)?;
        }
        Ok(())
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        self.plan_view(graph, view)
    }

    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.execute_view(ctx, view, step, pass)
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
