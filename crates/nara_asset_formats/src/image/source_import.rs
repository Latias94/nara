use serde::Deserialize;

use crate::{AssetMeta, IMAGE_IMPORTER};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageDecodeError, ImageExtent, ImageFlags,
    ImageFormat, ImageMipFilter,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ImageImportFilter {
    #[default]
    Nearest,
    Linear,
}

/// Pixel format to bake from source PNG data.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ImageImportCompression {
    #[default]
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    /// Encode RGB only, discarding alpha.
    Etc2Rgb8,
    Etc2Rgba8,
    Astc4x4,
    /// Choose BC5 for normals or BC7 for color when both base dimensions are block-aligned.
    Auto,
}

/// Storage compression inside the cooked image, applied independently to each mip.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ImageContainerCompression {
    #[default]
    Auto,
    None,
    Lz4,
    Zstd,
}

#[cfg(feature = "cooked-portable")]
impl From<ImageContainerCompression> for super::NimgCompression {
    fn from(value: ImageContainerCompression) -> Self {
        match value {
            ImageContainerCompression::Auto => Self::Auto,
            ImageContainerCompression::None => Self::Raw,
            ImageContainerCompression::Lz4 => Self::Lz4,
            ImageContainerCompression::Zstd => Self::Zstd,
        }
    }
}

/// Source settings for PNG images. `()` selects the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageImportSettings {
    pub srgb: bool,
    /// Sampling preference for authoring. Materials choose their sampler at draw time.
    pub filter: ImageImportFilter,
    /// Generate a mip chain with color averaging or normal renormalization.
    pub mipmaps: bool,
    pub compression: ImageImportCompression,
    /// Treat RGB as normal vectors. Requires `srgb: false`.
    pub normal_map: bool,
    /// Indicates that the source's RGB channels are already premultiplied by alpha.
    pub premultiplied_alpha: bool,
    pub container_compression: ImageContainerCompression,
}

impl Default for ImageImportSettings {
    fn default() -> Self {
        Self {
            srgb: true,
            filter: ImageImportFilter::Nearest,
            mipmaps: false,
            compression: ImageImportCompression::Rgba8,
            normal_map: false,
            premultiplied_alpha: false,
            container_compression: ImageContainerCompression::Auto,
        }
    }
}

impl ImageImportSettings {
    pub fn from_meta(meta: &AssetMeta) -> Result<Self, ImageImportError> {
        if meta.importer() != IMAGE_IMPORTER {
            return Err(ImageImportError::WrongImporter(meta.importer().to_owned()));
        }
        if meta.settings::<()>().is_ok() {
            return Ok(Self::default());
        }
        let settings = meta.settings::<Self>()?;
        if settings.srgb && settings.normal_map {
            return Err(ImageImportError::SrgbNormalMap);
        }
        Ok(settings)
    }

    #[must_use]
    pub const fn color_space(self) -> ImageColorSpace {
        if self.srgb {
            ImageColorSpace::Srgb
        } else {
            ImageColorSpace::Linear
        }
    }

    fn pixel_format(self, extent: ImageExtent) -> ImageFormat {
        match self.compression {
            ImageImportCompression::Rgba8 => ImageFormat::Rgba8,
            ImageImportCompression::Bc4 => ImageFormat::Bc4,
            ImageImportCompression::Bc5 => ImageFormat::Bc5,
            ImageImportCompression::Bc7 => ImageFormat::Bc7,
            ImageImportCompression::Etc2Rgb8 if self.srgb => ImageFormat::Etc2Rgb8UnormSrgb,
            ImageImportCompression::Etc2Rgb8 => ImageFormat::Etc2Rgb8Unorm,
            ImageImportCompression::Etc2Rgba8 if self.srgb => ImageFormat::Etc2Rgba8UnormSrgb,
            ImageImportCompression::Etc2Rgba8 => ImageFormat::Etc2Rgba8Unorm,
            ImageImportCompression::Astc4x4 if self.srgb => ImageFormat::Astc4x4UnormSrgb,
            ImageImportCompression::Astc4x4 => ImageFormat::Astc4x4Unorm,
            ImageImportCompression::Auto => {
                if !extent.width.is_multiple_of(4) || !extent.height.is_multiple_of(4) {
                    ImageFormat::Rgba8
                } else if self.normal_map {
                    ImageFormat::Bc5
                } else {
                    ImageFormat::Bc7
                }
            }
        }
    }

    fn flags(self) -> ImageFlags {
        let mut flags = ImageFlags::empty();
        if self.normal_map {
            flags = flags | ImageFlags::NORMAL_MAP;
        }
        if self.premultiplied_alpha {
            flags = flags | ImageFlags::PREMULTIPLIED_ALPHA;
        }
        flags
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImageImportError {
    #[error("PNG import requires importer '{IMAGE_IMPORTER}', got '{0}'")]
    WrongImporter(String),
    #[error("invalid image import settings: {0}")]
    Settings(#[from] ron::error::SpannedError),
    #[error("normal map import requires srgb: false")]
    SrgbNormalMap,
    #[cfg(not(feature = "mip-bake"))]
    #[error("PNG import to {0:?} requires the 'mip-bake' feature")]
    CompressionUnavailable(ImageFormat),
    #[error(transparent)]
    Mipmaps(#[from] ImageAssetCreateError),
    #[error(transparent)]
    Decode(#[from] ImageDecodeError),
    #[cfg(feature = "cooked-portable")]
    #[error(transparent)]
    Encode(#[from] super::CookedImageError),
}

/// Interprets a PNG using its `nara.image` sidecar, shared by authoring and Cook.
pub fn decode_png_source(bytes: &[u8], meta: &AssetMeta) -> Result<ImageAsset, ImageImportError> {
    decode_png_with_settings(bytes, ImageImportSettings::from_meta(meta)?)
}

pub fn decode_png_with_settings(
    bytes: &[u8],
    settings: ImageImportSettings,
) -> Result<ImageAsset, ImageImportError> {
    let mut image = ImageAsset::from_png(bytes, settings.color_space())?;
    let format = settings.pixel_format(image.extent());
    if settings.mipmaps {
        let filter = if settings.normal_map {
            ImageMipFilter::Normal
        } else {
            ImageMipFilter::Color
        };
        image = image.generate_mips(filter)?;
    }
    if format != ImageFormat::Rgba8 {
        #[cfg(feature = "mip-bake")]
        {
            image = image.compress(format)?;
        }
        #[cfg(not(feature = "mip-bake"))]
        return Err(ImageImportError::CompressionUnavailable(format));
    }
    Ok(image.with_flags(settings.flags()))
}
