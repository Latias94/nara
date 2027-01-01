use super::*;
use crate::image::{ImageAsset, ImageFormat::*, MAX_IMPORT_DIMENSION};

const MOBILE: [ImageFormat; 10] = [
    Etc2Rgb8Unorm,
    Etc2Rgb8UnormSrgb,
    Etc2Rgba8Unorm,
    Etc2Rgba8UnormSrgb,
    Astc4x4Unorm,
    Astc4x4UnormSrgb,
    Astc6x6Unorm,
    Astc6x6UnormSrgb,
    Astc8x8Unorm,
    Astc8x8UnormSrgb,
];
const ENCODABLE: [ImageFormat; 6] = [
    Etc2Rgb8Unorm,
    Etc2Rgb8UnormSrgb,
    Etc2Rgba8Unorm,
    Etc2Rgba8UnormSrgb,
    Astc4x4Unorm,
    Astc4x4UnormSrgb,
];
const VOID: [u8; 16] = [
    252, 253, 255, 255, 255, 255, 255, 255, 0, 17, 1, 99, 2, 201, 3, 251,
];

#[cfg(feature = "mip-bake")]
#[test]
fn compress_preserves_flags_and_encodes_every_partial_mip_in_the_source_color_space() {
    use crate::image::{ImageFlags, ImageMipFilter};
    let extent = ImageExtent {
        width: 7,
        height: 5,
    };
    for format in ENCODABLE {
        let color = format.mobile_color_space().unwrap();
        let other = match color {
            ImageColorSpace::Linear => ImageColorSpace::Srgb,
            ImageColorSpace::Srgb => ImageColorSpace::Linear,
        };
        let source = |space| ImageAsset::new(extent, Rgba8, space, (0..140).collect()).unwrap();
        assert!(matches!(
            source(other).compress(format),
            Err(Error::InvalidColor { .. })
        ));
        let original = source(color)
            .with_flags(ImageFlags::PREMULTIPLIED_ALPHA)
            .generate_mips(ImageMipFilter::Color)
            .unwrap();
        let baked = original.clone().compress(format).unwrap();
        assert_eq!(baked.flags(), original.flags());
        assert_eq!(baked.mip_level_count(), extent.mip_level_count());
        for (rgba, packed) in original.mips().zip(baked.mips()) {
            assert_eq!(rgba.extent, packed.extent);
            assert_eq!(
                packed.bytes,
                encode_rgba8_to_mobile_mip(format, rgba.extent, rgba.bytes).unwrap()
            );
        }
    }
}

#[test]
fn encoders_preserve_representable_solids_and_rgb8_discards_alpha() {
    for format in ENCODABLE {
        for color in [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [255, 0, 0, 17],
            [70, 87, 104, 98],
            [84, 101, 117, 231],
        ] {
            let mut block = vec![0; format.bytes_per_block() as usize];
            encode_mobile_block_rgba8(format, &color.repeat(16), &mut block).unwrap();
            if matches!(format, Astc4x4Unorm | Astc4x4UnormSrgb) {
                assert_eq!(block[..8], VOID[..8]);
            }
            let mut decoded = [0; 256];
            decode_mobile_block_rgba8(format, &block, &mut decoded).unwrap();
            let mut expected = color;
            if block.len() == 8 {
                expected[3] = 255;
            }
            assert_eq!(decoded[..64], expected.repeat(16), "{format:?}");
        }
    }
}

#[test]
fn etc2_selects_both_split_directions_and_base_precisions() {
    for (differential, a, b) in [
        (false, [70, 87, 104, 255], [172, 189, 206, 255]),
        (true, [84, 101, 117, 255], [92, 109, 125, 255]),
    ] {
        for flip in [false, true] {
            let mut tile = [0; 64];
            for (i, p) in tile.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let coordinate = if flip { i / 4 } else { i % 4 };
                *p = if coordinate < 2 { a } else { b };
            }
            let mut block = [0; 8];
            encode_mobile_block_rgba8(Etc2Rgb8Unorm, &tile, &mut block).unwrap();
            assert_eq!(block[3] & 1 != 0, flip);
            assert_eq!(block[3] & 2 != 0, differential);
            let mut decoded = [0; 256];
            decode_mobile_block_rgba8(Etc2Rgb8Unorm, &block, &mut decoded).unwrap();
            assert_eq!(decoded[..64], tile);
        }
    }
}

#[test]
fn astc_direct_endpoints_preserve_opposing_channels_and_weight_order() {
    for format in [Astc4x4Unorm, Astc4x4UnormSrgb] {
        let mut tile = [0; 64];
        for (i, pixel) in tile.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let t = i as u8 * 17;
            *pixel = [255 - t, t, 255 - t, t];
        }
        let mut block = [0; 16];
        encode_mobile_block_rgba8(format, &tile, &mut block).unwrap();
        let bits = u128::from_le_bytes(block);
        assert_eq!(bits & 0x7ff, 0x242);
        assert_eq!((bits >> 11) & 3, 0);
        assert_eq!((bits >> 13) & 15, 12);
        let mut decoded = [0; 256];
        decode_mobile_block_rgba8(format, &block, &mut decoded).unwrap();
        assert!(tile.iter().zip(decoded).all(|(&a, b)| a.abs_diff(b) <= 4));
    }
}

fn round_trip(format: ImageFormat, extent: ImageExtent, pixels: &[u8]) -> Vec<u8> {
    let bytes = encode_rgba8_to_mobile_mip(format, extent, pixels).unwrap();
    assert_eq!(bytes.len(), mip_byte_len(extent, format).unwrap());
    let mip = ImageMip {
        extent,
        bytes: &bytes,
    };
    let decoded = decode_block_compressed_to_rgba8(format, mip).unwrap();
    assert_eq!(decoded.len(), pixels.len());
    decoded
}

#[test]
fn smooth_color_and_alpha_ramps_exceed_thirty_db_per_channel() {
    let extent = ImageExtent::new(40, 40);
    for format in ENCODABLE {
        for alpha_only in [false, true] {
            if alpha_only && format.bytes_per_block() == 8 {
                continue;
            }
            let mut pixels = Vec::new();
            for y in 0..extent.height {
                for x in 0..extent.width {
                    let pixel = if alpha_only {
                        [33, 99, 165, ((x + 2 * y) * 255 / 117) as u8]
                    } else {
                        [
                            (x * 255 / 39) as u8,
                            (y * 255 / 39) as u8,
                            ((x + y) * 255 / 78) as u8,
                            255,
                        ]
                    };
                    pixels.extend_from_slice(&pixel);
                }
            }
            let decoded = round_trip(format, extent, &pixels);
            for c in 0..4 {
                let squared_error: f64 = pixels
                    .iter()
                    .zip(&decoded)
                    .skip(c)
                    .step_by(4)
                    .map(|(&a, &b)| f64::from(a.abs_diff(b)).powi(2))
                    .sum();
                let mse = squared_error / extent.pixel_count() as f64;
                let psnr = 10.0 * (255.0 * 255.0 / mse).log10();
                assert!(
                    psnr > 30.0,
                    "{format:?}, alpha_only={alpha_only}, channel {c}: {psnr} dB"
                );
            }
        }
    }
}

#[test]
fn solid_edge_blocks_keep_their_exact_colors_and_dimensions() {
    for extent in [ImageExtent::new(1, 1), ImageExtent::new(5, 7)] {
        let mut pixels = Vec::new();
        for y in 0..extent.height {
            for x in 0..extent.width {
                let color = match (x / 4, y / 4) {
                    (0, 0) => [255, 0, 0, 255],
                    (1, 0) => [0, 255, 0, 255],
                    (0, 1) => [0, 0, 255, 255],
                    _ => [17, 34, 51, 255],
                };
                pixels.extend_from_slice(&color);
            }
        }
        for format in ENCODABLE {
            assert_eq!(round_trip(format, extent, &pixels), pixels);
        }
    }
}

#[test]
fn partial_blocks_replicate_the_last_texel_before_cropping() {
    for format in ENCODABLE {
        for extent in [ImageExtent::new(1, 1), ImageExtent::new(5, 7)] {
            let mut pixels = Vec::new();
            let mut padded = Vec::new();
            let aligned = ImageExtent::new(
                extent.width.next_multiple_of(4),
                extent.height.next_multiple_of(4),
            );
            for y in 0..aligned.height {
                for x in 0..aligned.width {
                    let u = x.min(extent.width - 1);
                    let v = y.min(extent.height - 1);
                    let value = (17 * (u + v)) as u8;
                    let pixel = [value, value, value, 255];
                    padded.extend_from_slice(&pixel);
                    if u == x && v == y {
                        pixels.extend_from_slice(&pixel);
                    }
                }
            }
            assert_eq!(
                encode_rgba8_to_mobile_mip(format, extent, &pixels).unwrap(),
                encode_rgba8_to_mobile_mip(format, aligned, &padded).unwrap()
            );
            let decoded = round_trip(format, extent, &pixels);
            assert!(
                pixels
                    .iter()
                    .zip(decoded)
                    .all(|(&a, b)| a.abs_diff(b) <= 16)
            );
        }
    }
}

#[test]
fn encoding_rejects_invalid_formats_buffer_lengths_and_resource_limits() {
    for format in [Rgba8, Rgba16Float, Bc4, Bc7, Astc6x6Unorm, Astc8x8UnormSrgb] {
        let unsupported = Error::UnsupportedBlockCodec { format };
        assert_eq!(
            encode_mobile_block_rgba8(format, &[0; 64], &mut [0; 16]),
            Err(unsupported)
        );
        assert_eq!(
            encode_rgba8_to_mobile_mip(format, ImageExtent::new(1, 1), &[0; 4]),
            Err(unsupported)
        );
    }
    for format in ENCODABLE {
        let size = format.bytes_per_block() as usize;
        let mut block = [99; 17];
        for (input, output) in [(63, size), (65, size), (64, size - 1), (64, size + 1)] {
            assert_eq!(
                encode_mobile_block_rgba8(format, &[0; 65][..input], &mut block[..output]),
                Err(Error::InvalidBlock { format })
            );
            assert_eq!(block, [99; 17]);
        }
        let extent = ImageExtent::new(0, 1);
        assert_eq!(
            encode_rgba8_to_mobile_mip(format, extent, &[]),
            Err(Error::ZeroExtent { extent })
        );
        for extent in [
            ImageExtent::new(MAX_IMPORT_DIMENSION + 1, 1),
            ImageExtent::new(4096, 4097),
        ] {
            assert_eq!(
                encode_rgba8_to_mobile_mip(format, extent, &[]),
                Err(Error::MipExtentLimit { extent })
            );
        }
        let extent = ImageExtent::new(5, 7);
        assert_eq!(
            encode_rgba8_to_mobile_mip(format, extent, &[0; 139]),
            Err(Error::PixelLengthMismatch {
                extent,
                expected: 140,
                actual: 139
            })
        );
    }
}

#[test]
fn mobile_block_decoder_handles_arbitrary_bits_without_panicking() {
    let void = u128::from_le_bytes(VOID);
    let dual_plane = 0x3ba7f542c65073361e1590540de0a5be_u128;
    let edges = [
        0,
        u128::MAX,
        void,
        void ^ (1 << 9),
        void ^ (1 << 10),
        void ^ (1 << 63),
        dual_plane | (2 << 11),
        dual_plane | (3 << 11),
    ];
    let mut seed = 0x90befffa23a56f72d93017fc2c513847_u128;
    let random = (0..4096).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    });
    for bits in edges.into_iter().chain(random) {
        let block = bits.to_le_bytes();
        for format in MOBILE {
            let bytes = &block[..format.bytes_per_block() as usize];
            if let Err(error) = decode_mobile_block_rgba8(format, bytes, &mut [0; 256]) {
                assert!(
                    matches!(error, Error::InvalidBlock { format: reported } if reported == format),
                    "{format:?} {bits:032x}: {error:?}"
                );
            }
        }
    }
}

#[test]
fn mobile_edges_are_padded_on_disk_and_cropped_for_cpu_sampling() {
    for (i, format) in MOBILE.into_iter().enumerate() {
        let side = [4, 4, 4, 6, 8][i / 2];
        let size = if i < 2 { 8 } else { 16 };
        let extent = ImageExtent::new(side * 2 + 1, side + 1);
        let space = if i % 2 == 0 {
            ImageColorSpace::Linear
        } else {
            ImageColorSpace::Srgb
        };
        assert_eq!(format.block_width(), side);
        assert_eq!(format.bytes_per_block(), size as u32);
        let bytes = VOID[..size].repeat(6);
        let image = ImageAsset::new(extent, format, space, bytes.clone()).unwrap();
        assert!(
            ImageAsset::new(
                extent,
                format,
                if i % 2 == 0 {
                    ImageColorSpace::Srgb
                } else {
                    ImageColorSpace::Linear
                },
                bytes
            )
            .is_err()
        );
        let rgba = image.decode_base_rgba8().unwrap();
        assert_eq!(rgba.pixels().len(), extent.pixel_count() as usize * 4);
        assert_eq!(rgba.color_space(), space);
        if i >= 4 {
            assert_eq!(
                rgba.pixels(),
                [17, 99, 201, 251].repeat(extent.pixel_count() as usize)
            );
        }
        for len in [size - 1, size + 1] {
            let bytes = vec![0; len];
            assert!(decode_mobile_block_rgba8(format, &bytes, &mut [0; 256]).is_err());
            assert!(
                decode_block_compressed_to_rgba8(
                    format,
                    ImageMip {
                        extent: ImageExtent::new(1, 1),
                        bytes: &bytes
                    }
                )
                .is_err()
            );
        }
    }
}

#[test]
fn astc_rejects_reserved_modes_hdr_and_bad_void_bounds() {
    let mut hdr = VOID;
    hdr[1] = 255;
    let mut inverted = VOID;
    inverted[7] = 0;
    for block in [
        [0; 16],
        hdr,
        inverted,
        (0x3b9da5d3e73e4af217a45d82168041cf_u128).to_le_bytes(),
    ] {
        assert!(decode_mobile_block_rgba8(Astc4x4Unorm, &block, &mut [0; 256]).is_err());
    }
}

#[test]
fn astc_ldr_weight_infill_and_partition_vectors() {
    // Random blocks cross-checked with rusty_dds 0.11.6 scalar reference, UNORM8.
    for (format, bits, first, inside, last) in [
        (
            Astc4x4Unorm,
            0x3b9da5d3e73e4af217a45d82168001cfu128,
            [43, 43, 43, 255],
            [17, 17, 17, 255],
            [43, 43, 43, 255],
        ),
        (
            Astc4x4Unorm,
            0x3ba7f542c65073361e1590540de0a5be,
            [123, 122, 123, 121],
            [123, 122, 123, 125],
            [121, 121, 121, 142],
        ),
        (
            Astc6x6Unorm,
            0x81e553c725e7da2911310b3475c56a01,
            [24, 107, 181, 33],
            [17, 77, 130, 128],
            [18, 84, 143, 105],
        ),
        (
            Astc8x8Unorm,
            0xc112ac005b4d5526cd9c85eb7108cf0d,
            [38, 44, 214, 255],
            [57, 157, 157, 206],
            [38, 44, 214, 255],
        ),
        (
            Astc8x8Unorm,
            0x21cd8be59b2b260837750a954004597f,
            [120, 120, 120, 255],
            [114, 114, 114, 255],
            [163, 163, 163, 255],
        ),
    ] {
        let mut out = [0; 256];
        decode_mobile_block_rgba8(format, &bits.to_le_bytes(), &mut out).unwrap();
        let side = format.block_width() as usize;
        let pixels = out.as_chunks::<4>().0;
        assert_eq!(
            [pixels[0], pixels[side + 1], pixels[side * side - 1]],
            [first, inside, last]
        );
    }
}

#[test]
fn etc2_individual_differential_and_eac_selectors_are_column_major() {
    let mut out = [0; 256];
    decode_mobile_block_rgba8(Etc2Rgb8Unorm, &[0x44, 0x55, 0x66, 0, 0, 0, 0, 0], &mut out).unwrap();
    assert_eq!(out[..64], [70, 87, 104, 255].repeat(16));
    let mut block = [
        128, 0x20, 0x1c, 0, 0, 0, 0, 0, 0x81, 0x87, 0x80, 2, 0, 2, 0, 1,
    ];
    decode_mobile_block_rgba8(Etc2Rgba8UnormSrgb, &block, &mut out).unwrap();
    assert_eq!(&out[..4], &[140, 140, 140, 122]);
    assert_eq!(&out[16..20], &[130, 130, 130, 156]);
    assert_eq!(&out[8..12], &[142, 125, 134, 122]);
    block[1] = 0;
    decode_mobile_block_rgba8(Etc2Rgba8Unorm, &block, &mut out).unwrap();
    assert!(out[..64].as_chunks::<4>().0.iter().all(|p| p[3] == 128));
}

#[test]
fn etc2_overflow_selects_t_h_and_planar_modes() {
    let mut out = [0; 256];
    for (block, expected) in [
        ([4, 0x12, 0x34, 0x52, 0, 0, 0, 0], [0, 17, 34, 255]),
        ([0, 4, 0, 2, 0, 0, 0, 0], [6, 6, 6, 255]),
    ] {
        decode_mobile_block_rgba8(Etc2Rgb8Unorm, &block, &mut out).unwrap();
        assert_eq!(out[..64], expected.repeat(16));
    }
    decode_mobile_block_rgba8(Etc2Rgb8Unorm, &[0, 0, 4, 0x7f, 0, 0, 0, 63], &mut out).unwrap();
    for (i, p) in out[..64].as_chunks::<4>().0.iter().enumerate() {
        let ramp = [0, 64, 128, 191];
        assert_eq!(*p, [ramp[i % 4], 0, ramp[i / 4], 255]);
    }
}

#[cfg(feature = "cooked-portable")]
#[test]
fn nimg_v1_mobile_directory_round_trips_and_rejects_bad_ranges() {
    use crate::image::{NimgCompression, NimgEncodeOptions};
    for (index, format) in MOBILE.into_iter().enumerate() {
        let extent = ImageExtent::new(95, 61);
        let side = format.block_width();
        let count = extent.mip_level_count();
        let mut levels = Vec::new();
        for level in 0..count {
            let e = extent.mip_extent(level).unwrap();
            let mut block = VOID;
            block[9] = level as u8;
            levels.push(
                block[..format.bytes_per_block() as usize]
                    .repeat((e.width.div_ceil(side) * e.height.div_ceil(side)) as usize),
            );
        }
        let image = ImageAsset::with_mips(
            extent,
            format,
            format.mobile_color_space().unwrap(),
            count,
            levels.concat(),
        )
        .unwrap();
        for compression in [
            NimgCompression::Raw,
            NimgCompression::Lz4,
            NimgCompression::Zstd,
        ] {
            let bytes = image
                .encode_cooked_with(NimgEncodeOptions {
                    compression,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(&bytes[..6], b"NIMG\x01\x00");
            assert_eq!(bytes[6], 5 + index as u8);
            let header = ImageAsset::inspect_cooked(&bytes).unwrap();
            assert_eq!(
                header.mip(0).unwrap().is_compressed(),
                compression != NimgCompression::Raw
            );
            assert_eq!(ImageAsset::from_cooked(&bytes).unwrap(), image);
            for level in (0..count).rev() {
                assert_eq!(header.decode_mip(level).unwrap(), levels[level as usize]);
            }
            assert!(header.decode_mip(u32::MAX).is_err());
            assert!(ImageAsset::inspect_cooked(&bytes[..bytes.len() - 1]).is_err());
            let mut extra = bytes.clone();
            extra.push(0);
            assert!(ImageAsset::inspect_cooked(&extra).is_err());
            for offset in [24, 32, 36, 52] {
                let mut bad = bytes.clone();
                bad[offset..offset + 4].fill(255);
                assert!(ImageAsset::inspect_cooked(&bad).is_err());
            }
        }
    }
}

#[test]
fn astc_alpha_endpoints_preserve_fourteen_passing_texels_despite_rgb_extremes() {
    let mut pixels = [128, 128, 128, 255].repeat(16);
    pixels[..8].copy_from_slice(&[0, 0, 0, 1, 255, 255, 255, 1]);
    for format in [Astc4x4Unorm, Astc4x4UnormSrgb] {
        let decoded = round_trip(format, ImageExtent::new(4, 4), &pixels);
        assert_eq!(
            decoded
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] >= 128)
                .count(),
            14
        );
    }
}

#[cfg(all(feature = "mip-bake", feature = "authoring", feature = "image-import"))]
#[test]
fn astc_unorm16_alpha_and_xor_mask_verification_and_straight_dilated_mips() {
    use crate::image::{
        ImageImportCompression, ImageImportSettings, decode_image_with_settings, encode_rgba8_png,
    };
    // 1. ASTC sRGB alpha expands identically to linear UNORM16 (c * 257), not sRGB (c * 256 + 128).
    let mut tile = [[100, 100, 100, 100]; 16];
    tile[0] = [0, 0, 0, 0];
    tile[15] = [255, 255, 255, 255];
    let mut lin_block = [0u8; 16];
    let mut srgb_block = [0u8; 16];
    encode_mobile_block_rgba8(Astc4x4Unorm, tile.as_flattened(), &mut lin_block).unwrap();
    encode_mobile_block_rgba8(Astc4x4UnormSrgb, tile.as_flattened(), &mut srgb_block).unwrap();
    let lin_a16 = decode_block_compressed_alpha_unorm16(
        Astc4x4Unorm,
        ImageMip {
            extent: ImageExtent::new(4, 4),
            bytes: &lin_block,
        },
    )
    .unwrap();
    let srgb_a16 = decode_block_compressed_alpha_unorm16(
        Astc4x4UnormSrgb,
        ImageMip {
            extent: ImageExtent::new(4, 4),
            bytes: &srgb_block,
        },
    )
    .unwrap();
    assert_eq!(lin_a16, srgb_a16);
    // At weight w=25 between 0 and 65535, a16 = 25600 < 100 * 257 = 25700 even though 25600 >> 8 == 100.
    assert_eq!(lin_a16[1] >> 8, 100);
    assert!(lin_a16[1] < 100 * 257);
    let png = encode_rgba8_png(4, 4, tile.as_flattened()).unwrap();
    let imported = decode_image_with_settings(
        &png,
        ImageImportSettings {
            srgb: false,
            mipmaps: true,
            compression: ImageImportCompression::Astc4x4,
            alpha_cutoff: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        imported.format(),
        Rgba8,
        "UNORM16 mismatch must fall back to lossless Rgba8"
    );

    // 2. Opposite-sign per-texel flips (net zero coverage drift, non-zero XOR) must reject lossy cutout.
    let mut xor_pixels = Vec::with_capacity(8 * 4 * 4);
    for y in 0..4 {
        for x in 0..8 {
            let p = if x < 4 {
                // Block 0: alpha 100 quantizes below cutoff 100 (false negative).
                if x == 0 && y == 0 {
                    [0, 0, 0, 0]
                } else if x == 3 && y == 3 {
                    [255, 255, 255, 255]
                } else {
                    [100, 100, 100, 100]
                }
            } else {
                // Block 1: alpha 99 rounds up to passing on endpoints (false positive).
                if x == 4 && y == 0 {
                    [0, 0, 0, 0]
                } else if x == 7 && y == 3 {
                    [255, 255, 255, 255]
                } else {
                    [99, 99, 99, 103]
                }
            };
            xor_pixels.extend_from_slice(&p);
        }
    }
    let xor_png = encode_rgba8_png(8, 4, &xor_pixels).unwrap();
    let xor_imported = decode_image_with_settings(
        &xor_png,
        ImageImportSettings {
            srgb: false,
            mipmaps: true,
            compression: ImageImportCompression::Astc4x4,
            alpha_cutoff: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(xor_imported.format(), Rgba8);

    // 2. Straight-alpha sRGB image with alpha_edge_dilation and no alpha_cutoff must keep
    // pure opaque green on coarse mips instead of blending with transparent black.
    let mut green = [[0u8, 0, 0, 0]; 16];
    green[0] = [0, 255, 0, 255];
    let green_png = encode_rgba8_png(4, 4, green.as_flattened()).unwrap();
    let dilated = decode_image_with_settings(
        &green_png,
        ImageImportSettings {
            srgb: true,
            mipmaps: true,
            compression: ImageImportCompression::Rgba8,
            alpha_cutoff: None,
            alpha_edge_dilation: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let mip1 = dilated.mips().nth(1).unwrap().bytes;
    assert_eq!(&mip1[..3], &[0, 255, 0], "mip1 RGB must stay pure green");
}
