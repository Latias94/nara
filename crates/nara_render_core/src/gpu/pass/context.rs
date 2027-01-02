use crate::gpu::GpuAllocationId;
use std::sync::Arc;

use nara_asset::{
    Handle,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
    model::MeshAsset,
};

use crate::frame::RenderFramePacketExt;
use crate::{
    Color, ExtractedView, RenderFramePacket, RenderImage2d, RenderLayerMask, RenderViewId,
    ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GraphPass, GraphTexture,
        RenderTargetView, ResidencyBindGroupCache, ViewFrameContext3d, WgpuImageOutput,
        WgpuNativeWorkStats, WgpuRenderError,
        mesh_asset::{MeshKey, mesh_upload, pack_vertices, upload_wireframe_indices},
        premultiplied_clear_color,
    },
};

use super::{
    GpuFrameResources, PersistentTextureKey, PersistentTexturePair, ViewTemporalCamera,
    ViewTemporalContext, create_sampled_texture, resources::TemporalSample,
};
use crate::gpu::debug::{self, GpuScopeKind, ScopeContext, ScopeParts};
#[cfg(feature = "timestamp-support")]
use crate::gpu::timing::{CounterRecording, TimestampRecording};

/// Shared attachments and GPU services for encoding one pass.
pub struct RenderPassContext<'a> {
    gpu: &'a GpuContext,
    pub epoch: GpuEpoch,
    pub adapter: &'a wgpu::Adapter,
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub target: RenderTargetView<'a>,
    pub frame: &'a RenderFramePacket,
    work: &'a mut WgpuNativeWorkStats,
    resources: &'a mut GpuFrameResources,
    #[cfg(feature = "timestamp-support")]
    pub(in crate::gpu) timing: Option<&'a mut TimestampRecording>,
    #[cfg(feature = "timestamp-support")]
    counters: Option<&'a mut CounterRecording>,
    pub(in crate::gpu) ui_draws: usize,
    pub(in crate::gpu) world_instances: usize,
    pub(in crate::gpu) draw_calls: usize,
    #[cfg(feature = "debug-draw")]
    pub(crate) shadow_debug: Option<crate::DebugDraw3d>,
    pub(in crate::gpu) plans:
        Option<&'a std::collections::HashMap<RenderViewId, crate::gpu::ResolvedViewPlan>>,
    pub(in crate::gpu) reactive: Option<(crate::gpu::ReactiveMaskWrite, RenderTargetView<'a>)>,
    active_view: Option<ExtractedView>,
    scoped_post_process: bool,
    view_depth: Option<RenderTargetView<'a>>,
    overlay: Option<GraphPass<'a>>,
}

crate::gpu::descriptor::impl_pass_encoder!(RenderPassContext<'_>);

impl<'a> RenderPassContext<'a> {
    /// Check the actual output attachment and device before consuming a prepared overlay.
    /// A manual CPU capture without a submission binds to the device on its first use.
    pub fn accepts_overlay<T>(
        &self,
        frozen: &crate::FrozenFeatureFrame<T>,
        packet: &RenderFramePacket,
    ) -> bool {
        let extent = self.target.extent;
        let epoch = if frozen.gpu_epoch() == 0 && packet.gpu_epoch().is_none() {
            0
        } else {
            self.epoch.get()
        };
        frozen.is_valid_for([extent.width, extent.height], epoch)
            && packet.matches_prepared(self.frame)
            && (frozen.presentation_stamp() == 0
                || packet.presentation_stamp() == self.frame.presentation_stamp())
    }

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
            epoch: gpu.epoch(),
            adapter: gpu.adapter(),
            device: gpu.device(),
            queue: gpu.queue(),
            encoder,
            target,
            frame,
            work,
            resources,
            #[cfg(feature = "timestamp-support")]
            timing: None,
            #[cfg(feature = "timestamp-support")]
            counters: None,
            ui_draws: 0,
            world_instances: 0,
            draw_calls: 0,
            #[cfg(feature = "debug-draw")]
            shadow_debug: None,
            plans: None,
            reactive: None,
            active_view: None,
            scoped_post_process: false,
            view_depth: None,
            overlay: None,
        }
    }

    /// Bytes available after graph slots, histories and earlier pass allocations.
    pub fn remaining_attachment_bytes(&self) -> Option<u64> {
        self.resources
            .images
            .attachments
            .as_ref()
            .map(|budget| budget.remaining())
    }

    /// Reserve backing before retaining offscreen attachments.
    pub fn charge_attachment_bytes(&mut self, bytes: u64) -> Result<(), WgpuRenderError> {
        if let Some(budget) = &mut self.resources.images.attachments {
            budget.charge(bytes)?;
        }
        Ok(())
    }

    /// Metered allocations and queue writes for this pass.
    pub fn uploads(&mut self) -> crate::gpu::PassUploads<'_> {
        crate::gpu::PassUploads {
            gpu: self.gpu,
            resources: self.resources,
            work: self.work,
        }
    }

    /// The device context shared by passes in this submission.
    pub fn gpu_context(&self) -> &'a GpuContext {
        self.gpu
    }

    /// Returns the active driver pipeline cache handle for descriptors created on this device.
    #[must_use]
    pub fn pipeline_cache(&self) -> Option<&'a wgpu::PipelineCache> {
        self.gpu.pipeline_cache()
    }

    /// Keeps a resource or accounting reservation alive while the current commands are in flight.
    /// Discarding the target also releases its retentions.
    pub fn retain_for_submission(&mut self, resource: impl Send + Sync + 'static) {
        self.resources.retained.push(Box::new(resource));
    }

    #[cfg(feature = "timestamp-support")]
    pub(in crate::gpu) fn set_recorders(
        &mut self,
        timing: Option<&'a mut TimestampRecording>,
        counters: Option<&'a mut CounterRecording>,
    ) {
        self.timing = timing;
        self.counters = counters;
    }

    /// Groups the feature's commands and records a nested CPU/GPU interval when sampling.
    /// The closure can return a `Result` and can open further nested scopes.
    pub fn record_scope<R>(
        &mut self,
        label: &'static str,
        record: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.record_profiled(GpuScopeKind::Subpass(label), record)
    }

    pub fn insert_debug_marker(&mut self, label: &str) {
        debug::insert_encoder_marker(self.encoder, label);
    }

    pub(in crate::gpu) fn record_profiled<R>(
        &mut self,
        kind: GpuScopeKind,
        record: impl FnOnce(&mut Self) -> R,
    ) -> R {
        debug::record_scope(self, kind, record)
    }

    /// Binds the submission's shared `array<atomic<u32>>` counter bank. The first access
    /// clears it on the encoder. Passes in the submission coordinate their counter indices.
    /// Returns `None` while counters are disabled or all three readbacks are in flight.
    pub fn gpu_counter_buffer(&mut self) -> Option<&wgpu::Buffer> {
        #[cfg(feature = "timestamp-support")]
        {
            Some(self.counters.as_deref_mut()?.buffer(self.encoder))
        }
        #[cfg(not(feature = "timestamp-support"))]
        {
            None
        }
    }

    /// Returns an overlay scratch attachment declared by [`RenderPass::scratch_textures`](super::RenderPass::scratch_textures).
    pub fn scratch_texture(&self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.overlay
            .zip(index.checked_add(1))
            .ok_or(WgpuRenderError::InvalidTarget(
                "no overlay scratch at this index",
            ))
            .and_then(|(pass, index)| pass.write(index))
    }

    pub(in crate::gpu) fn set_node(
        &mut self,
        target: RenderTargetView<'a>,
        view: Option<ExtractedView>,
        depth: Option<RenderTargetView<'a>>,
        overlay: Option<GraphPass<'a>>,
    ) {
        self.target = target;
        self.reactive = None;
        self.active_view = view;
        self.scoped_post_process = false;
        self.view_depth = depth;
        self.overlay = overlay;
    }

    pub(in crate::gpu) fn set_effect_target(
        &mut self,
        target: RenderTargetView<'a>,
        view: Option<ExtractedView>,
    ) {
        self.set_node(target, view, None, None);
        self.scoped_post_process = view.is_some();
    }

    pub fn frame_image(&self, image: Handle<RenderImage2d>) -> Option<&'a wgpu::TextureView> {
        self.frame_image_output(image)?.native_view()
    }

    /// Borrows a declared image output, including its physical pool residency for binding caches.
    pub fn frame_image_output(&self, image: Handle<RenderImage2d>) -> Option<&'a WgpuImageOutput> {
        self.frame
            .frame_image_output(image)
            .filter(|output| output.0.is_live_on(self.gpu))
    }

    /// Shares the stock packed mesh buffers with other passes on this renderer.
    /// Bind the vertices using [`crate::gpu::mesh_asset::Vertex::LAYOUT`]. The immutable
    /// source allocation is the cache key, so an edited asset is uploaded separately.
    pub fn mesh_buffers(&mut self, mesh: &Arc<MeshAsset>) -> Result<GpuMesh, WgpuRenderError> {
        let key = MeshKey(Arc::clone(mesh));
        let frame = self.resources.frame;
        if let Some(buffers) = self
            .resources
            .meshes
            .as_mut()
            .and_then(|cache| cache.resident(&key, frame))
        {
            return Ok(buffers);
        }
        let mut vertices = std::mem::take(&mut self.resources.mesh_vertices);
        pack_vertices(mesh, &mut vertices);
        let upload = mesh_upload(mesh, &vertices);
        let mut cache = self.resources.meshes.take().unwrap_or_else(|| {
            GpuMeshCache::new(self.device, 1024)
                .with_dynamic_ceiling(super::resources::ACTIVE_ASSET_CEILING)
        });
        let result = cache.get_or_upload(self, key, upload, frame);
        self.resources.meshes = Some(cache);
        self.resources.mesh_vertices = vertices;
        result
    }

    /// Returns line indices sharing a mesh's vertex residency. Call [`Self::mesh_buffers`] first.
    pub fn mesh_wireframe_indices(
        &mut self,
        mesh: &Arc<MeshAsset>,
    ) -> Result<GpuMeshIndexBuffer, WgpuRenderError> {
        let key = MeshKey(Arc::clone(mesh));
        let frame = self.resources.frame;
        let mut cache = self.resources.meshes.take().ok_or_else(|| {
            WgpuRenderError::Validation("wireframe requires a resident mesh".into())
        })?;
        let result = cache.wireframe_indices(self, &key, frame, |context, gpu| {
            upload_wireframe_indices(context, mesh, gpu)
        });
        self.resources.meshes = Some(cache);
        result
    }

    /// Shared groups indexed by the layout and their bound allocation identities.
    pub fn residency_bind_groups(&mut self) -> &mut ResidencyBindGroupCache {
        &mut self.resources.residency_bind_groups
    }

    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .view(self.gpu, self.work, image, self.resources.frame)
    }

    /// Returns a sampled view alongside its physical [`GpuAllocationId`] and
    /// [`crate::gpu::PhysicalImageRevision`] so bind-group caches invalidate immediately after
    /// any committed mip migration.
    pub fn sampled_image_with_residency(
        &mut self,
        image: &ImageAsset,
    ) -> Result<
        (
            wgpu::TextureView,
            GpuAllocationId,
            crate::gpu::PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        self.resources
            .images
            .view_with_residency(self.gpu, self.work, image, self.resources.frame)
    }

    /// Returns a guaranteed full-resolution (`base_mip == 0`) view for fixed consumers
    /// (`ScalarPacker`, `IBL`, `ColorGradingLut`, `UI`). Always pins the image and returns
    /// [`WgpuRenderError::TargetsBusy`] rather than exposing a coarse tail mip.
    pub fn sampled_image_full_res(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .full_res_view(self.gpu, self.work, image, self.resources.frame)
    }

    /// Returns an immutable `D2Array` view, even for one layer. All layers must share the
    /// same extent, format, color space, and mip count.
    ///
    /// [`WgpuRenderError::TargetsBusy`] means a BC fallback upload needs another frame. The array is only
    /// available after every mip of every layer has been queued for upload. Like sampled
    /// images, these writes survive a dropped pass encoder.
    ///
    /// WGPU's OpenGL backend cannot sample single-layer or cube-compatible textures as arrays.
    pub fn sampled_image_array(
        &mut self,
        layers: &Arc<[ImageAsset]>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .array_view(self.gpu, self.work, layers, self.resources.frame)
    }

    /// Returns a `D2Array` view alongside its physical [`GpuAllocationId`] and
    /// [`crate::gpu::PhysicalImageRevision`].
    pub fn sampled_image_array_with_residency(
        &mut self,
        layers: &Arc<[ImageAsset]>,
    ) -> Result<
        (
            wgpu::TextureView,
            GpuAllocationId,
            crate::gpu::PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        self.resources.images.array_view_with_residency(
            self.gpu,
            self.work,
            layers,
            self.resources.frame,
        )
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

    #[cfg(feature = "render-prepare")]
    pub fn sampled_prepared_image_with_residency(
        &mut self,
        image: &crate::image::PreparedImageResource,
    ) -> Result<
        (
            wgpu::TextureView,
            GpuAllocationId,
            crate::gpu::PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        self.resources.images.prepared_view_with_residency(
            self.gpu,
            self.work,
            image,
            self.resources.frame,
        )
    }

    /// Submits a mip residency demand for a sampled image to be evaluated on the next migration step.
    pub fn submit_mip_demand(&mut self, demand: crate::gpu::ImageMipDemand) {
        self.resources.images.submit_mip_demand(demand);
    }

    /// Submits a continuous quarter-mip residency demand (`floor(lod * 4.0)`).
    pub fn submit_mip_demand_quarter_mips(
        &mut self,
        hash: ImageContentHash,
        quarter_mips: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_mip_demand_quarter_mips(hash, quarter_mips, pinned, priority);
    }

    /// Submits a coherent mip residency demand for a `D2Array` image stack.
    pub fn submit_array_mip_demand(
        &mut self,
        layers: &[ImageAsset],
        desired_mip: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_array_mip_demand(layers, desired_mip, pinned, priority);
    }

    /// Returns sampled-image mip residency counters on this renderer.
    #[must_use]
    pub fn mip_residency_stats(&self) -> crate::gpu::MipResidencyStats {
        self.resources.images.mip_residency_stats()
    }

    pub fn white_image(&mut self) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .white_view(self.gpu, self.work, self.resources.frame)
    }

    pub fn resident_image(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        self.resources.images.resident_view(hash)
    }

    /// Count visible UI commands separately from fullscreen and scene passes.
    pub fn record_ui_draws(&mut self, count: usize) {
        self.ui_draws = self.ui_draws.saturating_add(count);
        self.record_draw_calls(count);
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

    /// Looks up the admitted plan by stable camera identity, even in a pipeline-scoped packet.
    pub fn view_plan(&self, id: RenderViewId) -> Option<crate::gpu::ResolvedViewPlan> {
        self.plans
            .and_then(|plans| plans.get(&id))
            .copied()
            .or_else(|| crate::gpu::native_view_plan(self.frame, id))
    }
    pub fn resolved_view_plan(&self) -> Option<crate::gpu::ResolvedViewPlan> {
        self.view_plan(self.active_view_id()?)
    }
    /// The scene behind a view overlay, including when its color is isolated for coverage.
    pub fn overlay_backdrop(&self) -> Option<RenderTargetView<'a>> {
        self.overlay?.read(0).ok().map(|t| t.target)
    }
    pub fn overlay_reactive_mask(
        &self,
    ) -> Option<(crate::gpu::ReactiveMaskWrite, RenderTargetView<'a>)> {
        self.reactive
    }
    /// Returns the current world view while executing a view renderer, its overlays, or a
    /// view-scoped post-process effect.
    pub fn active_view(&self) -> Option<&ExtractedView> {
        self.active_view.as_ref()
    }

    /// The current view's stable identity, if the pass is scoped to a view.
    pub fn active_view_id(&self) -> Option<RenderViewId> {
        self.active_view().map(|view| view.id)
    }

    /// The current view's viewport in world raster pixels, before canvas magnification.
    pub fn active_viewport(&self) -> Option<ViewportRect> {
        self.active_view().map(|view| view.viewport)
    }

    /// Acquires this view's last submitted history and its writable destination.
    /// The caller must encode the write before returning success. For conditional writes,
    /// use [`Self::prepare_history_group`] and mark each slot after encoding its write.
    pub fn acquire_persistent_texture(
        &mut self,
        view: RenderViewId,
        slot: &'static str,
        descriptor: super::super::PooledTextureDescriptor,
        reset_history: bool,
    ) -> Result<PersistentTexturePair<'_>, WgpuRenderError> {
        self.resources.acquire_persistent_texture(
            self.gpu,
            self.work,
            PersistentTextureKey {
                view,
                slot,
                target: self.frame.temporal_target(),
            },
            descriptor,
            reset_history,
        )
    }

    /// Reserves a group atomically. Mark written slots after encoding their GPU writes.
    pub fn prepare_history_group<const N: usize>(
        &mut self,
        view: RenderViewId,
        requests: [(&'static str, super::super::PooledTextureDescriptor, bool); N],
    ) -> Result<[PersistentTexturePair<'_>; N], WgpuRenderError> {
        let requests = requests
            .map(|(slot, descriptor, reset)| (self.history_key(view, slot), descriptor, reset));
        self.resources
            .prepare_history_group(self.gpu, self.work, &requests)?;
        Ok(requests.map(|(key, _, _)| self.resources.persistent_pair(key)))
    }

    pub fn mark_history_written(&mut self, view: RenderViewId, slot: &'static str) {
        self.resources
            .mark_persistent_written(self.history_key(view, slot));
    }

    fn history_key(&self, view: RenderViewId, slot: &'static str) -> PersistentTextureKey {
        PersistentTextureKey {
            view,
            slot,
            target: self.frame.temporal_target(),
        }
    }

    /// Stages camera state that becomes visible to the next frame at submission.
    /// An origin-exempt camera keeps its basis when the frame's world origin shifts.
    pub fn prepare_view_temporal(
        &mut self,
        view: &ExtractedView,
        layers: RenderLayerMask,
        camera: ViewTemporalCamera,
        camera_origin_exempt: bool,
        cuts: super::ViewTemporalCuts,
    ) -> ViewTemporalContext {
        let clock = self.frame.virtual_time();
        let mut camera = camera;
        if let Some(plan) = self.view_plan(view.id) {
            camera.extent = plan.resolution.display_allocation;
            camera.viewport = plan.resolution.display_rect;
        }
        self.resources.prepare_temporal(
            view.id,
            TemporalSample {
                window_generation: self.frame.window_generation(),
                source: self.frame.source_generation(),
                target: self.frame.temporal_target(),
                submission_sequence: self.resources.next_submission_sequence(),
                camera_entity: view.camera_entity,
                layers,
                camera,
                camera_origin_exempt,
                world_origin_offset: self.frame.world_origin_offset(),
                cuts,
                time_seconds: clock.map_or(0.0, |time| time.elapsed_seconds()),
                delta_seconds: clock.map_or(0.0, |time| time.delta_seconds().max(0.0)),
                has_clock: clock.is_some(),
            },
        )
    }

    /// Publishes the GPU multiplier for this view's HDR composite.
    pub fn publish_view_exposure(&mut self, view: RenderViewId, exposure: wgpu::TextureView) {
        self.resources.view_exposure.insert(view, exposure);
    }

    pub(in crate::gpu) fn view_exposure(&self, view: RenderViewId) -> Option<&wgpu::TextureView> {
        self.resources.view_exposure.get(&view)
    }

    /// Publishes the resolved linear scene pre-exposure multiplier for this view in the current
    /// submission so downstream post-process passes share the 3D pass's single source of truth
    /// (including downlevel fallbacks when auto-exposure is unavailable).
    pub fn publish_view_pre_exposure(&mut self, view: RenderViewId, pre_exposure: f32) {
        self.resources.view_pre_exposure.insert(view, pre_exposure);
    }

    /// Looks up the resolved linear scene pre-exposure multiplier published for this view.
    pub fn view_pre_exposure(&self, view: RenderViewId) -> Option<f32> {
        self.resources.view_pre_exposure.get(&view).copied()
    }

    /// Publishes or replaces the metadata for this view in the current submission.
    pub fn publish_view_frame_context_3d(
        &mut self,
        view_id: RenderViewId,
        metadata: ViewFrameContext3d,
    ) {
        self.resources
            .view_frame_context_3d
            .insert(view_id, metadata);
    }

    /// Looks up metadata recorded by an earlier pass in the current submission.
    pub fn view_frame_context_3d(&self, view_id: RenderViewId) -> Option<&ViewFrameContext3d> {
        self.resources.view_frame_context_3d.get(&view_id)
    }

    /// Marks the active view after a post-process pass writes unjittered scene color.
    pub fn mark_scene_color_dejittered(&mut self) {
        if let Some(id) = self.active_view_id() {
            self.resources.mark_dejittered(id);
        }
    }

    /// Whether the active view's scene color is on the unjittered grid. Depth and velocity
    /// continue to use the raster grid.
    pub fn scene_color_dejittered(&self) -> bool {
        self.active_view_id()
            .is_some_and(|id| self.resources.is_dejittered(id))
    }

    pub(in crate::gpu) fn scene_color_sampling_changed(&self, view: RenderViewId) -> bool {
        self.resources.is_dejittered(view)
            != self
                .resources
                .was_dejittered(view, self.frame.temporal_target())
    }

    /// Borrows the current view's depth attachment. The stock 3D pass uses reverse Z.
    pub fn view_depth(&self) -> Option<RenderTargetView<'_>> {
        self.view_depth
    }

    pub fn image_sampler(&mut self, descriptor: SamplerDescriptor) -> wgpu::Sampler {
        self.resources.samplers.get_or_create(descriptor).clone()
    }

    /// Begins a color pass on the current target. View-scoped effects start with their
    /// viewport as the scissor, using full-raster coordinates. A clear initializes the
    /// entire attachment, which is isolated for a scoped effect.
    pub fn begin_color_pass(
        &mut self,
        label: &str,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> wgpu::RenderPass<'_> {
        let viewport = self.active_viewport().filter(|_| self.scoped_post_process);
        let target = self.target.view;
        let mut pass = begin_color_pass(self, target, label, load);
        if let Some(viewport) = viewport {
            pass.set_scissor_rect(
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            );
        }
        pass
    }

    /// Begins a color pass with the current view's depth attached read-only.
    pub fn begin_color_pass_with_view_depth(
        &mut self,
        label: &str,
        load: wgpu::LoadOp<wgpu::Color>,
    ) -> Option<wgpu::RenderPass<'_>> {
        let depth = self.view_depth?;
        let target = self.target.view;
        Some(crate::gpu::begin_raster_pass(
            self,
            label,
            &[crate::gpu::color_attachment(target, load, None)],
            Some(crate::gpu::depth_attachment(
                depth.view,
                None,
                wgpu::StoreOp::Store,
            )),
        ))
    }

    pub fn clear(&mut self, color: Color) {
        self.begin_color_pass(
            "nara_scene_clear",
            wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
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

    /// Suballocates a usage-aligned byte range from the renderer's pooled frame ring buffer.
    pub fn upload_buffer_range(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, std::ops::Range<u64>), WgpuRenderError> {
        self.resources.images.has_pending_queue_writes = true;
        self.resources
            .uploads
            .upload_range(self.gpu, self.work, label, usage, bytes)
    }

    /// Reserves the entire batch before recording copies. Never uses one-shot buffers.
    pub fn upload_pooled_batch<const N: usize>(
        &mut self,
        requests: [(&'static str, wgpu::BufferUsages, &[u8]); N],
    ) -> Result<[wgpu::Buffer; N], WgpuRenderError> {
        self.resources
            .uploads
            .upload_pooled_batch(self.gpu, self.encoder, self.work, requests)
    }

    /// The allocation ID remains live while the frame ring retains the buffer for reuse.
    pub fn upload_buffer_with_allocation(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, GpuAllocationId), WgpuRenderError> {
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
        #[cfg(feature = "gpu-resource-stats")]
        {
            self.work.created_buffer_calls += 1;
            super::super::trace_gpu_alloc(
                "pass_buffer",
                desc.label,
                format_args!("size={} usage={:?}", desc.size, desc.usage),
            );
        }
        self.device.create_buffer(desc)
    }

    /// Creates a persistent texture owned by the pass and records it in the frame statistics.
    pub fn create_texture(&mut self, desc: &wgpu::TextureDescriptor<'_>) -> wgpu::Texture {
        #[cfg(feature = "gpu-resource-stats")]
        {
            self.work.created_texture_calls += 1;
            super::super::trace_gpu_alloc(
                "pass_texture",
                desc.label,
                format_args!(
                    "size={}x{}x{} fmt={:?} mips={} samples={}",
                    desc.size.width,
                    desc.size.height,
                    desc.size.depth_or_array_layers,
                    desc.format,
                    desc.mip_level_count,
                    desc.sample_count
                ),
            );
        }
        self.device.create_texture(desc)
    }

    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, bytes: &[u8]) {
        self.uploads().write_buffer(buffer, offset, bytes);
    }

    pub fn record_static_morph_upload(&mut self, bytes: usize) {
        if cfg!(feature = "gpu-resource-stats") {
            self.work.static_morph_uploaded_bytes += bytes as u64;
        }
    }

    /// Records persistent 3D instance uploads in the submission's work report.
    pub fn record_draw_data_upload(&mut self, bytes: usize, dirty_slots: usize) {
        if cfg!(feature = "gpu-resource-stats") {
            self.work.draw_data_uploaded_bytes += bytes as u64;
            self.work.dirty_draw_slots += dirty_slots;
        }
    }

    pub fn record_geometry_bind_group_creation(&mut self) {
        if cfg!(feature = "gpu-resource-stats") {
            self.work.created_geometry_bind_group_calls += 1;
        }
    }

    /// Classifies the next [`crate::gpu::bind_group`] allocation as post-process work.
    pub fn record_post_process_bind_group_creation(&mut self) {
        crate::gpu::work::classify_next_bind_group(
            self.device,
            crate::gpu::BindGroupKind::PostProcess,
        );
    }

    pub fn create_sampled_texture(
        &mut self,
        label: &str,
        size: wgpu::Extent3d,
        format: wgpu::TextureFormat,
    ) -> wgpu::Texture {
        #[cfg(feature = "gpu-resource-stats")]
        {
            self.work.created_texture_calls += 1;
            super::super::trace_gpu_alloc(
                "sampled_texture",
                Some(label),
                format_args!(
                    "size={}x{}x{} fmt={format:?}",
                    size.width, size.height, size.depth_or_array_layers
                ),
            );
        }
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
        self.uploads().write_texture(target, pixels, layout, extent);
    }
}

impl ScopeContext for RenderPassContext<'_> {
    fn scope_parts(&mut self) -> ScopeParts<'_> {
        ScopeParts {
            encoder: self.encoder,
            #[cfg(feature = "timestamp-support")]
            timing: self.timing.as_deref_mut(),
        }
    }
}

pub fn begin_color_pass<'a>(
    encoder: &'a mut (impl crate::gpu::PassEncoder + ?Sized),
    target: &wgpu::TextureView,
    label: &str,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    crate::gpu::begin_raster_pass(
        encoder,
        label,
        &[crate::gpu::color_attachment(target, load, None)],
        None,
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/pass/context.rs"]
mod tests;
