use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};
use thiserror::Error;

use super::{SpriteAnimationAssetError, SpriteAnimationSet};

/// Loads an NSAN sprite animation or an authored `.flipbook.ron` document.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpriteAnimationLoader;

impl AssetLoader for SpriteAnimationLoader {
    type Asset = SpriteAnimationSet;
    type Error = SpriteAnimationLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::SpriteAnimation)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<SpriteAnimationSet, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(SpriteAnimationSet::from_cooked(bytes)?),
            #[cfg(feature = "animation-authoring")]
            RuntimeAssetMode::Source => {
                if bytes.len() > super::MAX_SPRITE_ANIMATION_SOURCE_BYTES {
                    return Err(SpriteAnimationAssetError::SourceTooLarge.into());
                }
                let source =
                    std::str::from_utf8(bytes).map_err(SpriteAnimationLoaderError::SourceUtf8)?;
                Ok(SpriteAnimationSet::from_ron(source)?)
            }
            #[cfg(not(feature = "animation-authoring"))]
            RuntimeAssetMode::Source => Err(SpriteAnimationLoaderError::SourceDisabled),
        }
    }
}

/// Failure to load a sprite animation asset through the runtime asset server.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SpriteAnimationLoaderError {
    #[cfg(not(feature = "animation-authoring"))]
    #[error("loading source sprite animations requires the 'animation-authoring' feature")]
    SourceDisabled,
    #[cfg(feature = "animation-authoring")]
    #[error("sprite animation source is not UTF-8")]
    SourceUtf8(#[source] std::str::Utf8Error),
    #[error(transparent)]
    Asset(#[from] SpriteAnimationAssetError),
}
