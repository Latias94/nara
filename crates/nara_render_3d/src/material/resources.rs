use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetSlot, TextureRef,
    image::{ImageAsset, SamplerDescriptor},
};
use nara_ecs::World;
use nara_pbr_shader::{Material3dBindingKind, Material3dResourceLayout};

use super::MaterialBindingError;

#[derive(Clone, Debug)]
pub(crate) enum CustomResource {
    Uniform(Arc<[u8]>),
    Storage {
        bytes: Arc<[u8]>,
        digest: blake3::Hash,
    },
    Texture {
        source: TextureRef,
        resident: Option<ImageAsset>,
    },
    ImageArray(Arc<[ImageAsset]>),
    Sampler(SamplerDescriptor),
}

impl CustomResource {
    pub(super) fn validate(
        &self,
        binding: u32,
        kind: Material3dBindingKind,
    ) -> Result<(), MaterialBindingError> {
        match (kind, self) {
            (Material3dBindingKind::Uniform { min_size }, Self::Uniform(bytes)) => {
                if bytes.len() as u64 != min_size {
                    return Err(MaterialBindingError::UniformSize {
                        expected: min_size,
                        actual: bytes.len() as u64,
                    });
                }
            }
            (Material3dBindingKind::Storage { min_size }, Self::Storage { bytes, .. }) => {
                if (bytes.len() as u64) < min_size || !bytes.len().is_multiple_of(4) {
                    return Err(MaterialBindingError::StorageSize {
                        min_size,
                        actual: bytes.len() as u64,
                    });
                }
            }
            (Material3dBindingKind::Texture2dArray, Self::ImageArray(layers)) => {
                let Some((first, rest)) = layers.split_first() else {
                    return Err(MaterialBindingError::ArrayLayers { binding });
                };
                if rest.iter().any(|layer| {
                    layer.extent() != first.extent()
                        || layer.format() != first.format()
                        || layer.color_space() != first.color_space()
                        || layer.mip_level_count() != first.mip_level_count()
                }) {
                    return Err(MaterialBindingError::ArrayLayers { binding });
                }
            }
            (Material3dBindingKind::Texture2d, Self::Texture { .. })
            | (Material3dBindingKind::Sampler, Self::Sampler(_)) => {}
            _ => {
                return Err(MaterialBindingError::Kind {
                    binding,
                    expected: binding_kind_name(kind),
                    actual: self.kind_name(),
                });
            }
        }
        Ok(())
    }

    const fn kind_name(&self) -> &'static str {
        match self {
            Self::Uniform(_) => "material_parameters",
            Self::Storage { .. } => "material_storage",
            Self::Texture { .. } => "texture_2d<f32>",
            Self::ImageArray(_) => "texture_2d_array<f32>",
            Self::Sampler(_) => "sampler",
        }
    }
}

pub(crate) const fn binding_kind_name(kind: Material3dBindingKind) -> &'static str {
    match kind {
        Material3dBindingKind::Uniform { .. } => "material_parameters",
        Material3dBindingKind::Storage { .. } => "material_storage",
        Material3dBindingKind::SceneColorImage => "scene_color_image",
        Material3dBindingKind::SceneColorSampler => "scene_color_sampler",
        Material3dBindingKind::Texture2d => "texture_2d<f32>",
        Material3dBindingKind::Texture2dArray => "texture_2d_array<f32>",
        Material3dBindingKind::Sampler => "sampler",
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct MaterialResources {
    bindings: BTreeMap<u32, CustomResource>,
    digest: [u8; 32],
}

impl MaterialResources {
    pub(super) fn get(&self, binding: u32) -> Option<&CustomResource> {
        self.bindings.get(&binding)
    }

    pub(super) const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub(super) fn insert(&mut self, binding: u32, resource: CustomResource) {
        self.bindings.insert(binding, resource);
        self.update_digest();
    }

    pub(super) fn textures(&self) -> impl Iterator<Item = &TextureRef> {
        self.bindings
            .values()
            .filter_map(|resource| match resource {
                CustomResource::Texture { source, .. } => Some(source),
                _ => None,
            })
    }

    pub(super) fn needs_capture(&self) -> bool {
        self.textures().any(|texture| {
            matches!(
                texture,
                TextureRef::Image(AssetSlot::Product(_) | AssetSlot::Handle(_))
            )
        })
    }

    pub(super) fn capture_textures(&mut self, world: &World) {
        for resource in self.bindings.values_mut() {
            if let CustomResource::Texture { source, resident } = resource
                && matches!(
                    source,
                    TextureRef::Image(AssetSlot::Product(_) | AssetSlot::Handle(_))
                )
            {
                *resident = source.resolve(world).cloned();
            }
        }
        self.update_digest();
    }

    fn update_digest(&mut self) {
        let mut hash = blake3::Hasher::new();
        for (&binding, resource) in &self.bindings {
            hash.update(&binding.to_le_bytes());
            match resource {
                CustomResource::Uniform(bytes) => {
                    hash.update(blake3::hash(bytes).as_bytes());
                }
                CustomResource::Storage { digest, .. } => {
                    hash.update(digest.as_bytes());
                }
                CustomResource::Texture { source, resident } => match source {
                    TextureRef::RenderTarget(target) => {
                        hash.update(&[0]);
                        hash.update(&target.id().raw().to_le_bytes());
                    }
                    TextureRef::Image(slot) => {
                        hash.update(&[1]);
                        if let Some(image) =
                            slot.inline_asset().map(Arc::as_ref).or(resident.as_ref())
                        {
                            hash.update(&image.content_hash().as_bytes());
                        }
                    }
                },
                CustomResource::ImageArray(layers) => {
                    hash.update(&(layers.len() as u64).to_le_bytes());
                    for layer in layers.iter() {
                        hash.update(&layer.content_hash().as_bytes());
                    }
                }
                CustomResource::Sampler(sampler) => {
                    hash.update(&[
                        sampler.min_filter as u8,
                        sampler.mag_filter as u8,
                        sampler.mipmap_filter as u8,
                        sampler.address_mode_u as u8,
                        sampler.address_mode_v as u8,
                        sampler.anisotropy_clamp.get(),
                    ]);
                }
            }
        }
        self.digest = *hash.finalize().as_bytes();
    }

    pub(super) fn validate(
        &self,
        layout: &Material3dResourceLayout,
        typed_uniform: bool,
    ) -> Result<(), MaterialBindingError> {
        for entry in layout.bindings() {
            match entry.kind {
                Material3dBindingKind::SceneColorImage
                | Material3dBindingKind::SceneColorSampler => continue,
                Material3dBindingKind::Uniform { .. } if typed_uniform => continue,
                _ => {}
            }
            self.get(entry.binding)
                .ok_or_else(|| MaterialBindingError::Missing {
                    binding: entry.binding,
                    kind: binding_kind_name(entry.kind),
                })?
                .validate(entry.binding, entry.kind)?;
        }
        Ok(())
    }
}
