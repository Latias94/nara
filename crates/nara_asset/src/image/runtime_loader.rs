#[cfg(feature = "cooked-portable")]
use std::{io, sync::Arc};

#[cfg(feature = "cooked-portable")]
use crate::ProductSnapshot;
use crate::{AssetLoadContext, AssetLoadError, AssetLoader, NpakEntryKind, RuntimeAssetMode};

use super::ImageAsset;
#[cfg(feature = "cooked-portable")]
use super::{
    CookedImageLayout, ImageAssetCreateError, ImageContentHash, ImageMipLoadError,
    ImageMipProvider, NIMG_HEADER_BYTES, NIMG_MAX_PREFIX_BYTES, StreamableImageDescriptor,
};

#[cfg(feature = "cooked-portable")]
const STREAMABLE_TAIL_MAX_EXTENT: u32 = 64;

#[cfg(feature = "cooked-portable")]
struct NpakMipProvider {
    snapshot: ProductSnapshot,
    layout: CookedImageLayout,
}

#[cfg(feature = "cooked-portable")]
impl ImageMipProvider for NpakMipProvider {
    fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
        let range = self
            .layout
            .mip_file_range(level)
            .ok_or(ImageMipLoadError::OutOfRange {
                level,
                count: self.layout.mip_level_count(),
            })?;
        let len =
            usize::try_from(range.end - range.start).map_err(|_| ImageMipLoadError::Decode {
                level,
                message: "mip range length exceeds usize".into(),
            })?;
        let stored = self
            .snapshot
            .read_range(range.start, len)
            .map_err(ImageMipLoadError::Io)?
            .ok_or_else(|| {
                ImageMipLoadError::Io(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "pinned product snapshot does not support range reads",
                ))
            })?;
        self.layout
            .decode_mip_slice(level, &stored)
            .map_err(|error| ImageMipLoadError::Decode {
                level,
                message: error.to_string(),
            })
    }

    fn stored_mip_bytes(&self, level: u32) -> Option<u64> {
        self.layout
            .mip(level)
            .map(|entry| u64::from(entry.stored_len))
    }
}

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

    fn try_load_streaming(
        &self,
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Option<ImageAsset>, AssetLoadError> {
        #[cfg(feature = "cooked-portable")]
        {
            let reference = context.reference();
            let Some(snapshot) =
                context.resolve_product_snapshot(reference, Some(NpakEntryKind::Image))?
            else {
                return Ok(None);
            };
            if snapshot.mode() != RuntimeAssetMode::Cooked {
                return Ok(None);
            }
            let product_len = snapshot.byte_len();
            if product_len < NIMG_HEADER_BYTES as u64 {
                return Ok(None);
            }
            let prefix_len = (NIMG_MAX_PREFIX_BYTES as u64).min(product_len) as usize;
            let Some(prefix) = snapshot
                .read_range(0, prefix_len)
                .map_err(|source| read_range_error(reference, source))?
            else {
                return Ok(None);
            };
            let layout =
                CookedImageLayout::inspect_prefix(&prefix, product_len).map_err(|error| {
                    AssetLoadError::Decode {
                        reference,
                        source: Box::new(ImageAssetLoaderError::Cooked(error)),
                    }
                })?;
            let tail_base_mip = layout.tail_base_mip(STREAMABLE_TAIL_MAX_EXTENT);
            if layout.mip_level_count() <= 1 || tail_base_mip == 0 {
                return Ok(None);
            }
            let first_range = layout
                .mip_file_range(tail_base_mip)
                .expect("validated tail_base_mip");
            let last_range = layout
                .mip_file_range(layout.mip_level_count() - 1)
                .expect("validated last mip");
            let tail_encoded_len = usize::try_from(
                last_range.end.saturating_sub(first_range.start),
            )
            .map_err(|_| AssetLoadError::Decode {
                reference,
                source: Box::new(ImageAssetLoaderError::Cooked(
                    super::CookedImageError::InvalidHeader("tail mip range overflow"),
                )),
            })?;
            let Some(tail_encoded) = snapshot
                .read_range(first_range.start, tail_encoded_len)
                .map_err(|source| read_range_error(reference, source))?
            else {
                return Ok(None);
            };
            let mut tail_pixels = Vec::new();
            for level in tail_base_mip..layout.mip_level_count() {
                let range = layout.mip_file_range(level).expect("validated mip level");
                let rel_start = (range.start - first_range.start) as usize;
                let rel_end = (range.end - first_range.start) as usize;
                let decoded = layout
                    .decode_mip_slice(level, &tail_encoded[rel_start..rel_end])
                    .map_err(|error| AssetLoadError::Decode {
                        reference,
                        source: Box::new(ImageAssetLoaderError::Cooked(error)),
                    })?;
                tail_pixels.extend_from_slice(&decoded);
            }
            let mut source_identity = [0u8; 40];
            source_identity[..32].copy_from_slice(&reference.to_bytes());
            source_identity[32..40].copy_from_slice(&snapshot.source_revision().to_le_bytes());
            let stable_id = ImageContentHash::for_streamable(
                layout.extent(),
                layout.format(),
                layout.color_space(),
                layout.flags(),
                layout.mip_level_count(),
                layout.directory_digest(),
                &source_identity,
            );
            let descriptor = StreamableImageDescriptor::new(
                layout.extent(),
                layout.format(),
                layout.color_space(),
                layout.flags(),
                layout.mip_level_count(),
                tail_base_mip,
                stable_id,
                tail_pixels,
                Arc::new(NpakMipProvider { snapshot, layout }),
            )
            .map_err(|error| AssetLoadError::Decode {
                reference,
                source: Box::new(ImageAssetLoaderError::Create(error)),
            })?;
            Ok(Some(ImageAsset::from_streamable(descriptor)))
        }
        #[cfg(not(feature = "cooked-portable"))]
        {
            let _ = context;
            Ok(None)
        }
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

#[cfg(feature = "cooked-portable")]
fn read_range_error(reference: crate::AssetProductRef, source: io::Error) -> AssetLoadError {
    if source.kind() == io::ErrorKind::NotFound {
        AssetLoadError::NotFound { reference }
    } else if reference.is_primary() {
        AssetLoadError::Read {
            id: reference.source_id(),
            source,
        }
    } else {
        AssetLoadError::ReadProduct { reference, source }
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
    #[cfg(feature = "cooked-portable")]
    #[error(transparent)]
    Create(#[from] ImageAssetCreateError),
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
