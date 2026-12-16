use super::*;
use crate::image::{ImageAsset, ImageExtent, ImageFormat::*};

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
const VOID: [u8; 16] = [
    252, 253, 255, 255, 255, 255, 255, 255, 0, 17, 1, 99, 2, 201, 3, 251,
];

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
