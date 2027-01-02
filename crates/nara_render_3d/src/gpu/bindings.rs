use nara_render_core::gpu::{
    BindGroupKey, BindGroupKind, BindGroupResource, GpuAllocationId, LayoutEntries,
    PhysicalImageRevision, ResidencyBindGroupCache, bind_group_with_kind,
};

#[derive(Default)]
pub(super) struct PassBindings {
    entries: ResidencyBindGroupCache<BindGroupKey>,
    // Reuse the variable-length key across hits. Clear the handles after lookup so
    // retired frame allocations are never pinned by the scratch space.
    scratch: Vec<(u32, BindGroupResource)>,
}
impl PassBindings {
    pub(super) fn rotating(capacity: usize) -> Self {
        Self {
            entries: ResidencyBindGroupCache::rotating(capacity),
            scratch: Vec::new(),
        }
    }
    pub(super) fn new(capacity: usize, ttl: u64) -> Self {
        Self {
            entries: ResidencyBindGroupCache::new(capacity, ttl),
            scratch: Vec::new(),
        }
    }

    pub(super) fn group<const N: usize>(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        (kind, label, entries): (BindGroupKind, &str, &[wgpu::BindGroupEntry<'_>]),
        residency: [Option<GpuAllocationId>; N],
    ) -> wgpu::BindGroup {
        let create = || bind_group_with_kind(device, kind, label, layout, entries);
        for entry in entries {
            let Some(resource) = BindGroupResource::from_entry(entry, PhysicalImageRevision::ZERO)
            else {
                self.scratch.clear();
                return create();
            };
            self.scratch.push(resource);
        }
        let group = self
            .entries
            .get_or_create_borrowed(layout, &self.scratch, residency, create);
        self.scratch.clear();
        group
    }
    pub(super) fn begin_frame(&mut self) {
        self.entries.begin_frame();
    }
}

pub(super) fn uniform<T: bytemuck::Pod>(
    context: &mut nara_render_core::gpu::RenderPassContext<'_>,
    label: &'static str,
    value: &T,
) -> Result<(wgpu::Buffer, GpuAllocationId), nara_render_core::gpu::WgpuRenderError> {
    context.upload_buffer_with_allocation(
        label,
        wgpu::BufferUsages::UNIFORM,
        bytemuck::bytes_of(value),
    )
}

/// All single-draw fullscreen stages use group zero and the view's scissor.
pub(super) fn fullscreen(
    context: &mut nara_render_core::gpu::RenderPassContext<'_>,
    label: &str,
    viewport: nara_render_core::ViewportRect,
    pipeline: &wgpu::RenderPipeline,
    group: &wgpu::BindGroup,
    colors: &[Option<wgpu::RenderPassColorAttachment<'_>>],
) {
    let mut pass = nara_render_core::gpu::begin_raster_pass(context, label, colors, None);
    super::set_viewport(&mut pass, viewport);
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.draw(0..3, 0..1);
    drop(pass);
    context.record_draw_calls(1);
}

pub(super) fn shader<'a>(
    device: &wgpu::Device,
    label: &str,
    source: impl Into<std::borrow::Cow<'a, str>>,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

pub(super) fn buffer(
    context: &mut nara_render_core::gpu::RenderPassContext<'_>,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    context.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    })
}

pub(super) const STORAGE_UPLOAD: wgpu::BufferUsages =
    wgpu::BufferUsages::STORAGE.union(wgpu::BufferUsages::COPY_DST);
pub(super) const UNIFORM_UPLOAD: wgpu::BufferUsages =
    wgpu::BufferUsages::UNIFORM.union(wgpu::BufferUsages::COPY_DST);

pub(super) fn texture(
    label: &str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::TextureDescriptor<'_> {
    wgpu::TextureDescriptor {
        label: Some(label),
        size,
        format,
        usage,
        dimension: wgpu::TextureDimension::D2,
        mip_level_count: 1,
        sample_count: 1,
        view_formats: &[],
        texture_binding_view_dimension: None,
    }
}

/// Write a tightly packed rectangle to one layer of an uncompressed texture.
pub(super) fn write_layer(
    context: &mut nara_render_core::gpu::RenderPassContext<'_>,
    texture: &wgpu::Texture,
    layer: u32,
    [x, y, width, height]: [u32; 4],
    bytes: &[u8],
) {
    let origin = wgpu::Origin3d { x, y, z: layer };
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let bytes_per_row = width
        * texture
            .format()
            .block_copy_size(None)
            .expect("color texture");
    context.write_texture(
        wgpu::TexelCopyTextureInfo {
            origin,
            ..texture.as_image_copy()
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            bytes_per_row: Some(bytes_per_row),
            ..Default::default()
        },
        size,
    );
}

pub(super) fn layout(
    device: &wgpu::Device,
    label: &str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    })
}

pub(super) fn depth_texture_entry(
    binding: u32,
    dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    LayoutEntries(wgpu::ShaderStages::FRAGMENT).at(binding, LayoutEntries::depth(dimension, false))
}

pub(super) fn buffer_entry<T>(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    LayoutEntries(visibility).at(
        binding,
        match ty {
            wgpu::BufferBindingType::Uniform => LayoutEntries::uniform::<T>(false),
            wgpu::BufferBindingType::Storage { read_only } => {
                LayoutEntries::storage::<T>(read_only, false)
            }
        },
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/passes/bindings.rs"]
mod gpu_native;
