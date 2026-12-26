use crate::{
    AssetError, AssetLoadContext, AssetLoader, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
};

use super::{TileSetAsset, TileSetAssetError};

/// Loads tile set metadata and declares typed image dependencies for the albedo atlas and
/// every configured companion surface map. Consumers still load image payloads independently.
#[derive(Debug, Default, Clone, Copy)]
pub struct TileSetLoader;

impl AssetLoader for TileSetLoader {
    type Asset = TileSetAsset;
    type Error = TileSetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::TileSet)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<TileSetAsset, Self::Error> {
        let asset = match context.mode() {
            RuntimeAssetMode::Cooked => TileSetAsset::from_cooked(bytes)?,
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                super::validate_source_len(bytes.len())?;
                let source = std::str::from_utf8(bytes).map_err(TileSetLoaderError::SourceUtf8)?;
                TileSetAsset::from_ron(source)?
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => return Err(TileSetLoaderError::SourceDisabled),
        };
        for image_id in asset.image_dependencies() {
            context.depend_on_product(AssetProductRef::primary(image_id), NpakEntryKind::Image)?;
        }
        Ok(asset)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TileSetLoaderError {
    #[cfg(not(feature = "authoring"))]
    #[error("loading source tile sets requires the 'authoring' feature")]
    SourceDisabled,
    #[cfg(feature = "authoring")]
    #[error("tile set source is not UTF-8")]
    SourceUtf8(#[source] std::str::Utf8Error),
    #[error(transparent)]
    TileSet(#[from] TileSetAssetError),
    #[error(transparent)]
    ImageKind(#[from] AssetError),
}
