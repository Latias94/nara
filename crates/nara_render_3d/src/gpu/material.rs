use std::collections::HashMap;

use nara_asset::{
    image::{ImageAsset, ImageContentHash, ImageFormat, SamplerDescriptor},
    model::{Material3dDescriptor, MaterialAlphaMode, MaterialTexture, TextureUvSet},
};
use nara_ecs::World;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::resolve_image_product;

pub(super) const TEXTURE_SLOTS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Alpha {
    Opaque,
    Mask,
    Blend,
}

impl From<MaterialAlphaMode> for Alpha {
    fn from(mode: MaterialAlphaMode) -> Self {
        match mode {
            MaterialAlphaMode::Opaque => Self::Opaque,
            MaterialAlphaMode::Mask { .. } => Self::Mask,
            MaterialAlphaMode::Blend => Self::Blend,
        }
    }
}

#[derive(Default)]
pub(super) struct MaterialImages([SampledSlot; TEXTURE_SLOTS]);

#[derive(Default)]
struct SampledSlot {
    image: Option<ImageAsset>,
    sampler: SamplerDescriptor,
    uv1: bool,
}

impl MaterialImages {
    pub(super) fn capture(world: &World, material: &Material3dDescriptor) -> Self {
        let slots = [
            material.base_color_texture,
            material.metallic_roughness_texture,
            material.normal_texture,
            material.occlusion_texture,
            material.emissive_texture,
        ];
        Self(slots.map(|slot| match slot {
            Some(MaterialTexture {
                image,
                sampler,
                uv_set,
                ..
            }) => SampledSlot {
                image: resolve_image_product(world, image).cloned(),
                sampler,
                uv1: uv_set == TextureUvSet::Uv1,
            },
            None => SampledSlot::default(),
        }))
    }

    pub(super) fn uv_mask(&self) -> u32 {
        self.0.iter().enumerate().fold(0, |bits, (index, slot)| {
            bits | (u32::from(slot.uv1) << index)
        })
    }

    pub(super) fn normal_map_flags(&self) -> u32 {
        const HAS_NORMAL_MAP: u32 = 1;
        const TWO_CHANNEL_NORMAL_MAP: u32 = 4;

        match self.0[2].image.as_ref().map(ImageAsset::format) {
            Some(ImageFormat::Bc5) => HAS_NORMAL_MAP | TWO_CHANNEL_NORMAL_MAP,
            Some(_) => HAS_NORMAL_MAP,
            None => 0,
        }
    }
}

pub(super) struct ImageBindings {
    views: HashMap<Option<ImageContentHash>, wgpu::TextureView>,
    materials: HashMap<MaterialKey, (wgpu::BindGroup, u64)>,
}

type MaterialKey = [(Option<ImageContentHash>, SamplerDescriptor); TEXTURE_SLOTS];

impl ImageBindings {
    pub(super) fn new() -> Self {
        Self {
            views: HashMap::new(),
            materials: HashMap::new(),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.views.clear();
        self.materials
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
    }

    pub(super) fn view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let key = image.map(ImageAsset::content_hash);
        if let Some(view) = self.views.get(&key) {
            return Ok(view.clone());
        }
        let view = match image {
            Some(image) => context.sampled_image(image)?,
            None => context.white_image()?,
        };
        self.views.insert(key, view.clone());
        Ok(view)
    }

    pub(super) fn material(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        images: &MaterialImages,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        // Touch shared residency even when the persistent bind group is reused.
        let mut resources = Vec::with_capacity(TEXTURE_SLOTS);
        for slot in &images.0 {
            resources.push((self.view(context, slot.image.as_ref())?, slot.sampler));
        }
        let key = std::array::from_fn(|index| {
            let slot = &images.0[index];
            (
                slot.image.as_ref().map(ImageAsset::content_hash),
                slot.sampler,
            )
        });
        if let Some((group, used)) = self.materials.get_mut(&key) {
            *used = frame;
            return Ok(group.clone());
        }
        let samplers: [wgpu::Sampler; TEXTURE_SLOTS] =
            std::array::from_fn(|index| context.image_sampler(resources[index].1));
        let entries: [wgpu::BindGroupEntry<'_>; TEXTURE_SLOTS * 2] = std::array::from_fn(|index| {
            let resource = if index.is_multiple_of(2) {
                wgpu::BindingResource::TextureView(&resources[index / 2].0)
            } else {
                wgpu::BindingResource::Sampler(&samplers[index / 2])
            };
            wgpu::BindGroupEntry {
                binding: index as u32,
                resource,
            }
        });
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_material_textures"),
                layout,
                entries: &entries,
            });
        // A pathological stream of different materials cannot grow device residency indefinitely.
        if self.materials.len() < 1024 {
            self.materials.insert(key, (group.clone(), frame));
        }
        Ok(group)
    }
}
