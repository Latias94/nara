#[cfg(feature = "hdr-import")]
use std::io::Cursor;

#[cfg(feature = "authoring")]
use serde::Deserialize;

#[cfg(feature = "authoring")]
use crate::{AssetMeta, HDR_IMAGE_IMPORTER};

#[cfg(all(feature = "hdr-import", not(feature = "authoring")))]
use super::{ImageAsset, ImageAssetCreateError, ImageExtent};
#[cfg(all(feature = "authoring", feature = "hdr-import"))]
use super::{ImageAsset, ImageMipFilter};
#[cfg(feature = "authoring")]
use super::{ImageAssetCreateError, ImageContainerCompression, ImageExtent};
#[cfg(feature = "hdr-import")]
use super::{
    ImageColorSpace, ImageEncodeError, ImageFormat, MAX_HDR_BYTES, MAX_IMPORT_DIMENSION,
    MAX_IMPORT_PIXELS, f32_to_f16,
};

/// Maximum finite linear radiance representable in binary16 (`ImageFormat::Rgba16Float`).
#[cfg(feature = "hdr-import")]
pub const MAX_HDR_RADIANCE: f32 = 65_504.0;

#[cfg(feature = "hdr-import")]
const RADIANCE_MAGIC: &[u8; 10] = b"#?RADIANCE";
#[cfg(feature = "hdr-import")]
const RGBE_MAGIC: &[u8; 6] = b"#?RGBE";
#[cfg(feature = "hdr-import")]
const EXR_MAGIC: &[u8; 4] = &[0x76, 0x2f, 0x31, 0x01];
#[cfg(feature = "hdr-import")]
const MAX_HDR_HEADER_BYTES: usize = 64 * 1024;
#[cfg(feature = "hdr-import")]
const MAX_EXR_HEADER_SCAN_BYTES: usize = 512 * 1024;
#[cfg(feature = "hdr-import")]
const MAX_EXR_PARTS: usize = 64;
#[cfg(feature = "hdr-import")]
const NEGATIVE_EPSILON: f32 = -1e-4;
#[cfg(feature = "hdr-import")]
const ALPHA_UPPER_EPSILON: f32 = 1.0 + 1e-4;

#[cfg(feature = "hdr-import")]
#[derive(Debug, thiserror::Error)]
pub enum HdrDecodeError {
    #[error("encoded HDR image exceeds the {limit}-byte limit")]
    EncodedTooLarge { limit: usize },
    #[error("HDR image extent {extent:?} exceeds the {limit}-pixel limit")]
    TooManyPixels { extent: ImageExtent, limit: u64 },
    #[error("HDR image extent {extent:?} exceeds the {limit}-texel dimension limit")]
    DimensionsExceedLimit { extent: ImageExtent, limit: u32 },
    #[error(
        "unsupported or unrecognized HDR image format (expected Radiance .hdr or OpenEXR .exr)"
    )]
    UnsupportedFormat,
    #[error("unsupported OpenEXR feature: {0}")]
    UnsupportedExr(&'static str),
    #[error("invalid HDR container header: {0}")]
    InvalidHeader(&'static str),
    #[error("HDR image contains a non-finite value at ({x}, {y}) channel {channel}")]
    NonFinitePixel {
        x: u32,
        y: u32,
        channel: &'static str,
    },
    #[error("HDR image contains negative radiance {value} at ({x}, {y}) channel {channel}")]
    NegativeRadiance {
        x: u32,
        y: u32,
        channel: &'static str,
        value: f32,
    },
    #[error("HDR image contains out-of-range alpha {value} at ({x}, {y}) (expected 0.0..=1.0)")]
    InvalidAlpha { x: u32, y: u32, value: f32 },
    #[error("could not allocate {bytes} bytes for HDR decoding")]
    AllocationFailed { bytes: usize },
    #[error("HDR image decoding failed: {0}")]
    Decode(#[from] ::image::ImageError),
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
}

/// Source import settings for Radiance `.hdr` and OpenEXR `.exr` environments. `()` selects defaults.
#[cfg(feature = "authoring")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HdrImageImportSettings {
    /// Generate a linear RGBA16F mip chain via area-weighted box filtering.
    pub mipmaps: bool,
    /// Require a 2:1 equirectangular panorama extent (`width == 2 * height`).
    pub panorama: bool,
    pub container_compression: ImageContainerCompression,
}

#[cfg(feature = "authoring")]
impl Default for HdrImageImportSettings {
    fn default() -> Self {
        Self {
            mipmaps: false,
            panorama: false,
            container_compression: ImageContainerCompression::Auto,
        }
    }
}

#[cfg(feature = "authoring")]
impl HdrImageImportSettings {
    pub fn from_meta(meta: &AssetMeta) -> Result<Self, HdrImageImportError> {
        if meta.importer() != HDR_IMAGE_IMPORTER {
            return Err(HdrImageImportError::WrongImporter(
                meta.importer().to_owned(),
            ));
        }
        if meta.settings::<()>().is_ok() {
            return Ok(Self::default());
        }
        Ok(meta.settings::<Self>()?)
    }
}

#[cfg(feature = "authoring")]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HdrImageImportError {
    #[error("HDR image import requires importer '{HDR_IMAGE_IMPORTER}', got '{0}'")]
    WrongImporter(String),
    #[error("invalid HDR image import settings: {0}")]
    Settings(#[from] ron::error::SpannedError),
    #[error("HDR panorama import requires a 2:1 extent, got {extent:?}")]
    InvalidPanoramaExtent { extent: ImageExtent },
    #[error(transparent)]
    Mipmaps(#[from] ImageAssetCreateError),
    #[cfg(feature = "hdr-import")]
    #[error(transparent)]
    Decode(#[from] HdrDecodeError),
    #[cfg(feature = "cooked-portable")]
    #[error(transparent)]
    Encode(#[from] super::CookedImageError),
}

/// Decodes a `.hdr` or `.exr` source using its `nara.hdr-image` sidecar settings.
#[cfg(all(feature = "authoring", feature = "hdr-import"))]
pub fn decode_hdr_source(
    bytes: &[u8],
    meta: &AssetMeta,
) -> Result<ImageAsset, HdrImageImportError> {
    decode_hdr_with_settings(bytes, &HdrImageImportSettings::from_meta(meta)?)
}

/// Decodes a `.hdr` or `.exr` source into linear `ImageFormat::Rgba16Float` using explicit settings.
#[cfg(all(feature = "authoring", feature = "hdr-import"))]
pub fn decode_hdr_with_settings(
    bytes: &[u8],
    settings: &HdrImageImportSettings,
) -> Result<ImageAsset, HdrImageImportError> {
    let mut image = ImageAsset::from_hdr_encoded(bytes)?;
    if settings.panorama {
        let extent = image.extent();
        if extent.width == 0 || extent.height.checked_mul(2) != Some(extent.width) {
            return Err(HdrImageImportError::InvalidPanoramaExtent { extent });
        }
    }
    if settings.mipmaps {
        image = image.generate_mips(ImageMipFilter::Color)?;
    }
    Ok(image)
}

#[cfg(feature = "hdr-import")]
fn validate_hdr_extent(width: u32, height: u32) -> Result<ImageExtent, HdrDecodeError> {
    let extent = ImageExtent::new(width, height);
    if width == 0 || height == 0 {
        return Err(ImageAssetCreateError::ZeroExtent { extent }.into());
    }
    if width > MAX_IMPORT_DIMENSION || height > MAX_IMPORT_DIMENSION {
        return Err(HdrDecodeError::DimensionsExceedLimit {
            extent,
            limit: MAX_IMPORT_DIMENSION,
        });
    }
    if extent.pixel_count() > MAX_IMPORT_PIXELS {
        return Err(HdrDecodeError::TooManyPixels {
            extent,
            limit: MAX_IMPORT_PIXELS,
        });
    }
    Ok(extent)
}

/// Pre-validates a Radiance `.hdr` header before handing it to `image::codecs::hdr::HdrDecoder`,
/// preventing unbounded header line reads and verifying extent limits before full allocation.
#[cfg(feature = "hdr-import")]
fn prevalidate_radiance_header(bytes: &[u8]) -> Result<(ImageExtent, bool), HdrDecodeError> {
    let strict = if bytes.starts_with(RADIANCE_MAGIC) {
        true
    } else if bytes.starts_with(RGBE_MAGIC) {
        false
    } else {
        return Err(HdrDecodeError::UnsupportedFormat);
    };
    let scan_end = bytes.len().min(MAX_HDR_HEADER_BYTES);
    let header_slice = &bytes[..scan_end];
    let mut pos = 0usize;
    let next_line = |pos: &mut usize| -> Option<&[u8]> {
        if *pos >= header_slice.len() {
            return None;
        }
        let start = *pos;
        let rel = header_slice[start..].iter().position(|&b| b == b'\n')?;
        *pos = start + rel + 1;
        let mut line = &header_slice[start..start + rel];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        Some(line)
    };
    // Skip signature line.
    if next_line(&mut pos).is_none() {
        return Err(HdrDecodeError::InvalidHeader(
            "truncated Radiance HDR signature line",
        ));
    }
    // Scan key=value attributes until the empty separator line.
    loop {
        let line = next_line(&mut pos).ok_or(HdrDecodeError::InvalidHeader(
            "unterminated Radiance HDR header",
        ))?;
        if line.is_empty() {
            break;
        }
    }
    let dims_line = next_line(&mut pos).ok_or(HdrDecodeError::InvalidHeader(
        "missing Radiance HDR resolution line",
    ))?;
    let dims_str = std::str::from_utf8(dims_line)
        .map_err(|_| HdrDecodeError::InvalidHeader("non-UTF-8 Radiance HDR resolution line"))?;
    let mut parts = dims_str.split_whitespace();
    let tag1 = parts
        .next()
        .ok_or(HdrDecodeError::InvalidHeader("incomplete resolution line"))?;
    let val1 = parts
        .next()
        .ok_or(HdrDecodeError::InvalidHeader("incomplete resolution line"))?;
    let tag2 = parts
        .next()
        .ok_or(HdrDecodeError::InvalidHeader("incomplete resolution line"))?;
    let val2 = parts
        .next()
        .ok_or(HdrDecodeError::InvalidHeader("incomplete resolution line"))?;
    if strict && parts.next().is_some() {
        return Err(HdrDecodeError::InvalidHeader(
            "unexpected trailing tokens in Radiance HDR resolution line",
        ));
    }
    if (tag1, tag2) != ("-Y", "+X") {
        return Err(HdrDecodeError::InvalidHeader(
            "unsupported Radiance HDR scanline orientation (expected -Y +X)",
        ));
    }
    let height: u32 = val1
        .parse()
        .map_err(|_| HdrDecodeError::InvalidHeader("invalid Radiance HDR height"))?;
    let width: u32 = val2
        .parse()
        .map_err(|_| HdrDecodeError::InvalidHeader("invalid Radiance HDR width"))?;
    let extent = validate_hdr_extent(width, height)?;
    Ok((extent, strict))
}

#[cfg(feature = "hdr-import")]
fn parse_exr_box2i(bytes: &[u8]) -> Result<([i32; 4], ImageExtent), HdrDecodeError> {
    if bytes.len() != 16 {
        return Err(HdrDecodeError::InvalidHeader(
            "OpenEXR window attribute must be 16 bytes",
        ));
    }
    let x_min = i32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let y_min = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let x_max = i32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let y_max = i32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let width = i64::from(x_max)
        .checked_sub(i64::from(x_min))
        .and_then(|d| d.checked_add(1))
        .ok_or(HdrDecodeError::InvalidHeader(
            "OpenEXR window width overflow",
        ))?;
    let height = i64::from(y_max)
        .checked_sub(i64::from(y_min))
        .and_then(|d| d.checked_add(1))
        .ok_or(HdrDecodeError::InvalidHeader(
            "OpenEXR window height overflow",
        ))?;
    if width <= 0 || height <= 0 {
        return Err(HdrDecodeError::InvalidHeader(
            "OpenEXR window has non-positive dimensions",
        ));
    }
    let width_u32 = u32::try_from(width).map_err(|_| HdrDecodeError::DimensionsExceedLimit {
        extent: ImageExtent::new(u32::MAX, u32::try_from(height).unwrap_or(u32::MAX)),
        limit: MAX_IMPORT_DIMENSION,
    })?;
    let height_u32 = u32::try_from(height).map_err(|_| HdrDecodeError::DimensionsExceedLimit {
        extent: ImageExtent::new(width_u32, u32::MAX),
        limit: MAX_IMPORT_DIMENSION,
    })?;
    let extent = validate_hdr_extent(width_u32, height_u32)?;
    Ok(([x_min, y_min, x_max, y_max], extent))
}

/// Pre-validates OpenEXR headers (`displayWindow`, `dataWindow`, deep flags, part count, and
/// offset arithmetic) BEFORE invoking `OpenExrDecoder`, blocking oversized data windows and OOM.
#[cfg(feature = "hdr-import")]
fn prevalidate_exr_header(bytes: &[u8]) -> Result<ImageExtent, HdrDecodeError> {
    if bytes.len() < 8 || &bytes[..4] != EXR_MAGIC {
        return Err(HdrDecodeError::UnsupportedFormat);
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if (version & 0xFF) != 2 {
        return Err(HdrDecodeError::InvalidHeader("unsupported OpenEXR version"));
    }
    if (version & 0x800) != 0 {
        return Err(HdrDecodeError::UnsupportedExr(
            "deep OpenEXR data is not supported",
        ));
    }
    let multi_part = (version & 0x1000) != 0;
    let scan_end = bytes.len().min(MAX_EXR_HEADER_SCAN_BYTES);
    let slice = &bytes[..scan_end];
    let mut pos = 8usize;
    let mut parts = 0usize;
    let mut first_display: Option<ImageExtent> = None;

    let read_cstr =
        |pos: &mut usize| -> Result<&[u8], HdrDecodeError> {
            let start = *pos;
            let rel = slice[start..].iter().position(|&b| b == 0).ok_or(
                HdrDecodeError::InvalidHeader("unterminated string in OpenEXR header"),
            )?;
            *pos = start + rel + 1;
            Ok(&slice[start..start + rel])
        };

    loop {
        if pos >= slice.len() {
            return Err(HdrDecodeError::InvalidHeader("truncated OpenEXR header"));
        }
        if multi_part && slice[pos] == 0 {
            break;
        }
        parts += 1;
        if parts > MAX_EXR_PARTS {
            return Err(HdrDecodeError::UnsupportedExr(
                "OpenEXR exceeds maximum supported part count",
            ));
        }
        let mut display_box: Option<([i32; 4], ImageExtent)> = None;
        let mut data_box: Option<([i32; 4], ImageExtent)> = None;
        loop {
            if pos >= slice.len() {
                return Err(HdrDecodeError::InvalidHeader(
                    "truncated OpenEXR attribute table",
                ));
            }
            if slice[pos] == 0 {
                pos += 1;
                break;
            }
            let name = read_cstr(&mut pos)?;
            let attr_type = read_cstr(&mut pos)?;
            if pos + 4 > slice.len() {
                return Err(HdrDecodeError::InvalidHeader(
                    "truncated OpenEXR attribute length",
                ));
            }
            let raw_len = i32::from_le_bytes(slice[pos..pos + 4].try_into().unwrap());
            pos += 4;
            let len = usize::try_from(raw_len)
                .map_err(|_| HdrDecodeError::InvalidHeader("negative OpenEXR attribute length"))?;
            if pos.checked_add(len).is_none_or(|end| end > slice.len()) {
                return Err(HdrDecodeError::InvalidHeader(
                    "truncated OpenEXR attribute payload",
                ));
            }
            let payload = &slice[pos..pos + len];
            pos += len;
            if name == b"displayWindow" && attr_type == b"box2i" {
                display_box = Some(parse_exr_box2i(payload)?);
            } else if name == b"dataWindow" && attr_type == b"box2i" {
                data_box = Some(parse_exr_box2i(payload)?);
            } else if name == b"type" && payload.starts_with(b"deep") {
                return Err(HdrDecodeError::UnsupportedExr(
                    "deep OpenEXR layers are not supported",
                ));
            }
        }
        let (display_coords, display_extent) = display_box.ok_or(HdrDecodeError::InvalidHeader(
            "OpenEXR header missing displayWindow",
        ))?;
        let (data_coords, _data_extent) = data_box.ok_or(HdrDecodeError::InvalidHeader(
            "OpenEXR header missing dataWindow",
        ))?;
        // Ensure data-to-display offset subtraction cannot overflow i32 inside the EXR crate.
        if data_coords[0].checked_sub(display_coords[0]).is_none()
            || data_coords[1].checked_sub(display_coords[1]).is_none()
        {
            return Err(HdrDecodeError::InvalidHeader(
                "OpenEXR window coordinate offset overflows i32",
            ));
        }
        if first_display.is_none() {
            first_display = Some(display_extent);
        }
        if !multi_part {
            break;
        }
    }
    first_display.ok_or(HdrDecodeError::InvalidHeader(
        "OpenEXR contains no valid image headers",
    ))
}

#[cfg(feature = "hdr-import")]
fn sanitize_radiance(
    value: f32,
    x: u32,
    y: u32,
    channel: &'static str,
    max_radiance: f32,
) -> Result<u16, HdrDecodeError> {
    if !value.is_finite() {
        return Err(HdrDecodeError::NonFinitePixel { x, y, channel });
    }
    if value < NEGATIVE_EPSILON {
        return Err(HdrDecodeError::NegativeRadiance {
            x,
            y,
            channel,
            value,
        });
    }
    let clamped = if value <= 0.0 {
        0.0
    } else {
        value.min(max_radiance)
    };
    Ok(f32_to_f16(clamped))
}

#[cfg(feature = "hdr-import")]
fn sanitize_alpha(value: f32, x: u32, y: u32) -> Result<u16, HdrDecodeError> {
    if !value.is_finite() {
        return Err(HdrDecodeError::NonFinitePixel { x, y, channel: "A" });
    }
    if !(NEGATIVE_EPSILON..=ALPHA_UPPER_EPSILON).contains(&value) {
        return Err(HdrDecodeError::InvalidAlpha { x, y, value });
    }
    let clamped = if value <= 0.0 { 0.0 } else { value.min(1.0) };
    Ok(f32_to_f16(clamped))
}

#[cfg(feature = "hdr-import")]
fn pack_f32_to_rgba16f(
    extent: ImageExtent,
    raw_f32_bytes: &[u8],
    channels: usize,
    max_radiance: f32,
) -> Result<Vec<u8>, HdrDecodeError> {
    let pixel_count = usize::try_from(extent.pixel_count())
        .map_err(|_| ImageAssetCreateError::ByteLengthOverflow { extent })?;
    let expected_raw = pixel_count
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(4))
        .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })?;
    if raw_f32_bytes.len() != expected_raw {
        return Err(HdrDecodeError::InvalidHeader(
            "decoded HDR byte length does not match extent and channel count",
        ));
    }
    let out_bytes = pixel_count
        .checked_mul(8)
        .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })?;
    let mut packed = Vec::new();
    packed
        .try_reserve_exact(out_bytes)
        .map_err(|_| HdrDecodeError::AllocationFailed { bytes: out_bytes })?;
    let width = extent.width;
    let stride = channels * 4;
    let alpha_one = f32_to_f16(1.0).to_le_bytes();
    for (index, pixel) in raw_f32_bytes.chunks_exact(stride).enumerate() {
        let x = (index as u32) % width;
        let y = (index as u32) / width;
        let r = f32::from_ne_bytes(pixel[0..4].try_into().unwrap());
        let g = f32::from_ne_bytes(pixel[4..8].try_into().unwrap());
        let b = f32::from_ne_bytes(pixel[8..12].try_into().unwrap());
        let rh = sanitize_radiance(r, x, y, "R", max_radiance)?;
        let gh = sanitize_radiance(g, x, y, "G", max_radiance)?;
        let bh = sanitize_radiance(b, x, y, "B", max_radiance)?;
        let ah = if channels == 4 {
            let a = f32::from_ne_bytes(pixel[12..16].try_into().unwrap());
            sanitize_alpha(a, x, y)?.to_le_bytes()
        } else {
            alpha_one
        };
        packed.extend_from_slice(&rh.to_le_bytes());
        packed.extend_from_slice(&gh.to_le_bytes());
        packed.extend_from_slice(&bh.to_le_bytes());
        packed.extend_from_slice(&ah);
    }
    Ok(packed)
}

#[cfg(feature = "hdr-import")]
impl ImageAsset {
    /// Decodes a Radiance RGBE (`.hdr`) or OpenEXR (`.exr`) image selected by magic bytes into
    /// linear [`ImageFormat::Rgba16Float`].
    ///
    /// Non-finite pixels and negative RGB radiance (`< -1e-4`) are rejected; tiny negative zeros
    /// in `[-1e-4, 0.0]` normalize to `+0.0`, and finite RGB values above `65504.0` clamp to
    /// `65504.0`. Missing alpha defaults to `1.0`; present alpha is validated in `[0.0, 1.0]`.
    pub fn from_hdr_encoded(bytes: &[u8]) -> Result<Self, HdrDecodeError> {
        if bytes.len() > MAX_HDR_BYTES {
            return Err(HdrDecodeError::EncodedTooLarge {
                limit: MAX_HDR_BYTES,
            });
        }
        if bytes.starts_with(EXR_MAGIC) {
            return Self::from_exr(bytes);
        }
        if bytes.starts_with(RADIANCE_MAGIC) || bytes.starts_with(RGBE_MAGIC) {
            return Self::from_hdr(bytes);
        }
        Err(HdrDecodeError::UnsupportedFormat)
    }

    /// Decodes a Radiance RGBE (`.hdr`) image into linear [`ImageFormat::Rgba16Float`].
    pub fn from_hdr(bytes: &[u8]) -> Result<Self, HdrDecodeError> {
        use ::image::{ColorType, ImageDecoder, codecs::hdr::HdrDecoder};

        if bytes.len() > MAX_HDR_BYTES {
            return Err(HdrDecodeError::EncodedTooLarge {
                limit: MAX_HDR_BYTES,
            });
        }
        let (expected_extent, strict) = prevalidate_radiance_header(bytes)?;
        let decoder = if strict {
            HdrDecoder::new(Cursor::new(bytes))?
        } else {
            HdrDecoder::new_nonstrict(Cursor::new(bytes))?
        };
        let (width, height) = decoder.dimensions();
        let extent = validate_hdr_extent(width, height)?;
        if extent != expected_extent {
            return Err(HdrDecodeError::InvalidHeader(
                "Radiance HDR decoder dimensions diverged from header",
            ));
        }
        let channels = match decoder.color_type() {
            ColorType::Rgb32F => 3,
            ColorType::Rgba32F => 4,
            _ => {
                return Err(HdrDecodeError::InvalidHeader(
                    "unexpected Radiance HDR color type",
                ));
            }
        };
        let raw_len = usize::try_from(decoder.total_bytes())
            .map_err(|_| ImageAssetCreateError::ByteLengthOverflow { extent })?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(raw_len)
            .map_err(|_| HdrDecodeError::AllocationFailed { bytes: raw_len })?;
        raw.resize(raw_len, 0);
        decoder.read_image(&mut raw)?;
        let packed = pack_f32_to_rgba16f(extent, &raw, channels, MAX_HDR_RADIANCE)?;
        Ok(Self::new(
            extent,
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            packed,
        )?)
    }

    /// Decodes an OpenEXR (`.exr`) image into linear [`ImageFormat::Rgba16Float`].
    pub fn from_exr(bytes: &[u8]) -> Result<Self, HdrDecodeError> {
        use ::image::{ColorType, ImageDecoder, codecs::openexr::OpenExrDecoder};

        if bytes.len() > MAX_HDR_BYTES {
            return Err(HdrDecodeError::EncodedTooLarge {
                limit: MAX_HDR_BYTES,
            });
        }
        let _header_extent = prevalidate_exr_header(bytes)?;
        let decoder = OpenExrDecoder::new(Cursor::new(bytes))?;
        let (width, height) = decoder.dimensions();
        let extent = validate_hdr_extent(width, height)?;
        let channels = match decoder.color_type() {
            ColorType::Rgb32F => 3,
            ColorType::Rgba32F => 4,
            _ => {
                return Err(HdrDecodeError::UnsupportedExr(
                    "OpenEXR layer must provide RGB32F or RGBA32F channels",
                ));
            }
        };
        let raw_len = usize::try_from(decoder.total_bytes())
            .map_err(|_| ImageAssetCreateError::ByteLengthOverflow { extent })?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(raw_len)
            .map_err(|_| HdrDecodeError::AllocationFailed { bytes: raw_len })?;
        raw.resize(raw_len, 0);
        decoder.read_image(&mut raw)?;
        let packed = pack_f32_to_rgba16f(extent, &raw, channels, MAX_HDR_RADIANCE)?;
        Ok(Self::new(
            extent,
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            packed,
        )?)
    }
}

/// Encodes linear RGB32F pixels into a Radiance `.hdr` container.
#[cfg(feature = "hdr-import")]
pub fn encode_rgb32f_hdr(
    width: u32,
    height: u32,
    rgb: &[[f32; 3]],
) -> Result<Vec<u8>, ImageEncodeError> {
    use ::image::{ExtendedColorType, ImageEncoder, codecs::hdr::HdrEncoder};

    if !(1..=MAX_IMPORT_DIMENSION).contains(&width)
        || !(1..=MAX_IMPORT_DIMENSION).contains(&height)
        || rgb.len() as u64 != u64::from(width) * u64::from(height)
    {
        return Err(ImageEncodeError::InvalidBuffer);
    }
    let mut raw = Vec::with_capacity(rgb.len() * 12);
    for &[r, g, b] in rgb {
        raw.extend_from_slice(&r.to_ne_bytes());
        raw.extend_from_slice(&g.to_ne_bytes());
        raw.extend_from_slice(&b.to_ne_bytes());
    }
    let mut out = Vec::new();
    HdrEncoder::new(&mut out).write_image(&raw, width, height, ExtendedColorType::Rgb32F)?;
    Ok(out)
}

/// Encodes linear RGBA32F pixels into an OpenEXR `.exr` container.
#[cfg(feature = "hdr-import")]
pub fn encode_rgba32f_exr(
    width: u32,
    height: u32,
    rgba: &[[f32; 4]],
) -> Result<Vec<u8>, ImageEncodeError> {
    use ::image::{ExtendedColorType, ImageEncoder, codecs::openexr::OpenExrEncoder};

    if !(1..=MAX_IMPORT_DIMENSION).contains(&width)
        || !(1..=MAX_IMPORT_DIMENSION).contains(&height)
        || rgba.len() as u64 != u64::from(width) * u64::from(height)
    {
        return Err(ImageEncodeError::InvalidBuffer);
    }
    let mut raw = Vec::with_capacity(rgba.len() * 16);
    for &[r, g, b, a] in rgba {
        raw.extend_from_slice(&r.to_ne_bytes());
        raw.extend_from_slice(&g.to_ne_bytes());
        raw.extend_from_slice(&b.to_ne_bytes());
        raw.extend_from_slice(&a.to_ne_bytes());
    }
    let mut out = Cursor::new(Vec::new());
    OpenExrEncoder::new(&mut out).write_image(&raw, width, height, ExtendedColorType::Rgba32F)?;
    Ok(out.into_inner())
}
