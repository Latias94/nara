use crate::{AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};

use super::ImageAsset;

/// Loads NIMG or source raster images according to the runtime byte source's mode.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageAssetLoader;

impl AssetLoader for ImageAssetLoader {
    type Asset = ImageAsset;
    type Error = ImageAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Image)
    }

    fn equivalent_on_reload(&self, previous: &ImageAsset, candidate: &ImageAsset) -> bool {
        previous == candidate
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<ImageAsset, Self::Error> {
        match (context.mode(), bytes) {
            #[cfg(feature = "cooked-portable")]
            (RuntimeAssetMode::Cooked, bytes) => Ok(ImageAsset::from_cooked(bytes)?),
            #[cfg(not(feature = "cooked-portable"))]
            (RuntimeAssetMode::Cooked, _) => Err(ImageAssetLoaderError::CookedDisabled),
            #[cfg(feature = "image-import")]
            (RuntimeAssetMode::Source, bytes) => {
                #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
                if let Some(meta) = context.meta() {
                    #[cfg(feature = "hdr-import")]
                    if meta.importer() == crate::HDR_IMAGE_IMPORTER {
                        return Ok(super::decode_hdr_source(bytes, &meta)?);
                    }
                    return Ok(super::decode_image_source(bytes, &meta)?);
                }
                Ok(ImageAsset::from_encoded(
                    bytes,
                    super::ImageColorSpace::Srgb,
                )?)
            }
            #[cfg(not(feature = "image-import"))]
            (RuntimeAssetMode::Source, _) => Err(ImageAssetLoaderError::SourceDisabled),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImageAssetLoaderError {
    #[cfg(not(feature = "cooked-portable"))]
    #[error("loading NIMG images requires the 'cooked-portable' or 'cooked' feature")]
    CookedDisabled,
    #[cfg(not(feature = "image-import"))]
    #[error("loading source raster images requires the 'image-import' feature")]
    SourceDisabled,
    #[cfg(feature = "cooked-portable")]
    #[error(transparent)]
    Cooked(#[from] super::CookedImageError),
    #[cfg(feature = "image-import")]
    #[error(transparent)]
    Png(#[from] super::ImageDecodeError),
    #[cfg(all(
        feature = "image-import",
        feature = "authoring",
        not(target_family = "wasm")
    ))]
    #[error(transparent)]
    Import(#[from] super::ImageImportError),
    #[cfg(all(
        feature = "hdr-import",
        feature = "authoring",
        not(target_family = "wasm")
    ))]
    #[error(transparent)]
    HdrImport(#[from] super::HdrImageImportError),
}

#[cfg(all(
    test,
    feature = "image-import",
    feature = "authoring",
    any(unix, windows)
))]
#[path = "../../tests/unit/image_runtime_loader.rs"]
mod tests;
