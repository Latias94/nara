use std::io::Cursor;

use ::image::{ColorType, DynamicImage, ImageDecoder, Limits, codecs::png::PngDecoder};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFormat,
    MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS, MAX_PNG_BYTES,
};

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PNG_DECODER_SCRATCH_BYTES: u64 = 16 * 1024 * 1024;
const RGBA16_BYTES_PER_PIXEL: u64 = 8;
const RGBA8_BYTES_PER_PIXEL: u64 = 4;
const MAX_RASTER_PIXEL_BUFFER_BYTES: u64 =
    MAX_IMPORT_PIXELS * (RGBA16_BYTES_PER_PIXEL + RGBA8_BYTES_PER_PIXEL);

#[derive(Debug, thiserror::Error)]
pub enum ImageEncodeError {
    #[error("expected tightly packed pixels with nonempty dimensions up to {MAX_IMPORT_DIMENSION}")]
    InvalidBuffer,
    #[error("image encoding failed: {0}")]
    Encode(#[from] ::image::ImageError),
}

/// Encodes a tightly packed RGBA8 surface without copying or converting its pixels.
pub fn encode_rgba8_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ImageEncodeError> {
    use ::image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    if !(1..=MAX_IMPORT_DIMENSION).contains(&width)
        || !(1..=MAX_IMPORT_DIMENSION).contains(&height)
        || rgba.len() as u64 != u64::from(width) * u64::from(height) * RGBA8_BYTES_PER_PIXEL
    {
        return Err(ImageEncodeError::InvalidBuffer);
    }
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(rgba, width, height, ExtendedColorType::Rgba8)?;
    Ok(png)
}

#[derive(Debug, thiserror::Error)]
pub enum ImageDecodeError {
    #[error("encoded raster image exceeds the {limit}-byte limit")]
    EncodedTooLarge { limit: usize },
    #[error("decoded RGBA8 image requires {required} bytes, exceeding the {limit}-byte budget")]
    DecodedTooLarge { required: usize, limit: usize },
    #[error("raster image extent {extent:?} exceeds the {limit}-pixel limit")]
    TooManyPixels { extent: ImageExtent, limit: u64 },
    #[error("unsupported or unrecognized raster image format")]
    UnsupportedFormat,
    #[error("animated {format} images are not supported as static textures")]
    AnimatedNotSupported { format: &'static str },
    #[error("raster image decoding failed: {0}")]
    Decode(#[from] ::image::ImageError),
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
}

fn raster_dimension_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMPORT_DIMENSION);
    limits.max_image_height = Some(MAX_IMPORT_DIMENSION);
    limits.max_alloc = Some(PNG_DECODER_SCRATCH_BYTES);
    limits
}

fn validate_raster_decoder<D: ImageDecoder>(
    decoder: &mut D,
) -> Result<ImageExtent, ImageDecodeError> {
    let (width, height) = decoder.dimensions();
    let extent = ImageExtent::new(width, height);
    if width == 0 || height == 0 {
        return Err(ImageAssetCreateError::ZeroExtent { extent }.into());
    }
    let mut dim_limits = Limits::no_limits();
    dim_limits.max_image_width = Some(MAX_IMPORT_DIMENSION);
    dim_limits.max_image_height = Some(MAX_IMPORT_DIMENSION);
    dim_limits.check_dimensions(width, height)?;
    if extent.pixel_count() > MAX_IMPORT_PIXELS {
        return Err(ImageDecodeError::TooManyPixels {
            extent,
            limit: MAX_IMPORT_PIXELS,
        });
    }
    let mut pixel_limits = Limits::no_limits();
    pixel_limits.max_image_width = Some(MAX_IMPORT_DIMENSION);
    pixel_limits.max_image_height = Some(MAX_IMPORT_DIMENSION);
    pixel_limits.max_alloc = Some(MAX_RASTER_PIXEL_BUFFER_BYTES);
    let mut pixel_budget = pixel_limits.clone();
    pixel_budget.reserve(decoder.total_bytes())?;
    if decoder.color_type() != ColorType::Rgba8 {
        let rgba8_bytes = extent
            .pixel_count()
            .checked_mul(RGBA8_BYTES_PER_PIXEL)
            .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })?;
        pixel_budget.reserve(rgba8_bytes)?;
    }
    decoder.set_limits(pixel_limits)?;
    Ok(extent)
}

fn png_decoder(bytes: &[u8]) -> Result<(impl ImageDecoder + '_, ImageExtent), ImageDecodeError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(ImageDecodeError::EncodedTooLarge {
            limit: MAX_PNG_BYTES,
        });
    }
    let mut decoder = PngDecoder::with_limits(Cursor::new(bytes), raster_dimension_limits())?;
    if decoder.is_apng()? {
        return Err(ImageDecodeError::AnimatedNotSupported { format: "APNG" });
    }
    let extent = validate_raster_decoder(&mut decoder)?;
    Ok((decoder, extent))
}

/// Checks the static PNG header and import limits without decoding the pixel stream.
#[cfg(feature = "image-import")]
pub fn inspect_png_dimensions(bytes: &[u8]) -> Result<ImageExtent, ImageDecodeError> {
    png_decoder(bytes).map(|(_, extent)| extent)
}

/// Decodes a static PNG only if its RGBA8 pixels fit the caller's remaining byte budget.
/// Decoder scratch space and intermediate color conversion buffers have separate import limits.
pub fn decode_png_rgba_within_budget(
    bytes: &[u8],
    color_space: ImageColorSpace,
    max_decoded_bytes: usize,
) -> Result<ImageAsset, ImageDecodeError> {
    let (decoder, extent) = png_decoder(bytes)?;
    let required = super::mip_byte_len(extent, ImageFormat::Rgba8)?;
    if required > max_decoded_bytes {
        return Err(ImageDecodeError::DecodedTooLarge {
            required,
            limit: max_decoded_bytes,
        });
    }
    let pixels = DynamicImage::from_decoder(decoder)?.into_rgba8().into_raw();
    Ok(ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        color_space,
        pixels,
    )?)
}

impl ImageAsset {
    /// Decodes a static raster image (PNG, and JPEG/WebP when `image-import-raster` is enabled)
    /// selected by magic bytes into tightly packed RGBA8 pixels in the chosen color space.
    ///
    /// Animated PNG (APNG) and animated WebP containers are rejected before pixel allocation.
    pub fn from_encoded(
        bytes: &[u8],
        color_space: ImageColorSpace,
    ) -> Result<Self, ImageDecodeError> {
        if bytes.len() > MAX_PNG_BYTES {
            return Err(ImageDecodeError::EncodedTooLarge {
                limit: MAX_PNG_BYTES,
            });
        }
        if bytes.starts_with(PNG_MAGIC) {
            return Self::from_png(bytes, color_space);
        }
        #[cfg(feature = "image-import-raster")]
        {
            if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
                return Self::from_jpeg(bytes, color_space);
            }
            if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
                return Self::from_webp(bytes, color_space);
            }
        }
        Err(ImageDecodeError::UnsupportedFormat)
    }

    /// Decodes a static PNG into tightly packed RGBA8 pixels in the chosen color space.
    ///
    /// PNG input is limited to 16 MiB, each dimension to 16,384, and total area to 16,777,216
    /// pixels. Animated PNG (APNG) is rejected before pixel allocation.
    pub fn from_png(bytes: &[u8], color_space: ImageColorSpace) -> Result<Self, ImageDecodeError> {
        decode_png_rgba_within_budget(bytes, color_space, usize::MAX)
    }

    /// Decodes a JPEG into tightly packed RGBA8 pixels in the chosen color space.
    #[cfg(feature = "image-import-raster")]
    pub fn from_jpeg(bytes: &[u8], color_space: ImageColorSpace) -> Result<Self, ImageDecodeError> {
        use ::image::codecs::jpeg::JpegDecoder;

        if bytes.len() > MAX_PNG_BYTES {
            return Err(ImageDecodeError::EncodedTooLarge {
                limit: MAX_PNG_BYTES,
            });
        }
        let mut decoder = JpegDecoder::new(Cursor::new(bytes))?;
        let extent = validate_raster_decoder(&mut decoder)?;
        let pixels = DynamicImage::from_decoder(decoder)?.into_rgba8().into_raw();
        Ok(Self::new(extent, ImageFormat::Rgba8, color_space, pixels)?)
    }

    /// Decodes a static WebP into tightly packed RGBA8 pixels in the chosen color space.
    /// Animated WebP containers are rejected before pixel allocation.
    #[cfg(feature = "image-import-raster")]
    pub fn from_webp(bytes: &[u8], color_space: ImageColorSpace) -> Result<Self, ImageDecodeError> {
        use ::image::codecs::webp::WebPDecoder;

        if bytes.len() > MAX_PNG_BYTES {
            return Err(ImageDecodeError::EncodedTooLarge {
                limit: MAX_PNG_BYTES,
            });
        }
        let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
        if decoder.has_animation() {
            return Err(ImageDecodeError::AnimatedNotSupported { format: "WebP" });
        }
        let extent = validate_raster_decoder(&mut decoder)?;
        let pixels = DynamicImage::from_decoder(decoder)?.into_rgba8().into_raw();
        Ok(Self::new(extent, ImageFormat::Rgba8, color_space, pixels)?)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/image_decode.rs"]
mod tests;
