use std::{collections::HashMap, sync::Arc};

use nara_asset::{
    Handle,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    Color, ExtractedView, RenderFramePacket, RenderImage2d, RenderImagePacket, ViewDimension,
    graph::{GraphError, PassId, RenderGraph, ResourceId},
};

use super::{
    FrameRingBuffer, GpuContext, GpuImageCache, PooledTextureDescriptor, RenderTargetView,
    SamplerCache, TextureCache, TextureLease, WgpuImageOutput, WgpuNativeWorkStats,
    WgpuRenderError,
};

/// Records GPU commands into the renderer's current frame encoder.
pub trait RenderPass {
    /// Starts a new submission and discards any unpublished results from the previous one.
    fn begin_frame(&mut self) {}

    /// Captures immutable input for the destination that the host is about to render.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// The renderer submits the encoder after every pass succeeds.
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError>;

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        None
    }

    /// Drops device-bound caches (such as pipelines or bind groups) after device loss.
    fn clear_caches(&mut self) {}
}

/// Draws one world view into the scene raster before post-processing and overlays.
pub trait RenderViewPass {
    fn begin_frame(&mut self) {}

    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    fn execute(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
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

/// Device-local overlay passes in registration order.
///
/// A desktop plugin can initialize this registry as a `NonSend` during app configuration.
/// The presenter takes ownership when it creates the renderer. Offscreen hosts register on their
/// renderer directly. Each overlay loads and updates the final color attachment.
#[derive(Default)]
pub struct RenderPassRegistry {
    overlays: Vec<(PassId, Box<dyn RenderPass>)>,
    views: HashMap<ViewDimension, Box<dyn RenderViewPass>>,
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

    pub fn execute_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        let pass = self
            .views
            .get_mut(&view.dimension())
            .ok_or(WgpuRenderError::InvalidTarget(
                "no renderer was registered for the view projection",
            ))?;
        context.resources.transient_scope += 1;
        pass.execute(context, view)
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

    pub fn has_overlays(&self) -> bool {
        !self.overlays.is_empty()
    }

    pub fn overlay_ids(&self) -> impl Iterator<Item = PassId> + '_ {
        self.overlays.iter().map(|(id, _)| *id)
    }

    /// Adds in-place updates of an imported color attachment to the graph.
    pub fn append_overlays<D>(&self, graph: &mut RenderGraph<D>, mut color: ResourceId) {
        for pass in self.overlay_ids() {
            let next = ResourceId(pass.0);
            graph.import(next);
            graph.add_pass(pass, &[color], &[next], &[]);
            color = next;
        }
    }

    pub fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        for pass in self.views.values_mut() {
            pass.prepare(world, frame);
        }
        for (_, pass) in &mut self.overlays {
            pass.prepare(world, frame);
        }
    }

    pub fn begin_frame(&mut self) {
        for pass in self.views.values_mut() {
            pass.begin_frame();
        }
        for (_, pass) in &mut self.overlays {
            pass.begin_frame();
        }
    }

    pub fn execute(
        &mut self,
        id: PassId,
        context: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, pass) = self.overlays.iter_mut().find(|(key, _)| *key == id).ok_or(
            WgpuRenderError::InvalidTarget("unregistered overlay in the frame plan"),
        )?;
        context.resources.transient_scope += 1;
        pass.execute(context)
    }

    pub fn clear_caches(&mut self) {
        for pass in self.views.values_mut() {
            pass.clear_caches();
        }
        for (_, pass) in &mut self.overlays {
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
            .filter_map(|(_, pass)| pass.presentation_hook())
    }
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    uploads: FrameRingBuffer,
    images: GpuImageCache,
    samplers: SamplerCache,
    frame: u64,
    transient_pool: TextureCache,
    transients: Vec<(Arc<TextureLease>, u64)>,
    transient_scope: u64,
}

impl GpuFrameResources {
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(device, "nara_sampled_image", 1024),
            samplers: SamplerCache::new(device),
            frame: 0,
            transient_pool: TextureCache::default(),
            transients: Vec::new(),
            transient_scope: 0,
        }
    }

    pub fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        self.uploads.begin_frame();
        self.transient_scope = 0;
    }

    /// Releases scratch attachments after the submission completes or the encoder is discarded.
    pub fn end_frame(&mut self, queue: &wgpu::Queue, submitted: bool) {
        self.uploads.end_frame();
        let transients = std::mem::take(&mut self.transients);
        if submitted && !transients.is_empty() {
            queue.on_submitted_work_done(move || drop(transients));
        }
    }

    pub fn resident_image(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        self.images.resident_view(hash)
    }
}

/// Shared attachments and GPU services for encoding one pass.
pub struct RenderPassContext<'a> {
    gpu: &'a GpuContext,
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub target: RenderTargetView<'a>,
    pub frame: &'a RenderFramePacket,
    frame_images: &'a [(RenderImagePacket, WgpuImageOutput)],
    work: &'a mut WgpuNativeWorkStats,
    resources: &'a mut GpuFrameResources,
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
        resources.transient_scope += 1;
        Self {
            gpu,
            device: gpu.device(),
            queue: gpu.queue(),
            encoder,
            target,
            frame,
            frame_images: &[],
            work,
            resources,
        }
    }

    /// Borrows a scratch texture exclusive to the current pass or view.
    /// Record its entire lifetime before returning. Later passes can reuse it.
    pub fn transient_texture(
        &mut self,
        descriptor: PooledTextureDescriptor,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        let scope = self.resources.transient_scope;
        if let Some((lease, last_scope)) = self
            .resources
            .transients
            .iter_mut()
            .find(|(lease, last_scope)| *last_scope != scope && lease.descriptor() == descriptor)
        {
            *last_scope = scope;
            return Ok(Arc::clone(lease));
        }
        let lease = self
            .resources
            .transient_pool
            .acquire(self.gpu, descriptor, self.work)?;
        self.resources.transients.push((Arc::clone(&lease), scope));
        Ok(lease)
    }

    /// Makes the frame's image outputs available to later targets through declared dependencies.
    pub fn with_frame_images(mut self, images: &'a [(RenderImagePacket, WgpuImageOutput)]) -> Self {
        self.frame_images = images;
        self
    }

    pub fn frame_image(&self, image: Handle<RenderImage2d>) -> Option<&'a wgpu::TextureView> {
        if !self.frame.image_inputs().contains(&image) {
            return None;
        }
        self.frame_images
            .iter()
            .find(|(packet, _)| packet.image() == image)?
            .1
            .native_view()
    }

    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .view(self.queue, self.work, image, self.resources.frame)
    }

    #[cfg(feature = "render-prepare")]
    pub fn sampled_prepared_image(
        &mut self,
        image: &crate::image::PreparedImageResource,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .prepared_view(self.queue, self.work, image, self.resources.frame)
    }

    pub fn white_image(&mut self) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .white_view(self.queue, self.work, self.resources.frame)
    }

    pub fn resident_image(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        self.resources.resident_image(hash)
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
            .upload(self.device, self.encoder, self.work, label, usage, bytes)
    }

    pub fn create_buffer(&mut self, desc: &wgpu::BufferDescriptor<'_>) -> wgpu::Buffer {
        self.work.created_buffer_calls += 1;
        self.device.create_buffer(desc)
    }

    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, bytes: &[u8]) {
        self.queue.write_buffer(buffer, offset, bytes);
        self.work.issued_buffer_write_calls += 1;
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
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    })
}
