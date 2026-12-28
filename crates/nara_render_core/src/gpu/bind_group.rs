use super::PhysicalImageRevision;
use wgpu::{
    BindGroupLayoutEntry, BindingType, BufferBindingType, SamplerBindingType, ShaderStages,
    TextureSampleType, TextureViewDimension,
};

/// Exact key for a scalar bind group. Use a stack array of (binding, resource) pairs with
/// ResidencyBindGroupCache::get_or_create_borrowed and supply allocation tokens separately.
pub type BindGroupKey = (wgpu::BindGroupLayout, Vec<(u32, BindGroupResource)>);

/// Handle identity distinguishes views of different mip levels, array layers and aspects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BindGroupResource<B = wgpu::Buffer, T = wgpu::TextureView, S = wgpu::Sampler> {
    Buffer {
        buffer: B,
        offset: u64,
        size: Option<wgpu::BufferSize>,
    },
    TextureView {
        view: T,
        revision: PhysicalImageRevision,
    },
    Sampler(S),
}

impl BindGroupResource {
    /// Converts scalar entries without allocating. Bypass the cache for unsupported bindings.
    pub fn from_entry(
        entry: &wgpu::BindGroupEntry<'_>,
        revision: PhysicalImageRevision,
    ) -> Option<(u32, Self)> {
        let resource = match &entry.resource {
            wgpu::BindingResource::Buffer(b) => Self::Buffer {
                buffer: b.buffer.clone(),
                offset: b.offset,
                size: b.size,
            },
            wgpu::BindingResource::TextureView(view) => Self::TextureView {
                view: (*view).clone(),
                revision,
            },
            wgpu::BindingResource::Sampler(sampler) => Self::Sampler((*sampler).clone()),
            _ => return None,
        };
        Some((entry.binding, resource))
    }
}

/// Stack layout builder. Share visibility across entries, or use explicit binding indices.
#[derive(Clone, Copy)]
pub struct LayoutEntries(pub ShaderStages);

impl LayoutEntries {
    pub fn sequential<const N: usize>(self, types: [BindingType; N]) -> [BindGroupLayoutEntry; N] {
        let mut binding = 0;
        types.map(|ty| {
            let entry = self.at(binding, ty);
            binding += 1;
            entry
        })
    }

    pub const fn at(self, binding: u32, ty: BindingType) -> BindGroupLayoutEntry {
        BindGroupLayoutEntry {
            binding,
            visibility: self.0,
            ty,
            count: None,
        }
    }

    pub const fn uniform<T>(dynamic: bool) -> BindingType {
        Self::buffer::<T>(BufferBindingType::Uniform, dynamic)
    }
    pub const fn storage<T>(read_only: bool, dynamic: bool) -> BindingType {
        Self::buffer::<T>(BufferBindingType::Storage { read_only }, dynamic)
    }
    const fn buffer<T>(ty: BufferBindingType, has_dynamic_offset: bool) -> BindingType {
        BindingType::Buffer {
            ty,
            has_dynamic_offset,
            min_binding_size: wgpu::BufferSize::new(size_of::<T>() as u64),
        }
    }
    pub const fn sampled(
        sample_type: TextureSampleType,
        view_dimension: TextureViewDimension,
        multisampled: bool,
    ) -> BindingType {
        BindingType::Texture {
            sample_type,
            view_dimension,
            multisampled,
        }
    }
    pub const fn depth(dimension: TextureViewDimension, multisampled: bool) -> BindingType {
        Self::sampled(TextureSampleType::Depth, dimension, multisampled)
    }
    pub const fn storage_texture(
        access: wgpu::StorageTextureAccess,
        format: wgpu::TextureFormat,
        view_dimension: TextureViewDimension,
    ) -> BindingType {
        BindingType::StorageTexture {
            access,
            format,
            view_dimension,
        }
    }
    pub const FILTERING: BindingType = BindingType::Sampler(SamplerBindingType::Filtering);
    pub const NON_FILTERING: BindingType = BindingType::Sampler(SamplerBindingType::NonFiltering);
    pub const COMPARISON: BindingType = BindingType::Sampler(SamplerBindingType::Comparison);
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/bind_group.rs"]
mod tests;
