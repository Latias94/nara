use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};

use super::{Mesh2dAsset, Mesh2dError};

#[derive(Debug, Default, Clone, Copy)]
pub struct Mesh2dLoader;

impl AssetLoader for Mesh2dLoader {
    type Asset = Mesh2dAsset;
    type Error = Mesh2dError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Mesh2d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Mesh2dAsset::from_cooked(bytes),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                super::Mesh2dSourceDocument::from_bytes(bytes)?.into_asset()
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(Mesh2dError::SourceDisabled),
        }
    }
}
