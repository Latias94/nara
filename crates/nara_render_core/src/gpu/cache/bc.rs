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
            ImageFormat::Bc7 => 4,
            ImageFormat::Rgba8 => return Err(WgpuRenderError::InvalidTarget("expected BC blocks")),
        };
        let width = mip.extent.width as usize;
        let pitch = aligned_pitch(width, channels)?;
        let rows = (STRIP_BUDGET.min(remaining) / pitch).min((mip.extent.height - top) as usize);
        if rows == 0 {
            return Ok(None);
        }
        let top = top as usize;
        let rows = if rows >= 4 && top.is_multiple_of(4) && rows < mip.extent.height as usize - top
        {
            rows / 4 * 4
        } else {
            rows
        };
        if self.scratch.is_none() {
            let mut scratch = Vec::new();
            scratch
                .try_reserve_exact(STRIP_BUDGET)
                .map_err(|_| WgpuRenderError::Capacity("BC staging strip"))?;
            scratch.resize(STRIP_BUDGET, 0);
            self.scratch = Some(scratch.into_boxed_slice());
        }
        let bytes = &mut self.scratch.as_mut().expect("allocated strip scratch")[..pitch * rows];
        let blocks_wide = width.div_ceil(4);
        let block_bytes = format.bytes_per_block() as usize;
        let bottom = top + rows;
        let mut decoded = [0; 64];
        for block_row in top / 4..bottom.div_ceil(4) {
            for block_column in 0..blocks_wide {
                let offset = (block_row * blocks_wide + block_column) * block_bytes;
                let block = &mip.bytes[offset..offset + block_bytes];
                match format {
                    ImageFormat::Bc4 => bcdec_rs::bc4(block, &mut decoded, 4, false),
                    ImageFormat::Bc5 => bcdec_rs::bc5(block, &mut decoded, 8, false),
                    ImageFormat::Bc7 => bcdec_rs::bc7(block, &mut decoded, 16),
                    ImageFormat::Rgba8 => unreachable!("the format has been validated"),
                };
                let left = block_column * 4;
                let valid = (width - left).min(4) * channels;
                let block_top = block_row * 4;
                for row in top.max(block_top)..bottom.min(block_top + 4) {
                    let source = (row - block_top) * channels * 4;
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
        .ok_or(WgpuRenderError::Capacity("BC staging row"))
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/cache/bc.rs"]
mod tests;
