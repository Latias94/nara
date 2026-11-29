use nara_asset::image::{ImageFormat, ImageMip};

use super::WgpuRenderError;

pub(super) fn expand(format: ImageFormat, mip: ImageMip<'_>) -> Result<Vec<u8>, WgpuRenderError> {
    let channels = match format {
        ImageFormat::Bc4 => 1,
        ImageFormat::Bc5 => 2,
        ImageFormat::Bc7 => 4,
        ImageFormat::Rgba8 => return Err(WgpuRenderError::InvalidTarget("expected BC blocks")),
    };
    let width = mip.extent.width as usize;
    let height = mip.extent.height as usize;
    let length = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(channels))
        .ok_or(WgpuRenderError::Capacity("expanded BC mip"))?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(length)
        .map_err(|_| WgpuRenderError::Capacity("expanded BC mip"))?;
    result.resize(length, 0);
    let blocks_wide = width.div_ceil(4);
    let mut decoded = [0; 64];
    for (index, block) in mip
        .bytes
        .chunks_exact(format.bytes_per_block() as usize)
        .enumerate()
    {
        match format {
            ImageFormat::Bc4 => bcdec_rs::bc4(block, &mut decoded, 4, false),
            ImageFormat::Bc5 => bcdec_rs::bc5(block, &mut decoded, 8, false),
            ImageFormat::Bc7 => bcdec_rs::bc7(block, &mut decoded, 16),
            ImageFormat::Rgba8 => unreachable!("the format has been validated"),
        };
        let left = index % blocks_wide * 4;
        let top = index / blocks_wide * 4;
        let valid_row = (width - left).min(4) * channels;
        for (index, row) in decoded
            .chunks_exact(channels * 4)
            .take((height - top).min(4))
            .enumerate()
        {
            let start = ((top + index) * width + left) * channels;
            result[start..start + valid_row].copy_from_slice(&row[..valid_row]);
        }
    }
    Ok(result)
}
