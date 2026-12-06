use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Weak,
};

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

use crate::{MaterialLayoutTier, resolve_image_product};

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
    storage: HashMap<blake3::Hash, (wgpu::Buffer, u64)>,
}

#[derive(PartialEq, Eq, Hash)]
struct MaterialKey {
    tier: MaterialLayoutTier,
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
            storage: HashMap::new(),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.views.clear();
        self.storage
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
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
        let hash = image.map(ImageAsset::content_hash);
        Ok(Self::cache_view(&mut self.views, context, hash, image)?.clone())
    }

    fn cache_view<'a>(
        views: &'a mut HashMap<Option<ImageContentHash>, wgpu::TextureView>,
        context: &mut RenderPassContext<'_>,
        hash: Option<ImageContentHash>,
        image: Option<&ImageAsset>,
    ) -> Result<&'a wgpu::TextureView, WgpuRenderError> {
        Ok(match views.entry(hash) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(match image {
                Some(image) => context.sampled_image(image)?,
                None => context.white_image()?,
            }),
        })
    }

    pub(super) fn material(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (tier, layout): (MaterialLayoutTier, &wgpu::BindGroupLayout),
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
        let slot_count = tier.material_texture_slots();
        let key = MaterialKey {
            tier,
            slots: std::array::from_fn(|index| {
                if index >= slot_count {
                    return (None, SamplerDescriptor::default());
                }
                let slot = &images.slots[index];
                (
                    slot.image.as_ref().map(ImageAsset::content_hash),
                    slot.sampler,
                )
            }),
            frame_view: frame_view.cloned(),
        };
        let cached = self.materials.get_mut(&key);
        if let Some(binding) = &cached
            && binding.used == frame
        {
            return Ok(binding.group.clone());
        }
        // Touch each shared image's residency once per frame, including on a bind group hit.
        for (index, slot) in images.slots[..slot_count].iter().enumerate() {
            if index != 0 || frame_view.is_none() {
                Self::cache_view(
                    &mut self.views,
                    context,
                    key.slots[index].0,
                    slot.image.as_ref(),
                )?;
            }
        }
        if let Some(binding) = cached {
            binding.used = frame;
            return Ok(binding.group.clone());
        }
        let samplers: [Option<wgpu::Sampler>; TEXTURE_SLOTS] = std::array::from_fn(|index| {
            (index < slot_count).then(|| context.image_sampler(key.slots[index].1))
        });
        let entries: [wgpu::BindGroupEntry<'_>; TEXTURE_SLOTS * 2] = std::array::from_fn(|index| {
            let slot = (index / 2).min(slot_count - 1);
            let resource = if index.is_multiple_of(2) {
                let view = if slot == 0
                    && let Some(view) = frame_view
                {
                    view
                } else {
                    &self.views[&key.slots[slot].0]
                };
                wgpu::BindingResource::TextureView(view)
            } else {
                wgpu::BindingResource::Sampler(
                    samplers[slot].as_ref().expect("active slot sampler"),
                )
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
                entries: &entries[..slot_count * 2],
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

    pub(super) fn custom_storage(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (bytes, digest): (&[u8], blake3::Hash),
        frame: u64,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        if let Some((buffer, used)) = self.storage.get_mut(&digest) {
            *used = frame;
            return Ok(buffer.clone());
        }
        let size = bytes.len() as u64;
        let limits = context.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if size > limit {
            return Err(crate::Material3dResourceError::BufferLimit {
                binding: 1,
                size,
                limit,
            }
            .into());
        }
        let buffer = context.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_material_storage"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        context.write_buffer(&buffer, 0, bytes);
        if self.storage.len() < MAX_MATERIAL_BINDINGS {
            self.storage.insert(digest, (buffer.clone(), frame));
        }
        Ok(buffer)
    }
}
