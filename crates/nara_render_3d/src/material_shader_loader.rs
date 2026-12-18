#[cfg(not(feature = "shader-reflect"))]
use nara_pbr_shader::ShaderCompileError;
use nara_pbr_shader::{Material3dShaderAsset, Material3dShaderAssetError};

/// Loads NM3S products with runtime revalidation via `shader-reflect`.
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
        #[cfg(feature = "shader-reflect")]
        {
            Material3dShaderAsset::from_cooked(bytes)
        }
        #[cfg(not(feature = "shader-reflect"))]
        {
            let _ = bytes;
            Err(ShaderCompileError::RequiresShaderReflect.into())
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/material_shader_loader.rs"]
mod tests;
