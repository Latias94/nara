use std::{collections::TryReserveError, io};

use crate::{ProductCompression, cooked::MAX_NPAK_LZ4_BYTES};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
    MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS, mip_byte_len, payload_byte_len,
};

const MAGIC: &[u8; 4] = b"NIMG";
const VERSION: u16 = 2;
const HEADER_BYTES: usize = 24;
const MIP_ENTRY_BYTES: usize = 16;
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

/// Validated NIMG v2 metadata borrowing the original directory and mip data.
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
    /// Encodes NIMG v2 with automatic per-level LZ4 compression.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedImageError> {
        self.encode_cooked_with(NimgEncodeOptions::default())
    }

    /// Encodes the 24-byte NIMG v2 header, 16-byte directory rows, and contiguous mip data.
    /// The codec is applied independently. A level is stored raw when compression cannot
    /// shrink it within the codec's size limits. All integer fields are little-endian.
    pub fn encode_cooked_with(
        &self,
        options: NimgEncodeOptions,
    ) -> Result<Vec<u8>, CookedImageError> {
        validate_extent(self.extent)?;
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
        bytes.extend_from_slice(&(self.flags | options.flags).bits().to_le_bytes());
        bytes.extend_from_slice(&[codec as u8, 0]);
        bytes.extend_from_slice(&self.extent.width.to_le_bytes());
        bytes.extend_from_slice(&self.extent.height.to_le_bytes());
        bytes.extend_from_slice(&self.mip_level_count.to_le_bytes());
        bytes.resize(data_start, 0);

        let mut scratch = Vec::new();
        let mut compressed = false;
        for (level, mip) in self.mips().enumerate() {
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
        let (prefix, _) = bytes
            .split_first_chunk::<6>()
            .ok_or(CookedImageError::InvalidHeader("truncated header"))?;
        if &prefix[..4] != MAGIC {
            return Err(CookedImageError::InvalidHeader("incorrect magic"));
        }
        let version = u16::from_le_bytes([prefix[4], prefix[5]]);
        if version != VERSION {
            return Err(CookedImageError::UnsupportedVersion(version));
        }
        let (header, rest) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(CookedImageError::InvalidHeader("truncated header"))?;
        let format = match header[6] {
            1 => ImageFormat::Rgba8,
            2 => ImageFormat::Bc4,
            3 => ImageFormat::Bc5,
            4 => ImageFormat::Bc7,
            _ => return Err(CookedImageError::InvalidHeader("unknown pixel format")),
        };
        let color_space = match header[7] {
            1 => ImageColorSpace::Srgb,
            2 => ImageColorSpace::Linear,
            _ => return Err(CookedImageError::InvalidHeader("unknown color space")),
        };
        let flags = ImageFlags::from_bits(u16::from_le_bytes([header[8], header[9]]))
            .ok_or(CookedImageError::InvalidHeader("unknown image flag bits"))?;
        let payload_codec = match header[10] {
            0 => NimgPayloadCodec::Raw,
            1 => NimgPayloadCodec::Lz4,
            2 => NimgPayloadCodec::Zstd,
            _ => return Err(CookedImageError::InvalidHeader("unknown payload codec")),
        };
        if header[11] != 0 {
            return Err(CookedImageError::InvalidHeader("reserved byte is nonzero"));
        }
        let extent = ImageExtent::new(read_u32(&header[12..16]), read_u32(&header[16..20]));
        let mip_level_count = read_u32(&header[20..24]);
        validate_extent(extent)?;
        let decoded_len = payload_byte_len(extent, format, color_space, mip_level_count)?;
        let (table, data) = rest
            .split_at_checked(mip_level_count as usize * MIP_ENTRY_BYTES)
            .ok_or(CookedImageError::InvalidHeader("truncated mip directory"))?;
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

    /// Decodes all levels of a checked NIMG v2 payload into tightly packed image bytes.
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

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("fixed u32 field"))
}

fn read_mip_entry(entry: &[u8; MIP_ENTRY_BYTES]) -> (u64, u32, u32) {
    (
        u64::from_le_bytes(entry[..8].try_into().expect("fixed offset field")),
        read_u32(&entry[8..12]),
        read_u32(&entry[12..16]),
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

#[cfg(not(target_family = "wasm"))]
fn encode_zstd(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(3)?;
    compressor.window_log(MAX_NIMG_ZSTD_WINDOW_BYTES.ilog2())?;
    compressor.include_checksum(true)?;
    compressor.compress(input)
}

#[cfg(target_family = "wasm")]
fn encode_zstd(input: &[u8]) -> io::Result<Vec<u8>> {
    Ok(encode_portable_zstd(input))
}

#[cfg(any(target_family = "wasm", test))]
fn encode_portable_zstd(input: &[u8]) -> Vec<u8> {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    compress_to_vec(input, CompressionLevel::Fastest)
}

#[cfg(not(target_family = "wasm"))]
fn decode_zstd(encoded: &[u8], output: &mut [u8]) -> io::Result<usize> {
    use zstd::zstd_safe;

    zstd_frame_window(encoded, output.len())?;
    let error = |code| invalid_zstd(zstd_safe::get_error_name(code));
    if zstd_safe::find_frame_compressed_size(encoded).map_err(error)? != encoded.len() {
        return Err(invalid_zstd("expected exactly one Zstd frame"));
    }
    zstd_safe::decompress(output, encoded).map_err(error)
}

#[cfg(target_family = "wasm")]
use decode_portable_zstd as decode_zstd;

#[cfg(any(target_family = "wasm", test))]
fn decode_portable_zstd(encoded: &[u8], output: &mut [u8]) -> io::Result<usize> {
    use ruzstd::decoding::StreamingDecoder;
    use std::io::Read;

    let window = zstd_frame_window(encoded, output.len())?;
    let mut decoder =
        StreamingDecoder::new_with_max_window_size(encoded, window).map_err(io::Error::other)?;
    // Drain output in chunks so the portable decoder keeps a bounded history buffer.
    for chunk in output.chunks_mut(64 * 1024) {
        decoder.read_exact(chunk)?;
    }
    if decoder.read(&mut [0])? != 0 {
        return Err(invalid_zstd("Zstd output exceeds the mip size"));
    }
    if !decoder.get_ref().is_empty() {
        return Err(invalid_zstd("expected exactly one Zstd frame"));
    }
    if decoder
        .decoder
        .get_checksum_from_data()
        .is_some_and(|checksum| decoder.decoder.get_calculated_checksum() != Some(checksum))
    {
        return Err(invalid_zstd("invalid Zstd frame checksum"));
    }
    Ok(output.len())
}

fn zstd_frame_window(encoded: &[u8], expected: usize) -> io::Result<u64> {
    // RFC 8878 frame header. Check the window before constructing either decoder.
    let fields = encoded
        .strip_prefix(b"\x28\xb5\x2f\xfd")
        .ok_or_else(|| invalid_zstd("expected a standard Zstd frame"))?;
    let Some((&descriptor, mut fields)) = fields.split_first() else {
        return Err(invalid_zstd("truncated Zstd frame header"));
    };
    if descriptor & 0x08 != 0 {
        return Err(invalid_zstd("reserved Zstd frame bit is set"));
    }
    let single_segment = descriptor & 0x20 != 0;
    let window = if single_segment {
        None
    } else {
        let (&byte, rest) = fields
            .split_first()
            .ok_or_else(|| invalid_zstd("missing Zstd window"))?;
        fields = rest;
        let base = 1u64 << (10 + (byte >> 3));
        Some(base + (base / 8) * u64::from(byte & 7))
    };
    let dictionary_len = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let (dictionary, fields) = fields
        .split_at_checked(dictionary_len)
        .ok_or_else(|| invalid_zstd("truncated Zstd dictionary ID"))?;
    if dictionary.iter().any(|&byte| byte != 0) {
        return Err(invalid_zstd("Zstd dictionaries are unsupported"));
    }
    let size_len = [usize::from(single_segment), 2, 4, 8][usize::from(descriptor >> 6)];
    if size_len != 0 {
        let size = fields
            .get(..size_len)
            .ok_or_else(|| invalid_zstd("truncated Zstd frame content size"))?;
        let mut field = [0; 8];
        field[..size_len].copy_from_slice(size);
        let declared = u64::from_le_bytes(field) + if size_len == 2 { 256 } else { 0 };
        if declared != expected as u64 {
            return Err(invalid_zstd(
                "Zstd frame content size does not match the mip",
            ));
        }
    }
    let window = window.unwrap_or(expected as u64);
    if window > MAX_NIMG_ZSTD_WINDOW_BYTES {
        return Err(invalid_zstd("Zstd window exceeds the NIMG 8 MiB limit"));
    }
    // The portable writer uses a 128 KiB window even for shorter levels.
    if window > expected.max(128 * 1024) as u64 {
        return Err(invalid_zstd("Zstd window exceeds the mip limit"));
    }
    Ok(window)
}

fn invalid_zstd(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn rejects_lz4_directory_lengths_outside_the_decoder_limits() {
        let mut bytes = [0; HEADER_BYTES + MIP_ENTRY_BYTES];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        bytes[6] = ImageFormat::Rgba8.tag();
        bytes[7] = ImageColorSpace::Linear.tag();
        bytes[10] = NimgPayloadCodec::Lz4 as u8;
        bytes[12..16].copy_from_slice(&2048u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&2048u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        let decoded_len = 2048u32 * 2048 * 4;
        bytes[HEADER_BYTES + 12..].copy_from_slice(&decoded_len.to_le_bytes());
        for (stored_len, expected) in [
            (
                MAX_NIMG_LZ4_BYTES as u32 + 1,
                "stored LZ4 length exceeds the block limit",
            ),
            (
                decoded_len.div_ceil(255) - 1,
                "decoded length exceeds the LZ4 expansion limit",
            ),
        ] {
            bytes[HEADER_BYTES + 8..HEADER_BYTES + 12].copy_from_slice(&stored_len.to_le_bytes());
            assert!(matches!(
                ImageAsset::inspect_cooked(&bytes),
                Err(CookedImageError::InvalidMip { level: 0, reason }) if reason == expected
            ));
        }
    }

    #[test]
    fn stores_a_mip_raw_when_its_lz4_block_would_exceed_the_limit() {
        let mut pixels = vec![0; 16 * 1024 * 1024];
        blake3::Hasher::new()
            .finalize_xof()
            .fill(&mut pixels[..MAX_NIMG_LZ4_BYTES]);
        let compressed_len = lz4_flex::block::compress(&pixels).len();
        assert!(compressed_len > MAX_NIMG_LZ4_BYTES && compressed_len < pixels.len());
        let image = ImageAsset::new(
            ImageExtent::new(2048, 2048),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let bytes = image
            .encode_cooked_with(NimgEncodeOptions {
                compression: NimgCompression::Lz4,
                ..NimgEncodeOptions::default()
            })
            .unwrap();
        let header = ImageAsset::inspect_cooked(&bytes).unwrap();
        assert_eq!(header.payload_codec(), NimgPayloadCodec::Lz4);
        let mip = header.mip(0).unwrap();
        assert!(!mip.is_compressed());
        assert_eq!(mip.bytes, image.pixels());
    }

    #[test]
    fn large_zstd_mips_keep_the_encoder_window_within_the_budget() {
        let pixels = vec![31; 16 * 1024 * 1024];
        let native = encode_zstd(&pixels).unwrap();
        let portable = encode_portable_zstd(&pixels);
        let mut decoded = vec![0; pixels.len()];
        for frame in [&native, &portable] {
            assert!(frame.len() < pixels.len());
            assert!(zstd_frame_window(frame, pixels.len()).unwrap() <= MAX_NIMG_ZSTD_WINDOW_BYTES);
            assert_eq!(
                decode_portable_zstd(frame, &mut decoded).unwrap(),
                pixels.len()
            );
            assert_eq!(decoded, pixels);
        }
        let oversized_window = b"\x28\xb5\x2f\xfd\x80\x70\x00\x00\x00\x01";
        assert_eq!(
            decode_portable_zstd(oversized_window, &mut decoded)
                .unwrap_err()
                .to_string(),
            "Zstd window exceeds the NIMG 8 MiB limit"
        );
    }

    #[test]
    fn native_and_portable_zstd_frames_interoperate() {
        let pixels = b"NIMG texture pixels".repeat(15_000);
        let mut decoded = vec![0; pixels.len()];
        let mut native = encode_zstd(&pixels).unwrap();
        assert!(native.len() < pixels.len());
        assert_eq!(
            decode_portable_zstd(&native, &mut decoded).unwrap(),
            pixels.len()
        );
        assert_eq!(decoded, pixels);
        *native.last_mut().unwrap() ^= 1;
        assert!(decode_portable_zstd(&native, &mut decoded).is_err());

        let portable = encode_portable_zstd(&pixels);
        assert!(portable.len() < pixels.len());
        assert_eq!(decode_zstd(&portable, &mut decoded).unwrap(), pixels.len());
        assert_eq!(decoded, pixels);
        assert!(decode_portable_zstd(&portable, &mut decoded[..pixels.len() - 1]).is_err());
    }

    #[test]
    fn rejects_overflow_in_packed_mip_chain() {
        assert!(matches!(
            ImageAsset::with_mips(
                ImageExtent::new(u32::MAX - 3, u32::MAX - 3),
                ImageFormat::Bc7,
                ImageColorSpace::Linear,
                2,
                Vec::new(),
            ),
            Err(ImageAssetCreateError::ByteLengthOverflow { .. })
        ));
    }
}
