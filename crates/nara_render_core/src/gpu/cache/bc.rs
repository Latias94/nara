use nara_asset::image::{ImageFormat, ImageMip};

use super::WgpuRenderError;

pub(super) const STRIP_BUDGET: usize = 256 * 1024;
pub(super) const ROW_ALIGNMENT: usize = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;

#[derive(Default)]
pub(super) struct StripDecoder {
    scratch: Option<Box<[u8]>>,
}

pub(super) struct Strip<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) pitch: u32,
    pub(super) rows: u32,
}

impl StripDecoder {
    pub(super) fn decode(
        &mut self,
        format: ImageFormat,
        mip: ImageMip<'_>,
        top: u32,
        remaining: usize,
    ) -> Result<Option<Strip<'_>>, WgpuRenderError> {
        let channels = match format {
            ImageFormat::Bc4 => 1,
            ImageFormat::Bc5 => 2,
            ImageFormat::Rgba8 | ImageFormat::Rgba16Float => {
                return Err(WgpuRenderError::InvalidTarget("expected compressed blocks"));
            }
            _ => 4,
        };
        let side = format.block_width() as usize;
        let width = mip.extent.width as usize;
        let pitch = aligned_pitch(width, channels)?;
        let rows = (STRIP_BUDGET.min(remaining) / pitch).min((mip.extent.height - top) as usize);
        if rows == 0 {
            return Ok(None);
        }
        let top = top as usize;
        let rows = if rows >= side
            && top.is_multiple_of(side)
            && rows < mip.extent.height as usize - top
        {
            rows / side * side
        } else {
            rows
        };
        if self.scratch.is_none() {
            let mut scratch = Vec::new();
            scratch
                .try_reserve_exact(STRIP_BUDGET)
                .map_err(|_| WgpuRenderError::Capacity("block staging strip"))?;
            scratch.resize(STRIP_BUDGET, 0);
            self.scratch = Some(scratch.into_boxed_slice());
        }
        let bytes = &mut self.scratch.as_mut().expect("allocated strip scratch")[..pitch * rows];
        let blocks_wide = width.div_ceil(side);
        let block_bytes = format.bytes_per_block() as usize;
        let bottom = top + rows;
        let mut decoded = [0; 256];
        for block_row in top / side..bottom.div_ceil(side) {
            for block_column in 0..blocks_wide {
                let offset = (block_row * blocks_wide + block_column) * block_bytes;
                let block = &mip.bytes[offset..offset + block_bytes];
                match format {
                    ImageFormat::Bc4 => bcdec_rs::bc4(block, &mut decoded, 4, false),
                    ImageFormat::Bc5 => bcdec_rs::bc5(block, &mut decoded, 8, false),
                    ImageFormat::Bc7 => bcdec_rs::bc7(block, &mut decoded, 16),
                    ImageFormat::Etc2Rgb8Unorm
                    | ImageFormat::Etc2Rgb8UnormSrgb
                    | ImageFormat::Etc2Rgba8Unorm
                    | ImageFormat::Etc2Rgba8UnormSrgb
                    | ImageFormat::Astc4x4Unorm
                    | ImageFormat::Astc4x4UnormSrgb
                    | ImageFormat::Astc6x6Unorm
                    | ImageFormat::Astc6x6UnormSrgb
                    | ImageFormat::Astc8x8Unorm
                    | ImageFormat::Astc8x8UnormSrgb => {
                        nara_asset::image::decode_mobile_block_rgba8(format, block, &mut decoded)
                            .map_err(|e| WgpuRenderError::Validation(e.to_string()))?
                    }
                    ImageFormat::Rgba8 | ImageFormat::Rgba16Float => {
                        return Err(WgpuRenderError::InvalidTarget("expected compressed blocks"));
                    }
                };
                let left = block_column * side;
                let valid = (width - left).min(side) * channels;
                let block_top = block_row * side;
                for row in top.max(block_top)..bottom.min(block_top + side) {
                    let source = (row - block_top) * channels * side;
                    let destination = (row - top) * pitch + left * channels;
                    bytes[destination..destination + valid]
                        .copy_from_slice(&decoded[source..source + valid]);
                }
            }
        }
        Ok(Some(Strip {
            bytes,
            pitch: pitch as u32,
            rows: rows as u32,
        }))
    }
}

pub(super) fn aligned_pitch(width: usize, channels: usize) -> Result<usize, WgpuRenderError> {
    width
        .checked_mul(channels)
        .and_then(|bytes| bytes.checked_next_multiple_of(ROW_ALIGNMENT))
        .filter(|&pitch| (1..=STRIP_BUDGET).contains(&pitch))
        .ok_or(WgpuRenderError::Capacity("block staging row"))
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/cache/bc.rs"]
mod tests;
