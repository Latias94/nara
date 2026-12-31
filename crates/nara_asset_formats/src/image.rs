//! Immutable CPU image values, typed storage, and format-specific codecs.

use std::{fmt, sync::Arc};

mod bc;
#[cfg(feature = "cooked-portable")]
mod cooked;
#[cfg(any(feature = "image-import", feature = "heightfield-import"))]
mod decode;
#[cfg(any(feature = "authoring", feature = "hdr-import"))]
mod hdr;
#[cfg(any(feature = "image-import", feature = "mip-bake"))]
mod mipmap;
mod mobile;
pub mod selection;
pub use nara_asset_core::texture::*;
#[cfg(all(feature = "authoring", feature = "image-import"))]
mod source_import;

#[cfg(feature = "hdr-import")]
pub use hdr::{HdrDecodeError, MAX_HDR_RADIANCE, encode_rgb32f_hdr, encode_rgba32f_exr};
#[cfg(feature = "authoring")]
pub use hdr::{HdrImageImportError, HdrImageImportSettings};
#[cfg(all(feature = "authoring", feature = "hdr-import"))]
pub use hdr::{decode_hdr_source, decode_hdr_with_settings};
pub use mobile::{
    decode_block_compressed_to_rgba8, decode_mobile_block_rgba8, encode_mobile_block_rgba8,
    encode_rgba8_to_mobile_mip,
};
#[cfg(all(feature = "authoring", feature = "image-import"))]
pub use source_import::{
    ImageImportCompression, ImageImportError, ImageImportFilter, ImageImportSettings,
    decode_image_for_profile, decode_image_source, decode_image_with_coverage,
    decode_image_with_settings, decode_png_source, decode_png_with_settings,
};

#[cfg(feature = "cooked-portable")]
pub use cooked::{
    CookedImageError, CookedImageHeader, CookedImageLayout, CookedImageMip, CookedImageMipEntry,
    NIMG_HEADER_BYTES, NIMG_MAX_PREFIX_BYTES, NIMG_MIP_ENTRY_BYTES, NimgCompression,
    NimgEncodeOptions, NimgPayloadCodec,
};
#[cfg(any(feature = "image-import", feature = "heightfield-import"))]
pub use decode::{ImageDecodeError, ImageEncodeError, encode_rgba8_png};
#[cfg(feature = "image-import")]
pub use decode::{decode_png_rgba_within_budget, inspect_png_dimensions};

/// Storage compression inside the cooked image, applied independently to each mip.
#[cfg(feature = "authoring")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum ImageContainerCompression {
    #[default]
    Auto,
    None,
    Lz4,
    Zstd,
}

#[cfg(all(feature = "authoring", feature = "cooked-portable"))]
impl From<ImageContainerCompression> for NimgCompression {
    fn from(value: ImageContainerCompression) -> Self {
        match value {
            ImageContainerCompression::Auto => Self::Auto,
            ImageContainerCompression::None => Self::Raw,
            ImageContainerCompression::Lz4 => Self::Lz4,
            ImageContainerCompression::Zstd => Self::Zstd,
        }
    }
}

pub const MAX_IMPORT_DIMENSION: u32 = 16_384;
pub const MAX_IMPORT_PIXELS: u64 = 16_777_216;
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_HDR_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FilterMode {
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum MipmapFilterMode {
    Nearest,
    Linear,
    BaseOnly,
}

impl MipmapFilterMode {
    pub(crate) const fn tag(self) -> u8 {
        match self {
            Self::Nearest => 0,
            Self::Linear => 1,
            Self::BaseOnly => 2,
        }
    }

    pub(crate) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Nearest),
            1 => Some(Self::Linear),
            2 => Some(Self::BaseOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum AddressMode {
    ClampToEdge,
    Repeat,
    MirrorRepeat,
}

/// A requested anisotropy limit from 1× (off) to 16×.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(into = "u8", try_from = "u8"))]
pub struct AnisotropyClamp(u8);

impl AnisotropyClamp {
    pub const OFF: Self = Self(1);
    pub const MAX: Self = Self(16);

    /// Rejects values outside `1..=16`.
    pub const fn new(value: u8) -> Result<Self, InvalidAnisotropyClamp> {
        if value >= Self::OFF.0 && value <= Self::MAX.0 {
            Ok(Self(value))
        } else {
            Err(InvalidAnisotropyClamp(value))
        }
    }

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for AnisotropyClamp {
    fn default() -> Self {
        Self::OFF
    }
}

impl TryFrom<u8> for AnisotropyClamp {
    type Error = InvalidAnisotropyClamp;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<AnisotropyClamp> for u8 {
    fn from(clamp: AnisotropyClamp) -> Self {
        clamp.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("sampler anisotropy clamp must be in 1..=16, found {0}")]
pub struct InvalidAnisotropyClamp(u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SamplerDescriptor {
    pub min_filter: FilterMode,
    pub mag_filter: FilterMode,
    pub mipmap_filter: MipmapFilterMode,
    pub address_mode_u: AddressMode,
    pub address_mode_v: AddressMode,
    /// Requested anisotropy. It is used only when all three filters are linear.
    #[cfg_attr(feature = "serde", serde(default))]
    pub anisotropy_clamp: AnisotropyClamp,
}

impl SamplerDescriptor {
    pub const LINEAR_CLAMP: Self = Self {
        min_filter: FilterMode::Linear,
        mag_filter: FilterMode::Linear,
        mipmap_filter: MipmapFilterMode::Linear,
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        anisotropy_clamp: AnisotropyClamp::OFF,
    };

    pub const NEAREST_CLAMP: Self = Self {
        min_filter: FilterMode::Nearest,
        mag_filter: FilterMode::Nearest,
        mipmap_filter: MipmapFilterMode::Nearest,
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        anisotropy_clamp: AnisotropyClamp::OFF,
    };

    /// Returns the limit allowed by these filters without changing the authored descriptor.
    #[must_use]
    pub const fn effective_anisotropy_clamp(self) -> AnisotropyClamp {
        match (self.min_filter, self.mag_filter, self.mipmap_filter) {
            (FilterMode::Linear, FilterMode::Linear, MipmapFilterMode::Linear) => {
                self.anisotropy_clamp
            }
            _ => AnisotropyClamp::OFF,
        }
    }
}

impl Default for SamplerDescriptor {
    fn default() -> Self {
        Self::LINEAR_CLAMP
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ImageFormat {
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    Etc2Rgb8Unorm,
    Etc2Rgb8UnormSrgb,
    Etc2Rgba8Unorm,
    Etc2Rgba8UnormSrgb,
    Astc4x4Unorm,
    Astc4x4UnormSrgb,
    Astc6x6Unorm,
    Astc6x6UnormSrgb,
    Astc8x8Unorm,
    Astc8x8UnormSrgb,
    Rgba16Float,
}

impl ImageFormat {
    /// Returns true for pixel formats stored directly without block compression.
    #[must_use]
    pub const fn is_uncompressed(self) -> bool {
        matches!(self, Self::Rgba8 | Self::Rgba16Float)
    }

    /// Returns true for linear floating-point HDR pixel formats.
    #[must_use]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Rgba16Float)
    }

    #[must_use]
    pub const fn block_width(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Rgba16Float => 1,
            Self::Astc6x6Unorm | Self::Astc6x6UnormSrgb => 6,
            Self::Astc8x8Unorm | Self::Astc8x8UnormSrgb => 8,
            _ => 4,
        }
    }

    #[must_use]
    pub const fn bytes_per_block(self) -> u32 {
        match self {
            Self::Rgba8 => 4,
            Self::Rgba16Float | Self::Bc4 | Self::Etc2Rgb8Unorm | Self::Etc2Rgb8UnormSrgb => 8,
            _ => 16,
        }
    }

    /// Mobile formats encode the sampling transfer function in their format tag.
    pub const fn mobile_color_space(self) -> Option<ImageColorSpace> {
        match self {
            Self::Rgba8 | Self::Rgba16Float | Self::Bc4 | Self::Bc5 | Self::Bc7 => None,
            Self::Etc2Rgb8UnormSrgb
            | Self::Etc2Rgba8UnormSrgb
            | Self::Astc4x4UnormSrgb
            | Self::Astc6x6UnormSrgb
            | Self::Astc8x8UnormSrgb => Some(ImageColorSpace::Srgb),
            _ => Some(ImageColorSpace::Linear),
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Rgba8 => 1,
            Self::Bc4 => 2,
            Self::Bc5 => 3,
            Self::Bc7 => 4,
            Self::Etc2Rgb8Unorm => 5,
            Self::Etc2Rgb8UnormSrgb => 6,
            Self::Etc2Rgba8Unorm => 7,
            Self::Etc2Rgba8UnormSrgb => 8,
            Self::Astc4x4Unorm => 9,
            Self::Astc4x4UnormSrgb => 10,
            Self::Astc6x6Unorm => 11,
            Self::Astc6x6UnormSrgb => 12,
            Self::Astc8x8Unorm => 13,
            Self::Astc8x8UnormSrgb => 14,
            Self::Rgba16Float => 15,
        }
    }
}

/// Converts an IEEE-754 binary16 bit pattern to `f32`.
#[must_use]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);
    match exp {
        0 => {
            if mant == 0 {
                f32::from_bits(sign)
            } else {
                // Exact in binary32: mant is a 10-bit integer scaled by 2^-24.
                let value = (mant as f32) * f32::from_bits(0x3380_0000);
                f32::from_bits(sign | value.to_bits())
            }
        }
        31 => f32::from_bits(sign | 0x7F80_0000 | (mant << 13)),
        _ => f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13)),
    }
}

/// Converts an `f32` to IEEE-754 binary16 using round-to-nearest-even.
#[must_use]
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs = bits & 0x7FFF_FFFF;
    if abs >= 0x7F80_0000 {
        return if abs == 0x7F80_0000 {
            sign | 0x7C00
        } else {
            sign | 0x7E00 | (((abs >> 13) as u16) & 0x03FF)
        };
    }
    // Round-to-nearest-even overflow threshold for binary16 (65520.0).
    if abs >= 0x477F_F000 {
        return sign | 0x7C00;
    }
    if abs < 0x3880_0000 {
        if abs < 0x3300_0000 {
            return sign;
        }
        let exp = (abs >> 23) as i32 - 127;
        let sig = (abs & 0x007F_FFFF) | 0x0080_0000;
        let shift = (-14 - exp) as u32 + 13;
        let half = 1u32 << (shift - 1);
        let rem = sig & ((1u32 << shift) - 1);
        let mut q = sig >> shift;
        if rem > half || (rem == half && (q & 1) != 0) {
            q += 1;
        }
        return sign | (q as u16);
    }
    let exp = ((abs >> 23) - 112) as u16;
    let mant = abs & 0x007F_FFFF;
    let rem = mant & 0x1FFF;
    let mut q = mant >> 13;
    if rem > 0x1000 || (rem == 0x1000 && (q & 1) != 0) {
        q += 1;
    }
    sign | ((exp << 10) + q as u16)
}

/// Validates packed little-endian RGBA16F pixels:
/// RGB lanes must be finite and in `0.0..=65504.0`; alpha must be finite and in `0.0..=1.0`.
pub(crate) fn validate_hdr_pixels(pixels: &[u8]) -> Result<(), ImageAssetCreateError> {
    if !pixels.len().is_multiple_of(8) {
        return Err(ImageAssetCreateError::InvalidHdrPixel);
    }
    let (chunks, _) = pixels.as_chunks::<8>();
    for pixel in chunks {
        let r = u16::from_le_bytes([pixel[0], pixel[1]]);
        let g = u16::from_le_bytes([pixel[2], pixel[3]]);
        let b = u16::from_le_bytes([pixel[4], pixel[5]]);
        let a = u16::from_le_bytes([pixel[6], pixel[7]]);
        for lane in [r, g, b] {
            let finite = (lane & 0x7C00) != 0x7C00;
            let non_negative = (lane & 0x8000) == 0 || (lane & 0x7FFF) == 0;
            if !finite || !non_negative {
                return Err(ImageAssetCreateError::InvalidHdrPixel);
            }
        }
        // Binary16 1.0 is 0x3C00; positive binary16 encodings are order-preserving.
        if a != 0x8000 && a > 0x3C00 {
            return Err(ImageAssetCreateError::InvalidHdrPixel);
        }
    }
    Ok(())
}

pub(crate) fn validate_image_flags(
    format: ImageFormat,
    flags: ImageFlags,
) -> Result<(), ImageAssetCreateError> {
    if format.is_hdr() && flags != ImageFlags::empty() {
        return Err(ImageAssetCreateError::InvalidFlags { format, flags });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ImageColorSpace {
    Srgb,
    Linear,
}

impl ImageColorSpace {
    const fn tag(self) -> u8 {
        match self {
            Self::Srgb => 1,
            Self::Linear => 2,
        }
    }
}

/// Semantic flags carried with the pixels through baking, storage, and reload.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageFlags(u16);

impl ImageFlags {
    pub const NORMAL_MAP: Self = Self(1);
    pub const PREMULTIPLIED_ALPHA: Self = Self(2);

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn from_bits(bits: u16) -> Option<Self> {
        let known = Self::NORMAL_MAP.0 | Self::PREMULTIPLIED_ALPHA.0;
        if bits & !known == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl std::ops::BitOr for ImageFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Selects what the mip filter averages across source texels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageMipFilter {
    Color,
    Normal,
    AlphaCoverage { cutoff: f32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ImageExtent {
    pub width: u32,
    pub height: u32,
}

impl ImageExtent {
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    #[must_use]
    pub const fn pixel_count(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    #[must_use]
    pub fn mip_level_count(self) -> u32 {
        if self.width == 0 || self.height == 0 {
            return 0;
        }
        u32::BITS - self.width.max(self.height).leading_zeros()
    }

    #[must_use]
    pub fn mip_extent(self, level: u32) -> Option<Self> {
        (level < self.mip_level_count())
            .then(|| Self::new((self.width >> level).max(1), (self.height >> level).max(1)))
    }
}

/// A hash of the image descriptor and its pixels, for renderer caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageContentHash([u8; 32]);

impl ImageContentHash {
    #[must_use]
    pub const fn as_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Computes a stable identity for a streamable image from its full NIMG header/directory
    /// metadata and source product identity (never colliding across identical low-res tails and
    /// never changing when mips promote or demote).
    #[must_use]
    pub fn for_streamable(
        extent: ImageExtent,
        format: ImageFormat,
        color: ImageColorSpace,
        flags: ImageFlags,
        mip_level_count: u32,
        directory_digest: [u8; 32],
        source_identity: &[u8],
    ) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.image.streamable.v1\0");
        hasher.update(&extent.width.to_le_bytes());
        hasher.update(&extent.height.to_le_bytes());
        hasher.update(&[format.tag(), color.tag()]);
        hasher.update(&flags.bits().to_le_bytes());
        hasher.update(&mip_level_count.to_le_bytes());
        hasher.update(&directory_digest);
        hasher.update(&(source_identity.len() as u64).to_le_bytes());
        hasher.update(source_identity);
        Self(*hasher.finalize().as_bytes())
    }

    fn compute(
        extent: ImageExtent,
        format: ImageFormat,
        color: ImageColorSpace,
        flags: ImageFlags,
        mip_level_count: u32,
        pixels: &[u8],
    ) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nara.image.content.v1\0");
        hasher.update(&extent.width.to_le_bytes());
        hasher.update(&extent.height.to_le_bytes());
        hasher.update(&[format.tag(), color.tag()]);
        hasher.update(&flags.bits().to_le_bytes());
        hasher.update(&mip_level_count.to_le_bytes());
        hasher.update(pixels);
        Self(*hasher.finalize().as_bytes())
    }
}

/// Errors returned while decoding on-demand mip levels for a streamable [`ImageAsset`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImageMipLoadError {
    #[error("mip level {level} is out of range for image with {count} levels")]
    OutOfRange { level: u32, count: u32 },
    #[error("mip I/O error: {0}")]
    Io(#[source] std::io::Error),
    #[error("mip {level} decode error: {message}")]
    Decode { level: u32, message: String },
    #[error("mip {level} decoded to {actual} bytes, expected {expected}")]
    LengthMismatch {
        level: u32,
        actual: usize,
        expected: usize,
    },
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
}

/// On-demand provider supplying decoded bytes for non-resident high-resolution mip levels.
pub trait ImageMipProvider: Send + Sync + 'static {
    /// Decodes and returns tightly packed bytes for mip `level` in the image's [`ImageFormat`].
    fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError>;

    /// Optional compressed/stored byte size of `level` in the backing archive for budget estimates.
    fn stored_mip_bytes(&self, _level: u32) -> Option<u64> {
        None
    }
}

/// Describes how a GPU texture's physical base mip and format should be created for a target
/// `requested_base_mip`, handling block-compressed alignment (`BC4/5/7`, `ETC2`, `ASTC 6x6`),
/// narrow `1x1`/`2x2` tails, and NPOT extents cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MipBasePlan {
    /// Upload natively starting at `base_mip` with `physical_extent` (block-aligned if needed).
    NativeBase {
        base_mip: u32,
        physical_extent: ImageExtent,
    },
    /// Cannot sub-chain natively at the requested mip; keep full resolution (`base_mip = 0`) pinned.
    PinnedFullRes,
    /// Expand block-compressed data to `Rgba8` starting at `base_mip`.
    ExpandToRgba8 { base_mip: u32 },
}

/// Plans a WebGPU-valid base mip and physical texture extent for `(extent, format, mip_level_count)`.
#[must_use]
pub fn plan_mip_base(
    extent: ImageExtent,
    format: ImageFormat,
    mip_level_count: u32,
    requested_base_mip: u32,
    supports_native_format: bool,
) -> MipBasePlan {
    if mip_level_count == 0 || extent.width == 0 || extent.height == 0 {
        return MipBasePlan::PinnedFullRes;
    }
    let max_level = mip_level_count - 1;
    let clamped = requested_base_mip.min(max_level);
    if format.is_uncompressed() {
        let physical_extent = extent.mip_extent(clamped).unwrap_or(extent);
        return MipBasePlan::NativeBase {
            base_mip: clamped,
            physical_extent,
        };
    }
    if !supports_native_format {
        return MipBasePlan::ExpandToRgba8 { base_mip: clamped };
    }
    let bw = format.block_width();
    // WebGPU requires compressed 2D texture base dimensions to be multiples of `block_width`.
    // Walk finer from `clamped` toward `0` to find the coarsest block-aligned mip level.
    let mut candidate = clamped;
    loop {
        if let Some(mip_ext) = extent.mip_extent(candidate)
            && mip_ext.width.is_multiple_of(bw)
            && mip_ext.height.is_multiple_of(bw)
        {
            return MipBasePlan::NativeBase {
                base_mip: candidate,
                physical_extent: mip_ext,
            };
        }
        if candidate == 0 {
            break;
        }
        candidate -= 1;
    }
    // Even mip 0 is not a multiple of `bw` (e.g., NPOT ASTC 6x6); expand to RGBA8 so the
    // texture stays valid on WebGPU and remains freely streamable across all mip levels.
    MipBasePlan::ExpandToRgba8 { base_mip: clamped }
}

/// Metadata, always-resident cold tail bytes, and on-demand mip provider for a streamable image.
pub struct StreamableImageDescriptor {
    extent: ImageExtent,
    format: ImageFormat,
    color_space: ImageColorSpace,
    flags: ImageFlags,
    initial_flags: ImageFlags,
    mip_level_count: u32,
    tail_base_mip: u32,
    base_stable_id: ImageContentHash,
    stable_id: ImageContentHash,
    tail_pixels: ImagePixels,
    provider: Arc<dyn ImageMipProvider>,
}

impl StreamableImageDescriptor {
    /// Constructs and validates a tail-first streamable image descriptor.
    ///
    /// `tail_pixels` must hold tightly packed bytes for mip levels `tail_base_mip..mip_level_count`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        extent: ImageExtent,
        format: ImageFormat,
        color_space: ImageColorSpace,
        flags: ImageFlags,
        mip_level_count: u32,
        tail_base_mip: u32,
        stable_id: ImageContentHash,
        tail_pixels: Vec<u8>,
        provider: Arc<dyn ImageMipProvider>,
    ) -> Result<Self, ImageAssetCreateError> {
        let _full_len = payload_byte_len(extent, format, color_space, mip_level_count)?;
        validate_image_flags(format, flags)?;
        if tail_base_mip >= mip_level_count {
            return Err(ImageAssetCreateError::InvalidMipCount {
                extent,
                count: tail_base_mip + 1,
            });
        }
        let mut expected_tail_len = 0usize;
        let mut tail_base_len = 0usize;
        for level in tail_base_mip..mip_level_count {
            let mip_ext = extent.mip_extent(level).expect("validated mip count");
            let len = mip_byte_len(mip_ext, format)?;
            if level == tail_base_mip {
                tail_base_len = len;
            }
            expected_tail_len = expected_tail_len
                .checked_add(len)
                .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })?;
        }
        if tail_pixels.len() != expected_tail_len {
            return Err(ImageAssetCreateError::PixelLengthMismatch {
                extent: extent.mip_extent(tail_base_mip).unwrap_or(extent),
                expected: expected_tail_len,
                actual: tail_pixels.len(),
            });
        }
        if format.is_hdr() {
            validate_hdr_pixels(&tail_pixels)?;
        }
        Ok(Self {
            extent,
            format,
            color_space,
            flags,
            initial_flags: flags,
            mip_level_count,
            tail_base_mip,
            base_stable_id: stable_id,
            stable_id,
            tail_pixels: ImagePixels {
                packed: Arc::new(tail_pixels),
                base_len: tail_base_len,
            },
            provider,
        })
    }

    #[must_use]
    pub const fn extent(&self) -> ImageExtent {
        self.extent
    }

    #[must_use]
    pub const fn format(&self) -> ImageFormat {
        self.format
    }

    #[must_use]
    pub const fn color_space(&self) -> ImageColorSpace {
        self.color_space
    }

    #[must_use]
    pub const fn flags(&self) -> ImageFlags {
        self.flags
    }

    #[must_use]
    pub const fn mip_level_count(&self) -> u32 {
        self.mip_level_count
    }

    #[must_use]
    pub const fn tail_base_mip(&self) -> u32 {
        self.tail_base_mip
    }

    #[must_use]
    pub const fn stable_id(&self) -> ImageContentHash {
        self.stable_id
    }

    #[must_use]
    pub fn tail_pixels(&self) -> &ImagePixels {
        &self.tail_pixels
    }

    #[must_use]
    pub fn tail_packed_bytes(&self) -> &[u8] {
        self.tail_pixels.packed.as_slice()
    }

    #[must_use]
    pub fn provider(&self) -> &Arc<dyn ImageMipProvider> {
        &self.provider
    }

    /// Returns tightly packed bytes for `level` (zero-I/O copy from resident tail when
    /// `level >= tail_base_mip`, otherwise decodes on demand via `provider`).
    pub fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
        if level >= self.mip_level_count {
            return Err(ImageMipLoadError::OutOfRange {
                level,
                count: self.mip_level_count,
            });
        }
        if level >= self.tail_base_mip {
            let mut offset = 0usize;
            for l in self.tail_base_mip..level {
                let ext = self.extent.mip_extent(l).expect("validated mip count");
                offset += mip_byte_len(ext, self.format)?;
            }
            let ext = self.extent.mip_extent(level).expect("validated mip count");
            let len = mip_byte_len(ext, self.format)?;
            return Ok(self.tail_pixels.packed[offset..offset + len].to_vec());
        }
        let ext = self.extent.mip_extent(level).expect("validated mip count");
        let expected = mip_byte_len(ext, self.format)?;
        let bytes = self.provider.load_mip(level)?;
        if bytes.len() != expected {
            return Err(ImageMipLoadError::LengthMismatch {
                level,
                actual: bytes.len(),
                expected,
            });
        }
        if self.format.is_hdr() {
            validate_hdr_pixels(&bytes)?;
        }
        Ok(bytes)
    }
}

impl fmt::Debug for StreamableImageDescriptor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamableImageDescriptor")
            .field("extent", &self.extent)
            .field("format", &self.format)
            .field("color_space", &self.color_space)
            .field("flags", &self.flags)
            .field("mip_level_count", &self.mip_level_count)
            .field("tail_base_mip", &self.tail_base_mip)
            .field("stable_id", &self.stable_id)
            .field("tail_bytes", &self.tail_pixels.packed.len())
            .finish()
    }
}

impl PartialEq for StreamableImageDescriptor {
    fn eq(&self, other: &Self) -> bool {
        self.extent == other.extent
            && self.format == other.format
            && self.color_space == other.color_space
            && self.flags == other.flags
            && self.mip_level_count == other.mip_level_count
            && self.tail_base_mip == other.tail_base_mip
            && self.stable_id == other.stable_id
            && self.tail_pixels == other.tail_pixels
    }
}

impl Eq for StreamableImageDescriptor {}

#[derive(Clone, PartialEq, Eq)]
enum ImageStorage {
    Resident(ImagePixels),
    Streamable(Arc<StreamableImageDescriptor>),
}

/// Shared immutable bytes for the base mip level.
#[derive(Clone, PartialEq, Eq)]
pub struct ImagePixels {
    packed: Arc<Vec<u8>>,
    base_len: usize,
}

impl ImagePixels {
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.packed[..self.base_len]
    }
}

/// A mip level's logical extent and tightly packed bytes in the parent image's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMip<'a> {
    pub extent: ImageExtent,
    pub bytes: &'a [u8],
}

#[derive(Clone, PartialEq, Eq)]
pub struct ImageAsset {
    extent: ImageExtent,
    format: ImageFormat,
    color_space: ImageColorSpace,
    flags: ImageFlags,
    mip_level_count: u32,
    content_hash: ImageContentHash,
    storage: ImageStorage,
}

impl ImageAsset {
    /// Takes ownership of the tightly packed base level of a procedural image.
    pub fn new(
        extent: ImageExtent,
        format: ImageFormat,
        color_space: ImageColorSpace,
        pixels: Vec<u8>,
    ) -> Result<Self, ImageAssetCreateError> {
        Self::with_mips(extent, format, color_space, 1, pixels)
    }

    /// Takes ownership of tightly packed mip levels in order from the base to the smallest.
    pub fn with_mips(
        extent: ImageExtent,
        format: ImageFormat,
        color_space: ImageColorSpace,
        mip_level_count: u32,
        pixels: Vec<u8>,
    ) -> Result<Self, ImageAssetCreateError> {
        Self::with_mips_and_flags(
            extent,
            format,
            color_space,
            ImageFlags::empty(),
            mip_level_count,
            pixels,
        )
    }

    /// Wraps a validated tail-first [`StreamableImageDescriptor`] without forcing full mip-0 CPU
    /// decode. Logical `extent()` and `mip_level_count()` reflect the full image while CPU RAM
    /// retains only `tail_base_mip..mip_level_count`.
    #[must_use]
    pub fn from_streamable(descriptor: StreamableImageDescriptor) -> Self {
        let extent = descriptor.extent;
        let format = descriptor.format;
        let color_space = descriptor.color_space;
        let flags = descriptor.flags;
        let mip_level_count = descriptor.mip_level_count;
        let content_hash = descriptor.stable_id;
        Self {
            extent,
            format,
            color_space,
            flags,
            mip_level_count,
            content_hash,
            storage: ImageStorage::Streamable(Arc::new(descriptor)),
        }
    }

    fn with_mips_and_flags(
        extent: ImageExtent,
        format: ImageFormat,
        color_space: ImageColorSpace,
        flags: ImageFlags,
        mip_level_count: u32,
        pixels: Vec<u8>,
    ) -> Result<Self, ImageAssetCreateError> {
        let expected = payload_byte_len(extent, format, color_space, mip_level_count)?;
        validate_image_flags(format, flags)?;
        if pixels.len() != expected {
            return Err(ImageAssetCreateError::PixelLengthMismatch {
                extent,
                expected,
                actual: pixels.len(),
            });
        }
        if format.is_hdr() {
            validate_hdr_pixels(&pixels)?;
        }
        Ok(Self {
            extent,
            format,
            color_space,
            flags,
            mip_level_count,
            content_hash: ImageContentHash::compute(
                extent,
                format,
                color_space,
                flags,
                mip_level_count,
                &pixels,
            ),
            storage: ImageStorage::Resident(ImagePixels {
                packed: Arc::new(pixels),
                base_len: mip_byte_len(extent, format)?,
            }),
        })
    }

    #[must_use]
    pub const fn extent(&self) -> ImageExtent {
        self.extent
    }

    #[must_use]
    pub const fn format(&self) -> ImageFormat {
        self.format
    }

    #[must_use]
    pub const fn color_space(&self) -> ImageColorSpace {
        self.color_space
    }

    #[must_use]
    pub const fn flags(&self) -> ImageFlags {
        self.flags
    }

    /// Returns `true` when this image holds only a low-res CPU tail and streams higher mips on
    /// demand from an [`ImageMipProvider`].
    #[must_use]
    pub fn is_streamable(&self) -> bool {
        matches!(self.storage, ImageStorage::Streamable(_))
    }

    /// First mip level currently resident in CPU memory (`0` for fully resident images).
    #[must_use]
    pub fn tail_base_mip(&self) -> u32 {
        match &self.storage {
            ImageStorage::Resident(_) => 0,
            ImageStorage::Streamable(desc) => desc.tail_base_mip,
        }
    }

    /// Returns the underlying [`StreamableImageDescriptor`] when this image is streamable.
    #[must_use]
    pub fn streamable(&self) -> Option<&StreamableImageDescriptor> {
        match &self.storage {
            ImageStorage::Resident(_) => None,
            ImageStorage::Streamable(desc) => Some(desc),
        }
    }

    /// Replaces the flags after validating that they are supported by this image format.
    pub fn try_with_flags(mut self, flags: ImageFlags) -> Result<Self, ImageAssetCreateError> {
        validate_image_flags(self.format, flags)?;
        if self.flags != flags {
            self.flags = flags;
            match &mut self.storage {
                ImageStorage::Resident(pixels) => {
                    self.content_hash = ImageContentHash::compute(
                        self.extent,
                        self.format,
                        self.color_space,
                        flags,
                        self.mip_level_count,
                        &pixels.packed,
                    );
                }
                ImageStorage::Streamable(desc) => {
                    let next_hash = if flags == desc.initial_flags {
                        desc.base_stable_id
                    } else {
                        ImageContentHash::for_streamable(
                            self.extent,
                            self.format,
                            self.color_space,
                            flags,
                            self.mip_level_count,
                            desc.base_stable_id.as_bytes(),
                            b"flags-override",
                        )
                    };
                    let updated = StreamableImageDescriptor {
                        extent: desc.extent,
                        format: desc.format,
                        color_space: desc.color_space,
                        flags,
                        initial_flags: desc.initial_flags,
                        mip_level_count: desc.mip_level_count,
                        tail_base_mip: desc.tail_base_mip,
                        base_stable_id: desc.base_stable_id,
                        stable_id: next_hash,
                        tail_pixels: desc.tail_pixels.clone(),
                        provider: Arc::clone(&desc.provider),
                    };
                    self.content_hash = next_hash;
                    *desc = Arc::new(updated);
                }
            }
        }
        Ok(self)
    }

    /// Replaces the flags while retaining the shared pixel bytes.
    ///
    /// # Panics
    ///
    /// Panics if `flags` are invalid for this image's format (for example, `NORMAL_MAP` or
    /// `PREMULTIPLIED_ALPHA` on `ImageFormat::Rgba16Float`). Use [`Self::try_with_flags`] for
    /// fallible inputs.
    #[must_use]
    pub fn with_flags(self, flags: ImageFlags) -> Self {
        self.try_with_flags(flags)
            .expect("image flags must be valid for the image format")
    }

    #[must_use]
    pub const fn content_hash(&self) -> ImageContentHash {
        self.content_hash
    }

    #[must_use]
    pub const fn mip_level_count(&self) -> u32 {
        self.mip_level_count
    }

    /// Iterates every mip level currently resident in CPU memory alongside its mip level index
    /// (`0..mip_level_count` for resident images; `tail_base_mip..mip_level_count` for streamable).
    pub fn resident_mips(&self) -> impl ExactSizeIterator<Item = (u32, ImageMip<'_>)> {
        let (start_level, mut remaining) = match &self.storage {
            ImageStorage::Resident(pixels) => (0u32, pixels.packed.as_slice()),
            ImageStorage::Streamable(desc) => {
                (desc.tail_base_mip, desc.tail_pixels.packed.as_slice())
            }
        };
        (start_level..self.mip_level_count).map(move |level| {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let len = mip_byte_len(extent, self.format).expect("validated mip length");
            let (bytes, next) = remaining.split_at(len);
            remaining = next;
            (level, ImageMip { extent, bytes })
        })
    }

    /// Iterates resident mip levels (`0..mip_level_count` for fully resident images, or
    /// `tail_base_mip..mip_level_count` for streamable images).
    pub fn mips(&self) -> impl ExactSizeIterator<Item = ImageMip<'_>> {
        self.resident_mips().map(|(_, mip)| mip)
    }

    /// Returns the finest mip level currently resident in CPU memory alongside its true mip
    /// extent (`mip 0` for resident images, or `tail_base_mip` for streamable images).
    ///
    /// CPU consumers that sample or inspect resident pixels without triggering mip-0 I/O
    /// (such as alpha picking or thumbnailing) should use this instead of pairing `extent()`
    /// with `pixels()`.
    #[must_use]
    pub fn resident_base_mip(&self) -> ImageMip<'_> {
        self.resident_mips()
            .next()
            .map(|(_, mip)| mip)
            .expect("validated image always has at least one resident mip")
    }

    /// Returns tightly packed mip-0 bytes ONLY when mip 0 is resident in CPU memory.
    #[must_use]
    pub fn try_resident_base_pixels(&self) -> Option<&[u8]> {
        match &self.storage {
            ImageStorage::Resident(pixels) => Some(pixels.as_slice()),
            ImageStorage::Streamable(desc) if desc.tail_base_mip == 0 => {
                Some(desc.tail_pixels.as_slice())
            }
            ImageStorage::Streamable(_) => None,
        }
    }

    /// Returns the tightly packed resident base level (mip 0 for resident images, or
    /// `tail_base_mip` for streamable images). Compressed images retain their encoded blocks.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        match &self.storage {
            ImageStorage::Resident(pixels) => pixels.as_slice(),
            ImageStorage::Streamable(desc) => desc.tail_pixels.as_slice(),
        }
    }

    #[must_use]
    pub fn shared_pixels(&self) -> ImagePixels {
        match &self.storage {
            ImageStorage::Resident(pixels) => pixels.clone(),
            ImageStorage::Streamable(desc) => desc.tail_pixels.clone(),
        }
    }

    /// Returns tightly packed bytes for any mip level, decoding on demand when streamable.
    pub fn decode_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
        if level >= self.mip_level_count {
            return Err(ImageMipLoadError::OutOfRange {
                level,
                count: self.mip_level_count,
            });
        }
        match &self.storage {
            ImageStorage::Resident(_) => {
                let (_, mip) = self.resident_mips().find(|(l, _)| *l == level).ok_or(
                    ImageMipLoadError::OutOfRange {
                        level,
                        count: self.mip_level_count,
                    },
                )?;
                Ok(mip.bytes.to_vec())
            }
            ImageStorage::Streamable(desc) => desc.load_mip(level),
        }
    }

    /// Materializes a complete CPU-resident [`ImageAsset`] (cheap clone if already resident;
    /// decodes missing high-resolution mips on demand if streamable).
    pub fn materialize_full(&self) -> Result<Self, ImageMipLoadError> {
        match &self.storage {
            ImageStorage::Resident(_) => Ok(self.clone()),
            ImageStorage::Streamable(desc) => {
                let total = payload_byte_len(
                    self.extent,
                    self.format,
                    self.color_space,
                    self.mip_level_count,
                )?;
                let mut pixels = Vec::with_capacity(total);
                for level in 0..desc.tail_base_mip {
                    pixels.extend_from_slice(&desc.load_mip(level)?);
                }
                pixels.extend_from_slice(desc.tail_packed_bytes());
                Ok(Self::with_mips_and_flags(
                    self.extent,
                    self.format,
                    self.color_space,
                    self.flags,
                    self.mip_level_count,
                    pixels,
                )?)
            }
        }
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    pub fn generate_mips(self, filter: ImageMipFilter) -> Result<Self, ImageAssetCreateError> {
        if self.format.is_hdr() {
            return match filter {
                ImageMipFilter::Color => self.generate_hdr_mips(),
                ImageMipFilter::Normal | ImageMipFilter::AlphaCoverage { .. } => {
                    Err(ImageAssetCreateError::InvalidMipSource)
                }
            };
        }
        match filter {
            ImageMipFilter::Color => self.generate_rgba8_mips(mipmap::Rgba8Filter::Color),
            ImageMipFilter::Normal => self.generate_rgba8_mips(mipmap::Rgba8Filter::Normal),
            ImageMipFilter::AlphaCoverage { cutoff } => self.generate_alpha_coverage_mips(cutoff),
        }
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    fn generate_hdr_mips(self) -> Result<Self, ImageAssetCreateError> {
        if self.format != ImageFormat::Rgba16Float
            || self.color_space != ImageColorSpace::Linear
            || self.flags != ImageFlags::empty()
        {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        self.validate_bake_extent()?;
        let count = self.extent.mip_level_count();
        if count == 1 {
            return Ok(self);
        }
        let mut bytes = mipmap::pixel_buffer(payload_byte_len(
            self.extent,
            self.format,
            self.color_space,
            count,
        )?)?;
        bytes.extend_from_slice(base_pixels);
        let mut previous = 0;
        for level in 0..count - 1 {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let mip = mipmap::downsample_rgba16f(extent, &bytes[previous..])?;
            previous = bytes.len();
            bytes.extend_from_slice(&mip);
        }
        Self::with_mips_and_flags(
            self.extent,
            self.format,
            self.color_space,
            self.flags,
            count,
            bytes,
        )
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    fn generate_rgba8_mips(
        self,
        filter: mipmap::Rgba8Filter,
    ) -> Result<Self, ImageAssetCreateError> {
        if self.format != ImageFormat::Rgba8
            || (filter == mipmap::Rgba8Filter::Normal
                && self.color_space != ImageColorSpace::Linear)
        {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        self.validate_bake_extent()?;
        let count = self.extent.mip_level_count();
        if count == 1 {
            return Ok(self);
        }
        let mut bytes = mipmap::pixel_buffer(payload_byte_len(
            self.extent,
            self.format,
            self.color_space,
            count,
        )?)?;
        bytes.extend_from_slice(base_pixels);
        let mut previous = 0;
        for level in 0..count - 1 {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let mip =
                mipmap::downsample_rgba8(extent, &bytes[previous..], self.color_space, filter)?;
            previous = bytes.len();
            bytes.extend_from_slice(&mip);
        }
        Self::with_mips_and_flags(
            self.extent,
            self.format,
            self.color_space,
            self.flags,
            count,
            bytes,
        )
    }

    #[cfg(feature = "mip-bake")]
    pub fn compress(self, format: ImageFormat) -> Result<Self, ImageAssetCreateError> {
        if self.try_resident_base_pixels().is_none() {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        if self.format == format {
            return Ok(self);
        }
        if self.format != ImageFormat::Rgba8 {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        self.validate_bake_extent()?;
        let capacity =
            payload_byte_len(self.extent, format, self.color_space, self.mip_level_count)?;
        let mut bytes = mipmap::pixel_buffer(capacity)?;
        if format.mobile_color_space().is_some() {
            for mip in self.mips() {
                bytes.extend_from_slice(&mobile::encode_rgba8_to_mobile_mip(
                    format, mip.extent, mip.bytes,
                )?);
            }
        } else {
            let variant = mipmap::bc_variant(format)?;
            for mip in self.mips() {
                bytes.extend_from_slice(&mipmap::encode_blocks(mip.extent, mip.bytes, variant));
            }
        }
        Self::with_mips_and_flags(
            self.extent,
            format,
            self.color_space,
            self.flags,
            self.mip_level_count,
            bytes,
        )
    }

    /// Expands block-compressed base texels to RGBA8 for CPU sampling, retaining their color space.
    /// Already uncompressed resident images retain their original allocation.
    ///
    /// Rejects streamable images whose mip 0 is not resident in CPU memory; use
    /// [`Self::materialize_base_rgba8`] when on-demand mip-0 decoding is desired.
    pub fn decode_base_rgba8(self) -> Result<Self, ImageAssetCreateError> {
        if self.format.is_hdr() {
            return Err(ImageAssetCreateError::UnsupportedBlockCodec {
                format: self.format,
            });
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        if self.format == ImageFormat::Rgba8 {
            return Ok(self);
        }
        let data = decode_block_compressed_to_rgba8(
            self.format,
            ImageMip {
                extent: self.extent,
                bytes: base_pixels,
            },
        )?;
        Self::with_mips_and_flags(
            self.extent,
            ImageFormat::Rgba8,
            self.color_space,
            self.flags,
            1,
            data,
        )
    }

    /// Materializes a CPU-resident single-mip RGBA8 base image, decoding only mip 0 on demand
    /// when `self` is streamable and expanding block-compressed base blocks when needed.
    pub fn materialize_base_rgba8(&self) -> Result<Self, ImageMipLoadError> {
        if self.format.is_hdr() {
            return Err(ImageMipLoadError::InvalidImage(
                ImageAssetCreateError::UnsupportedBlockCodec {
                    format: self.format,
                },
            ));
        }
        if let Some(base_pixels) = self.try_resident_base_pixels() {
            if self.format == ImageFormat::Rgba8 && !self.is_streamable() {
                return Ok(self.clone());
            }
            let data = if self.format == ImageFormat::Rgba8 {
                base_pixels.to_vec()
            } else {
                decode_block_compressed_to_rgba8(
                    self.format,
                    ImageMip {
                        extent: self.extent,
                        bytes: base_pixels,
                    },
                )?
            };
            return Ok(Self::with_mips_and_flags(
                self.extent,
                ImageFormat::Rgba8,
                self.color_space,
                self.flags,
                1,
                data,
            )?);
        }
        let mip0 = self.decode_mip(0)?;
        let data = if self.format == ImageFormat::Rgba8 {
            mip0
        } else {
            decode_block_compressed_to_rgba8(
                self.format,
                ImageMip {
                    extent: self.extent,
                    bytes: &mip0,
                },
            )?
        };
        Ok(Self::with_mips_and_flags(
            self.extent,
            ImageFormat::Rgba8,
            self.color_space,
            self.flags,
            1,
            data,
        )?)
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    fn validate_bake_extent(&self) -> Result<(), ImageAssetCreateError> {
        if self.extent.width > MAX_IMPORT_DIMENSION
            || self.extent.height > MAX_IMPORT_DIMENSION
            || self.extent.pixel_count() > MAX_IMPORT_PIXELS
        {
            return Err(ImageAssetCreateError::MipExtentLimit {
                extent: self.extent,
            });
        }
        Ok(())
    }
}

fn mip_byte_len(extent: ImageExtent, format: ImageFormat) -> Result<usize, ImageAssetCreateError> {
    let block = format.block_width();
    u64::from(extent.width.div_ceil(block))
        .checked_mul(u64::from(extent.height.div_ceil(block)))
        .and_then(|blocks| blocks.checked_mul(u64::from(format.bytes_per_block())))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })
}

fn payload_byte_len(
    extent: ImageExtent,
    format: ImageFormat,
    color: ImageColorSpace,
    mip_level_count: u32,
) -> Result<usize, ImageAssetCreateError> {
    if extent.width == 0 || extent.height == 0 {
        return Err(ImageAssetCreateError::ZeroExtent { extent });
    }
    let block = format.block_width();
    if format.mobile_color_space().is_none()
        && (!extent.width.is_multiple_of(block) || !extent.height.is_multiple_of(block))
    {
        return Err(ImageAssetCreateError::UnalignedBase { extent, format });
    }
    if format
        .mobile_color_space()
        .is_some_and(|expected| color != expected)
        || (color == ImageColorSpace::Srgb
            && matches!(
                format,
                ImageFormat::Bc4 | ImageFormat::Bc5 | ImageFormat::Rgba16Float
            ))
    {
        return Err(ImageAssetCreateError::InvalidColor { format, color });
    }
    if !(1..=extent.mip_level_count()).contains(&mip_level_count) {
        return Err(ImageAssetCreateError::InvalidMipCount {
            extent,
            count: mip_level_count,
        });
    }
    (0..mip_level_count).try_fold(0_usize, |total, level| {
        let mip = extent.mip_extent(level).expect("validated mip count");
        total
            .checked_add(mip_byte_len(mip, format)?)
            .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })
    })
}

impl fmt::Debug for ImageAsset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageAsset")
            .field("extent", &self.extent)
            .field("format", &self.format)
            .field("color_space", &self.color_space)
            .field("flags", &self.flags)
            .field("mip_level_count", &self.mip_level_count)
            .field("content_hash", &self.content_hash)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageAssetCreateError {
    #[error("could not allocate {bytes} bytes for baked image data")]
    AllocationFailed { bytes: usize },
    #[error("image extent must be non-zero, got {extent:?}")]
    ZeroExtent { extent: ImageExtent },
    #[error("image extent {extent:?} overflows the packed byte length")]
    ByteLengthOverflow { extent: ImageExtent },
    #[error("image extent {extent:?} requires {expected} packed bytes, got {actual}")]
    PixelLengthMismatch {
        extent: ImageExtent,
        expected: usize,
        actual: usize,
    },
    #[error("image extent {extent:?} does not align to the {format:?} block size")]
    UnalignedBase {
        extent: ImageExtent,
        format: ImageFormat,
    },
    #[error("image format {format:?} does not support {color:?} sampling")]
    InvalidColor {
        format: ImageFormat,
        color: ImageColorSpace,
    },
    #[error("image extent {extent:?} cannot hold {count} mip levels")]
    InvalidMipCount { extent: ImageExtent, count: u32 },
    #[error("mip generation exceeds the import size limits at {extent:?}")]
    MipExtentLimit { extent: ImageExtent },
    #[error("texture baking requires RGBA8 input with linear channels for normals")]
    InvalidMipSource,
    #[error("unsupported block codec for {format:?}")]
    UnsupportedBlockCodec { format: ImageFormat },
    #[error("invalid or unsupported LDR block for {format:?}")]
    InvalidBlock { format: ImageFormat },
    #[error("image format {format:?} does not support flags {flags:?}")]
    InvalidFlags {
        format: ImageFormat,
        flags: ImageFlags,
    },
    #[error("HDR image contains non-finite, negative, or out-of-range binary16 pixels")]
    InvalidHdrPixel,
}

#[cfg(test)]
#[path = "../tests/unit/image_hdr.rs"]
mod hdr_tests;
