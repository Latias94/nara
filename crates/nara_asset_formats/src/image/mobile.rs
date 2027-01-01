//! Bounded CPU block encoders and fallback decoders for mobile texture formats.
mod astc;
mod astc_encode;
mod etc2;
mod etc2_encode;
use super::{
    ImageAssetCreateError as Error, ImageColorSpace, ImageExtent, ImageFormat, ImageMip,
    layout::validate_mip, mip_byte_len,
};

fn validate_encoder(format: ImageFormat) -> Result<(), Error> {
    if format.block_width() != 4 || format.mobile_color_space().is_none() {
        return Err(Error::UnsupportedBlockCodec { format });
    }
    Ok(())
}

/// Encodes a tightly packed 4x4 RGBA8 tile without changing its transfer function.
/// The output must hold exactly one ETC2 RGB8, ETC2 RGBA8 or ASTC 4x4 block.
/// ETC2 RGB8 discards alpha. Compression is lossy, including some ETC2 solid colors.
pub fn encode_mobile_block_rgba8(
    format: ImageFormat,
    rgba_tile: &[u8],
    output: &mut [u8],
) -> Result<(), Error> {
    validate_encoder(format)?;
    let invalid = Error::InvalidBlock { format };
    let tile: &[u8; 64] = rgba_tile.try_into().map_err(|_| invalid)?;
    if output.len() != format.bytes_per_block() as usize {
        return Err(invalid);
    }
    match format {
        ImageFormat::Etc2Rgb8Unorm | ImageFormat::Etc2Rgb8UnormSrgb => {
            output.copy_from_slice(&etc2_encode::encode_etc2_rgb8_block(tile));
        }
        ImageFormat::Etc2Rgba8Unorm | ImageFormat::Etc2Rgba8UnormSrgb => {
            output.copy_from_slice(&etc2_encode::encode_etc2_rgba8_block(tile));
        }
        ImageFormat::Astc4x4Unorm | ImageFormat::Astc4x4UnormSrgb => {
            let srgb = format == ImageFormat::Astc4x4UnormSrgb;
            output.copy_from_slice(&astc_encode::encode_astc_4x4_block(tile, srgb));
        }
        _ => return Err(Error::UnsupportedBlockCodec { format }),
    }
    Ok(())
}

/// Encodes one RGBA8 mip in row-major block order, replicating the final row and column
/// to pad partial 4x4 blocks. The caller supplies bytes in the target color space.
pub fn encode_rgba8_to_mobile_mip(
    format: ImageFormat,
    extent: ImageExtent,
    rgba: &[u8],
) -> Result<Vec<u8>, Error> {
    validate_encoder(format)?;
    validate_mip(extent, ImageFormat::Rgba8, rgba)?;
    let size = mip_byte_len(extent, format)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Error::AllocationFailed { bytes: size })?;
    bytes.resize(size, 0);
    let (width, height) = (extent.width as usize, extent.height as usize);
    let columns = width.div_ceil(4);
    let mut tile = [0; 64];
    for (index, block) in bytes
        .chunks_exact_mut(format.bytes_per_block() as usize)
        .enumerate()
    {
        let (left, top) = (index % columns * 4, index / columns * 4);
        for (i, pixel) in tile.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (left + i % 4).min(width - 1);
            let y = (top + i / 4).min(height - 1);
            let start = (y * width + x) * 4;
            pixel.copy_from_slice(&rgba[start..start + 4]);
        }
        encode_mobile_block_rgba8(format, &tile, block)?;
    }
    Ok(bytes)
}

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
        ImageFormat::Astc4x4Unorm
        | ImageFormat::Astc4x4UnormSrgb
        | ImageFormat::Astc6x6Unorm
        | ImageFormat::Astc6x6UnormSrgb
        | ImageFormat::Astc8x8Unorm
        | ImageFormat::Astc8x8UnormSrgb => astc::decode(
            u128::from_le_bytes(block.try_into().map_err(|_| invalid)?),
            format.block_width() as usize,
            color == ImageColorSpace::Srgb,
            output,
        )
        .ok_or(invalid)?,
        _ => return Err(Error::UnsupportedBlockCodec { format }),
    }
    Ok(())
}

/// Expands one tightly packed BC4, BC5, BC7, ETC2 or ASTC mip, cropping partial edge blocks.
pub fn decode_block_compressed_to_rgba8(
    format: ImageFormat,
    mip: ImageMip<'_>,
) -> Result<Vec<u8>, Error> {
    let ImageMip { extent, bytes } = mip;
    validate_mip(extent, format, bytes)?;
    let bc = matches!(
        format,
        ImageFormat::Bc4 | ImageFormat::Bc5 | ImageFormat::Bc7
    );
    if !bc && format.mobile_color_space().is_none() {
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
        if bc {
            super::bc::decode(format, block, &mut tile);
        } else {
            decode_mobile_block_rgba8(format, block, &mut tile)?;
        }
        let (x, y) = (i % columns * side, i / columns * side);
        let len = 4 * side.min(width - x);
        for row in 0..side.min(height - y) {
            let start = ((y + row) * width + x) * 4;
            pixels[start..start + len].copy_from_slice(&tile[row * side * 4..][..len]);
        }
    }
    Ok(pixels)
}

/// Decodes the alpha channel of a block-compressed mip at hardware UNORM16 precision.
/// ASTC interpolates LDR alpha directly in UNORM16 (`0..=65535`), while BC/ETC2 decode to UNORM8
/// (`a8 * 257`). Comparing `a16 >= u16::from(cutoff) * 257` matches the GPU alpha-test predicate.
#[cfg(all(feature = "authoring", feature = "image-import", feature = "mip-bake"))]
pub(super) fn decode_block_compressed_alpha_unorm16(
    format: ImageFormat,
    mip: ImageMip<'_>,
) -> Result<Vec<u16>, Error> {
    let ImageMip { extent, bytes } = mip;
    validate_mip(extent, format, bytes)?;
    let is_astc = matches!(
        format,
        ImageFormat::Astc4x4Unorm
            | ImageFormat::Astc4x4UnormSrgb
            | ImageFormat::Astc6x6Unorm
            | ImageFormat::Astc6x6UnormSrgb
            | ImageFormat::Astc8x8Unorm
            | ImageFormat::Astc8x8UnormSrgb
    );
    if !is_astc {
        let decoded = decode_block_compressed_to_rgba8(format, mip)?;
        let count = extent.pixel_count() as usize;
        let mut alpha = Vec::new();
        alpha
            .try_reserve_exact(count)
            .map_err(|_| Error::AllocationFailed {
                bytes: count.saturating_mul(std::mem::size_of::<u16>()),
            })?;
        alpha.extend(
            decoded
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u16::from(p[3]) * 257),
        );
        return Ok(alpha);
    }
    let color = format
        .mobile_color_space()
        .ok_or(Error::UnsupportedBlockCodec { format })?;
    let invalid = Error::InvalidBlock { format };
    let count = extent.pixel_count() as usize;
    let mut alpha = Vec::new();
    alpha
        .try_reserve_exact(count)
        .map_err(|_| Error::AllocationFailed {
            bytes: count.saturating_mul(std::mem::size_of::<u16>()),
        })?;
    alpha.resize(count, 0);
    let (width, height, side) = (
        extent.width as usize,
        extent.height as usize,
        format.block_width() as usize,
    );
    let columns = width.div_ceil(side);
    let mut tile = [0u16; 64];
    for (i, block) in bytes
        .chunks_exact(format.bytes_per_block() as usize)
        .enumerate()
    {
        astc::decode_alpha_unorm16(
            u128::from_le_bytes(block.try_into().map_err(|_| invalid)?),
            side,
            color == ImageColorSpace::Srgb,
            &mut tile,
        )
        .ok_or(invalid)?;
        let (x, y) = (i % columns * side, i / columns * side);
        let len = side.min(width - x);
        for row in 0..side.min(height - y) {
            let start = (y + row) * width + x;
            alpha[start..start + len].copy_from_slice(&tile[row * side..][..len]);
        }
    }
    Ok(alpha)
}

#[cfg(test)]
#[path = "../../tests/unit/mobile.rs"]
mod tests;
