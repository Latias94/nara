//! Bounded CPU fallback shared by asset sampling and incremental GPU uploads.
mod astc;
mod etc2;
use super::{
    ImageAssetCreateError as Error, ImageColorSpace, ImageFormat, ImageMip, MAX_IMPORT_DIMENSION,
    MAX_IMPORT_PIXELS, mip_byte_len,
};

/// Decodes one ETC2 or ASTC LDR block into the first `block_width² * 4` bytes, row-major.
/// Channel values retain their encoded transfer function. No allocation is required.
pub fn decode_mobile_block_rgba8(
    format: ImageFormat,
    block: &[u8],
    output: &mut [u8; 256],
) -> Result<(), Error> {
    let invalid = Error::InvalidBlock { format };
    let color = format
        .mobile_color_space()
        .ok_or(Error::UnsupportedBlockCodec { format })?;
    if block.len() != format.bytes_per_block() as usize {
        return Err(invalid);
    }
    match format {
        ImageFormat::Etc2Rgb8Unorm
        | ImageFormat::Etc2Rgb8UnormSrgb
        | ImageFormat::Etc2Rgba8Unorm
        | ImageFormat::Etc2Rgba8UnormSrgb => etc2::decode(block, output),
        _ => astc::decode(
            u128::from_le_bytes(block.try_into().map_err(|_| invalid)?),
            format.block_width() as usize,
            color == ImageColorSpace::Srgb,
            output,
        )
        .ok_or(invalid)?,
    }
    Ok(())
}

/// Expands one tightly packed ETC2 or ASTC mip, cropping partial edge blocks.
/// BC expansion additionally requires `mip-bake` and a block-aligned extent.
pub fn decode_block_compressed_to_rgba8(
    format: ImageFormat,
    mip: ImageMip<'_>,
) -> Result<Vec<u8>, Error> {
    let ImageMip { extent, bytes } = mip;
    if extent.pixel_count() == 0 {
        return Err(Error::ZeroExtent { extent });
    }
    if extent.width > MAX_IMPORT_DIMENSION
        || extent.height > MAX_IMPORT_DIMENSION
        || extent.pixel_count() > MAX_IMPORT_PIXELS
    {
        return Err(Error::MipExtentLimit { extent });
    }
    let expected = mip_byte_len(extent, format)?;
    if bytes.len() != expected {
        return Err(Error::PixelLengthMismatch {
            extent,
            expected,
            actual: bytes.len(),
        });
    }
    if format.mobile_color_space().is_none() {
        #[cfg(feature = "mip-bake")]
        if format != ImageFormat::Rgba8
            && extent.width.is_multiple_of(4)
            && extent.height.is_multiple_of(4)
        {
            return super::mipmap::decode_blocks(extent, bytes, format);
        }
        return Err(Error::UnsupportedBlockCodec { format });
    }
    let size = extent.pixel_count() as usize * 4;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(size)
        .map_err(|_| Error::AllocationFailed { bytes: size })?;
    pixels.resize(size, 0);
    let (width, height, side) = (
        extent.width as usize,
        extent.height as usize,
        format.block_width() as usize,
    );
    let columns = width.div_ceil(side);
    let mut tile = [0; 256];
    for (i, block) in bytes
        .chunks_exact(format.bytes_per_block() as usize)
        .enumerate()
    {
        decode_mobile_block_rgba8(format, block, &mut tile)?;
        let (x, y) = (i % columns * side, i / columns * side);
        let len = 4 * side.min(width - x);
        for row in 0..side.min(height - y) {
            let start = ((y + row) * width + x) * 4;
            pixels[start..start + len].copy_from_slice(&tile[row * side * 4..][..len]);
        }
    }
    Ok(pixels)
}

#[cfg(test)]
#[path = "../../tests/unit/mobile.rs"]
mod tests;
