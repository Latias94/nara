use std::{any::Any, collections::HashMap, sync::Arc};

use nara_asset::{
    Handle, RuntimeAssetSource,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    Color, Extent2d, ExtractedView, RenderFramePacket, RenderImage2d, RenderImagePacket,
    ViewDimension,
    graph::{GraphError, PassId},
};

use super::{
    FrameRingBuffer, GpuContext, GpuImageCache, GraphPass, GraphTexture, PooledTextureDescriptor,
    PostProcessPass, PostProcessStage, RenderTargetView, SamplerCache, TextureCache, TextureLease,
    ViewGraph, WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
};

/// Records GPU commands into the renderer's current frame encoder.
pub trait RenderPass {
    /// Starts a new submission and discards any unpublished results from the previous one.
    fn begin_frame(&mut self) {}

    /// Discards unpublished results when any pass rejects the submission.
    fn abort_frame(&mut self) {}

    /// Captures immutable input for the destination that the host is about to render.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Declares scratch textures used only by this overlay's node, in binding order.
    /// During planning, derive the descriptors from the world, target packet, and attachment
    /// geometry without side effects or relying on `begin_frame` or `prepare` for this target.
    /// View overlays receive the scene attachment's extent and format. Screen overlays receive
    /// the final output's extent and format.
    ///
    /// Textures with `COPY_DST` are isolated from other nodes in the same submission so
    /// queue uploads cannot replace data before an earlier node consumes it.
    fn scratch_textures(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _extent: Extent2d,
        _format: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        Vec::new()
    }

    /// The renderer submits the encoder after every pass succeeds.
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError>;

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        None
    }

    /// Drops device-bound caches (such as pipelines or bind groups) after device loss.
    fn clear_caches(&mut self) {}
}

/// Draws one world view into the scene raster before post-processing and overlays.
pub trait RenderViewPass: Any {
    /// Starts CPU extraction for a submission, before discovering image reads or planning targets.
    /// The hook also runs when no destination uses this pass's view dimension.
    fn begin_frame_extraction(&mut self, _world: &World, _has_views: bool) {}

    /// Advances frame-local state after the renderer accepts the batch for recording.
    fn begin_frame(&mut self) {}

    fn abort_frame(&mut self) {}

    /// Captures CPU data for a destination. The renderer calls this during planning and again
    /// after `begin_frame` before recording the destination.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Captures a destination with access to declared post-process reads. The default forwards
    /// to `prepare`. Use the lookup to avoid capturing data for unrequested shared attachments.
    fn prepare_with_shared_transients(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _has_consumer: &dyn Fn(&'static str) -> bool,
    ) {
        self.prepare(world, frame);
    }

    /// Declares same-submission image reads inferred from this destination's draw data.
    /// Runs before graph planning. The resolved inputs are available during planning and
    /// through [`RenderPassContext::frame_image`] when recording.
    fn frame_image_reads(
        &mut self,
        _world: &World,
        _frame: &RenderFramePacket,
        _device: &wgpu::Device,
        _has_consumer: &dyn Fn(&'static str) -> bool,
        _read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Requests a linear HDR scene attachment after preparation for destinations that inherit post-processing.
    fn needs_hdr(&self) -> bool {
        false
    }

    /// Requires a linear HDR scene attachment even on targets with effects disabled.
    /// Those targets preserve their channels through a direct output blit.
    fn requires_linear_scene(&self) -> bool {
        false
    }

    /// Declares a view from its prepared inputs before `begin_frame` and target recording.
    /// The result must remain valid as earlier targets record work in this submission.
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError>;

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError>;

    fn clear_caches(&mut self) {}
}

/// Connects an overlay's recorded frame to the window that displays it.
pub trait RenderPresentationHook {
    /// Publishes the result of this frame and target once its swapchain image presents.
    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError>;

    /// Invalidates visible geometry while the host restores or reconfigures the surface.
    fn on_surface_invalidated(&mut self, _world: &mut World, _window: WindowId) {}

    /// Withdraws presentation and input ownership for all of the host's windows when it retires.
    fn on_surface_detached(&mut self, _world: &mut World) {}

    /// Applies input-dependent platform state even while a new presentation is pending.
    fn sync_window_input(&mut self, _world: &mut World) {}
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

    pub(super) fn view_renderer(&self, dimension: ViewDimension) -> Option<&dyn RenderViewPass> {
        self.views.get(&dimension).map(Box::as_ref)
    }

    /// Accesses a registered view renderer to configure its extensions in place.
    pub fn view_pass_mut<P: RenderViewPass>(&mut self, dimension: ViewDimension) -> Option<&mut P> {
        let pass: &mut dyn Any = self.views.get_mut(&dimension)?.as_mut();
        pass.downcast_mut()
    }

    pub(super) fn view_overlays(
        &self,
        dimension: ViewDimension,
    ) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.view_overlays
            .iter()
            .enumerate()
            .filter(move |(_, (target, _, _))| *target == dimension)
            .map(|(index, (_, id, pass))| (index, *id, pass.as_ref()))
    }

    pub(super) fn screen_overlays(&self) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.overlays
            .iter()
            .enumerate()
            .map(|(index, (id, pass))| (index, *id, pass.as_ref()))
    }

    pub(super) fn record_view(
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

    /// Runs the effect once per active destination, in registration order within its stage.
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

    pub(super) fn post_processes(
        &self,
    ) -> impl Iterator<Item = (usize, PassId, PostProcessStage, &dyn PostProcessPass)> {
        self.post_process
            .iter()
            .enumerate()
            .map(|(index, (id, stage, pass))| (index, *id, *stage, pass.as_ref()))
    }

    pub(super) fn record_post_process(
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

    pub(super) fn prepare_views(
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

    pub(super) fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        device: &wgpu::Device,
        mut read: impl FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        let extent = frame
            .world_canvas()
            .map_or(frame.target().extent(), |canvas| canvas.extent());
        let has_consumer = |label| {
            frame.post_process_mode() == crate::PostProcessMode::Inherit
                && self.post_process.iter().any(|(_, _, pass)| {
                    pass.required_view_transients().contains(&label)
                        && !matches!(pass.plan(world, frame, extent, device), Ok(None))
                })
        };
        for (dimension, pass) in &mut self.views {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                pass.frame_image_reads(world, frame, device, &has_consumer, &mut read)?;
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

    pub(super) fn begin_frame_extraction<'a>(
        &mut self,
        world: &World,
        frames: impl Iterator<Item = &'a RenderFramePacket> + Clone,
    ) {
        for (dimension, pass) in &mut self.views {
            let has_views = frames.clone().any(|frame| {
                frame
                    .views()
                    .iter()
                    .any(|view| view.dimension() == *dimension)
            });
            pass.begin_frame_extraction(world, has_views);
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

    pub(super) fn record_overlay(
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

    pub fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        for hook in self.hooks() {
            hook.on_presented(world, frame)?;
        }
        Ok(())
    }

    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        for hook in self.hooks() {
            hook.on_surface_invalidated(world, window);
        }
    }

    pub fn on_surface_detached(&mut self, world: &mut World) {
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
    }
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    uploads: FrameRingBuffer,
    images: GpuImageCache,
    samplers: SamplerCache,
    frame: u64,
    pub(super) textures: TextureCache,
    transients: Vec<Arc<TextureLease>>,
}

impl GpuFrameResources {
    pub fn new(context: &GpuContext) -> Self {
        Self {
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(context, "nara_sampled_image", 1024),
            samplers: SamplerCache::new(context.device()),
            frame: 0,
            textures: TextureCache::default(),
            transients: Vec::new(),
        }
    }

    pub fn begin_frame(&mut self, epoch: super::GpuEpoch) {
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        self.uploads.begin_frame(epoch);
    }

    pub(super) fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.images.set_asset_source(source);
    }

    pub(super) fn discard_caches(&mut self) {
        self.images.clear();
        self.samplers.clear();
        self.uploads = FrameRingBuffer::default();
        self.textures.reset();
    }

    pub(super) fn retain_transients(&self, retained: &mut Vec<Box<dyn Send + Sync>>) {
        retained.extend(
            self.transients
                .iter()
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>),
        );
    }

    pub(super) fn end_frame(
        &mut self,
        context: &GpuContext,
        owner: &super::work::GpuBoundary<'_>,
        submission: Option<&super::GpuSubmission>,
        upload_retirement: Option<&super::GpuSubmission>,
    ) {
        self.uploads
            .end_frame(context, owner, submission.or(upload_retirement));
        if submission.is_none() {
            for lease in &self.transients {
                lease.discard();
            }
        }
        self.transients.clear();
    }

    pub(super) fn graph_textures(
        &mut self,
        gpu: &GpuContext,
        descriptors: &[PooledTextureDescriptor],
        work: &mut WgpuNativeWorkStats,
    ) -> Result<Vec<Arc<TextureLease>>, WgpuRenderError> {
        let mut slots = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let descriptor = descriptor.normalized();
            let reusable = descriptor
                .can_alias()
                .then(|| {
                    self.transients.iter().find(|lease| {
                        Arc::strong_count(lease) == 1 && lease.descriptor() == descriptor
                    })
                })
                .flatten();
            let lease = if let Some(lease) = reusable {
                Arc::clone(lease)
            } else {
                let lease = self.textures.acquire(gpu, descriptor, work)?;
                self.transients.push(Arc::clone(&lease));
                lease
            };
            slots.push(lease);
        }
        Ok(slots)
    }
}

/// Shared attachments and GPU services for encoding one pass.
pub struct RenderPassContext<'a> {
    gpu: &'a GpuContext,
    pub adapter: &'a wgpu::Adapter,
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub target: RenderTargetView<'a>,
    pub frame: &'a RenderFramePacket,
    frame_images: &'a [(RenderImagePacket, WgpuImageOutput)],
    work: &'a mut WgpuNativeWorkStats,
    resources: &'a mut GpuFrameResources,
    pub(super) world_instances: usize,
    pub(super) draw_calls: usize,
    #[cfg(feature = "debug-draw")]
    pub(crate) shadow_debug: Option<crate::DebugDraw3d>,
    active_view: Option<ExtractedView>,
    view_depth: Option<RenderTargetView<'a>>,
    overlay: Option<GraphPass<'a>>,
}

impl<'a> RenderPassContext<'a> {
    pub fn new(
        gpu: &'a GpuContext,
        encoder: &'a mut wgpu::CommandEncoder,
        target: RenderTargetView<'a>,
        frame: &'a RenderFramePacket,
        work: &'a mut WgpuNativeWorkStats,
        resources: &'a mut GpuFrameResources,
    ) -> Self {
        Self {
            gpu,
            adapter: gpu.adapter(),
            device: gpu.device(),
            queue: gpu.queue(),
            encoder,
            target,
            frame,
            frame_images: &[],
            work,
            resources,
            world_instances: 0,
            draw_calls: 0,
            #[cfg(feature = "debug-draw")]
            shadow_debug: None,
            active_view: None,
            view_depth: None,
            overlay: None,
        }
    }

    /// Returns an overlay scratch attachment declared by [`RenderPass::scratch_textures`].
    pub fn scratch_texture(&self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.overlay
            .zip(index.checked_add(1))
            .ok_or(WgpuRenderError::InvalidTarget(
                "no overlay scratch at this index",
            ))
            .and_then(|(pass, index)| pass.write(index))
    }

    pub(super) fn set_node(
        &mut self,
        target: RenderTargetView<'a>,
        view: Option<ExtractedView>,
        depth: Option<RenderTargetView<'a>>,
        overlay: Option<GraphPass<'a>>,
    ) {
        self.target = target;
        self.active_view = view;
        self.view_depth = depth;
        self.overlay = overlay;
    }

    /// Makes the frame's image outputs available to later targets through declared dependencies.
    pub fn with_frame_images(mut self, images: &'a [(RenderImagePacket, WgpuImageOutput)]) -> Self {
        self.frame_images = images;
        self
    }

    pub fn frame_image(&self, image: Handle<RenderImage2d>) -> Option<&'a wgpu::TextureView> {
        self.frame_image_output(image)?.native_view()
    }

    /// Borrows a declared image output, including its physical pool residency for binding caches.
    pub fn frame_image_output(&self, image: Handle<RenderImage2d>) -> Option<&'a WgpuImageOutput> {
        if !self.frame.image_inputs().contains(&image) {
            return None;
        }
        self.frame_images
            .iter()
            .find_map(|(packet, output)| (packet.image() == image).then_some(output))
    }

    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .view(self.gpu, self.work, image, self.resources.frame)
    }

    #[cfg(feature = "render-prepare")]
    pub fn sampled_prepared_image(
        &mut self,
        image: &crate::image::PreparedImageResource,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .prepared_view(self.gpu, self.work, image, self.resources.frame)
    }

    pub fn white_image(&mut self) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .white_view(self.gpu, self.work, self.resources.frame)
    }

    pub fn resident_image(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        self.resources.images.resident_view(hash)
    }

    /// Counts submitted world instances for this destination's presentation report.
    pub fn record_world_instances(&mut self, count: usize) {
        self.world_instances = self.world_instances.saturating_add(count);
    }

    /// Adds the number of draw commands this pass encoded to the destination's report.
    pub fn record_draw_calls(&mut self, count: usize) {
        self.draw_calls = self.draw_calls.saturating_add(count);
    }

    /// Appends this view's shadow camera volume to the developer overlay when enabled.
    #[cfg(feature = "debug-draw")]
    pub fn record_shadow_frustum(&mut self, world_to_clip: nara_core::Mat4, color: Color) {
        if let Some(draw) = &mut self.shadow_debug
            && let Some(mapping) = crate::ViewMapping3d::new(world_to_clip)
        {
            draw.frustum(mapping, 128.0, color);
        }
    }

    /// Returns the current world view while executing a view renderer or its overlays.
    pub fn active_view(&self) -> Option<&ExtractedView> {
        self.active_view.as_ref()
    }

    /// Borrows the current view's depth attachment. The stock 3D pass uses reverse Z.
    pub fn view_depth(&self) -> Option<RenderTargetView<'_>> {
        self.view_depth
    }

    pub fn image_sampler(&mut self, descriptor: SamplerDescriptor) -> wgpu::Sampler {
        self.resources.samplers.get_or_create(descriptor).clone()
    }

    pub fn begin_color_pass(
        &mut self,
        label: &str,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPass<'_> {
        begin_color_pass(self.encoder, self.target.view, label, load)
    }

    /// Begins a color pass with the current view's depth attached read-only.
    pub fn begin_color_pass_with_view_depth(
        &mut self,
        label: &str,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> Option<wgpu::RenderPass<'_>> {
        let depth = self.view_depth?;
        Some(self.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[color_attachment(self.target.view, load)],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth.view,
                depth_ops: None,
                stencil_ops: None,
            }),
            ..Default::default()
        }))
    }

    pub fn clear(&mut self, color: Color) {
        self.begin_color_pass(
            "nara_scene_clear",
            wgpu::LoadOp::Clear(super::premultiplied_clear_color(color)),
        );
    }

    /// Uploads nonempty 4-byte-aligned bytes through the renderer's pooled frame ring buffer.
    pub fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.resources
            .uploads
            .upload(self.gpu, self.encoder, self.work, label, usage, bytes)
    }

    /// The weak token expires when the frame ring stops retaining this buffer for reuse.
    pub fn upload_buffer_with_residency(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, std::sync::Weak<()>), WgpuRenderError> {
        self.resources.uploads.upload_with_residency(
            self.gpu,
            self.encoder,
            self.work,
            label,
            usage,
            bytes,
        )
    }

    pub fn create_buffer(&mut self, desc: &wgpu::BufferDescriptor<'_>) -> wgpu::Buffer {
        self.work.created_buffer_calls += 1;
        self.device.create_buffer(desc)
    }

    /// Creates a persistent texture owned by the pass and records it in the frame statistics.
    pub fn create_texture(&mut self, desc: &wgpu::TextureDescriptor<'_>) -> wgpu::Texture {
        self.work.created_texture_calls += 1;
        self.device.create_texture(desc)
    }

    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, bytes: &[u8]) {
        self.queue.write_buffer(buffer, offset, bytes);
        self.work.issued_buffer_write_calls += 1;
    }

    /// Records persistent 3D instance uploads in the submission's work report.
    pub fn record_draw_data_upload(&mut self, bytes: usize, dirty_slots: usize) {
        self.work.draw_data_uploaded_bytes += bytes as u64;
        self.work.dirty_draw_slots += dirty_slots;
    }

    pub fn record_geometry_bind_group_creation(&mut self) {
        self.work.created_geometry_bind_group_calls += 1;
    }

    pub fn create_sampled_texture(
        &mut self,
        label: &str,
        size: wgpu::Extent3d,
        format: wgpu::TextureFormat,
    ) -> wgpu::Texture {
        self.work.created_texture_calls += 1;
        create_sampled_texture(self.device, label, size, format)
    }

    /// Schedules a queue upload before the submission's recorded passes. Upload once per
    /// destination subresource, or use an encoder copy when an update must run between passes.
    pub fn write_texture(
        &mut self,
        target: wgpu::TexelCopyTextureInfo<'_>,
        pixels: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        extent: wgpu::Extent3d,
    ) {
        self.queue.write_texture(target, pixels, layout, extent);
        self.work.issued_texture_write_calls += 1;
    }
}

pub(super) fn create_sampled_texture(
    device: &wgpu::Device,
    label: &str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

pub const fn texture_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

pub const fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

pub fn begin_color_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    label: &str,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[color_attachment(target, load)],
        ..Default::default()
    })
}

fn color_attachment(
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load,
            store: wgpu::StoreOp::Store,
        },
    })
}

#[cfg(test)]
mod tests {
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
