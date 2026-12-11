use std::sync::Arc;

use nara_asset::Handle;
use nara_ecs::{
    World,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImage2d, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{
        GpuContext, GraphPass, RenderPassContext, RenderPresentationHook, RenderViewPass,
        ViewGraph, WgpuRenderError,
    },
};
use nara_render_data::RenderLayers;

use crate::{LodGroup3d, Mesh3d, Render3dShared, RenderFeature3dStage, vfx::VfxScene};

use super::{
    DecalScene, Gpu3dPass, GpuDriven, GpuDrivenConfig, InstanceBuffer, MaterialRequests, MeshPool,
    ViewDraws,
    batch::CullAdmission,
    frame_images, ibl, motion, presentation,
    scene::{Background, CapturedScene},
    schedule, vfx,
};

#[derive(Default)]
pub(super) struct TargetCaptures {
    stamp: Option<(WorldId, Tick)>,
    active: Option<usize>,
    used: usize,
    targets: Vec<CapturedTarget>,
}

#[derive(Default)]
struct CapturedTarget {
    views: Option<Arc<[ExtractedView]>>,
    outlines: bool,
    scene: CapturedScene,
    draws: ViewDraws,
}

impl CapturedTarget {
    fn swap(&mut self, scene: &mut CapturedScene, draws: &mut ViewDraws) {
        std::mem::swap(&mut self.scene, scene);
        std::mem::swap(&mut self.draws, draws);
    }
}

impl TargetCaptures {
    pub(super) fn clear(&mut self) {
        self.targets.truncate(self.used);
        for target in &mut self.targets {
            target.views = None;
            target.scene.clear();
        }
        if self.targets.is_empty() {
            self.targets.shrink_to_fit();
        }
        self.stamp = None;
        self.active = None;
        self.used = 0;
    }

    pub(super) fn select(
        &mut self,
        frame: &RenderFramePacket,
        outlines: bool,
        scene: &mut CapturedScene,
        draws: &mut ViewDraws,
    ) -> bool {
        // Resolving target dependencies clones packets and keeps their shared view slices.
        let found = self.targets[..self.used].iter().position(|target| {
            target
                .views
                .as_deref()
                .is_some_and(|views| std::ptr::eq(views, frame.views()))
        });
        let index = found.unwrap_or_else(|| {
            let index = self.used;
            self.used += 1;
            if index == self.targets.len() {
                self.targets.push(CapturedTarget::default());
            }
            self.targets[index].views = Some(frame.shared_views());
            index
        });
        if let Some(previous) = self.active.replace(index)
            && previous != index
        {
            self.targets[previous].swap(scene, draws);
            self.targets[index].swap(scene, draws);
        }
        let target = &mut self.targets[index];
        let reused = found.is_some() && target.outlines == outlines;
        target.outlines = outlines;
        reused
    }
}

impl Gpu3dPass {
    fn publish_submitted_target(&mut self, world: &World, frame: &RenderFramePacket) {
        self.view_jitters.lock().finish(frame, true);
        self.motion.history.finish(frame, true);
        for feature in self.features_mut() {
            feature.finish_target(frame, true);
        }
        // A 2D-only submission skips view preparation. Let features see an actual submitted
        // packet once so idle resources can age even when the same packet is submitted again.
        if !self.features_extracted_for_submission
            && frame.presentation_stamp().submission_id.is_some()
        {
            self.extract_features(world, frame);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.submitted(frame);
            gpu.images.finish_target(frame, true);
        }
        let pool = self.driven.pool.stats();
        self.driven.publish(frame, pool);
    }

    fn capture_draws(&mut self, world: &World, frame: &RenderFramePacket, outlines: bool) {
        if let Some(stamp) = self.target_captures.stamp {
            if stamp != (world.id(), world.read_change_tick()) {
                self.target_captures.clear();
            } else if self.target_captures.select(
                frame,
                outlines,
                &mut self.scene.target,
                &mut self.draws,
            ) {
                return;
            }
        }
        self.scene.capture(world, frame, outlines, &self.lod_views);
        if self.scene.instances.draws.is_empty()
            && let Some(gpu) = &mut self.gpu
            && gpu.instances.release_resident()
        {
            gpu.clear_instance_bindings();
            self.driven.pool = MeshPool::default();
            self.draws = ViewDraws::default();
            self.upload_bytes = Vec::new();
        }
        let frame_number = self
            .frame
            .saturating_add(u64::from(self.extraction_started));
        let culling = self.driven.cull_limits().map(|limits| CullAdmission {
            limits,
            pool: &mut self.driven.pool,
            frame: frame_number,
        });
        self.draws.prepare(&self.scene, frame, culling);
    }

    fn prepare_target(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        let planning = frame.presentation_stamp().submission_id.is_none();
        if !self.extraction_started && (planning || !self.batch_extracted) {
            let target = frame.target().logical_id();
            let previous = self.fallback_planning_target.take();
            self.fallback_planning_target = planning.then_some(target);
            if let Some(previous) = previous {
                let requests = std::mem::take(self.material_requests.get_mut());
                self.fallback_material_requests.insert(previous, requests);
            }
            *self.material_requests.get_mut() = if planning {
                MaterialRequests::default()
            } else {
                self.fallback_material_requests
                    .remove(&target)
                    .unwrap_or_default()
            };
            self.lod_views.capture(world, &[frame], false);
            self.extract_probe_lods(world, &[frame]);
            self.scene.instances.begin_extraction();
        }
        self.uploaded = None;
        self.selected_for_target = false;
        self.shared_plans.get_mut().clear();
        let authored_wind = crate::WorldWind3d::from_world(world);
        self.wind_authored = authored_wind.is_some();
        self.wind = authored_wind.unwrap_or_default().sanitized();
        self.csm_views.clear();
        self.normal_views.clear();
        let mut outlines = false;
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            if has_consumer(view.id, Render3dShared::CSM_LABEL) {
                self.csm_views.push(view.id);
            }
            if has_consumer(view.id, Render3dShared::NORMAL_LABEL) {
                self.normal_views.push(view.id);
            }
            outlines |= has_consumer(view.id, crate::Outline3d::MASK_LABEL);
        }
        self.capture_draws(world, frame, outlines);
        if let Some(gpu) = &mut self.gpu {
            gpu.probe_buffer.clear_target();
        }
        let layers = self
            .scene
            .views
            .values()
            .fold(RenderLayers::NONE, |layers, view| layers.union(view.layers));
        self.vfx_scene
            .capture_with_queries(world, layers, &mut self.vfx_queries);
        if !self.gpu_particles_installed {
            self.register_feature(
                RenderFeature3dStage::AfterTransparent,
                vfx::gpu_particles::GpuParticles::default(),
            );
            self.gpu_particles_installed = true;
        }
        if planning {
            for feature in self.features_mut() {
                feature.plan_target(world, frame);
            }
        }
        self.active_features_for_target = self.capture_features(world, frame, |view| {
            has_consumer(view.id, Render3dShared::CSM_LABEL)
        });
        self.scene.capture_probes(world, &self.draws);
        let decal_frusta = frame.views().iter().filter_map(|view| {
            let batches = self.draws.view(view.id).ok()?;
            let after_opaque = self.features[RenderFeature3dStage::AfterOpaque as usize]
                .iter()
                .any(|feature| feature.is_active_for_view(view));
            if !batches.has_decal_receivers(after_opaque) {
                return None;
            }
            Some((batches.layers, batches.frustum))
        });
        self.decal_scene.capture(world, decal_frusta);
    }

    fn extract_features(&mut self, world: &World, frame: &RenderFramePacket) {
        self.features_extracted_for_submission |=
            frame.presentation_stamp().submission_id.is_some();
        for feature in self.features_mut() {
            feature.extract(world, frame);
        }
    }

    fn capture_features(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        publish_csm: impl Fn(&ExtractedView) -> bool,
    ) -> bool {
        self.extract_features(world, frame);
        let resolution = self
            .scene
            .shadow_config
            .cascade_resolution
            .min(self.shadow_texture_limit.unwrap_or(u32::MAX));
        self.draws.capture_features(
            &self.scene,
            frame.views(),
            self.features.each_ref().map(Vec::as_slice),
            (resolution, publish_csm),
        )
    }
}

impl RenderViewPass for Gpu3dPass {
    fn prepare_device(&mut self, gpu: &GpuContext) {
        self.reset_device_epoch(gpu);
        self.shadow_texture_limit = Some(gpu.device().limits().max_texture_dimension_2d);
        self.driven.prepare_device(gpu);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        for feature in self.features_mut() {
            feature.begin_frame_extraction(world, frames, complete);
        }
        self.mesh_presentation.set_enabled(world);
        self.view_jitters
            .lock()
            .stage_retirements(world, frames, complete);
        self.motion
            .history
            .stage_retirements(world, frames, complete);
        self.driven.requested = world
            .get_resource::<GpuDrivenConfig>()
            .copied()
            .unwrap_or_default()
            .mode;
        self.driven.stage_retirements(frames, complete);
        self.fallback_planning_target = None;
        self.fallback_material_requests.clear();
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.lod_views.capture(world, frames, complete);
        self.lightmap_views.get_mut().clear();
        self.scene.instances.lods.prune(world, &self.lod_views);
        let has_views = !self.lod_views.is_empty();
        self.extraction_started = true;
        self.batch_extracted = true;
        self.target_captures.clear();
        let previous_world = self.scene.instances.world();
        if previous_world.is_some_and(|previous| !has_views || previous != world.id()) {
            let instances = if previous_world == Some(world.id()) {
                self.scene.instances.take_history()
            } else {
                self.driven.clear_views();
                Default::default()
            };
            self.driven.pool = MeshPool::default();
            self.scene.reset(instances);
            self.draws = ViewDraws::default();
            self.target_captures = TargetCaptures::default();
            self.vfx_scene = VfxScene::default();
            self.decal_scene = DecalScene::default();
            self.upload_bytes = Vec::new();
            self.uploaded = None;
            if let Some(gpu) = &mut self.gpu {
                gpu.instances = InstanceBuffer::default();
                gpu.clear_instance_bindings();
                gpu.pipelines.clear_material_groups();
            }
        }
        self.scene.instances.last_good.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.prune_captures(world);
            gpu.pipelines
                .capture_last_good(world, &mut self.scene.instances.last_good);
        }
        self.extract_probe_lods(world, frames);
        self.scene.instances.begin_extraction();
        self.driven.pool.prune(self.frame.saturating_add(1));
    }

    fn begin_frame(&mut self) {
        self.batch_extracted = std::mem::take(&mut self.extraction_started);
        if !self.batch_extracted {
            if let Some(target) = self.fallback_planning_target.take() {
                let requests = std::mem::take(self.material_requests.get_mut());
                self.fallback_material_requests.insert(target, requests);
            }
            self.target_captures.clear();
            self.lightmap_views.get_mut().clear();
        }
        self.frame = self.frame.saturating_add(1);
        self.features_extracted_for_submission = false;

        self.mesh_presentation.abort_recording();
        self.uploaded = None;
        self.vfx.begin_frame(self.frame);
        self.driven.begin_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.begin_frame(self.frame);
            // A probe-only mesh may be visible on just one face of an amortized cycle.
            let mesh_grace = if self.lod_views.probes.is_empty() {
                3
            } else {
                u64::from(ibl::CUBE_LAYERS)
            };
            gpu.meshes.prune(self.frame, mesh_grace);
            gpu.geometry.begin_frame(self.frame);
            gpu.motion.prune(self.frame);
            gpu.normal.prune(self.frame);
            gpu.images.begin_frame(self.frame);
            gpu.custom_bindings.begin_frame(self.frame);
            gpu.ibl.begin_frame();
            gpu.lightmaps.begin_frame();
            gpu.color_bindings = None;
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.batch_extracted = false;
        self.fallback_planning_target = None;
        self.fallback_material_requests.clear();
        self.view_jitters.lock().finish_retirements(submitted);
        self.motion.history.finish_retirements(submitted);
        self.driven.finish_retirements(submitted);
        for feature in self.features_mut() {
            feature.finish_frame_extraction(submitted);
        }
    }

    fn on_removed(&mut self) {
        *self.view_jitters.lock() = Default::default();
        self.motion.history = Default::default();
    }

    fn abort_frame(&mut self) {
        self.view_jitters.lock().abort();
        self.motion.history.abort();
        self.mesh_presentation.abort_recording();
        self.batch_extracted = false;
        self.fallback_planning_target = None;
        self.fallback_material_requests.clear();
        self.target_captures.clear();
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.uploaded = None;
        self.vfx.abort_frame();
        self.driven.abort_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.abort_frame();
            gpu.images.abort_frame();
            gpu.probe_buffer.clear_target();
            if let Some(gtao) = &mut gpu.gtao {
                gtao.clear_pending();
            }
            gpu.color_bindings = None;
            gpu.commands.clear();
            gpu.shadow_commands.clear();
        }
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.view_jitters.lock().finish(frame, false);
        self.motion.history.finish(frame, false);
        for feature in self.features_mut() {
            feature.finish_target(frame, submitted);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.images.finish_target(frame, submitted);
            if submitted {
                gpu.ibl.submitted(frame);
            } else {
                gpu.ibl.discard(
                    frame.target().logical_id(),
                    Some(frame.presentation_stamp()),
                );
            }
        }
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        let outlines = frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit;
        self.prepare_target(world, frame, &|_, label| {
            outlines && label == crate::Outline3d::MASK_LABEL
        });
    }

    fn prepare_with_shared_transients(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(&'static str) -> bool,
    ) {
        self.prepare_target(world, frame, &|_, label| has_consumer(label));
    }

    fn prepare_with_view_transients(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        self.prepare_target(world, frame, has_consumer);
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        device: &wgpu::Device,
        has_consumer: &dyn Fn(&'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if !self.frame_images.iter(world).any(|(entity, _)| {
            entity.contains::<Mesh3d>()
                || entity.contains::<LodGroup3d>()
                || entity.contains::<crate::MultiMesh3d>()
        }) {
            return Ok(());
        }
        let stamp = (world.id(), world.read_change_tick());
        if self.extraction_started && self.target_captures.stamp != Some(stamp) {
            self.target_captures.clear();
            self.target_captures.stamp = Some(stamp);
        }
        self.capture_draws(world, frame, has_consumer(crate::Outline3d::MASK_LABEL));
        if self.features[1..]
            .iter()
            .flatten()
            .any(|feature| feature.needs_scene_lighting())
        {
            // Lighting-only views can also sample masked casters' frame images via shadows.
            self.capture_features(world, frame, |_| has_consumer(Render3dShared::CSM_LABEL));
        }
        frame_images::declare(&self.scene, &self.draws, device, read)
    }

    fn requires_linear_scene(&self) -> bool {
        self.active_features_for_target
            || self.draws.uses_scene_color()
            || self.scene.views.values().any(|view| {
                view.auto_exposure.is_some()
                    || matches!(view.background, Some(Background::Atmosphere(_)))
            })
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        schedule::plan(self, graph, view)?;
        if self
            .scene
            .views
            .get(&view.id)
            .is_some_and(|settings| settings.auto_exposure.is_some())
        {
            graph.read_final_color(
                nara_render_core::graph::PassId("nara.3d.auto_exposure"),
                schedule::AUTO_EXPOSURE,
            );
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record_step(context, view, step, pass)
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        *self.view_jitters.lock() = Default::default();
        self.motion = motion::MotionFrame::default();
        self.wind_noise = None;
        self.mesh_presentation = presentation::MeshPresentation::default();
        self.batch_extracted = false;
        self.fallback_planning_target = None;
        self.fallback_material_requests.clear();
        self.target_captures.clear();
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.scene.instances.last_good.clear();
        self.gpu = None;
        self.pipeline_cache = None;
        self.uploaded = None;
        self.driven = GpuDriven::default();
        self.vfx.clear_caches();
        self.decals.clear_caches();
        self.clear_feature_caches();
    }
}

impl RenderPresentationHook for Gpu3dPass {
    fn on_window_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(world, frame);

        self.mesh_presentation.window_submitted(frame);
    }

    fn on_window_discarded(
        &mut self,
        window: nara_window::WindowId,
        stamp: RenderPresentationStamp,
    ) {
        let target = RenderTarget::Window(window);
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, Some(stamp));
        }

        self.mesh_presentation.discard(target, stamp);
    }

    fn on_presented(
        &mut self,
        _world: &mut World,
        _frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        self.mesh_presentation.present_window(_world, _frame);
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(world, frame);

        self.mesh_presentation.submit_image(world, frame);
    }

    fn on_image_invalidated(
        &mut self,
        _world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.view_jitters.lock().retire_target(target, stamp);
        self.motion.history.retire_target(target, stamp);
        for feature in self.features_mut() {
            feature.retire_targets(&|candidate, submitted| {
                candidate == target && stamp.is_none_or(|stamp| stamp == submitted)
            });
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, stamp);
        }
        if self.driven.retire_target(target, stamp) {
            self.scene.instances.lods.retire_target(target);
        }

        self.mesh_presentation.invalidate(_world, target, stamp);
    }

    fn on_surface_invalidated(&mut self, _world: &mut World, window: nara_window::WindowId) {
        let target = RenderTarget::Window(window);
        self.view_jitters.lock().retire_target(target, None);
        self.motion.history.retire_target(target, None);
        self.driven.retire_target(target, None);
        self.scene.instances.lods.retire_target(target);
        for feature in self.features_mut() {
            feature.retire_targets(&|candidate, _| candidate == target);
        }

        self.mesh_presentation.invalidate(_world, target, None);
    }

    fn on_surface_detached(&mut self, _world: &mut World) {
        self.view_jitters.lock().retire_windows();
        self.motion.history.retire_windows();
        self.scene.instances.lods.clear_history();
        for feature in self.features_mut() {
            feature.retire_targets(&|target, _| target.window_id(None).is_some());
        }

        self.mesh_presentation.detach(_world);
    }
}
