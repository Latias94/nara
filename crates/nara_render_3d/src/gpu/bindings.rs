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
mod tests;
