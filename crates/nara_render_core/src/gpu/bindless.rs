//! Device-local binding arrays. Drop the tables and their groups on GPU epoch changes.
use super::{
    GpuAllocationId, MAX_SAMPLER_BINDING_ARRAY_ELEMENTS, MAX_TEXTURE_BINDING_ARRAY_ELEMENTS,
    PhysicalImageRevision, sampler_layout_entry, texture_layout_entry,
};
use nara_asset::image::{ImageContentHash, SamplerDescriptor};
use std::{collections::HashMap, num::NonZeroU32};

pub const BINDLESS_SLOT_WHITE: u32 = 0;
pub const BINDLESS_SLOT_FLAT_NORMAL: u32 = 1;
pub const BINDLESS_SLOT_BLACK: u32 = 2;
pub const BINDLESS_RESERVED_TEXTURE_SLOTS: u32 = 3;
pub const BINDLESS_SAMPLER_DEFAULT: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct BindlessLeanSlots {
    pub slots: [u32; 5],
}
const _: () = assert!(size_of::<BindlessLeanSlots>() == 20);

pub const fn pack_bindless_slot(texture: u32, sampler: u32) -> u32 {
    (texture & 0xffff) | ((sampler & 0xffff) << 16)
}

pub struct StaticSamplerPalette {
    entries: Vec<(SamplerDescriptor, wgpu::Sampler)>,
    indices: HashMap<SamplerDescriptor, u32>,
    max_samplers: u32,
    revision: u64,
}

impl StaticSamplerPalette {
    pub fn new(max_samplers: u32, create: impl FnOnce(SamplerDescriptor) -> wgpu::Sampler) -> Self {
        assert!((1..=MAX_SAMPLER_BINDING_ARRAY_ELEMENTS).contains(&max_samplers));
        let default = SamplerDescriptor::default();
        Self {
            entries: vec![(default, create(default))],
            indices: HashMap::from([(default, BINDLESS_SAMPLER_DEFAULT)]),
            max_samplers,
            revision: 0,
        }
    }

    pub fn acquire(
        &mut self,
        sampler: SamplerDescriptor,
        create: impl FnOnce(SamplerDescriptor) -> wgpu::Sampler,
    ) -> Option<u32> {
        if let Some(&index) = self.indices.get(&sampler) {
            return Some(index);
        }
        let index = self.len() as u32;
        if index == self.max_samplers {
            return None;
        }
        self.entries.push((sampler, create(sampler)));
        self.indices.insert(sampler, index);
        self.revision += 1;
        Some(index)
    }

    /// Whether all descriptors can be acquired without resetting the palette.
    pub fn fits(&self, requested: &std::collections::HashSet<SamplerDescriptor>) -> bool {
        self.len()
            + requested
                .iter()
                .filter(|s| !self.indices.contains_key(*s))
                .count()
            <= self.max_samplers as usize
    }

    pub fn sampler_refs(&self) -> Vec<&wgpu::Sampler> {
        self.entries.iter().map(|(_, sampler)| sampler).collect()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn max_samplers(&self) -> u32 {
        self.max_samplers
    }
}

struct ResidentTexture {
    hash: ImageContentHash,
    view: wgpu::TextureView,
    allocation_id: Option<GpuAllocationId>,
    revision: PhysicalImageRevision,
    last_used_frame: u64,
}

pub struct BindlessTextureTable {
    fixed: [wgpu::TextureView; 3],
    entries: Vec<ResidentTexture>,
    by_hash: HashMap<ImageContentHash, usize>,
    max_textures: u32,
    revision: u64,
}

impl BindlessTextureTable {
    /// Fixed views must be white, flat normal and black, in that order.
    pub fn new(max_textures: u32, fixed: [wgpu::TextureView; 3]) -> Self {
        assert!(
            (BINDLESS_RESERVED_TEXTURE_SLOTS..=MAX_TEXTURE_BINDING_ARRAY_ELEMENTS)
                .contains(&max_textures)
        );
        Self {
            fixed,
            entries: Vec::new(),
            by_hash: HashMap::new(),
            max_textures,
            revision: 0,
        }
    }

    /// Run before assigning slots. Compaction can change indices of surviving textures.
    pub fn begin_frame(&mut self, frame: u64, ttl_frames: u64) {
        let before = self.entries.len();
        for i in (0..before).rev() {
            if frame.saturating_sub(self.entries[i].last_used_frame) > ttl_frames {
                let old = self.entries.swap_remove(i);
                self.by_hash.remove(&old.hash);
                if let Some(moved) = self.entries.get(i) {
                    self.by_hash.insert(moved.hash, i);
                }
            }
        }
        if before != self.entries.len() {
            self.revision += 1;
        }
    }

    pub fn acquire(
        &mut self,
        hash: ImageContentHash,
        view: &wgpu::TextureView,
        allocation_id: Option<GpuAllocationId>,
        image_revision: PhysicalImageRevision,
        frame: u64,
    ) -> Option<u32> {
        let index = if let Some(&i) = self.by_hash.get(&hash) {
            let entry = &mut self.entries[i];
            entry.last_used_frame = frame;
            if (entry.allocation_id, entry.revision) == (allocation_id, image_revision) {
                return Some(BINDLESS_RESERVED_TEXTURE_SLOTS + i as u32);
            }
            i
        } else if self.active_texture_count() < self.max_textures as usize {
            self.entries.len()
        } else {
            // Replace in place so indices already issued this frame stay valid.
            let (i, oldest) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.last_used_frame < frame)
                .min_by_key(|(_, e)| e.last_used_frame)?;
            self.by_hash.remove(&oldest.hash);
            i
        };
        let resident = ResidentTexture {
            hash,
            view: view.clone(),
            allocation_id,
            revision: image_revision,
            last_used_frame: frame,
        };
        if index == self.entries.len() {
            self.entries.push(resident);
        } else {
            self.entries[index] = resident;
        }
        self.by_hash.insert(hash, index);
        self.revision += 1;
        Some(BINDLESS_RESERVED_TEXTURE_SLOTS + index as u32)
    }

    /// Metal marks every bound view in use at each bind. Never pad to layout capacity.
    pub fn collect_views<'a>(&'a self, out: &mut Vec<&'a wgpu::TextureView>) {
        out.clear();
        out.extend(&self.fixed);
        out.extend(self.entries.iter().map(|entry| &entry.view));
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn active_texture_count(&self) -> usize {
        self.fixed.len() + self.entries.len()
    }
}

impl super::MaterialSubmissionCaps {
    /// wgpu-core counts sampler arrays against both the aggregate per-stage
    /// binding array budget and the separate sampler budget.
    pub fn bindless_material_limits(&self) -> Option<(u32, u32)> {
        let total = self.max_texture_binding_array_elements;
        let samplers = self
            .max_sampler_binding_array_elements
            .min(MAX_SAMPLER_BINDING_ARRAY_ELEMENTS)
            .min(total.saturating_sub(BINDLESS_RESERVED_TEXTURE_SLOTS));
        (self.supports_bindless_materials() && samplers > 0).then_some((
            (total - samplers).min(MAX_TEXTURE_BINDING_ARRAY_ELEMENTS),
            samplers,
        ))
    }
}

pub fn bindless_material_group_layout_entries(
    max_textures: u32,
    max_samplers: u32,
    min_slots_buffer_bytes: u64,
) -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        wgpu::BindGroupLayoutEntry {
            count: NonZeroU32::new(max_textures),
            ..texture_layout_entry(0)
        },
        wgpu::BindGroupLayoutEntry {
            count: NonZeroU32::new(max_samplers),
            ..sampler_layout_entry(1)
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(min_slots_buffer_bytes),
            },
            count: None,
        },
    ]
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/bindless.rs"]
mod tests;
