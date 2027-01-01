//! Immutable CPU image values, typed storage, and format-specific codecs.

use std::{fmt, sync::Arc};

mod conversion;
mod format;
mod layout;
mod sampler;

pub use format::{ImageColorSpace, ImageFlags, ImageFormat, f16_to_f32, f32_to_f16};
pub(crate) use format::{validate_hdr_pixels, validate_image_flags};
pub use layout::{ImageExtent, MipBasePlan, plan_mip_base};
use layout::{mip_byte_len, payload_byte_len};
pub use sampler::{
    AddressMode, AnisotropyClamp, FilterMode, InvalidAnisotropyClamp, MipmapFilterMode,
    SamplerDescriptor,
};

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

/// Selects what the mip filter averages across source texels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageMipFilter {
    Color,
    Normal,
    AlphaCoverage { cutoff: f32 },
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
                count: tail_base_mip.saturating_add(1),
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
                let mut pixels = Vec::new();
                pixels.try_reserve_exact(total).map_err(|error| {
                    ImageMipLoadError::Io(std::io::Error::new(
                        std::io::ErrorKind::OutOfMemory,
                        error,
                    ))
                })?;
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
