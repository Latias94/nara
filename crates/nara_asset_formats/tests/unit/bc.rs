use crate::image::{ImageExtent, ImageFormat::*, ImageMip, decode_block_compressed_to_rgba8};

#[test]
fn shipping_blocks_crop_and_fill_missing_channels() {
    let extent = ImageExtent::new(5, 3);
    for format in [Bc4, Bc5, Bc7] {
        let mut blocks = vec![0; 2 * format.bytes_per_block() as usize];
        let mut expected = Vec::new();
        for (i, block) in blocks
            .chunks_exact_mut(format.bytes_per_block() as usize)
            .enumerate()
        {
            if format == Bc7 {
                // Mode 6, both endpoints black or white, including alpha.
                block.fill(255 * i as u8);
                block[0] = 0x40 | ((i as u8) << 7);
            } else {
                block[0] = 100 + i as u8;
                if format == Bc5 {
                    block[8] = 200;
                }
            }
        }
        for _ in 0..3 {
            for i in [0, 0, 0, 0, 1] {
                expected.extend(match format {
                    Bc4 => [100 + i, 0, 0, 255],
                    Bc5 => [100 + i, 200, 0, 255],
                    _ => [255 * i; 4],
                });
            }
        }
        let decode = |bytes| decode_block_compressed_to_rgba8(format, ImageMip { extent, bytes });
        assert_eq!(decode(&blocks).unwrap(), expected);
        assert!(decode(&blocks[1..]).is_err());
    }
    assert_eq!(
        decode_block_compressed_to_rgba8(
            Bc7,
            ImageMip {
                extent: ImageExtent::new(1, 1),
                bytes: &[0; 16]
            }
        )
        .unwrap(),
        [0; 4]
    );
}

#[cfg(feature = "mip-bake")]
#[test]
fn all_modes_partitions_rotations_and_index_selections_match_reference() {
    use block_compression::decode::decompress_blocks_as_rgba8;
    let mut seed = 0x12345678u32;
    for format in [Bc4, Bc5, Bc7] {
        let variant = crate::image::mipmap::bc_variant(format).unwrap();
        for mode in 0..8 {
            for field in 0..64u128 {
                let mut blocks = vec![0; 4 * format.bytes_per_block() as usize];
                for byte in &mut blocks {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *byte = (seed >> 24) as u8;
                }
                if format == Bc7 {
                    // Force every legal partition and both index selections for mode 4.
                    let width = [4, 6, 6, 6, 3, 2, 0, 6][mode];
                    for block in blocks.as_chunks_mut::<16>().0 {
                        let shift = mode + 1 + width;
                        let mut bits = u128::from_le_bytes(*block) >> shift << shift;
                        bits |= (1 << mode) | ((field & ((1 << width) - 1)) << (mode + 1));
                        *block = bits.to_le_bytes();
                    }
                }
                let mut reference = [0; 256];
                decompress_blocks_as_rgba8(variant, 8, 8, &blocks, &mut reference);
                if format != Bc7 {
                    // The reference writes zero for absent alpha, GPU sampling returns one.
                    for pixel in reference.as_chunks_mut::<4>().0 {
                        pixel[3] = 255;
                    }
                }
                for (width, height) in [(8, 8), (5, 7), (7, 6)] {
                    let extent = ImageExtent::new(width, height);
                    let got = decode_block_compressed_to_rgba8(
                        format,
                        ImageMip {
                            extent,
                            bytes: &blocks,
                        },
                    )
                    .unwrap();
                    let stride = width as usize * 4;
                    assert_eq!(got.len(), stride * height as usize);
                    for (row, expected) in
                        got.chunks_exact(stride).zip(reference.as_chunks::<32>().0)
                    {
                        assert_eq!(
                            row,
                            &expected[..stride],
                            "{format:?} mode {mode} field {field}"
                        );
                    }
                }
            }
        }
    }
}
