//! Group 3 texture slots shared by material validation and runtime binding.
use super::{Material3dBindingKind, Material3dResourceLayout};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomMaterialTextureBinding {
    pub slot: u32,
    pub texture_binding: u32,
    pub sampler_binding: Option<u32>,
}

struct TextureLayout {
    textures: Vec<u32>,
    samplers: Vec<u32>,
}

impl TextureLayout {
    fn collect(layout: &Material3dResourceLayout) -> Result<Self, &'static str> {
        use Material3dBindingKind::*;
        let mut textures = Vec::new();
        let mut samplers = Vec::new();
        for entry in layout.bindings() {
            match entry.kind {
                Texture2d => textures.push(entry.binding),
                Sampler => samplers.push(entry.binding),
                Storage { .. } | Texture2dArray => {
                    return Err("unsupported custom shader resource kind");
                }
                Uniform { .. } | SceneColorImage | SceneColorSampler => {}
            }
        }
        textures.sort_unstable();
        samplers.sort_unstable();
        if samplers.len() > 1 && samplers.len() != textures.len() {
            return Err("incompatible custom shader sampler layout");
        }
        Ok(Self { textures, samplers })
    }

    fn resolve(&self, binding: u32) -> Result<Option<u32>, &'static str> {
        let index = self
            .textures
            .binary_search(&binding)
            .map_err(|_| "missing custom shader texture binding")?;
        Ok(match self.samplers.as_slice() {
            [] => None,
            [shared] => Some(*shared),
            paired => Some(paired[index]),
        })
    }
}

impl Material3dResourceLayout {
    /// Returns the shared or positionally paired sampler for a custom texture, if available.
    #[must_use]
    pub fn sampler_binding_for_texture(&self, texture_binding: u32) -> Option<u32> {
        TextureLayout::collect(self)
            .ok()?
            .resolve(texture_binding)
            .ok()?
    }
}

/// Resolves a complete set of custom slots in caller order. Bindings 0 through 3 are reserved.
pub fn resolve_custom_material_textures(
    layout: &Material3dResourceLayout,
    slots: &[u32],
) -> Result<Vec<CustomMaterialTextureBinding>, &'static str> {
    let layout = TextureLayout::collect(layout)?;
    if slots.len() != layout.textures.len() {
        return Err("incompatible custom shader texture count");
    }
    slots
        .iter()
        .enumerate()
        .map(|(i, &slot)| {
            if slots[..i].contains(&slot) {
                return Err("duplicate custom shader texture slot");
            }
            let texture_binding = slot
                .checked_add(4)
                .ok_or("custom shader texture slot overflow")?;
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
