use std::{collections::HashMap, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    Handle,
    image::{ImageAsset, ImageContentHash, ImageFormat, SamplerDescriptor},
    model::{
        Material3dDescriptor, MaterialAlphaMode, MaterialTexture, ShadingModel3d, TextureUvSet,
        UvTransform2d,
    },
};
use nara_ecs::World;
use nara_render_core::{
    RenderImage2d,
    gpu::{RenderPassContext, WgpuRenderError},
};

use crate::resolve_image_product;

pub(super) const TEXTURE_SLOTS: usize = 10;
const MATERIAL_UNLIT: u32 = 1 << 0;
const BASE_COLOR_PREMULTIPLIED: u32 = 1 << 1;
const MAX_MATERIAL_BINDINGS: usize = 1024;

/// Shared by every draw of the material. Texture slot order matches the WESL bind group.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SurfaceData {
    base_color: [f32; 4],
    emissive_cutoff: [f32; 4],
    surface: [f32; 4],
    coat: [f32; 4],
    sheen: [f32; 4],
    flags: [u32; 4],
    uv_transform: [[[f32; 4]; 2]; TEXTURE_SLOTS],
}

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
pub(super) struct MaterialImages {
    slots: [SampledSlot; TEXTURE_SLOTS],
    pub(super) render_image: Option<Handle<RenderImage2d>>,
}

#[derive(Default)]
struct SampledSlot {
    image: Option<ImageAsset>,
    sampler: SamplerDescriptor,
    uv1: bool,
    transform: UvTransform2d,
}

impl MaterialImages {
    pub(super) fn capture(
        world: &World,
        material: &Material3dDescriptor,
        render_image: Option<Handle<RenderImage2d>>,
    ) -> Self {
        let slots = [
            material.base_color_texture,
            material.metallic_roughness_texture,
            material.normal_texture,
            material.occlusion_texture,
            material.emissive_texture,
            material.clearcoat_texture,
            material.clearcoat_roughness_texture,
            material.clearcoat_normal_texture,
            material.sheen_color_texture,
            material.sheen_roughness_texture,
        ];
        let slots = std::array::from_fn(|index| match slots[index] {
            Some(MaterialTexture {
                image,
                sampler,
                uv_set,
                uv_transform,
            }) => SampledSlot {
                image: if index == 0 && render_image.is_some() {
                    None
                } else {
                    resolve_image_product(world, image).cloned()
                },
                sampler,
                uv1: uv_set == TextureUvSet::Uv1,
                transform: uv_transform,
            },
            None => SampledSlot::default(),
        });
        Self {
            slots,
            render_image,
        }
    }

    pub(super) fn surface_data(&self, material: &Material3dDescriptor) -> SurfaceData {
        let mut flags = [0; 4];
        for (index, slot) in self.slots.iter().enumerate() {
            let bit = 1 << index;
            if slot.uv1 {
                flags[0] |= bit;
            }
            if slot.uv1
                || slot.transform.scale.min_element() <= 0.0
                || slot.transform.rotation != 0.0
            {
                flags[1] |= bit;
            }
            if matches!(index, 2 | 7)
                && let Some(image) = &slot.image
            {
                flags[2] |= bit;
                if image.format() == ImageFormat::Bc5 {
                    flags[2] |= bit << 16;
                }
            }
        }
        if material.shading_model == ShadingModel3d::Unlit {
            flags[3] |= MATERIAL_UNLIT;
        }
        if self.render_image.is_some() {
            flags[3] |= BASE_COLOR_PREMULTIPLIED;
        }
        let cutoff = match material.alpha_mode {
            MaterialAlphaMode::Mask { cutoff } => cutoff,
            _ => 0.0,
        };
        let color = material.base_color;
        SurfaceData {
            base_color: [color.r, color.g, color.b, color.a],
            emissive_cutoff: material.emissive.extend(cutoff).to_array(),
            surface: [
                material.metallic,
                material.roughness,
                material.normal_scale,
                material.occlusion_strength,
            ],
            coat: [
                material.clearcoat_factor,
                material.clearcoat_roughness,
                material.clearcoat_normal_scale,
                0.0,
            ],
            sheen: material
                .sheen_color
                .extend(material.sheen_roughness)
                .to_array(),
            flags,
            uv_transform: std::array::from_fn(|index| {
                let transform = self.slots[index].transform;
                let (sin, cos) = transform.rotation.sin_cos();
                [
                    [
                        cos * transform.scale.x,
                        sin * transform.scale.y,
                        transform.offset.x,
                        0.0,
                    ],
                    [
                        -sin * transform.scale.x,
                        cos * transform.scale.y,
                        transform.offset.y,
                        0.0,
                    ],
                ]
            }),
        }
    }
}

pub(super) struct ImageBindings {
    views: HashMap<Option<ImageContentHash>, wgpu::TextureView>,
    materials: HashMap<MaterialKey, MaterialBinding>,
}

#[derive(PartialEq, Eq, Hash)]
struct MaterialKey {
    slots: [(Option<ImageContentHash>, SamplerDescriptor); TEXTURE_SLOTS],
    frame_view: Option<wgpu::TextureView>,
}

struct MaterialBinding {
    group: wgpu::BindGroup,
    used: u64,
    residency: Option<Weak<()>>,
}

impl ImageBindings {
    pub(super) fn new() -> Self {
        Self {
            views: HashMap::new(),
            materials: HashMap::new(),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.views.clear();
        self.materials.retain(|_, binding| {
            frame.saturating_sub(binding.used) <= 3
                && binding
                    .residency
                    .as_ref()
                    .is_none_or(|residency| residency.strong_count() != 0)
        });
    }

    #[cfg(test)]
    pub(super) fn frame_image_group(&self, view: &wgpu::TextureView) -> Option<&wgpu::BindGroup> {
        self.materials.iter().find_map(|(key, binding)| {
            (key.frame_view.as_ref() == Some(view)).then_some(&binding.group)
        })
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
        let (frame_output, frame_view) = if let Some(image) = images.render_image {
            let output = context.frame_image_output(image);
            let (output, view) = output
                .and_then(|output| output.native_view().map(|view| (output, view)))
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D material base-color image was not produced in the frame",
                ))?;
            (Some(output), Some(view))
        } else {
            (None, None)
        };
        // Touch shared residency even when the persistent bind group is reused.
        let mut resources = Vec::with_capacity(TEXTURE_SLOTS);
        for (index, slot) in images.slots.iter().enumerate() {
            let view = if index == 0
                && let Some(view) = frame_view
            {
                view.clone()
            } else {
                self.view(context, slot.image.as_ref())?
            };
            resources.push((view, slot.sampler));
        }
        let key = MaterialKey {
            slots: std::array::from_fn(|index| {
                let slot = &images.slots[index];
                (
                    slot.image.as_ref().map(ImageAsset::content_hash),
                    slot.sampler,
                )
            }),
            frame_view: frame_view.cloned(),
        };
        if let Some(binding) = self.materials.get_mut(&key) {
            binding.used = frame;
            return Ok(binding.group.clone());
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
        if self.materials.len() < MAX_MATERIAL_BINDINGS {
            self.materials.insert(
                key,
                MaterialBinding {
                    group: group.clone(),
                    used: frame,
                    residency: frame_output.map(|output| output.weak_residency()),
                },
            );
        }
        Ok(group)
    }
}
