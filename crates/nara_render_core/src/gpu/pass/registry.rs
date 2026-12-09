use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
};

use nara_asset::Handle;
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderImage2d, RenderImageRegistration,
    RenderPresentationStamp, ViewDimension,
    gpu::{
        GpuContext, GraphPass, PostProcessPass, PostProcessStage, TextureCache, TextureLease,
        WgpuImageOutput, WgpuRenderError,
    },
    graph::{GraphError, PassId},
};

use super::{RenderPass, RenderPassContext, RenderPresentationHook, RenderViewPass};

const MAX_PENDING_WINDOW_SUBMISSIONS: usize = 8;

struct ImagePresentation {
    image: Handle<RenderImage2d>,
    stamp: RenderPresentationStamp,
    lifetime: ImagePresentationLifetime,
}

enum ImagePresentationLifetime {
    Registered(RenderImageRegistration),
    Leased(Weak<TextureLease>),
    External,
}

/// Device-local world renderers, post-process effects, and overlays.
///
/// A desktop plugin can initialize this registry as a `NonSend` during app configuration.
/// The presenter takes ownership when it creates the renderer. Offscreen hosts register on their
/// renderer directly. Each overlay loads and updates the final color attachment.
#[derive(Default)]
pub struct RenderPassRegistry {
    overlays: Vec<(PassId, Box<dyn RenderPass>)>,
    views: HashMap<ViewDimension, Box<dyn RenderViewPass>>,
    view_overlays: Vec<(ViewDimension, PassId, Box<dyn RenderPass>)>,
    post_process: Vec<(PassId, PostProcessStage, Box<dyn PostProcessPass>)>,
    windows: HashMap<WindowId, VecDeque<RenderPresentationStamp>>,
    image_outputs: VecDeque<ImagePresentation>,
}

impl RenderPassRegistry {
    pub fn register_view_pass(
        &mut self,
        dimension: ViewDimension,
        pass: impl RenderViewPass + 'static,
    ) -> Result<(), WgpuRenderError> {
        if self.views.contains_key(&dimension) {
            return Err(WgpuRenderError::InvalidTarget(
                "a view pass already owns this projection dimension",
            ));
        }
        self.views.insert(dimension, Box::new(pass));
        Ok(())
    }

    /// Removes the view renderer owning `dimension`, allowing a custom pipeline to replace it.
    pub fn remove_view_pass(
        &mut self,
        dimension: ViewDimension,
    ) -> Option<Box<dyn RenderViewPass>> {
        self.views.remove(&dimension)
    }

    pub(in crate::gpu) fn view_renderer(
        &self,
        dimension: ViewDimension,
    ) -> Option<&dyn RenderViewPass> {
        self.views.get(&dimension).map(Box::as_ref)
    }

    /// Accesses a registered view renderer to configure its extensions in place.
    pub fn view_pass_mut<P: RenderViewPass>(&mut self, dimension: ViewDimension) -> Option<&mut P> {
        let pass: &mut dyn Any = self.views.get_mut(&dimension)?.as_mut();
        pass.downcast_mut()
    }

    pub(in crate::gpu) fn view_overlays(
        &self,
        dimension: ViewDimension,
    ) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.view_overlays
            .iter()
            .enumerate()
            .filter(move |(_, (target, _, _))| *target == dimension)
            .map(|(index, (_, id, pass))| (index, *id, pass.as_ref()))
    }

    pub(in crate::gpu) fn screen_overlays(
        &self,
    ) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.overlays
            .iter()
            .enumerate()
            .map(|(index, (id, pass))| (index, *id, pass.as_ref()))
    }

    pub(in crate::gpu) fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        bindings: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.views
            .get_mut(&view.dimension())
            .ok_or(WgpuRenderError::InvalidTarget(
                "unregistered renderer in the frame plan",
            ))?
            .record(context, view, step, bindings)
    }

    /// Runs effects in registration order within their stage, once per target or scoped view.
    pub fn register_post_process(
        &mut self,
        id: PassId,
        stage: PostProcessStage,
        pass: impl PostProcessPass + 'static,
    ) -> Result<(), GraphError> {
        if self
            .post_process
            .iter()
            .any(|(previous, _, _)| *previous == id)
        {
            return Err(GraphError::DuplicatePass(id));
        }
        self.post_process.push((id, stage, Box::new(pass)));
        Ok(())
    }

    pub fn remove_post_process(&mut self, id: PassId) -> Option<Box<dyn PostProcessPass>> {
        let index = self
            .post_process
            .iter()
            .position(|(key, _, _)| *key == id)?;
        Some(self.post_process.remove(index).2)
    }

    /// Accesses a registered effect to edit its runtime parameters and preserve its GPU caches.
    pub fn post_process_mut<P: PostProcessPass>(&mut self, id: PassId) -> Option<&mut P> {
        let (_, _, pass) = self
            .post_process
            .iter_mut()
            .find(|(key, _, _)| *key == id)?;
        let pass: &mut dyn std::any::Any = pass.as_mut();
        pass.downcast_mut()
    }

    pub(in crate::gpu) fn post_processes(
        &self,
    ) -> impl Iterator<Item = (usize, PassId, PostProcessStage, &dyn PostProcessPass)> {
        self.post_process
            .iter()
            .enumerate()
            .map(|(index, (id, stage, pass))| (index, *id, *stage, pass.as_ref()))
    }

    pub(in crate::gpu) fn record_post_process(
        &mut self,
        index: usize,
        world: &World,
        context: &mut RenderPassContext<'_>,
        bindings: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, _, pass) =
            self.post_process
                .get_mut(index)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "unregistered post-process pass in the frame plan",
                ))?;
        pass.prepare(world, context.frame);
        pass.record(context, bindings)
    }

    pub fn register_overlay(
        &mut self,
        id: PassId,
        pass: impl RenderPass + 'static,
    ) -> Result<(), GraphError> {
        if self.overlay_ids().any(|previous| previous == id) {
            return Err(GraphError::DuplicatePass(id));
        }
        self.overlays.push((id, Box::new(pass)));
        Ok(())
    }

    pub fn remove_overlay(&mut self, id: PassId) -> Option<Box<dyn RenderPass>> {
        let index = self.overlays.iter().position(|(key, _)| *key == id)?;
        Some(self.overlays.remove(index).1)
    }

    /// Draws after each matching world view, before compositing and screen overlays.
    /// A pass can use the view renderer's depth attachment when one is published.
    pub fn register_view_overlay(
        &mut self,
        dimension: ViewDimension,
        id: PassId,
        pass: impl RenderPass + 'static,
    ) -> Result<(), GraphError> {
        if self
            .view_overlays
            .iter()
            .any(|(_, previous, _)| *previous == id)
        {
            return Err(GraphError::DuplicatePass(id));
        }
        self.view_overlays.push((dimension, id, Box::new(pass)));
        Ok(())
    }

    pub fn remove_view_overlay(&mut self, id: PassId) -> Option<Box<dyn RenderPass>> {
        let index = self
            .view_overlays
            .iter()
            .position(|(_, key, _)| *key == id)?;
        Some(self.view_overlays.remove(index).2)
    }

    pub fn has_overlays(&self) -> bool {
        !self.overlays.is_empty()
    }

    pub fn overlay_ids(&self) -> impl Iterator<Item = PassId> + '_ {
        self.overlays.iter().map(|(id, _)| *id)
    }

    /// Captures overlays for a manually managed destination.
    pub fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        for (_, pass) in &mut self.overlays {
            pass.prepare(world, frame);
        }
        for (dimension, _, pass) in &mut self.view_overlays {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                pass.prepare(world, frame);
            }
        }
    }

    pub(in crate::gpu) fn prepare_views(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        shared_consumers: &[&'static str],
    ) -> bool {
        let mut needs_hdr = false;
        let has_consumer = |label| shared_consumers.contains(&label);
        let inherits_effects = frame.post_process_mode() == crate::PostProcessMode::Inherit;
        for (dimension, pass) in &mut self.views {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                pass.prepare_with_shared_transients(world, frame, &has_consumer);
                needs_hdr |= pass.requires_linear_scene() || inherits_effects && pass.needs_hdr();
            }
        }
        needs_hdr
    }

    pub(in crate::gpu) fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        gpu: &GpuContext,
        mut read: impl FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        let extent = frame
            .world_canvas()
            .map_or(frame.target().extent(), |canvas| canvas.extent());
        let has_consumer = |label| {
            frame.post_process_mode() == crate::PostProcessMode::Inherit
                && self.post_process.iter().any(|(_, _, pass)| {
                    pass.required_view_transients().contains(&label)
                        && pass
                            .view_scope(world, frame)
                            .invocations(frame)
                            .next()
                            .is_some()
                        && !matches!(pass.plan_with_gpu(world, frame, extent, gpu), Ok(None))
                })
        };
        for (dimension, pass) in &mut self.views {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                pass.frame_image_reads(world, frame, gpu.device(), &has_consumer, &mut read)?;
            }
        }
        Ok(())
    }

    pub fn begin_frame(&mut self) {
        for pass in self.views.values_mut() {
            pass.begin_frame();
        }
        for (_, pass) in &mut self.overlays {
            pass.begin_frame();
        }
        for (_, _, pass) in &mut self.view_overlays {
            pass.begin_frame();
        }
        for (_, _, pass) in &mut self.post_process {
            pass.begin_frame();
        }
    }

    pub(in crate::gpu) fn begin_frame_extraction(
        &mut self,
        gpu: &GpuContext,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        for pass in self.views.values_mut() {
            pass.prepare_device(gpu);
            pass.begin_frame_extraction(world, frames, complete);
        }
    }

    pub(in crate::gpu) fn finish_unpresented_target(
        &mut self,
        frame: &RenderFramePacket,
        submitted: bool,
    ) {
        for pass in self.views.values_mut() {
            pass.finish_unpresented_target(frame, submitted);
        }
    }

    pub(crate) fn abort_frame(&mut self) {
        for pass in self.views.values_mut() {
            pass.abort_frame();
        }
        for (_, pass) in &mut self.overlays {
            pass.abort_frame();
        }
        for (_, _, pass) in &mut self.view_overlays {
            pass.abort_frame();
        }
        for (_, _, pass) in &mut self.post_process {
            pass.abort_frame();
        }
    }

    pub(crate) fn adopt(&mut self, pending: &mut Self) -> Result<(), WgpuRenderError> {
        if let Some(id) = pending
            .overlay_ids()
            .find(|id| self.overlay_ids().any(|old| old == *id))
        {
            return Err(GraphError::DuplicatePass(id).into());
        }
        if pending
            .views
            .keys()
            .any(|dimension| self.views.contains_key(dimension))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "a view pass already owns this projection dimension",
            ));
        }
        if let Some((_, id, _)) = pending.view_overlays.iter().find(|(_, id, _)| {
            self.view_overlays
                .iter()
                .any(|(_, previous, _)| previous == id)
        }) {
            return Err(GraphError::DuplicatePass(*id).into());
        }
        if let Some((id, _, _)) = pending.post_process.iter().find(|(id, _, _)| {
            self.post_process
                .iter()
                .any(|(previous, _, _)| previous == id)
        }) {
            return Err(GraphError::DuplicatePass(*id).into());
        }
        self.views.extend(pending.views.drain());
        self.overlays.append(&mut pending.overlays);
        self.view_overlays.append(&mut pending.view_overlays);
        self.post_process.append(&mut pending.post_process);
        Ok(())
    }

    pub(in crate::gpu) fn record_overlay(
        &mut self,
        index: usize,
        for_view: bool,
        context: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let pass = if for_view {
            self.view_overlays.get_mut(index).map(|(_, _, pass)| pass)
        } else {
            self.overlays.get_mut(index).map(|(_, pass)| pass)
        }
        .ok_or(WgpuRenderError::InvalidTarget(
            "unregistered overlay in the frame plan",
        ))?;
        pass.execute(context)
    }

    pub fn clear_caches(&mut self) {
        self.windows.clear();
        // Published images remain tracked until the owner can withdraw their snapshots from World.
        for pass in self.views.values_mut() {
            pass.clear_caches();
        }
        for (_, pass) in &mut self.overlays {
            pass.clear_caches();
        }
        for (_, _, pass) in &mut self.view_overlays {
            pass.clear_caches();
        }
        for (_, _, pass) in &mut self.post_process {
            pass.clear_caches();
        }
    }

    /// Publishes a successfully displayed window using its packet from the render report.
    pub fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let RenderFrameTarget::Window(window) = frame.target() else {
            return Ok(());
        };
        if !self.take_window_submission(window.id, frame.presentation_stamp()) {
            return Ok(());
        }
        let mut result = Ok(());
        for hook in self.hooks() {
            result = result.and(hook.on_presented(world, frame));
        }
        result
    }

    /// Releases a submitted window frame that the host will never display.
    pub fn discard_window_submission(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        if self.take_window_submission(window, stamp) {
            self.notify_window_discarded(window, stamp);
        }
    }

    fn take_window_submission(&mut self, window: WindowId, stamp: RenderPresentationStamp) -> bool {
        let Some(pending) = self.windows.get_mut(&window) else {
            return false;
        };
        let Some(index) = pending.iter().position(|candidate| *candidate == stamp) else {
            return false;
        };
        pending.remove(index);
        if pending.is_empty() {
            self.windows.remove(&window);
        }
        true
    }

    fn notify_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        for hook in self.hooks() {
            hook.on_window_discarded(window, stamp);
        }
    }

    pub(in crate::gpu) fn on_submitted(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        output: Option<&WgpuImageOutput>,
    ) {
        match frame.target() {
            RenderFrameTarget::Window(window) => {
                let pending = self.windows.entry(window.id).or_default();
                pending.push_back(frame.presentation_stamp());
                if pending.len() > MAX_PENDING_WINDOW_SUBMISSIONS
                    && let Some(discarded) = pending.pop_front()
                {
                    self.notify_window_discarded(window.id, discarded);
                }
                for hook in self.hooks() {
                    hook.on_window_submitted(world, frame);
                }
            }
            RenderFrameTarget::Image(image) => {
                let registration = frame.image_registration();
                if registration.is_some_and(|registration| !registration.is_live()) {
                    self.finish_unpresented_target(frame, true);
                    return;
                }
                let image = image.image();
                self.image_outputs
                    .retain(|presented| presented.image != image);
                let mut index = 0;
                while let Some(presented) = self.image_outputs.get(index) {
                    if matches!(&presented.lifetime,
                        ImagePresentationLifetime::Registered(registration) if !registration.is_live())
                    {
                        let retired = self
                            .image_outputs
                            .remove(index)
                            .expect("registered image exists");
                        self.notify_image_invalidated(world, retired.image, Some(retired.stamp));
                    } else {
                        index += 1;
                    }
                }
                let lifetime = if let Some(registration) = registration {
                    ImagePresentationLifetime::Registered(registration.clone())
                } else if let Some(output) = output {
                    ImagePresentationLifetime::Leased(Arc::downgrade(&output.0))
                } else {
                    ImagePresentationLifetime::External
                };
                self.image_outputs.push_back(ImagePresentation {
                    image,
                    stamp: frame.presentation_stamp(),
                    lifetime,
                });
                // A lease still held by a producer, sampler, or host can still be displayed.
                while self.image_outputs.len() > TextureCache::MAX_ACTIVE
                    && let Some(index) = self.image_outputs.iter().position(|presented| {
                        matches!(&presented.lifetime,
                            ImagePresentationLifetime::Leased(lease) if lease.strong_count() == 0)
                    })
                {
                    let abandoned = self
                        .image_outputs
                        .remove(index)
                        .expect("the lease index exists");
                    self.notify_image_invalidated(world, abandoned.image, Some(abandoned.stamp));
                }
                for hook in self.hooks() {
                    hook.on_image_submitted(world, frame);
                }
            }
        }
    }

    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.windows.remove(&window);
        for hook in self.hooks() {
            hook.on_surface_invalidated(world, window);
        }
    }

    /// Withdraws hit geometry for a host-managed image that is no longer displayed or sampled.
    /// Call this when retiring an unregistered attachment supplied to `render_to_view`.
    pub fn on_image_invalidated(&mut self, world: &World, image: Handle<RenderImage2d>) {
        self.image_outputs
            .retain(|presented| presented.image != image);
        self.notify_image_invalidated(world, image, None);
    }

    fn notify_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        for hook in self.hooks() {
            hook.on_image_invalidated(world, image, stamp);
        }
    }

    pub(in crate::gpu) fn revoke_image_presentations(&mut self, world: &mut World) {
        for presented in std::mem::take(&mut self.image_outputs) {
            self.notify_image_invalidated(world, presented.image, Some(presented.stamp));
        }
    }

    pub fn on_surface_detached(&mut self, world: &mut World) {
        self.windows.clear();
        self.revoke_image_presentations(world);
        for hook in self.hooks() {
            hook.on_surface_detached(world);
        }
    }

    pub fn sync_window_input(&mut self, world: &mut World) {
        for hook in self.hooks() {
            hook.sync_window_input(world);
        }
    }

    fn hooks(&mut self) -> impl Iterator<Item = &mut dyn RenderPresentationHook> {
        self.overlays
            .iter_mut()
            .map(|(_, pass)| pass)
            .chain(self.view_overlays.iter_mut().map(|(_, _, pass)| pass))
            .filter_map(|pass| pass.presentation_hook())
            .chain(
                self.views
                    .values_mut()
                    .filter_map(|pass| pass.presentation_hook()),
            )
    }
}

#[cfg(test)]
mod tests {
    use crate::gpu::ViewGraph;

    use super::*;

    struct DummyViewPass(&'static str);

    impl RenderViewPass for DummyViewPass {
        fn plan(
            &self,
            _graph: &mut ViewGraph<'_>,
            _view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }

        fn record(
            &mut self,
            _context: &mut RenderPassContext<'_>,
            _view: &ExtractedView,
            _step: u8,
            _pass: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    #[test]
    fn pending_window_submissions_are_bounded_and_consumed_by_exact_stamp() {
        use std::num::NonZeroU64;

        use nara_window::{Window, WindowResolution};

        use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

        let mut registry = RenderPassRegistry::default();
        let mut world = World::new();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let views = ExtractedViews::default();
        let window = WindowId::new(1);
        let other = WindowId::new(2);
        let packet = |id, submission| {
            let mut window = Window::new("pending presentation", WindowResolution::new(64, 64));
            window.id = id;
            let mut builder = RenderFrameBuilder::new(source, 7, &views);
            builder.add_window(&window, true);
            let mut packet = builder.build().unwrap().packets()[0].clone();
            packet.submission_id = NonZeroU64::new(submission);
            packet
        };
        let other_packet = packet(other, 1);
        registry.on_submitted(&world, &other_packet, None);
        for index in 1..=MAX_PENDING_WINDOW_SUBMISSIONS as u64 + 1 {
            registry.on_submitted(&world, &packet(window, index), None);
        }
        let pending = &registry.windows[&window];
        assert_eq!(pending.len(), MAX_PENDING_WINDOW_SUBMISSIONS);
        assert_eq!(
            pending.front(),
            Some(&packet(window, 2).presentation_stamp())
        );
        registry
            .on_presented(&mut world, &packet(window, 1))
            .unwrap();
        assert_eq!(
            registry.windows[&window].len(),
            MAX_PENDING_WINDOW_SUBMISSIONS
        );
        registry
            .on_presented(&mut world, &packet(window, 2))
            .unwrap();
        registry.discard_window_submission(window, packet(window, 3).presentation_stamp());
        registry
            .on_presented(&mut world, &packet(window, 3))
            .unwrap();
        assert_eq!(
            registry.windows[&window].front(),
            Some(&packet(window, 4).presentation_stamp())
        );
        registry.on_surface_invalidated(&mut world, window);
        assert!(!registry.windows.contains_key(&window));
        assert_eq!(
            registry.windows[&other].front(),
            Some(&other_packet.presentation_stamp())
        );
        registry.on_presented(&mut world, &other_packet).unwrap();
        assert!(registry.windows.is_empty());
    }

    #[test]
    fn remove_view_pass_replaces_dimension_owner() {
        let mut registry = RenderPassRegistry::default();
        assert!(registry.remove_view_pass(ViewDimension::ThreeD).is_none());

        registry
            .register_view_pass(ViewDimension::ThreeD, DummyViewPass("stock"))
            .unwrap();
        assert!(
            registry
                .register_view_pass(ViewDimension::ThreeD, DummyViewPass("duplicate"))
                .is_err()
        );

        let removed = registry.remove_view_pass(ViewDimension::ThreeD);
        assert!(removed.is_some());
        assert!(
            registry
                .view_pass_mut::<DummyViewPass>(ViewDimension::ThreeD)
                .is_none()
        );

        registry
            .register_view_pass(ViewDimension::ThreeD, DummyViewPass("custom"))
            .unwrap();
        assert_eq!(
            registry
                .view_pass_mut::<DummyViewPass>(ViewDimension::ThreeD)
                .map(|pass| pass.0),
            Some("custom")
        );
    }
}
