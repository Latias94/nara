//! Bounded pure-Rust KTX2 2D texture preview decoder.
//!
//! Decodes uncompressed KTX2 (`supercompressionScheme == 0`) 2D textures across all
//! formats supported by `nara_asset::image::ImageFormat`, preserving mip chains and
//! returning structured diagnostics for corrupt or unsupported inputs.

use nara_asset::{
    AssetMeta,
    image::{
        ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
        ImageImportError, ImageImportSettings, MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS,
    },
};

const KTX2_IDENTIFIER: &[u8; 12] = b"\xabKTX 20\xbb\r\n\x1a\n";
pub(super) const MAX_KTX2_BYTES: usize = 32 * 1024 * 1024;
const KTX2_HEADER_BYTES: usize = 80;
const KTX2_LEVEL_INDEX_ENTRY_BYTES: usize = 24;

#[derive(Debug, thiserror::Error)]
pub enum Ktx2DecodeError {
    #[error("KTX2 payload exceeds the {limit}-byte preview limit")]
    TooLarge { limit: usize },
    #[error("truncated or missing KTX2 header")]
    InvalidHeader,
    #[error("unsupported KTX2 VkFormat {vk_format}: {reason}")]
    UnsupportedFormat {
        vk_format: u32,
        reason: &'static str,
    },
    #[error(
        "unsupported KTX2 supercompression scheme {scheme} (only uncompressed KTX2 is supported for preview)"
    )]
    UnsupportedSupercompression { scheme: u32 },
    #[error("unsupported KTX2 texture layout: {0}")]
    UnsupportedLayout(&'static str),
    #[error("KTX2 extent {width}x{height} exceeds preview limits")]
    ExtentLimit { width: u32, height: u32 },
    #[error("invalid KTX2 level {level} index entry: {reason}")]
    InvalidLevel { level: u32, reason: &'static str },
    #[error("KTX2 image import settings error: {0}")]
    Settings(#[from] ImageImportError),
    #[error(transparent)]
    Image(#[from] ImageAssetCreateError),
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, Ktx2DecodeError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(Ktx2DecodeError::InvalidHeader)?;
    Ok(u32::from_le_bytes(
        slice.try_into().expect("4-byte u32 slice"),
    ))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, Ktx2DecodeError> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or(Ktx2DecodeError::InvalidHeader)?;
    Ok(u64::from_le_bytes(
        slice.try_into().expect("8-byte u64 slice"),
    ))
}

fn map_vk_format(vk_format: u32) -> Result<(ImageFormat, ImageColorSpace), Ktx2DecodeError> {
    match vk_format {
        0 => Err(Ktx2DecodeError::UnsupportedFormat {
            vk_format,
            reason: "VK_FORMAT_UNDEFINED (transcode-only Basis/UASTC KTX2) is not supported for direct 2D preview",
        }),
        // VK_FORMAT_R8G8B8A8_UNORM / SRGB
        37 => Ok((ImageFormat::Rgba8, ImageColorSpace::Linear)),
        43 => Ok((ImageFormat::Rgba8, ImageColorSpace::Srgb)),
        // VK_FORMAT_BC4_UNORM / BC5_UNORM / BC7_UNORM / BC7_SRGB
        139 => Ok((ImageFormat::Bc4, ImageColorSpace::Linear)),
        141 => Ok((ImageFormat::Bc5, ImageColorSpace::Linear)),
        145 => Ok((ImageFormat::Bc7, ImageColorSpace::Linear)),
        146 => Ok((ImageFormat::Bc7, ImageColorSpace::Srgb)),
        // VK_FORMAT_ETC2_R8G8B8 / R8G8B8A8 UNORM / SRGB
        147 => Ok((ImageFormat::Etc2Rgb8Unorm, ImageColorSpace::Linear)),
        148 => Ok((ImageFormat::Etc2Rgb8UnormSrgb, ImageColorSpace::Srgb)),
        151 => Ok((ImageFormat::Etc2Rgba8Unorm, ImageColorSpace::Linear)),
        152 => Ok((ImageFormat::Etc2Rgba8UnormSrgb, ImageColorSpace::Srgb)),
        // VK_FORMAT_ASTC_4x4 / 6x6 / 8x8 UNORM / SRGB
        157 => Ok((ImageFormat::Astc4x4Unorm, ImageColorSpace::Linear)),
        158 => Ok((ImageFormat::Astc4x4UnormSrgb, ImageColorSpace::Srgb)),
        165 => Ok((ImageFormat::Astc6x6Unorm, ImageColorSpace::Linear)),
        166 => Ok((ImageFormat::Astc6x6UnormSrgb, ImageColorSpace::Srgb)),
        171 => Ok((ImageFormat::Astc8x8Unorm, ImageColorSpace::Linear)),
        172 => Ok((ImageFormat::Astc8x8UnormSrgb, ImageColorSpace::Srgb)),
        _ => Err(Ktx2DecodeError::UnsupportedFormat {
            vk_format,
            reason: "pixel format is not supported by Nara's 2D preview image backend",
        }),
    }
}

fn expected_mip_byte_len(extent: ImageExtent, format: ImageFormat) -> Option<usize> {
    let block = format.block_width();
    let blocks_x = u64::from(extent.width.div_ceil(block));
    let blocks_y = u64::from(extent.height.div_ceil(block));
    let bytes = blocks_x
        .checked_mul(blocks_y)?
        .checked_mul(u64::from(format.bytes_per_block()))?;
    usize::try_from(bytes).ok()
}

/// Decodes a KTX2 2D texture into an [`ImageAsset`], optionally applying `.meta` semantic flags.
pub(super) fn decode_ktx2(
    bytes: &[u8],
    meta: Option<&AssetMeta>,
) -> Result<ImageAsset, Ktx2DecodeError> {
    if bytes.len() > MAX_KTX2_BYTES {
        return Err(Ktx2DecodeError::TooLarge {
            limit: MAX_KTX2_BYTES,
        });
    }
    if bytes.len() < KTX2_HEADER_BYTES || &bytes[..12] != KTX2_IDENTIFIER {
        return Err(Ktx2DecodeError::InvalidHeader);
    }

    let vk_format = read_u32_le(bytes, 12)?;
    let type_size = read_u32_le(bytes, 16)?;
    let pixel_width = read_u32_le(bytes, 20)?;
    let pixel_height = read_u32_le(bytes, 24)?;
    let pixel_depth = read_u32_le(bytes, 28)?;
    let layer_count = read_u32_le(bytes, 32)?;
    let face_count = read_u32_le(bytes, 36)?;
    let raw_level_count = read_u32_le(bytes, 40)?;
    let supercompression_scheme = read_u32_le(bytes, 44)?;

    let (format, color_space) = map_vk_format(vk_format)?;
    if supercompression_scheme != 0 {
        return Err(Ktx2DecodeError::UnsupportedSupercompression {
            scheme: supercompression_scheme,
        });
    }
    if type_size != 1 {
        return Err(Ktx2DecodeError::UnsupportedLayout(
            "expected typeSize == 1 for byte/block-addressed KTX2 formats",
        ));
    }
    if pixel_depth != 0 {
        return Err(Ktx2DecodeError::UnsupportedLayout(
            "3D KTX2 textures are not supported in 2D preview",
        ));
    }
    if layer_count > 1 {
        return Err(Ktx2DecodeError::UnsupportedLayout(
            "KTX2 texture arrays are not supported in 2D preview",
        ));
    }
    if face_count != 1 {
        return Err(Ktx2DecodeError::UnsupportedLayout(
            "KTX2 cubemaps are not supported in 2D preview",
        ));
    }
    if pixel_width == 0 || pixel_height == 0 {
        return Err(Ktx2DecodeError::UnsupportedLayout(
            "KTX2 2D texture dimensions must be non-zero",
        ));
    }
    let extent = ImageExtent::new(pixel_width, pixel_height);
    if extent.width > MAX_IMPORT_DIMENSION
        || extent.height > MAX_IMPORT_DIMENSION
        || extent.pixel_count() > MAX_IMPORT_PIXELS
    {
        return Err(Ktx2DecodeError::ExtentLimit {
            width: extent.width,
            height: extent.height,
        });
    }

    let level_count = raw_level_count.max(1);
    if level_count > extent.mip_level_count() {
        return Err(Ktx2DecodeError::InvalidLevel {
            level: level_count,
            reason: "levelCount exceeds the mip chain for this image extent",
        });
    }

    let index_end = (level_count as usize)
        .checked_mul(KTX2_LEVEL_INDEX_ENTRY_BYTES)
        .and_then(|size| KTX2_HEADER_BYTES.checked_add(size))
        .ok_or(Ktx2DecodeError::InvalidHeader)?;
    if bytes.len() < index_end {
        return Err(Ktx2DecodeError::InvalidHeader);
    }

    let mut total_bytes = 0usize;
    let mut ranges = Vec::with_capacity(level_count as usize);
    for level in 0..level_count {
        let entry = KTX2_HEADER_BYTES + (level as usize) * KTX2_LEVEL_INDEX_ENTRY_BYTES;
        let byte_offset = read_u64_le(bytes, entry)?;
        let byte_length = read_u64_le(bytes, entry + 8)?;
        let uncompressed_length = read_u64_le(bytes, entry + 16)?;
        if byte_length != uncompressed_length {
            return Err(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "byteLength does not match uncompressedByteLength for uncompressed KTX2",
            });
        }
        let start = usize::try_from(byte_offset).map_err(|_| Ktx2DecodeError::InvalidLevel {
            level,
            reason: "mip offset overflows host pointer size",
        })?;
        let len = usize::try_from(byte_length).map_err(|_| Ktx2DecodeError::InvalidLevel {
            level,
            reason: "mip length overflows host pointer size",
        })?;
        if start < index_end {
            return Err(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip payload overlaps the KTX2 header or level index",
            });
        }
        let end = start
            .checked_add(len)
            .ok_or(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip range overflows",
            })?;
        if end > bytes.len() {
            return Err(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip payload extends past end of file",
            });
        }
        let mip_extent = extent
            .mip_extent(level)
            .ok_or(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip level out of range",
            })?;
        let expected_len =
            expected_mip_byte_len(mip_extent, format).ok_or(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip byte length overflows",
            })?;
        if len != expected_len {
            return Err(Ktx2DecodeError::InvalidLevel {
                level,
                reason: "mip byte length does not match image format and extent",
            });
        }
        total_bytes = total_bytes
            .checked_add(len)
            .filter(|&sum| sum <= MAX_KTX2_BYTES)
            .ok_or(Ktx2DecodeError::TooLarge {
                limit: MAX_KTX2_BYTES,
            })?;
        ranges.push(start..end);
    }

    let mut packed = Vec::with_capacity(total_bytes);
    for range in ranges {
        packed.extend_from_slice(&bytes[range]);
    }
    let mut image = ImageAsset::with_mips(extent, format, color_space, level_count, packed)?;
    if let Some(meta) = meta {
        let settings = ImageImportSettings::from_meta(meta)?;
        let mut flags = ImageFlags::empty();
        if settings.normal_map {
            flags = flags | ImageFlags::NORMAL_MAP;
        }
        if settings.premultiplied_alpha {
            flags = flags | ImageFlags::PREMULTIPLIED_ALPHA;
        }
        image = image.with_flags(flags);
    }
    Ok(image)
}

/// Builds a spec-compliant uncompressed 2D KTX2 byte buffer for unit tests.
#[cfg(test)]
pub(crate) fn encode_test_ktx2(extent: ImageExtent, vk_format: u32, mips: &[&[u8]]) -> Vec<u8> {
    let levels = mips.len() as u32;
    let index_end = KTX2_HEADER_BYTES + mips.len() * KTX2_LEVEL_INDEX_ENTRY_BYTES;
    let total_payload: usize = mips.iter().map(|mip| mip.len()).sum();
    let mut out = Vec::with_capacity(index_end + total_payload);
    out.extend_from_slice(KTX2_IDENTIFIER);
    out.extend_from_slice(&vk_format.to_le_bytes()); // vkFormat
    out.extend_from_slice(&1u32.to_le_bytes()); // typeSize
    out.extend_from_slice(&extent.width.to_le_bytes()); // pixelWidth
    out.extend_from_slice(&extent.height.to_le_bytes()); // pixelHeight
    out.extend_from_slice(&0u32.to_le_bytes()); // pixelDepth
    out.extend_from_slice(&0u32.to_le_bytes()); // layerCount
    out.extend_from_slice(&1u32.to_le_bytes()); // faceCount
    out.extend_from_slice(&levels.to_le_bytes()); // levelCount
    out.extend_from_slice(&0u32.to_le_bytes()); // supercompressionScheme = None
    // DFD/KVD/SGD index offsets & lengths (all zero)
    out.extend_from_slice(&[0u8; 32]);
    let mut offset = index_end as u64;
    for mip in mips {
        let len = mip.len() as u64;
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        offset += len;
    }
    for mip in mips {
        out.extend_from_slice(mip);
    }
    out
}
