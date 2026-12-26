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
                    _ => unreachable!("test covers BC blocks"),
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

#[test]
fn mobile_strips_crop_partial_blocks_with_one_row_per_frame() {
    use nara_asset::image::decode_block_compressed_to_rgba8;
    let mut decoder = StripDecoder::default();
    for format in [
        ImageFormat::Etc2Rgb8Unorm,
        ImageFormat::Etc2Rgba8UnormSrgb,
        ImageFormat::Astc4x4Unorm,
        ImageFormat::Astc6x6UnormSrgb,
        ImageFormat::Astc8x8Unorm,
    ] {
        let side = format.block_width();
        let extent = ImageExtent::new(side + 1, side + 3);
        let mut bytes = Vec::new();
        for v in [17, 34, 51, 68] {
            let block = [
                252, 253, 255, 255, 255, 255, 255, 255, 0, v, 0, v, 0, v, 255, 255,
            ];
            bytes.extend_from_slice(&block[16 - format.bytes_per_block() as usize..]);
        }
        let mip = ImageMip {
            extent,
            bytes: &bytes,
        };
        let reference = decode_block_compressed_to_rgba8(format, mip).unwrap();
        let pitch = extent.width as usize * 4;
        for y in 0..extent.height {
            let strip = decoder
                .decode(format, mip, y, ROW_ALIGNMENT)
                .unwrap()
                .unwrap();
            assert_eq!(strip.rows, 1);
            assert_eq!(
                &strip.bytes[..pitch],
                &reference[y as usize * pitch..][..pitch]
            );
        }
    }
    let invalid = ImageMip {
        extent: ImageExtent::new(4, 4),
        bytes: &[0; 16],
    };
    assert!(
        decoder
            .decode(ImageFormat::Astc4x4Unorm, invalid, 0, ROW_ALIGNMENT)
            .is_err()
    );
    let hdr_mip = ImageMip {
        extent: ImageExtent::new(1, 1),
        bytes: &[0; 8],
    };
    assert!(matches!(
        decoder.decode(ImageFormat::Rgba16Float, hdr_mip, 0, ROW_ALIGNMENT),
        Err(WgpuRenderError::InvalidTarget("expected compressed blocks"))
    ));
}
