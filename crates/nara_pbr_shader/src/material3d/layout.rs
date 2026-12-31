//! Group 3 texture slots shared by material validation and runtime binding.
use super::{Material3dBindingKind, Material3dResourceLayout};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomMaterialTextureBinding {
    pub slot: u32,
    pub texture_binding: u32,
    pub sampler_binding: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum TextureLayoutError {
    #[error("unsupported custom shader resource kind")]
    UnsupportedResource,
    #[error("incompatible custom shader sampler layout")]
    SamplerLayout,
    #[error("missing custom shader texture binding {0}")]
    MissingBinding(u32),
    #[error("incompatible custom shader texture count")]
    TextureCount,
    #[error("duplicate custom shader texture slot {0}")]
    DuplicateSlot(u32),
    #[error("custom shader texture slot overflow at {0}")]
    SlotOverflow(u32),
}

impl From<TextureLayoutError> for String {
    fn from(error: TextureLayoutError) -> Self {
        error.to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct TextureLayout {
    pairs: Vec<(u32, Option<u32>)>,
    shared: Option<u32>,
    has_unsupported_resource: bool,
}

impl TextureLayout {
    // Each binding stream is already sorted. Fill both columns by ordinal,
    // even when a sampler precedes its paired texture in the declaration.
    // Record Storage/Texture2dArray so high-level texture slot resolution rejects
    // them while runtime sampler-pairing queries still protect Texture2d bindings.
    pub(super) fn collect(
        bindings: &[super::Material3dBinding],
    ) -> Result<Self, TextureLayoutError> {
        use Material3dBindingKind::*;
        let mut pairs = Vec::new();
        let (mut textures, mut samplers) = (0, 0);
        let mut has_unsupported_resource = false;
        for entry in bindings {
            let index = match entry.kind {
                Texture2d => &mut textures,
                Sampler => &mut samplers,
                Storage { .. } | Texture2dArray => {
                    has_unsupported_resource = true;
                    continue;
                }
                Uniform { .. } | SceneColorImage | SceneColorSampler => continue,
            };
            if *index == pairs.len() {
                pairs.push((0, None));
            }
            if entry.kind == Texture2d {
                pairs[*index].0 = entry.binding;
            } else {
                pairs[*index].1 = Some(entry.binding);
            }
            *index += 1;
        }
        if samplers > 1 && samplers != textures {
            return Err(TextureLayoutError::SamplerLayout);
        }
        let shared = if samplers == 1 { pairs[0].1 } else { None };
        pairs.truncate(textures);
        Ok(Self {
            pairs,
            shared,
            has_unsupported_resource,
        })
    }

    fn resolve(&self, binding: u32) -> Result<Option<u32>, TextureLayoutError> {
        let index = self
            .pairs
            .binary_search_by_key(&binding, |pair| pair.0)
            .map_err(|_| TextureLayoutError::MissingBinding(binding))?;
        Ok(self.shared.or(self.pairs[index].1))
    }
}

impl Material3dResourceLayout {
    /// Returns the shared or positionally paired sampler for a custom texture, if available.
    #[must_use]
    pub fn sampler_binding_for_texture(&self, texture_binding: u32) -> Option<u32> {
        self.textures.as_ref().ok()?.resolve(texture_binding).ok()?
    }
}

/// Resolves a complete set of custom slots in caller order. Bindings 0 through 3 are reserved.
pub fn resolve_custom_material_textures(
    layout: &Material3dResourceLayout,
    slots: &[u32],
) -> Result<Vec<CustomMaterialTextureBinding>, TextureLayoutError> {
    let layout = layout.textures.as_ref().map_err(|error| *error)?;
    if layout.has_unsupported_resource {
        return Err(TextureLayoutError::UnsupportedResource);
    }
    if slots.len() != layout.pairs.len() {
        return Err(TextureLayoutError::TextureCount);
    }
    slots
        .iter()
        .enumerate()
        .map(|(i, &slot)| {
            if slots[..i].contains(&slot) {
                return Err(TextureLayoutError::DuplicateSlot(slot));
            }
            let texture_binding = slot
                .checked_add(4)
                .ok_or(TextureLayoutError::SlotOverflow(slot))?;
            Ok(CustomMaterialTextureBinding {
                slot,
                texture_binding,
                sampler_binding: layout.resolve(texture_binding)?,
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "../../tests/unit/custom_textures.rs"]
mod tests;
