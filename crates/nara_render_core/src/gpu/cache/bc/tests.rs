use super::*;
use nara_asset::image::ImageExtent;

#[test]
fn strips_match_reference_blocks_at_every_texel() {
    let mut decoder = StripDecoder::default();
    for (format, channels) in [
        (ImageFormat::Bc4, 1),
        (ImageFormat::Bc5, 2),
        (ImageFormat::Bc7, 4),
    ] {
        for (width, height) in [(8, 8), (6, 4), (3, 2), (1, 1), (4096_u32, 4096_u32)] {
            let extent = ImageExtent::new(width, height);
            let blocks_wide = width.div_ceil(4) as usize;
            let blocks_high = height.div_ceil(4) as usize;
            let block_bytes = format.bytes_per_block() as usize;
            let patterns: [[u8; 16]; 11] = std::array::from_fn(|pattern| {
                std::array::from_fn(|index| {
                    if index == 0 && format == ImageFormat::Bc7 {
                        64
                    } else {
                        (pattern * 53 + index * 37) as u8
                    }
                })
            });
            let reference = patterns.map(|block| {
                let mut decoded = [0; 64];
                match format {
                    ImageFormat::Bc4 => bcdec_rs::bc4(&block, &mut decoded, 4, false),
                    ImageFormat::Bc5 => bcdec_rs::bc5(&block, &mut decoded, 8, false),
                    ImageFormat::Bc7 => bcdec_rs::bc7(&block, &mut decoded, 16),
                    ImageFormat::Rgba8 => unreachable!(),
                }
                decoded
            });
            let pattern_at = |row: usize, column: usize| (row * 3 + column) % patterns.len();
            let blocks: Vec<_> = (0..blocks_high)
                .flat_map(|row| {
                    (0..blocks_wide).flat_map(move |column| {
                        let pattern = patterns[pattern_at(row, column)];
                        pattern.into_iter().take(block_bytes)
                    })
                })
                .collect();
            let mut top = 0;
            while top < height {
                let budget = if height < 10 {
                    ROW_ALIGNMENT
                } else {
                    STRIP_BUDGET
                };
                let strip = decoder
                    .decode(
                        format,
                        ImageMip {
                            extent,
                            bytes: &blocks,
                        },
                        top,
                        budget,
                    )
                    .unwrap()
                    .unwrap();
                assert!(strip.bytes.len() <= budget);
                assert_eq!(strip.pitch as usize % ROW_ALIGNMENT, 0);
                for (local_row, row) in strip.bytes.chunks_exact(strip.pitch as usize).enumerate() {
                    let row_index = top as usize + local_row;
                    let texels = row[..width as usize * channels].chunks_exact(channels);
                    for (column, texel) in texels.enumerate() {
                        let block = &reference[pattern_at(row_index / 4, column / 4)];
                        let offset = (row_index % 4 * 4 + column % 4) * channels;
                        assert_eq!(texel, &block[offset..offset + channels]);
                    }
                }
                top += strip.rows;
            }
            assert_eq!(decoder.scratch.as_ref().unwrap().len(), STRIP_BUDGET);
        }
    }
}
