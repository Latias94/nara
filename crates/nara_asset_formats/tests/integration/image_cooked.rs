use nara_asset_core::ProductCompression;
use nara_asset_formats::image::{
    CookedImageError, ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags,
    ImageFormat, NimgCompression, NimgEncodeOptions, NimgPayloadCodec,
};

const HEADER: usize = 24;
const ROW: usize = 16;

fn image_with_mips(format: ImageFormat) -> ImageAsset {
    let extent = ImageExtent::new(64, 32);
    let count = extent.mip_level_count();
    let mut pixels = Vec::new();
    for level in 0..count {
        let mip = extent.mip_extent(level).unwrap();
        let block = format.block_width();
        let bytes =
            mip.width.div_ceil(block) * mip.height.div_ceil(block) * format.bytes_per_block();
        if level + 1 == count {
            pixels.extend((0..bytes).map(|value| value as u8));
        } else {
            pixels.extend(std::iter::repeat_n(17 + level as u8, bytes as usize));
        }
    }
    ImageAsset::with_mips(extent, format, ImageColorSpace::Linear, count, pixels).unwrap()
}

fn encode(image: &ImageAsset, compression: NimgCompression) -> Vec<u8> {
    image
        .encode_cooked_with(NimgEncodeOptions {
            compression,
            ..NimgEncodeOptions::default()
        })
        .unwrap()
}

#[test]
fn formats_codecs_and_flags_round_trip_with_raw_tail_levels() {
    let flags = ImageFlags::NORMAL_MAP | ImageFlags::PREMULTIPLIED_ALPHA;
    for format in [
        ImageFormat::Rgba8,
        ImageFormat::Bc4,
        ImageFormat::Bc5,
        ImageFormat::Bc7,
    ] {
        let plain = image_with_mips(format);
        let image = plain.clone().with_flags(flags);
        assert_ne!(image, plain);
        assert_ne!(image.content_hash(), plain.content_hash());
        for (compression, codec) in [
            (NimgCompression::Raw, NimgPayloadCodec::Raw),
            (NimgCompression::Lz4, NimgPayloadCodec::Lz4),
            (NimgCompression::Zstd, NimgPayloadCodec::Zstd),
            (NimgCompression::Auto, NimgPayloadCodec::Lz4),
        ] {
            let bytes = encode(&image, compression);
            let header = ImageAsset::inspect_cooked(&bytes).unwrap();
            assert_eq!(header.extent(), image.extent());
            assert_eq!(header.format(), format);
            assert_eq!(header.color_space(), image.color_space());
            assert_eq!(header.flags(), flags);
            assert_eq!(header.payload_codec(), codec);
            assert_eq!(header.mip_level_count(), image.mip_level_count());
            let mut end = 0;
            for (entry, mip) in header.mips().zip(image.mips()) {
                assert_eq!(entry.offset, end);
                assert_eq!(entry.extent, mip.extent);
                assert_eq!(entry.uncompressed_len as usize, mip.bytes.len());
                assert_eq!(header.mip(entry.level), Some(entry));
                assert_eq!(header.decode_mip(entry.level).unwrap(), mip.bytes);
                assert_eq!(
                    ImageAsset::decode_cooked_mip(&bytes, entry.level).unwrap(),
                    mip.bytes
                );
                let start = HEADER + ROW * header.mip_level_count() as usize + end as usize;
                assert!(std::ptr::eq(entry.bytes.as_ptr(), bytes[start..].as_ptr()));
                end += u64::from(entry.stored_len);
            }
            let base = header.mip(0).unwrap();
            assert_eq!(base.is_compressed(), codec != NimgPayloadCodec::Raw);
            assert!(!header.mips().last().unwrap().is_compressed());
            assert_eq!(
                header.recommended_product_compression(),
                if base.is_compressed() {
                    ProductCompression::None
                } else {
                    ProductCompression::Auto
                }
            );
            assert_eq!(ImageAsset::from_cooked(&bytes).unwrap(), image);
        }
    }
}

#[test]
fn encode_options_can_add_flags_and_auto_stays_raw_for_an_incompressible_image() {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![123, 87, 11, 35],
    )
    .unwrap()
    .with_flags(ImageFlags::PREMULTIPLIED_ALPHA);
    let bytes = image
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Auto,
            flags: ImageFlags::NORMAL_MAP,
        })
        .unwrap();
    let header = ImageAsset::inspect_cooked(&bytes).unwrap();
    assert_eq!(header.payload_codec(), NimgPayloadCodec::Raw);
    assert_eq!(
        header.flags(),
        ImageFlags::PREMULTIPLIED_ALPHA | ImageFlags::NORMAL_MAP
    );
    assert_eq!(header.mip(0).unwrap().bytes, image.pixels());
    assert!(matches!(
        header.decode_mip(1),
        Err(CookedImageError::MissingMip { level: 1 })
    ));
}

#[test]
fn rejects_unsupported_versions_and_malformed_headers() {
    let bytes = image_with_mips(ImageFormat::Rgba8).encode_cooked().unwrap();
    for version in [0u16, 2, 3, u16::MAX] {
        let mut broken = bytes.clone();
        broken[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(
            matches!(ImageAsset::from_cooked(&broken), Err(CookedImageError::UnsupportedVersion(found)) if found == version)
        );
    }
    for (offset, value) in [(0, 255), (6, 0), (7, 0), (8, 4), (9, 128), (10, 3), (11, 1)] {
        let mut broken = bytes.clone();
        broken[offset] = value;
        assert!(
            matches!(
                ImageAsset::inspect_cooked(&broken),
                Err(CookedImageError::InvalidHeader(_))
            ),
            "byte {offset}"
        );
    }

    let mut bc = image_with_mips(ImageFormat::Bc7).encode_cooked().unwrap();
    bc[16] -= 1;
    assert!(matches!(
        ImageAsset::inspect_cooked(&bc),
        Err(CookedImageError::InvalidImage(
            ImageAssetCreateError::UnalignedBase { .. }
        ))
    ));
}

#[test]
fn rejects_truncated_noncontiguous_and_inconsistent_mip_directories() {
    let image = image_with_mips(ImageFormat::Rgba8);
    let bytes = encode(&image, NimgCompression::Raw);
    let table_end = HEADER + ROW * image.mip_level_count() as usize;
    for len in [
        0,
        5,
        HEADER - 1,
        HEADER,
        table_end - 1,
        table_end,
        bytes.len() - 1,
    ] {
        assert!(
            ImageAsset::inspect_cooked(&bytes[..len]).is_err(),
            "length {len}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(ImageAsset::inspect_cooked(&trailing).is_err());
    let mutations = [
        (HEADER, 1u64.to_le_bytes().to_vec()),
        (HEADER + ROW, 0u64.to_le_bytes().to_vec()),
        (HEADER + ROW, u64::MAX.to_le_bytes().to_vec()),
        (HEADER + 8, 0u32.to_le_bytes().to_vec()),
        (HEADER + 8, 4096u32.to_le_bytes().to_vec()),
        (HEADER + 8, 8193u32.to_le_bytes().to_vec()),
        (HEADER + 12, 8191u32.to_le_bytes().to_vec()),
    ];
    for (offset, replacement) in mutations {
        let mut broken = bytes.clone();
        broken[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(
            matches!(
                ImageAsset::inspect_cooked(&broken),
                Err(CookedImageError::InvalidMip { .. })
            ),
            "byte {offset}"
        );
    }
}

#[test]
fn inspection_and_tail_decode_ignore_invalid_base_streams() {
    let image = image_with_mips(ImageFormat::Rgba8);
    for compression in [NimgCompression::Lz4, NimgCompression::Zstd] {
        let mut bytes = encode(&image, compression);
        let header = ImageAsset::inspect_cooked(&bytes).unwrap();
        let base = header.mip(0).unwrap();
        assert!(base.is_compressed());
        let data_start = HEADER + ROW * header.mip_level_count() as usize;
        let data_end = data_start + base.stored_len as usize;
        bytes[data_start..data_end].fill(255);
        assert!(ImageAsset::inspect_cooked(&bytes).is_ok());
        for level in [1, image.mip_level_count() - 1] {
            assert_eq!(
                ImageAsset::decode_cooked_mip(&bytes, level).unwrap(),
                image.mips().nth(level as usize).unwrap().bytes
            );
        }
        assert!(matches!(
            ImageAsset::decode_cooked_mip(&bytes, 0),
            Err(CookedImageError::Decode { level: 0, .. })
        ));
        assert!(matches!(
            ImageAsset::from_cooked(&bytes),
            Err(CookedImageError::Decode { level: 0, .. })
        ));
    }
}

#[test]
fn compressed_mip_output_length_is_checked_independently_of_the_directory() {
    let image = ImageAsset::new(
        ImageExtent::new(32, 32),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![3; 4096],
    )
    .unwrap();
    let short_lz4 = lz4_flex::block::compress(&[3; 4095]);
    let mut bytes = encode(&image, NimgCompression::Lz4);
    let block = &bytes[HEADER + ROW..];
    let truncated = block[..block.len() - 1].to_vec();
    replace_single_mip(&mut bytes, &truncated);
    assert!(matches!(
        ImageAsset::from_cooked(&bytes),
        Err(CookedImageError::Decode {
            level: 0,
            codec: NimgPayloadCodec::Lz4,
            ..
        })
    ));
    replace_single_mip(&mut bytes, &short_lz4);
    assert!(matches!(
        ImageAsset::from_cooked(&bytes),
        Err(CookedImageError::DecodedLength {
            level: 0,
            expected: 4096,
            actual: 4095
        })
    ));

    let mut bytes = encode(&image, NimgCompression::Zstd);
    let mut frame = bytes[HEADER + ROW..].to_vec();
    frame.push(0);
    replace_single_mip(&mut bytes, &frame);
    assert!(ImageAsset::decode_cooked_mip(&bytes, 0).is_err());
    // The per-mip limit still applies to windows below the absolute decoder budget.
    let oversized_window = b"\x28\xb5\x2f\xfd\x40\x50\x00\x0f";
    replace_single_mip(&mut bytes, oversized_window);
    assert!(matches!(
        ImageAsset::decode_cooked_mip(&bytes, 0),
        Err(CookedImageError::Decode { level: 0, codec: NimgPayloadCodec::Zstd, message })
            if message == "Zstd window exceeds the mip limit"
    ));
}

#[test]
fn rejects_zstd_windows_exceeding_the_budget_even_when_they_fit_the_mip() {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![3; 4],
    )
    .unwrap();
    let mut bytes = encode(&image, NimgCompression::Zstd);
    let dimension = 2048u32;
    let decoded_len = 4 * dimension * dimension;
    bytes[12..16].copy_from_slice(&dimension.to_le_bytes());
    bytes[16..20].copy_from_slice(&dimension.to_le_bytes());
    bytes[HEADER + 12..HEADER + ROW].copy_from_slice(&decoded_len.to_le_bytes());
    // Both headers declare 16 MiB of output. One carries a window descriptor and the
    // single-segment frame uses its content size as the window.
    for frame in [
        b"\x28\xb5\x2f\xfd\x80\x70\x00\x00\x00\x01".as_slice(),
        b"\x28\xb5\x2f\xfd\xa0\x00\x00\x00\x01".as_slice(),
    ] {
        replace_single_mip(&mut bytes, frame);
        assert!(ImageAsset::inspect_cooked(&bytes).is_ok());
        assert!(matches!(
            ImageAsset::decode_cooked_mip(&bytes, 0),
            Err(CookedImageError::Decode { level: 0, codec: NimgPayloadCodec::Zstd, message })
                if message == "Zstd window exceeds the NIMG 8 MiB limit"
        ));
    }
}

fn replace_single_mip(bytes: &mut Vec<u8>, data: &[u8]) {
    bytes.truncate(HEADER + ROW);
    bytes[HEADER + 8..HEADER + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
}

#[test]
fn mobile_random_access_is_independent_of_a_corrupted_base_level() {
    use nara_asset_formats::image::{ImageMip, decode_block_compressed_to_rgba8};
    let extent = ImageExtent::new(72, 72);
    for (format, block, expected) in [
        (
            ImageFormat::Astc6x6UnormSrgb,
            vec![
                252, 253, 255, 255, 255, 255, 255, 255, 0, 21, 0, 22, 0, 23, 0, 255,
            ],
            [21, 22, 23, 255],
        ),
        (
            ImageFormat::Etc2Rgb8UnormSrgb,
            vec![17, 34, 51, 0, 0, 0, 0, 0],
            [19, 36, 53, 255],
        ),
    ] {
        let side = 72 / format.block_width();
        let image = ImageAsset::with_mips(
            extent,
            format,
            ImageColorSpace::Srgb,
            2,
            block.repeat((side * side * 5 / 4) as usize),
        )
        .unwrap();
        for codec in [NimgCompression::Lz4, NimgCompression::Zstd] {
            let mut bytes = encode(&image, codec);
            let header = ImageAsset::inspect_cooked(&bytes).unwrap();
            let base = header.mip(0).unwrap();
            assert!(base.is_compressed());
            let start = HEADER + 2 * ROW;
            let end = start + base.stored_len as usize;
            bytes[start..end].fill(255);
            assert!(ImageAsset::from_cooked(&bytes).is_err());
            let mip = ImageAsset::decode_cooked_mip(&bytes, 1).unwrap();
            let pixels = decode_block_compressed_to_rgba8(
                format,
                ImageMip {
                    extent: ImageExtent::new(36, 36),
                    bytes: &mip,
                },
            )
            .unwrap();
            assert_eq!(pixels, expected.repeat(36 * 36));
        }
    }
}
