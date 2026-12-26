use nara_core::wire::{ByteReader, WireError};
use std::{collections::TryReserveError, io};

use crate::{
    ProductCompression,
    cooked::MAX_NPAK_LZ4_BYTES,
    zstd_frame::{self, invalid as invalid_zstd},
};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
    MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS, mip_byte_len, payload_byte_len, validate_hdr_pixels,
    validate_image_flags,
};

pub const NIMG_HEADER_BYTES: usize = 24;
pub const NIMG_MIP_ENTRY_BYTES: usize = 16;
/// Maximum prefix byte size covering the 24 B header + up to 16 mip directory entries (32K×32K).
pub const NIMG_MAX_PREFIX_BYTES: usize = NIMG_HEADER_BYTES + 16 * NIMG_MIP_ENTRY_BYTES;
const MAGIC: &[u8; 4] = b"NIMG";
const VERSION: u16 = 1;
const HEADER_BYTES: usize = NIMG_HEADER_BYTES;
const MIP_ENTRY_BYTES: usize = NIMG_MIP_ENTRY_BYTES;
const MAX_NIMG_LZ4_BYTES: usize = MAX_NPAK_LZ4_BYTES;
const MAX_NIMG_ZSTD_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Selects container compression independently of the image's GPU pixel format.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum NimgCompression {
    /// Try LZ4 and write a raw header tag if all levels are stored raw.
    #[default]
    Auto,
    Raw,
    Lz4,
    Zstd,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NimgEncodeOptions {
    pub compression: NimgCompression,
    /// Additional flags to store alongside the flags on the image.
    pub flags: ImageFlags,
}

/// Codec used by the mips whose stored length is smaller than their decoded length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NimgPayloadCodec {
    Raw = 0,
    Lz4 = 1,
    Zstd = 2,
}

/// One validated directory row inside [`CookedImageLayout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CookedImageMipEntry {
    pub level: u32,
    pub extent: ImageExtent,
    /// Offset relative to the start of the mip data region (`data_start()`).
    pub offset: u64,
    pub stored_len: u32,
    pub uncompressed_len: u32,
}

impl CookedImageMipEntry {
    #[must_use]
    pub const fn is_compressed(self) -> bool {
        self.stored_len < self.uncompressed_len
    }
}

/// Owned, prefix-validated NIMG v1 layout enabling range reads and single-mip streaming without
/// fetching or decoding the full product payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedImageLayout {
    extent: ImageExtent,
    format: ImageFormat,
    color_space: ImageColorSpace,
    flags: ImageFlags,
    payload_codec: NimgPayloadCodec,
    data_start: u64,
    directory_digest: [u8; 32],
    mips: Vec<CookedImageMipEntry>,
}

impl CookedImageLayout {
    /// Parses and validates an NIMG v1 prefix (`>= 24 + 16 * mip_count` bytes) against the exact
    /// backing `product_len`, supporting both large multi-mip textures and small `< 280 B` images.
    pub fn inspect_prefix(prefix: &[u8], product_len: u64) -> Result<Self, CookedImageError> {
        let mut reader = ByteReader::new(prefix);
        let truncated = |_| CookedImageError::InvalidHeader("truncated header");
        reader
            .expect_header(MAGIC, VERSION)
            .map_err(|error| match error {
                WireError::InvalidMagic => CookedImageError::InvalidHeader("incorrect magic"),
                WireError::UnsupportedVersion(version) => {
                    CookedImageError::UnsupportedVersion(version)
                }
                error => truncated(error),
            })?;
        let format = parse_image_format(reader.u8().map_err(truncated)?)?;
        let color_space = parse_color_space(reader.u8().map_err(truncated)?)?;
        let flags = ImageFlags::from_bits(reader.u16().map_err(truncated)?)
            .ok_or(CookedImageError::InvalidHeader("unknown image flag bits"))?;
        let payload_codec = parse_payload_codec(reader.u8().map_err(truncated)?)?;
        if reader.u8().map_err(truncated)? != 0 {
            return Err(CookedImageError::InvalidHeader("reserved byte is nonzero"));
        }
        let extent = ImageExtent::new(
            reader.u32().map_err(truncated)?,
            reader.u32().map_err(truncated)?,
        );
        let mip_level_count = reader.u32().map_err(truncated)?;
        validate_extent(extent)?;
        validate_image_flags(format, flags)?;
        let _decoded_len = payload_byte_len(extent, format, color_space, mip_level_count)?;
        let table_bytes = (mip_level_count as usize)
            .checked_mul(MIP_ENTRY_BYTES)
            .ok_or(CookedImageError::InvalidHeader("mip directory overflow"))?;
        let data_start = (HEADER_BYTES as u64)
            .checked_add(table_bytes as u64)
            .ok_or(CookedImageError::InvalidHeader("mip directory overflow"))?;
        if product_len < data_start {
            return Err(CookedImageError::InvalidHeader("truncated mip directory"));
        }
        let data_len = product_len - data_start;
        let table = reader
            .take(table_bytes)
            .map_err(|_| CookedImageError::InvalidHeader("truncated mip directory"))?;
        let directory_digest = *blake3::hash(&prefix[..data_start as usize]).as_bytes();
        let (directory, _) = table.as_chunks::<MIP_ENTRY_BYTES>();
        let mut mips = Vec::with_capacity(mip_level_count as usize);
        let mut end = 0u64;
        for (level, entry) in (0..mip_level_count).zip(directory) {
            let invalid = |reason| CookedImageError::InvalidMip { level, reason };
            let (offset, stored_len, uncompressed_len) = read_mip_entry(entry);
            let mip_extent = extent.mip_extent(level).expect("validated mip count");
            if uncompressed_len as usize != mip_byte_len(mip_extent, format)? {
                return Err(invalid("decoded length does not match the mip extent"));
            }
            if stored_len == 0 || stored_len > uncompressed_len {
                return Err(invalid("invalid stored length"));
            }
            if payload_codec == NimgPayloadCodec::Raw && stored_len != uncompressed_len {
                return Err(invalid("raw payload codec requires raw mip bytes"));
            }
            if payload_codec == NimgPayloadCodec::Lz4 && stored_len < uncompressed_len {
                if stored_len as usize > MAX_NIMG_LZ4_BYTES {
                    return Err(invalid("stored LZ4 length exceeds the block limit"));
                }
                if u64::from(uncompressed_len) > u64::from(stored_len) * 255 {
                    return Err(invalid("decoded length exceeds the LZ4 expansion limit"));
                }
            }
            if offset != end {
                return Err(invalid("noncontiguous mip data offset"));
            }
            end = end
                .checked_add(u64::from(stored_len))
                .ok_or_else(|| invalid("mip data offset overflow"))?;
            if end > data_len {
                return Err(invalid("truncated mip data"));
            }
            mips.push(CookedImageMipEntry {
                level,
                extent: mip_extent,
                offset,
                stored_len,
                uncompressed_len,
            });
        }
        if end != data_len {
            return Err(CookedImageError::InvalidHeader("trailing mip data"));
        }
        Ok(Self {
            extent,
            format,
            color_space,
            flags,
            payload_codec,
            data_start,
            directory_digest,
            mips,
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
    pub const fn payload_codec(&self) -> NimgPayloadCodec {
        self.payload_codec
    }

    #[must_use]
    pub const fn data_start(&self) -> u64 {
        self.data_start
    }

    #[must_use]
    pub const fn directory_digest(&self) -> [u8; 32] {
        self.directory_digest
    }

    #[must_use]
    pub fn mip_level_count(&self) -> u32 {
        self.mips.len() as u32
    }

    #[must_use]
    pub fn mip(&self, level: u32) -> Option<CookedImageMipEntry> {
        self.mips.get(level as usize).copied()
    }

    #[must_use]
    pub fn mips(&self) -> &[CookedImageMipEntry] {
        &self.mips
    }

    /// Product-relative byte range (`start..end`) for mip `level`'s stored payload.
    #[must_use]
    pub fn mip_file_range(&self, level: u32) -> Option<std::ops::Range<u64>> {
        let entry = self.mip(level)?;
        let start = self.data_start.checked_add(entry.offset)?;
        let end = start.checked_add(u64::from(entry.stored_len))?;
        Some(start..end)
    }

    /// Coarsest mip level whose width and height are both `<= tail_max_extent` (or `0` if only 1
    /// mip exists). Always returns a valid level in `0..mip_level_count()`.
    #[must_use]
    pub fn tail_base_mip(&self, tail_max_extent: u32) -> u32 {
        let count = self.mip_level_count();
        if count <= 1 {
            return 0;
        }
        for entry in &self.mips {
            if entry.extent.width <= tail_max_extent && entry.extent.height <= tail_max_extent {
                return entry.level;
            }
        }
        count - 1
    }

    /// Decodes one mip level from its exact stored byte slice (obtained via `mip_file_range`).
    pub fn decode_mip_slice(
        &self,
        level: u32,
        stored_bytes: &[u8],
    ) -> Result<Vec<u8>, CookedImageError> {
        let entry = self
            .mip(level)
            .ok_or(CookedImageError::MissingMip { level })?;
        if stored_bytes.len() != entry.stored_len as usize {
            return Err(CookedImageError::InvalidMip {
                level,
                reason: "stored slice length does not match mip directory",
            });
        }
        let mip = CookedImageMip {
            level: entry.level,
            extent: entry.extent,
            offset: entry.offset,
            stored_len: entry.stored_len,
            uncompressed_len: entry.uncompressed_len,
            bytes: stored_bytes,
        };
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(entry.uncompressed_len as usize)?;
        if mip.is_compressed() {
            pixels.resize(entry.uncompressed_len as usize, 0);
            mip.decode_into(self.payload_codec, &mut pixels)?;
        } else {
            pixels.extend_from_slice(stored_bytes);
        }
        if self.format.is_hdr() {
            validate_hdr_pixels(&pixels)?;
        }
        Ok(pixels)
    }
}

fn parse_image_format(tag: u8) -> Result<ImageFormat, CookedImageError> {
    match tag {
        1 => Ok(ImageFormat::Rgba8),
        2 => Ok(ImageFormat::Bc4),
        3 => Ok(ImageFormat::Bc5),
        4 => Ok(ImageFormat::Bc7),
        5 => Ok(ImageFormat::Etc2Rgb8Unorm),
        6 => Ok(ImageFormat::Etc2Rgb8UnormSrgb),
        7 => Ok(ImageFormat::Etc2Rgba8Unorm),
        8 => Ok(ImageFormat::Etc2Rgba8UnormSrgb),
        9 => Ok(ImageFormat::Astc4x4Unorm),
        10 => Ok(ImageFormat::Astc4x4UnormSrgb),
        11 => Ok(ImageFormat::Astc6x6Unorm),
        12 => Ok(ImageFormat::Astc6x6UnormSrgb),
        13 => Ok(ImageFormat::Astc8x8Unorm),
        14 => Ok(ImageFormat::Astc8x8UnormSrgb),
        15 => Ok(ImageFormat::Rgba16Float),
        _ => Err(CookedImageError::InvalidHeader("unknown pixel format")),
    }
}

fn parse_color_space(tag: u8) -> Result<ImageColorSpace, CookedImageError> {
    match tag {
        1 => Ok(ImageColorSpace::Srgb),
        2 => Ok(ImageColorSpace::Linear),
        _ => Err(CookedImageError::InvalidHeader("unknown color space")),
    }
}

fn parse_payload_codec(tag: u8) -> Result<NimgPayloadCodec, CookedImageError> {
    match tag {
        0 => Ok(NimgPayloadCodec::Raw),
        1 => Ok(NimgPayloadCodec::Lz4),
        2 => Ok(NimgPayloadCodec::Zstd),
        _ => Err(CookedImageError::InvalidHeader("unknown payload codec")),
    }
}

/// Validated NIMG v1 metadata borrowing the original directory and mip data.
#[derive(Debug, Clone, Copy)]
pub struct CookedImageHeader<'a> {
    extent: ImageExtent,
    format: ImageFormat,
    color_space: ImageColorSpace,
    flags: ImageFlags,
    payload_codec: NimgPayloadCodec,
    directory: &'a [[u8; MIP_ENTRY_BYTES]],
    data: &'a [u8],
    decoded_len: usize,
}

/// A level's directory entry and its stored bytes. Offsets are relative to the mip data region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CookedImageMip<'a> {
    pub level: u32,
    pub extent: ImageExtent,
    pub offset: u64,
    pub stored_len: u32,
    pub uncompressed_len: u32,
    pub bytes: &'a [u8],
}

impl CookedImageMip<'_> {
    #[must_use]
    pub const fn is_compressed(self) -> bool {
        self.stored_len < self.uncompressed_len
    }
}

impl<'a> CookedImageHeader<'a> {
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
    pub const fn payload_codec(&self) -> NimgPayloadCodec {
        self.payload_codec
    }

    #[must_use]
    pub const fn mip_level_count(&self) -> u32 {
        self.directory.len() as u32
    }

    #[must_use]
    pub fn mip(&self, level: u32) -> Option<CookedImageMip<'a>> {
        let entry = self.directory.get(level as usize)?;
        Some(self.describe_mip(level, entry))
    }

    pub fn mips(&self) -> impl ExactSizeIterator<Item = CookedImageMip<'a>> + '_ {
        self.directory
            .iter()
            .enumerate()
            .map(|(level, entry)| self.describe_mip(level as u32, entry))
    }

    /// Selects the outer NPAK compression hint from the mip directory without decoding pixels.
    /// Returns `None` when any mip is compressed and `Auto` when every mip is stored raw.
    #[must_use]
    pub fn recommended_product_compression(&self) -> ProductCompression {
        if self.mips().any(CookedImageMip::is_compressed) {
            ProductCompression::None
        } else {
            ProductCompression::Auto
        }
    }

    /// Decodes just this level using the already-validated directory.
    pub fn decode_mip(&self, level: u32) -> Result<Vec<u8>, CookedImageError> {
        let mip = self
            .mip(level)
            .ok_or(CookedImageError::MissingMip { level })?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(mip.uncompressed_len as usize)?;
        if mip.is_compressed() {
            pixels.resize(mip.uncompressed_len as usize, 0);
            mip.decode_into(self.payload_codec, &mut pixels)?;
        } else {
            pixels.extend_from_slice(mip.bytes);
        }
        if self.format.is_hdr() {
            validate_hdr_pixels(&pixels)?;
        }
        Ok(pixels)
    }

    fn describe_mip(&self, level: u32, entry: &[u8; MIP_ENTRY_BYTES]) -> CookedImageMip<'a> {
        let (offset, stored_len, uncompressed_len) = read_mip_entry(entry);
        let start = offset as usize;
        CookedImageMip {
            level,
            extent: self.extent.mip_extent(level).expect("validated mip count"),
            offset,
            stored_len,
            uncompressed_len,
            bytes: &self.data[start..start + stored_len as usize],
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedImageError {
    #[error("invalid cooked image header: {0}")]
    InvalidHeader(&'static str),
    #[error("unsupported cooked image version {0}")]
    UnsupportedVersion(u16),
    #[error("cooked image extent {extent:?} exceeds the texture profile limits")]
    ExtentLimit { extent: ImageExtent },
    #[error("invalid cooked image mip {level}: {reason}")]
    InvalidMip { level: u32, reason: &'static str },
    #[error("cooked image has no mip {level}")]
    MissingMip { level: u32 },
    #[error("could not encode the cooked image mip with {codec:?}: {message}")]
    Encode {
        codec: NimgPayloadCodec,
        message: String,
    },
    #[error("could not decode cooked image mip {level} with {codec:?}: {message}")]
    Decode {
        level: u32,
        codec: NimgPayloadCodec,
        message: String,
    },
    #[error("cooked image mip {level} decoded to {actual} bytes, expected {expected}")]
    DecodedLength {
        level: u32,
        actual: usize,
        expected: usize,
    },
    #[error("could not allocate cooked image bytes: {0}")]
    Capacity(#[from] TryReserveError),
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
}

impl ImageAsset {
    /// Encodes NIMG v1 with automatic per-level LZ4 compression.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedImageError> {
        self.encode_cooked_with(NimgEncodeOptions::default())
    }

    /// Encodes the 24-byte NIMG v1 header, 16-byte directory rows, and contiguous mip data.
    /// The codec is applied independently. A level is stored raw when compression cannot
    /// shrink it within the codec's size limits. All integer fields are little-endian.
    pub fn encode_cooked_with(
        &self,
        options: NimgEncodeOptions,
    ) -> Result<Vec<u8>, CookedImageError> {
        validate_extent(self.extent)?;
        let merged_flags = self.flags | options.flags;
        validate_image_flags(self.format, merged_flags)?;
        let codec = match options.compression {
            NimgCompression::Raw => NimgPayloadCodec::Raw,
            NimgCompression::Auto | NimgCompression::Lz4 => NimgPayloadCodec::Lz4,
            NimgCompression::Zstd => NimgPayloadCodec::Zstd,
        };
        let data_start = HEADER_BYTES + self.mip_level_count as usize * MIP_ENTRY_BYTES;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(data_start)?;
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&[self.format.tag(), self.color_space.tag()]);
        bytes.extend_from_slice(&merged_flags.bits().to_le_bytes());
        bytes.extend_from_slice(&[codec as u8, 0]);
        bytes.extend_from_slice(&self.extent.width.to_le_bytes());
        bytes.extend_from_slice(&self.extent.height.to_le_bytes());
        bytes.extend_from_slice(&self.mip_level_count.to_le_bytes());
        bytes.resize(data_start, 0);

        let mut scratch = Vec::new();
        let mut compressed = false;
        let full_image: std::borrow::Cow<'_, ImageAsset> = if self.is_streamable() {
            std::borrow::Cow::Owned(self.materialize_full().map_err(|error| {
                CookedImageError::Decode {
                    level: 0,
                    codec,
                    message: error.to_string(),
                }
            })?)
        } else {
            std::borrow::Cow::Borrowed(self)
        };
        for (level, mip) in full_image.mips().enumerate() {
            let offset = (bytes.len() - data_start) as u64;
            let stored = codec.encode_mip(mip.bytes, &mut scratch)?;
            let stored_len = stored.len() as u32;
            let uncompressed_len = mip.bytes.len() as u32;
            compressed |= stored_len < uncompressed_len;
            let entry = HEADER_BYTES + level * MIP_ENTRY_BYTES;
            bytes[entry..entry + 8].copy_from_slice(&offset.to_le_bytes());
            bytes[entry + 8..entry + 12].copy_from_slice(&stored_len.to_le_bytes());
            bytes[entry + 12..entry + 16].copy_from_slice(&uncompressed_len.to_le_bytes());
            bytes.try_reserve(stored.len())?;
            bytes.extend_from_slice(stored);
        }
        if options.compression == NimgCompression::Auto && !compressed {
            bytes[10] = NimgPayloadCodec::Raw as u8;
        }
        Ok(bytes)
    }

    /// Checks the metadata and the exact layout of all mip levels without reading pixel data.
    pub fn inspect_cooked(bytes: &[u8]) -> Result<CookedImageHeader<'_>, CookedImageError> {
        let mut reader = ByteReader::new(bytes);
        let truncated = |_| CookedImageError::InvalidHeader("truncated header");
        reader
            .expect_header(MAGIC, VERSION)
            .map_err(|error| match error {
                WireError::InvalidMagic => CookedImageError::InvalidHeader("incorrect magic"),
                WireError::UnsupportedVersion(version) => {
                    CookedImageError::UnsupportedVersion(version)
                }
                error => truncated(error),
            })?;
        let format = match reader.u8().map_err(truncated)? {
            1 => ImageFormat::Rgba8,
            2 => ImageFormat::Bc4,
            3 => ImageFormat::Bc5,
            4 => ImageFormat::Bc7,
            5 => ImageFormat::Etc2Rgb8Unorm,
            6 => ImageFormat::Etc2Rgb8UnormSrgb,
            7 => ImageFormat::Etc2Rgba8Unorm,
            8 => ImageFormat::Etc2Rgba8UnormSrgb,
            9 => ImageFormat::Astc4x4Unorm,
            10 => ImageFormat::Astc4x4UnormSrgb,
            11 => ImageFormat::Astc6x6Unorm,
            12 => ImageFormat::Astc6x6UnormSrgb,
            13 => ImageFormat::Astc8x8Unorm,
            14 => ImageFormat::Astc8x8UnormSrgb,
            15 => ImageFormat::Rgba16Float,

            _ => return Err(CookedImageError::InvalidHeader("unknown pixel format")),
        };
        let color_space = match reader.u8().map_err(truncated)? {
            1 => ImageColorSpace::Srgb,
            2 => ImageColorSpace::Linear,
            _ => return Err(CookedImageError::InvalidHeader("unknown color space")),
        };
        let flags = ImageFlags::from_bits(reader.u16().map_err(truncated)?)
            .ok_or(CookedImageError::InvalidHeader("unknown image flag bits"))?;
        let payload_codec = match reader.u8().map_err(truncated)? {
            0 => NimgPayloadCodec::Raw,
            1 => NimgPayloadCodec::Lz4,
            2 => NimgPayloadCodec::Zstd,
            _ => return Err(CookedImageError::InvalidHeader("unknown payload codec")),
        };
        if reader.u8().map_err(truncated)? != 0 {
            return Err(CookedImageError::InvalidHeader("reserved byte is nonzero"));
        }
        let extent = ImageExtent::new(
            reader.u32().map_err(truncated)?,
            reader.u32().map_err(truncated)?,
        );
        let mip_level_count = reader.u32().map_err(truncated)?;
        validate_extent(extent)?;
        validate_image_flags(format, flags)?;
        let decoded_len = payload_byte_len(extent, format, color_space, mip_level_count)?;
        let table = reader
            .take(mip_level_count as usize * MIP_ENTRY_BYTES)
            .map_err(|_| CookedImageError::InvalidHeader("truncated mip directory"))?;
        let data = reader.as_slice();
        let (directory, _) = table.as_chunks::<MIP_ENTRY_BYTES>();
        let mut end = 0;
        for (level, entry) in (0..mip_level_count).zip(directory) {
            let invalid = |reason| CookedImageError::InvalidMip { level, reason };
            let (offset, stored_len, uncompressed_len) = read_mip_entry(entry);
            let mip_extent = extent.mip_extent(level).expect("validated mip count");
            if uncompressed_len as usize != mip_byte_len(mip_extent, format)? {
                return Err(invalid("decoded length does not match the mip extent"));
            }
            if stored_len == 0 || stored_len > uncompressed_len {
                return Err(invalid("invalid stored length"));
            }
            if payload_codec == NimgPayloadCodec::Raw && stored_len != uncompressed_len {
                return Err(invalid("raw payload codec requires raw mip bytes"));
            }
            if payload_codec == NimgPayloadCodec::Lz4 && stored_len < uncompressed_len {
                // Bound length accumulation in lz4_flex's 32-bit checked decoder.
                if stored_len as usize > MAX_NIMG_LZ4_BYTES {
                    return Err(invalid("stored LZ4 length exceeds the block limit"));
                }
                if u64::from(uncompressed_len) > u64::from(stored_len) * 255 {
                    return Err(invalid("decoded length exceeds the LZ4 expansion limit"));
                }
            }
            if offset != end {
                return Err(invalid("noncontiguous mip data offset"));
            }
            // The preceding checks bound the running offset by the validated decoded length.
            end += u64::from(stored_len);
            if end > data.len() as u64 {
                return Err(invalid("truncated mip data"));
            }
        }
        if end != data.len() as u64 {
            return Err(CookedImageError::InvalidHeader("trailing mip data"));
        }
        Ok(CookedImageHeader {
            extent,
            format,
            color_space,
            flags,
            payload_codec,
            directory,
            data,
            decoded_len,
        })
    }

    /// Validates the directory and decodes only the requested mip level.
    pub fn decode_cooked_mip(bytes: &[u8], level: u32) -> Result<Vec<u8>, CookedImageError> {
        Self::inspect_cooked(bytes)?.decode_mip(level)
    }

    /// Decodes all levels of a checked NIMG v1 payload into tightly packed image bytes.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedImageError> {
        let header = Self::inspect_cooked(bytes)?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(header.decoded_len)?;
        for mip in header.mips() {
            if mip.is_compressed() {
                let start = pixels.len();
                pixels.resize(start + mip.uncompressed_len as usize, 0);
                mip.decode_into(header.payload_codec, &mut pixels[start..])?;
            } else {
                pixels.extend_from_slice(mip.bytes);
            }
        }
        Ok(Self::with_mips_and_flags(
            header.extent,
            header.format,
            header.color_space,
            header.flags,
            header.mip_level_count(),
            pixels,
        )?)
    }
}

impl NimgPayloadCodec {
    fn encode_mip<'a>(
        self,
        input: &'a [u8],
        scratch: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], CookedImageError> {
        let len = match self {
            Self::Raw => return Ok(input),
            Self::Lz4 => {
                let size = lz4_flex::block::get_maximum_output_size(input.len());
                if size > scratch.len() {
                    scratch.try_reserve_exact(size - scratch.len())?;
                    scratch.resize(size, 0);
                }
                lz4_flex::block::compress_into(input, scratch).map_err(|error| {
                    CookedImageError::Encode {
                        codec: self,
                        message: error.to_string(),
                    }
                })?
            }
            Self::Zstd => {
                *scratch = encode_zstd(input).map_err(|error| CookedImageError::Encode {
                    codec: self,
                    message: error.to_string(),
                })?;
                scratch.len()
            }
        };
        Ok(
            if len < input.len() && (self != Self::Lz4 || len <= MAX_NIMG_LZ4_BYTES) {
                &scratch[..len]
            } else {
                input
            },
        )
    }
}

impl CookedImageMip<'_> {
    fn decode_into(
        self,
        codec: NimgPayloadCodec,
        output: &mut [u8],
    ) -> Result<(), CookedImageError> {
        let level = self.level;
        let error = |message| CookedImageError::Decode {
            level,
            codec,
            message,
        };
        let actual = match codec {
            NimgPayloadCodec::Raw => return Err(error("compressed mip with a raw codec".into())),
            // The crate enables checked LZ4 decoding. The destination is bounded by the extent.
            NimgPayloadCodec::Lz4 => lz4_flex::block::decompress_into(self.bytes, output)
                .map_err(|source| error(source.to_string()))?,
            NimgPayloadCodec::Zstd => {
                decode_zstd(self.bytes, output).map_err(|source| error(source.to_string()))?
            }
        };
        if actual != output.len() {
            return Err(CookedImageError::DecodedLength {
                level,
                actual,
                expected: output.len(),
            });
        }
        Ok(())
    }
}

fn read_mip_entry(entry: &[u8; MIP_ENTRY_BYTES]) -> (u64, u32, u32) {
    const _: () = assert!(MIP_ENTRY_BYTES == 8 + 4 + 4);
    let mut reader = ByteReader::new(entry);
    (
        reader.u64().expect("fixed offset"),
        reader.u32().expect("fixed stored length"),
        reader.u32().expect("fixed decoded length"),
    )
}

fn validate_extent(extent: ImageExtent) -> Result<(), CookedImageError> {
    if extent.width > MAX_IMPORT_DIMENSION
        || extent.height > MAX_IMPORT_DIMENSION
        || extent.pixel_count() > MAX_IMPORT_PIXELS
    {
        return Err(CookedImageError::ExtentLimit { extent });
    }
    Ok(())
}

#[cfg(all(not(target_family = "wasm"), feature = "cooked"))]
fn encode_zstd(input: &[u8]) -> io::Result<Vec<u8>> {
    zstd_frame::encode_native(input, MAX_NIMG_ZSTD_WINDOW_BYTES.ilog2())
}

#[cfg(any(target_family = "wasm", not(feature = "cooked")))]
fn encode_zstd(input: &[u8]) -> io::Result<Vec<u8>> {
    Ok(encode_portable_zstd(input))
}

#[cfg(any(target_family = "wasm", not(feature = "cooked"), test))]
fn encode_portable_zstd(input: &[u8]) -> Vec<u8> {
    zstd_frame::encode_portable(input)
}

#[cfg(all(not(target_family = "wasm"), feature = "cooked"))]
fn decode_zstd(encoded: &[u8], output: &mut [u8]) -> io::Result<usize> {
    zstd_frame_window(encoded, output.len())?;
    zstd_frame::decode_native(encoded, output)
}

#[cfg(any(target_family = "wasm", not(feature = "cooked")))]
use decode_portable_zstd as decode_zstd;

#[cfg(any(target_family = "wasm", not(feature = "cooked"), test))]
fn decode_portable_zstd(encoded: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let window = zstd_frame_window(encoded, output.len())?;
    zstd_frame::decode_portable(encoded, output, window)
}

fn zstd_frame_window(encoded: &[u8], expected: usize) -> io::Result<u64> {
    let header = zstd_frame::header(encoded)?;
    if header
        .content_size
        .is_some_and(|size| size != expected as u64)
    {
        return Err(invalid_zstd(
            "Zstd frame content size does not match the mip",
        ));
    }
    let window = header.window;
    if window > MAX_NIMG_ZSTD_WINDOW_BYTES {
        return Err(invalid_zstd("Zstd window exceeds the NIMG 8 MiB limit"));
    }
    // The portable writer uses a 128 KiB window even for shorter levels.
    if window > expected.max(128 * 1024) as u64 {
        return Err(invalid_zstd("Zstd window exceeds the mip limit"));
    }
    Ok(window)
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/image_cooked.rs"]
mod tests;
