use crate::{AssetError, AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};

use super::{FretAssetError, FretAtlasAsset, FretDocumentAsset, FretShaderAsset};

#[derive(Debug, Default, Clone, Copy)]
pub struct FretDocumentAssetLoader;

impl AssetLoader for FretDocumentAssetLoader {
    type Asset = FretDocumentAsset;
    type Error = FretAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::FretBundle)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let bundle = FretDocumentAsset::from_cooked(bytes)?;
        for (product, kind) in bundle.dependencies() {
            context.depend_on_product(product, kind)?;
        }
        Ok(bundle)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct FretAtlasAssetLoader;

impl AssetLoader for FretAtlasAssetLoader {
    type Asset = FretAtlasAsset;
    type Error = FretAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::FretAtlas)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let atlas = FretAtlasAsset::from_cooked(bytes)?;
        for (product, kind) in atlas.dependencies() {
            context.depend_on_product(product, kind)?;
        }
        Ok(atlas)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct FretShaderAssetLoader;

impl AssetLoader for FretShaderAssetLoader {
    type Asset = FretShaderAsset;
    type Error = FretAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::FretShader)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(FretShaderAsset::from_cooked(bytes)?)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FretAssetLoaderError {
    #[error("Fret asset loaders require cooked products")]
    SourceUnsupported,
    #[error(transparent)]
    Cooked(#[from] FretAssetError),
    #[error(transparent)]
    Link(#[from] AssetError),
}

fn require_cooked(context: &AssetLoadContext<'_>) -> Result<(), FretAssetLoaderError> {
    match context.mode() {
        RuntimeAssetMode::Cooked => Ok(()),
        RuntimeAssetMode::Source => Err(FretAssetLoaderError::SourceUnsupported),
    }
}
