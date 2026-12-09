use std::sync::Arc;

use nara_asset::{
    Handle,
    image::{ImageAsset, ImageContentHash, SamplerDescriptor},
};

use crate::{
    Color, ExtractedView, RenderFramePacket, RenderImage2d, RenderImagePacket, RenderViewId,
    ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, GraphPass, GraphTexture, RenderTargetView, View3dMetadata,
        WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError, premultiplied_clear_color,
    },
};

use super::{
    GpuFrameResources, PersistentTextureKey, PersistentTexturePair, ViewTemporalCamera,
    ViewTemporalContext, create_sampled_texture, resources::TemporalSample,
};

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
    frame_images: &'a [(RenderImagePacket, WgpuImageOutput)],
    work: &'a mut WgpuNativeWorkStats,
    resources: &'a mut GpuFrameResources,
    pub(in crate::gpu) world_instances: usize,
    pub(in crate::gpu) draw_calls: usize,
    #[cfg(feature = "debug-draw")]
    pub(crate) shadow_debug: Option<crate::DebugDraw3d>,
    active_view: Option<ExtractedView>,
    scoped_post_process: bool,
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
            epoch: gpu.epoch(),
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
            scoped_post_process: false,
            view_depth: None,
            overlay: None,
        }
    }

    /// The device context shared by passes in this submission.
    pub fn gpu_context(&self) -> &'a GpuContext {
        self.gpu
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
        self.frame_images.iter().find_map(|(packet, output)| {
            (packet.image() == image && output.0.is_live_on(self.gpu)).then_some(output)
        })
    }

    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.resources
            .images
            .view(self.gpu, self.work, image, self.resources.frame)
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
            PersistentTextureKey { view, slot },
            descriptor,
            reset_history,
        )
    }

    /// Stages camera state that becomes visible to the next frame at submission.
    /// `cut` is a camera-owned revision that changes when an explicit cut is requested.
    pub fn prepare_view_temporal(
        &mut self,
        view: RenderViewId,
        camera: ViewTemporalCamera,
        cut: Option<u64>,
    ) -> ViewTemporalContext {
        let clock = self.frame.captured_time().map(|time| time.virtual_time());
        self.resources.prepare_temporal(
            view,
            TemporalSample {
                source: self.frame.source_generation(),
                camera,
                cut,
                time_seconds: clock.map_or(0.0, |time| time.elapsed_seconds() as f32),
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

    /// Publishes or replaces the metadata for this view in the current submission.
    pub fn publish_view_3d_metadata(&mut self, view_id: RenderViewId, metadata: View3dMetadata) {
        self.resources.view_3d_metadata.insert(view_id, metadata);
    }

    /// Looks up metadata recorded by an earlier pass in the current submission.
    pub fn view_3d_metadata(&self, view_id: RenderViewId) -> Option<&View3dMetadata> {
        self.resources.view_3d_metadata.get(&view_id)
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
        let mut pass = begin_color_pass(self.encoder, self.target.view, label, load);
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

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use nara_core::{Mat4, Vec3, Vec4};
    use nara_ecs::Entity;

    use super::*;
    use crate::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderTarget, ViewLoadOp,
        ViewMapping3d, ViewportRect, build_image_render_frame_packet,
    };

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn view_3d_metadata_is_isolated_by_view_and_cleared_between_submissions() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let extent = Extent2d::new(4, 4).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image = RenderImage2d::allocate_handle().unwrap();
        let packet = RenderImagePacket::new(image, extent).unwrap();
        let first = RenderViewId::try_acquire().unwrap();
        let second = first.subview(0);
        let missing = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        for id in [first, second] {
            views.push(ExtractedView {
                id,
                camera_entity: Entity::PLACEHOLDER,
                target: RenderTarget::Image(image),
                order: 0,
                viewport,
                mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
                load: if id == first {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            });
        }
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let frame = build_image_render_frame_packet(source, 1, &views, packet)
            .unwrap()
            .unwrap();
        let next = build_image_render_frame_packet(source, 2, &views, packet)
            .unwrap()
            .unwrap();
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let texture = create_sampled_texture(
            gpu.device(),
            "metadata test",
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            format,
        );
        let target = RenderTargetView {
            view: &texture.create_view(&Default::default()),
            extent,
            format,
        };
        let mut resources = GpuFrameResources::new(&gpu);
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        let mut work = WgpuNativeWorkStats::default();
        let metadata = View3dMetadata {
            view_proj: Mat4::IDENTITY,
            inv_view_proj: Mat4::IDENTITY,
            camera_position: Vec3::X,
            viewport,
            attachment_extent: extent,
            scene_color_bounds: Vec4::new(0.125, 0.125, 0.875, 0.875),
            sun_direction: Vec3::NEG_Y,
            sun_radiance: Vec3::ONE,
            ambient_color: Vec3::ZERO,
            sky_horizon: Vec3::ZERO,
            sky_zenith: Vec3::ZERO,
            fog_color: Vec3::ZERO,
            fog_params: Vec4::ZERO,
            fog_mode: 0,
            temporal: ViewTemporalContext {
                prev_world_to_clip: Mat4::IDENTITY,
                prev_relative_world_to_clip: Mat4::IDENTITY,
                prev_origin: Vec3::X,
                time_seconds: 0.0,
                delta_seconds: 0.0,
                frame_index: 0,
                history_reset: true,
            },
        };
        let other = View3dMetadata {
            camera_position: Vec3::Y,
            ..metadata
        };
        resources.begin_frame(gpu.epoch());
        {
            let mut context = RenderPassContext::new(
                &gpu,
                &mut encoder,
                target,
                &frame,
                &mut work,
                &mut resources,
            );
            context.publish_view_3d_metadata(first, metadata);
            assert!(context.view_3d_metadata(second).is_none());
            context.publish_view_3d_metadata(second, other);
            assert_eq!(context.view_3d_metadata(first), Some(&metadata));
            assert_eq!(context.view_3d_metadata(second), Some(&other));
            assert!(context.view_3d_metadata(missing).is_none());
        }
        resources.begin_frame(gpu.epoch());
        let mut context =
            RenderPassContext::new(&gpu, &mut encoder, target, &next, &mut work, &mut resources);
        assert!(context.view_3d_metadata(first).is_none());
        assert!(context.view_3d_metadata(second).is_none());
        context.publish_view_3d_metadata(first, other);
        assert_eq!(context.view_3d_metadata(first), Some(&other));
    }
}
