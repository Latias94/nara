use nara_render_core::gpu::{
    BindGroupKind, GpuAllocationId, ResidencyBindGroupCache, bind_group_with_kind,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum CachedBindingKey {
    Buffer(wgpu::Buffer, u64, Option<wgpu::BufferSize>),
    TextureView(wgpu::TextureView),
    Sampler(wgpu::Sampler),
}

pub(super) fn binding_key(entry: &wgpu::BindGroupEntry<'_>) -> (u32, CachedBindingKey) {
    use wgpu::BindingResource::*;
    let resource = match entry.resource {
        Buffer(ref b) => CachedBindingKey::Buffer(b.buffer.clone(), b.offset, b.size),
        TextureView(v) => CachedBindingKey::TextureView(v.clone()),
        Sampler(s) => CachedBindingKey::Sampler(s.clone()),
        _ => unreachable!("unexpected view binding resource"),
    };
    (entry.binding, resource)
}

type GroupKey = (wgpu::BindGroupLayout, Box<[(u32, CachedBindingKey)]>);

#[derive(Default)]
pub(super) struct PassBindings {
    entries: ResidencyBindGroupCache<GroupKey>,
}
impl PassBindings {
    pub(super) fn group<const N: usize>(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        (kind, label, entries): (BindGroupKind, &str, &[wgpu::BindGroupEntry<'_>]),
        residency: [Option<GpuAllocationId>; N],
    ) -> wgpu::BindGroup {
        let key = (layout.clone(), entries.iter().map(binding_key).collect());
        self.entries.optional(key, residency, || {
            bind_group_with_kind(device, kind, label, layout, entries)
        })
    }
    pub(super) fn begin_frame(&mut self) {
        self.entries.begin_frame();
    }
}
pub(super) fn depth_texture_entry(
    binding: u32,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension,
            multisampled: false,
        },
        count: None,
    }
}

pub(super) fn buffer_entry<T>(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(size_of::<T>() as u64),
        },
        count: None,
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/passes/bindings.rs"]
mod tests;
