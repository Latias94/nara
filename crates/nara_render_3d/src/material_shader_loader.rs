use nara_pbr_shader::{Material3dShaderAsset, Material3dShaderAssetError};

/// Loads NM3S products with bounded ABI and digest validation.
#[derive(Debug, Default, Clone, Copy)]
pub struct Material3dShaderLoader;

impl nara_asset::AssetLoader for Material3dShaderLoader {
    type Asset = Material3dShaderAsset;
    type Error = Material3dShaderAssetError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::Material3dShader)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.mode() != nara_asset::RuntimeAssetMode::Cooked {
            return Err(Material3dShaderAssetError::SourceUnsupported);
        }
        Material3dShaderAsset::from_cooked(bytes)
    }
}

#[cfg(test)]
#[path = "../tests/unit/material_shader_loader.rs"]
mod tests;
