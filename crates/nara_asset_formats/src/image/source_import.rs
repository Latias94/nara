use serde::Deserialize;

use crate::{AssetMeta, IMAGE_IMPORTER};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageContainerCompression,
    ImageDecodeError, ImageFlags, ImageFormat, ImageMipFilter, TextureProfile,
    selection::{ImageUsage, select_format},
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
    /// Choose by target, using desktop BC when the target has no preference.
    Auto,
}

/// Source settings for raster images (PNG, JPEG, WebP). `()` selects the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageImportSettings {
    pub srgb: bool,
    /// Sampling preference for authoring. Materials choose their sampler at draw time.
    pub filter: ImageImportFilter,
    /// Generate a mip chain with color averaging or normal renormalization.
    pub mipmaps: bool,
    pub compression: ImageImportCompression,
    /// Inclusive passing alpha code (1..=254) for coverage-preserving mips.
    pub alpha_cutoff: Option<u8>,
    /// Number of straight RGB rings to fill independently on each mip.
    pub alpha_edge_dilation: Option<u8>,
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
            alpha_cutoff: None,
            alpha_edge_dilation: None,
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
        settings.validate()?;
        Ok(settings)
    }

    /// A target profile or Auto alone cannot opt a mask into lossy storage.
    pub fn allows_cutout_compression(self) -> bool {
        self.alpha_cutoff.is_some()
            && matches!(
                self.compression,
                ImageImportCompression::Bc7
                    | ImageImportCompression::Astc4x4
                    | ImageImportCompression::Etc2Rgba8
            )
    }

    fn validate(self) -> Result<(), ImageImportError> {
        if let Some(code) = self.alpha_cutoff {
            if !(1..=254).contains(&code) {
                return Err(ImageImportError::InvalidAlphaCutoff(code));
            }
            if !self.mipmaps {
                return Err(ImageImportError::CutoffRequiresMips);
            }
            if matches!(
                self.compression,
                ImageImportCompression::Bc4
                    | ImageImportCompression::Bc5
                    | ImageImportCompression::Etc2Rgb8
            ) {
                return Err(ImageImportError::CutoutLosesAlpha(self.compression));
            }
        }
        if self.premultiplied_alpha && self.alpha_edge_dilation.is_some() {
            return Err(ImageAssetCreateError::PremultipliedDilation.into());
        }
        if self.premultiplied_alpha && self.compression == ImageImportCompression::Bc4 {
            return Err(ImageImportError::PremultipliedBc4);
        }
        if self.srgb && self.normal_map {
            return Err(ImageImportError::SrgbNormalMap);
        }
        Ok(())
    }

    #[must_use]
    pub const fn color_space(self) -> ImageColorSpace {
        if self.srgb {
            ImageColorSpace::Srgb
        } else {
            ImageColorSpace::Linear
        }
    }

    fn pixel_format(self, image: &ImageAsset, profile: TextureProfile) -> ImageFormat {
        if profile != TextureProfile::Default {
            let usage = if self.compression == ImageImportCompression::Bc4
                && !self.normal_map
                && !self.srgb
            {
                ImageUsage::Occlusion
            } else {
                ImageUsage::Standard
            };
            return select_format(profile, image, usage);
        }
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
                select_format(TextureProfile::Bc, image, ImageUsage::Standard)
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
    #[error("alpha_cutoff must be in 1..=254, got {0}")]
    InvalidAlphaCutoff(u8),
    #[error("alpha_cutoff requires mipmaps: true")]
    CutoffRequiresMips,
    #[error("{0:?} discards alpha and cannot encode a cutout")]
    CutoutLosesAlpha(ImageImportCompression),
    #[error("normal map import requires srgb: false")]
    SrgbNormalMap,
    #[error("Bc4 discards alpha and cannot encode premultiplied alpha")]
    PremultipliedBc4,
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

/// Interprets a raster image using its `nara.image` sidecar, shared by authoring and Cook.
pub fn decode_image_source(bytes: &[u8], meta: &AssetMeta) -> Result<ImageAsset, ImageImportError> {
    decode_image_with_settings(bytes, ImageImportSettings::from_meta(meta)?)
}

/// Decodes a static raster image (PNG, and JPEG/WebP when `image-import-raster` is enabled)
/// using explicit import settings.
pub fn decode_image_with_settings(
    bytes: &[u8],
    settings: ImageImportSettings,
) -> Result<ImageAsset, ImageImportError> {
    decode_image_for_profile(bytes, settings, TextureProfile::Default)
}

/// Resolves target storage after mip generation and before block compression.
pub fn decode_image_for_profile(
    bytes: &[u8],
    settings: ImageImportSettings,
    profile: TextureProfile,
) -> Result<ImageAsset, ImageImportError> {
    decode_image_with_coverage(bytes, settings, profile, None)
}

/// Use the material's inclusive passing code when generating external mask mips.
pub fn decode_image_with_coverage(
    bytes: &[u8],
    settings: ImageImportSettings,
    profile: TextureProfile,
    alpha_cutoff: Option<u8>,
) -> Result<ImageAsset, ImageImportError> {
    settings.validate()?;
    let alpha_cutoff = settings.alpha_cutoff.or(alpha_cutoff);
    let mut image =
        ImageAsset::from_encoded(bytes, settings.color_space())?.with_flags(settings.flags());
    if settings.mipmaps {
        if let Some(code) = alpha_cutoff {
            image = image.generate_mips(ImageMipFilter::AlphaCoverage {
                cutoff: f32::from(code) / 255.0,
            })?;
        } else if settings.normal_map {
            image = image.generate_mips(ImageMipFilter::Normal)?;
        } else if !settings.premultiplied_alpha && settings.alpha_edge_dilation.is_some() {
            // Keep transparent RGB from darkening straight-alpha mip levels before dilation.
            image = image.generate_rgba8_mips(super::mipmap::Rgba8Filter::AlphaWeightedColor)?;
        } else {
            image = image.generate_mips(ImageMipFilter::Color)?;
        }
    }
    if let Some(radius) = settings.alpha_edge_dilation {
        image = image.dilate_transparent_rgb(radius)?;
    }
    let format = if alpha_cutoff.is_some() && !settings.allows_cutout_compression() {
        ImageFormat::Rgba8
    } else {
        settings.pixel_format(&image, profile)
    };
    if format != ImageFormat::Rgba8 {
        #[cfg(feature = "mip-bake")]
        {
            if let Some(cutoff) = alpha_cutoff {
                // A target override may choose BC5 for reconstructible normal maps.
                if !matches!(
                    format,
                    ImageFormat::Bc7
                        | ImageFormat::Astc4x4Unorm
                        | ImageFormat::Astc4x4UnormSrgb
                        | ImageFormat::Etc2Rgba8Unorm
                        | ImageFormat::Etc2Rgba8UnormSrgb
                ) {
                    return Ok(image);
                }
                let encoded = image.clone().compress(format)?;
                if coverage_within_tolerance(&image, &encoded, cutoff)? {
                    return Ok(encoded);
                }
                // Retain the entire pre-encode chain, including scaled alpha and dilated RGB.
                return Ok(image);
            }
            image = image.compress(format)?;
        }
        #[cfg(not(feature = "mip-bake"))]
        return Err(ImageImportError::CompressionUnavailable(format));
    }
    Ok(image)
}

/// Allow at most one percent of per-texel binary mask disagreement (XOR) on every level.
/// Integer comparison requires zero flipped texels below 100 texels, including the 1x1 tail,
/// and evaluates ASTC alpha at hardware UNORM16 precision (`a16 >= cutoff * 257`).
#[cfg(feature = "mip-bake")]
fn coverage_within_tolerance(
    source: &ImageAsset,
    encoded: &ImageAsset,
    cutoff: u8,
) -> Result<bool, ImageAssetCreateError> {
    let cutoff16 = u16::from(cutoff) * 257;
    for (original, compressed) in source.mips().zip(encoded.mips()) {
        let decoded_alpha =
            super::mobile::decode_block_compressed_alpha_unorm16(encoded.format(), compressed)?;
        let mismatched = original
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .zip(decoded_alpha)
            .filter(|(src, dec_a16)| (src[3] >= cutoff) != (*dec_a16 >= cutoff16))
            .count() as u64;
        if mismatched * 100 > original.extent.pixel_count() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Interprets a raster image using its `nara.image` sidecar, shared by authoring and Cook.
pub fn decode_png_source(bytes: &[u8], meta: &AssetMeta) -> Result<ImageAsset, ImageImportError> {
    decode_image_source(bytes, meta)
}

pub fn decode_png_with_settings(
    bytes: &[u8],
    settings: ImageImportSettings,
) -> Result<ImageAsset, ImageImportError> {
    decode_image_with_settings(bytes, settings)
}
