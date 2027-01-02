use super::*;

impl Gpu3dPass {
    fn retire_target(
        &mut self,
        world: &World,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let same = |candidate| candidate == target;
        let matches =
            |candidate, submitted| same(candidate) && stamp.is_none_or(|stamp| stamp == submitted);
        self.target_captures.invalidate_materials(same);
        self.gi.retire(matches);
        self.view_jitters.lock().retire_target(target, stamp);
        self.motion.history.retire_target(target, stamp);
        self.wind_history.retire_target(target, stamp);
        self.csm.retire_target(target, stamp);
        for feature in self.submission_features_mut() {
            feature.retire_targets(&matches);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, stamp);
            gpu.custom_bindings.retire_targets(same);
        }
        if self.driven.retire_target(target, stamp) || matches!(target, RenderTarget::Window(_)) {
            self.scene.instances.lods.retire_targets(same);
        }

        MeshPresentation::invalidate(world, target, stamp);
    }

    pub(super) fn finish_target(
        &mut self,
        frame: &RenderFramePacket,
        publish: bool,
        submitted: bool,
    ) {
        self.gi.finish(frame, publish);
        self.scene
            .instances
            .lods
            .finish_target(frame.target().logical_id(), publish);
        self.view_jitters.lock().finish(frame, publish);
        self.motion.history.finish(frame, publish);
        self.wind_history.finish(frame, publish);
        self.csm.finish(frame, publish);
        if let Some(capture) = self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
        {
            for view in capture.views.as_deref().unwrap_or_default() {
                self.csm.take_recycled(view.id);
            }
        }
        for feature in self.submission_features_mut() {
            feature.finish_target(frame, submitted);
            feature.finish_target_publication(frame, publish);
        }
    }

    fn publish_submitted_target(&mut self, frame: &RenderFramePacket) {
        if self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
            .is_some_and(|t| t.views.is_some())
            && let Some(warm) = &mut self.startup_prewarm
        {
            warm.submitted = true;
        }
        self.target_captures.commit_fields(frame);
        self.finish_target(frame, true, true);
        if let Some(gpu) = &mut self.gpu {
            gpu.finish_target(frame, true, &mut self.scene.instances);
        }
        let pool = self.driven.pool.stats();
        let capture = self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
            .filter(|c| c.matches(frame.target()));
        let Some(capture) = capture else { return };
        let views = capture.views.as_deref().unwrap_or_default();
        self.driven.publish(frame, views, pool, |id| {
            let mut stats = capture
                .plans
                .borrow()
                .get(&id)
                .map(|plan| plan.recording.submission.get())
                .unwrap_or_default();
            #[cfg(not(target_family = "wasm"))]
            if let Some(delta) = capture.depth_stats.get(&id).and_then(|slot| slot.get()) {
                crate::gpu::record::add_draw_stats(&mut stats, *delta);
            }
            stats.draw_batches = capture.draws.view(id).map_or(0, |view| view.all().len());
            stats.surface_upload_bytes = capture
                .uploaded
                .as_ref()
                .map_or(0, |data| data.surface_upload_bytes);
            stats.bindless = capture.scene.bindless.stats();
            stats
        });
    }
}

impl RenderPresentationHook for Gpu3dPass {
    fn on_window_submitted(&mut self, _: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(frame);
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
        for feature in self.submission_features_mut() {
            feature.discard_presentation(target, stamp);
        }
    }

    fn on_presented(&mut self, _world: &mut World, _frame: &RenderFramePacket) -> GpuResult {
        Ok(())
    }

    fn on_image_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(frame);
    }

    fn collect_target_presentation(
        &mut self,
        frame: &RenderFramePacket,
        snapshots: &mut nara_render_core::gpu::TargetPresentations,
    ) {
        self.mesh_presentation.collect(frame, snapshots);
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        self.retire_target(world, RenderTarget::Image(image), stamp);
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: nara_window::WindowId) {
        self.retire_target(world, RenderTarget::Window(window), None);
    }

    fn on_surface_detached(&mut self, _world: &mut World) {
        let window_target = |target: RenderTarget| target.window_id(None).is_some();
        self.target_captures.invalidate_materials(window_target);
        self.gi.retire(|target, _| window_target(target));
        self.view_jitters.lock().retire_windows();
        self.motion.history.retire_windows();
        self.wind_history.retire_windows();
        self.csm.retire_windows();
        self.driven.retire_targets(window_target, None);
        self.scene.instances.lods.retire_targets(window_target);
        for feature in self.submission_features_mut() {
            feature.retire_targets(&|target, _| window_target(target));
        }

        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard_matching(window_target);
            gpu.custom_bindings.retire_targets(window_target);
        }
        self.mesh_presentation.detach(_world);
    }
}
