use nara_pbr_shader::{Shader3dAsset, Shader3dAssetError};

/// Loads NM3S products with bounded ABI and digest validation.
#[derive(Debug, Default, Clone, Copy)]
pub struct Shader3dLoader;

impl nara_asset::AssetLoader for Shader3dLoader {
    type Asset = Shader3dAsset;
    type Error = Shader3dAssetError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::Shader3d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.mode() != nara_asset::RuntimeAssetMode::Cooked {
            return Err(Shader3dAssetError::SourceUnsupported);
        }
        Shader3dAsset::from_cooked(bytes)
    }
}

#[cfg(test)]
#[path = "../tests/unit/material_shader_loader.rs"]
mod tests;
