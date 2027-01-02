//! Pass-owned dynamic uniform buffer pages reused across views and frames.

use nara_render_core::gpu::{
    GpuAllocationId, MeteredAllocation, RenderPassContext, WgpuRenderError,
};

// Queue writes precede every encoded pass. Each invocation gets a distinct aligned
// range, and growth keeps all earlier allocation owners alive until frame settlement.
pub(crate) struct UniformPages<T = MeteredAllocation<wgpu::Buffer>> {
    current: Option<T>,
    earlier: Vec<T>,
    pub(crate) offset: u64,
}

impl<T> UniformPages<T> {
    pub(crate) const EMPTY: Self = Self {
        current: None,
        earlier: Vec::new(),
        offset: 0,
    };

    pub(crate) fn grow(&mut self, page: T) {
        if let Some(old) = self.current.replace(page) {
            self.earlier.push(old);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.earlier.clear();
        self.offset = 0;
    }
}

pub(crate) struct UniformSlice<'a> {
    pub(crate) buffer: &'a wgpu::Buffer,
    pub(crate) id: GpuAllocationId,
    pub(crate) dynamic_offset: u32,
}

impl UniformPages {
    pub(crate) fn aligned_stride(device: &wgpu::Device, uniform_size: u64) -> u64 {
        let alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
        uniform_size.next_multiple_of(alignment)
    }

    pub(crate) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        label: &'static str,
        stride: u64,
        bytes: &[u8],
    ) -> Result<UniformSlice<'_>, WgpuRenderError> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(4) || (bytes.len() as u64) > stride {
            return Err(WgpuRenderError::InvalidTarget(
                "uniform upload size exceeds aligned stride",
            ));
        }
        let dynamic_offset = u32::try_from(self.offset)
            .map_err(|_| WgpuRenderError::Capacity("post-process uniform offsets"))?;
        let end = self
            .offset
            .checked_add(stride)
            .ok_or(WgpuRenderError::Capacity("post-process uniform buffer"))?;
        let limit = context.device.limits().max_buffer_size;
        if end > limit {
            return Err(WgpuRenderError::Capacity("post-process uniform buffer"));
        }
        if self.current.as_ref().is_none_or(|page| page.bytes() < end) {
            let size = end
                .checked_next_power_of_two()
                .map_or(limit, |pow2| pow2.min(limit));
            let page = context.uploads().create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?;
            self.grow(page);
        }
        let page = self
            .current
            .as_ref()
            .ok_or(WgpuRenderError::Capacity("post-process uniforms"))?;
        let buffer = page.get(context.epoch)?;
        context.uploads().write_buffer(buffer, self.offset, bytes);
        self.offset = end;
        Ok(UniformSlice {
            buffer,
            id: page.id(),
            dynamic_offset,
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn upload_rejects_empty_unaligned_and_oversized_slices() {
    use nara_render_core::{
        Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderLayerMask, RenderTarget, ViewMapping3d, ViewportRect,
        build_image_render_frame_packet,
        gpu::{GpuContext, GpuFrameResources, RenderTargetView, WgpuNativeWorkStats},
    };

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();

    let extent = Extent2d::new(4, 4).unwrap();
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("uniform_pages_test"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = texture.create_view(&Default::default());
    let target = RenderTargetView {
        view: &view,
        extent,
        format: wgpu::TextureFormat::Rgba8Unorm,
    };
    let mut world = nara_ecs::World::new();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        nara_render_core::RenderViewId::try_acquire().unwrap(),
        world.spawn_empty().id(),
        RenderLayerMask::ALL,
        RenderTarget::Image(image.image()),
        ViewportRect::from_extent(extent).unwrap(),
        ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = build_image_render_frame_packet(source, 1, &views, image)
        .unwrap()
        .unwrap();
    let mut encoder = gpu.create_command_encoder("uniform_pages_test");
    let mut work = WgpuNativeWorkStats::default();
    let mut resources = GpuFrameResources::new(&gpu);
    let mut context = RenderPassContext::new(
        &gpu,
        &mut encoder,
        target,
        &packet,
        &mut work,
        &mut resources,
    );

    let mut pages = UniformPages::EMPTY;
    let stride = UniformPages::aligned_stride(gpu.device(), 16);

    for (test_stride, bytes) in [
        (stride, &[][..]),
        (stride, &[0u8; 1][..]),
        (stride, &[0u8; 2][..]),
        (stride, &[0u8; 3][..]),
        (stride, &[0u8; 5][..]),
        (16, &[0u8; 20][..]),
        (0, &[0u8; 4][..]),
    ] {
        let err = pages
            .upload(&mut context, "test", test_stride, bytes)
            .err()
            .expect("invalid uniform upload must fail");
        assert!(
            matches!(
                err,
                WgpuRenderError::InvalidTarget("uniform upload size exceeds aligned stride")
            ),
            "unexpected error for stride={test_stride}, len={}: {err:?}",
            bytes.len()
        );
        assert_eq!(pages.offset, 0);
    }

    let valid = [0u8; 16];
    let slice = pages.upload(&mut context, "test", stride, &valid).unwrap();
    assert_eq!(slice.dynamic_offset, 0);
    assert_eq!(pages.offset, stride);
}
