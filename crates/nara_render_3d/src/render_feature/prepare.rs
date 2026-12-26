use std::sync::Arc;

use nara_asset::{image::ImageAsset, model::MeshAsset};
use nara_render_core::{
    RenderFramePacket,
    gpu::{
        GpuAllocationId, GpuContext, GpuMesh, PooledTextureDescriptor, RenderPassContext,
        ResidencyBindGroupCache, WgpuRenderError,
    },
};

/// GPU services available before beginning the active raster pass.
pub struct RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) context: &'a mut RenderPassContext<'frame>,
    pub(crate) scratch: Option<(&'a wgpu::TextureView, GpuAllocationId)>,
    pub(crate) scene_lighting_layout: Option<&'a wgpu::BindGroupLayout>,
}

impl<'a, 'frame> RenderFeature3dPrepare<'a, 'frame> {
    /// Acquires a ping-pong history texture for this feature's view.
    pub fn acquire_persistent_texture(
        &mut self,
        view: nara_render_core::RenderViewId,
        slot: &'static str,
        descriptor: PooledTextureDescriptor,
        reset_history: bool,
    ) -> Result<nara_render_core::gpu::PersistentTexturePair<'_>, WgpuRenderError> {
        self.context
            .acquire_persistent_texture(view, slot, descriptor, reset_history)
    }

    /// Prepares all histories in a group before any of its writes are recorded.
    pub fn prepare_history_group<const N: usize>(
        &mut self,
        view: nara_render_core::RenderViewId,
        requests: [(&'static str, PooledTextureDescriptor, bool); N],
    ) -> Result<[nara_render_core::gpu::PersistentTexturePair<'_>; N], WgpuRenderError> {
        self.context.prepare_history_group(view, requests)
    }

    /// Marks a prepared slot after its write has been recorded.
    pub fn mark_history_written(
        &mut self,
        view: nara_render_core::RenderViewId,
        slot: &'static str,
    ) {
        self.context.mark_history_written(view, slot);
    }

    /// Borrows the pooled transient declared by this feature for its current color stage.
    /// The view handle identifies its physical allocation across submissions.
    pub fn scratch_texture(&self) -> Option<&'a wgpu::TextureView> {
        self.scratch.as_ref().map(|(view, _)| *view)
    }

    /// Expires when the graph pool retires the scratch allocation.
    pub fn scratch_residency(&self) -> Option<GpuAllocationId> {
        self.scratch.map(|(_, id)| id)
    }

    /// Shared device/adapter context for the active submission.
    pub fn gpu_context(&self) -> &'frame GpuContext {
        self.context.gpu_context()
    }

    /// Returns the active driver pipeline cache handle for descriptors created on this device.
    #[must_use]
    pub fn pipeline_cache(&self) -> Option<&'frame wgpu::PipelineCache> {
        self.context.pipeline_cache()
    }

    pub fn device(&self) -> &'frame wgpu::Device {
        self.context.device
    }

    /// Destination packet for the active feature hook.
    pub fn frame_packet(&self) -> &'frame RenderFramePacket {
        self.context.frame
    }

    /// Keeps a resource alive through verified completion of this target's commands.
    pub fn retain_for_submission(&mut self, resource: impl Send + Sync + 'static) {
        self.context.retain_for_submission(resource);
    }

    /// Queue writes run before the entire submission. Use [`Self::upload_buffer`] when
    /// different views in the same submission need different contents.
    pub fn queue(&self) -> &'frame wgpu::Queue {
        self.context.queue
    }

    /// Active command encoder for recording compute passes or GPU buffer/texture copies before the
    /// raster pass starts.
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.context.encoder
    }

    /// Begins a compute pass on the active frame encoder before the raster pass starts.
    pub fn begin_compute_pass<'pass>(
        &'pass mut self,
        descriptor: &wgpu::ComputePassDescriptor<'_>,
    ) -> wgpu::ComputePass<'pass> {
        self.context.encoder.begin_compute_pass(descriptor)
    }

    /// Writes bytes to a GPU buffer via the frame queue.
    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, data: &[u8]) {
        self.context.write_buffer(buffer, offset, data);
    }

    /// Records draw calls emitted by a custom feature into the frame render report.
    pub fn record_draw_calls(&mut self, draws: usize) {
        self.context.record_draw_calls(draws);
    }

    pub fn insert_debug_marker(&mut self, label: &str) {
        self.context.insert_debug_marker(label);
    }

    /// Records a named scope on the frame encoder. Enable scope profiling to sample it.
    pub fn record_scope<R>(
        &mut self,
        label: &'static str,
        record: impl FnOnce(&mut RenderFeature3dPrepare<'_, 'frame>) -> R,
    ) -> R {
        self.context.record_scope(label, |context| {
            record(&mut RenderFeature3dPrepare {
                context,
                scratch: self.scratch,
                scene_lighting_layout: self.scene_lighting_layout,
            })
        })
    }

    /// Returns the submission's reserved counter bank when a slot is available.
    pub fn gpu_counter_buffer(&mut self) -> Option<&wgpu::Buffer> {
        self.context.gpu_counter_buffer()
    }

    /// Returns the immutable buffers for the stock packed mesh layout.
    pub fn mesh_buffers(&mut self, mesh: &Arc<MeshAsset>) -> Result<GpuMesh, WgpuRenderError> {
        self.context.mesh_buffers(mesh)
    }

    pub fn residency_bind_groups(&mut self) -> &mut ResidencyBindGroupCache {
        self.context.residency_bind_groups()
    }

    /// Returns a sampled view using the renderer's shared image cache.
    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.sampled_image(image)
    }

    /// Returns a sampled view alongside its physical allocation identity and revision.
    pub fn sampled_image_with_residency(
        &mut self,
        image: &ImageAsset,
    ) -> Result<
        (
            wgpu::TextureView,
            GpuAllocationId,
            nara_render_core::gpu::PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        self.context.sampled_image_with_residency(image)
    }

    /// Returns a guaranteed full-resolution (`base_mip == 0`) sampled view, pinning the image.
    pub fn sampled_image_full_res(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.sampled_image_full_res(image)
    }

    /// Returns the shared 1×1 white fallback texture view.
    pub fn white_image(&mut self) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.white_image()
    }

    /// Returns a sampled 2D array view of matching image layers through the shared image cache.
    pub fn sampled_image_array(
        &mut self,
        layers: &Arc<[ImageAsset]>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.sampled_image_array(layers)
    }

    /// Returns a sampled 2D array view alongside its physical allocation identity and revision.
    pub fn sampled_image_array_with_residency(
        &mut self,
        layers: &Arc<[ImageAsset]>,
    ) -> Result<
        (
            wgpu::TextureView,
            GpuAllocationId,
            nara_render_core::gpu::PhysicalImageRevision,
        ),
        WgpuRenderError,
    > {
        self.context.sampled_image_array_with_residency(layers)
    }

    /// Submits a sampled-image mip residency demand for the renderer's streaming cache.
    pub fn submit_mip_demand(&mut self, demand: nara_render_core::gpu::ImageMipDemand) {
        self.context.submit_mip_demand(demand);
    }

    /// Submits a coherent mip residency demand for a 2D texture array stack.
    pub fn submit_array_mip_demand(
        &mut self,
        layers: &[ImageAsset],
        desired_mip: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.context
            .submit_array_mip_demand(layers, desired_mip, pinned, priority);
    }

    /// Returns the stock group 0 PBR layout matching the active view's scene lighting group.
    pub fn scene_lighting_layout(&self) -> Option<&wgpu::BindGroupLayout> {
        self.scene_lighting_layout
    }

    /// Uploads nonempty, four-byte-aligned data using the renderer's frame ring.
    pub fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.context.upload_buffer(label, usage, bytes)
    }

    /// Creates a feature-owned buffer and counts it in the render report.
    pub fn create_buffer(&mut self, descriptor: &wgpu::BufferDescriptor<'_>) -> wgpu::Buffer {
        self.context.create_buffer(descriptor)
    }

    /// Creates a feature-owned texture and counts it in the render report.
    pub fn create_texture(&mut self, descriptor: &wgpu::TextureDescriptor<'_>) -> wgpu::Texture {
        self.context.create_texture(descriptor)
    }
}
