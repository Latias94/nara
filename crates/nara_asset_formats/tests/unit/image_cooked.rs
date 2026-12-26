use super::*;

#[test]
fn rejects_lz4_directory_lengths_outside_the_decoder_limits() {
    let mut bytes = [0; HEADER_BYTES + MIP_ENTRY_BYTES];
    bytes[..4].copy_from_slice(MAGIC);
    bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
    bytes[6] = ImageFormat::Rgba8.tag();
    bytes[7] = ImageColorSpace::Linear.tag();
    bytes[10] = NimgPayloadCodec::Lz4 as u8;
    bytes[12..16].copy_from_slice(&2048u32.to_le_bytes());
    bytes[16..20].copy_from_slice(&2048u32.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    let decoded_len = 2048u32 * 2048 * 4;
    bytes[HEADER_BYTES + 12..].copy_from_slice(&decoded_len.to_le_bytes());
    for (stored_len, expected) in [
        (
            MAX_NIMG_LZ4_BYTES as u32 + 1,
            "stored LZ4 length exceeds the block limit",
        ),
        (
            decoded_len.div_ceil(255) - 1,
            "decoded length exceeds the LZ4 expansion limit",
        ),
    ] {
        bytes[HEADER_BYTES + 8..HEADER_BYTES + 12].copy_from_slice(&stored_len.to_le_bytes());
        assert!(matches!(
            ImageAsset::inspect_cooked(&bytes),
            Err(CookedImageError::InvalidMip { level: 0, reason }) if reason == expected
        ));
    }
}

#[test]
fn stores_a_mip_raw_when_its_lz4_block_would_exceed_the_limit() {
    let mut pixels = vec![0; 16 * 1024 * 1024];
    blake3::Hasher::new()
        .finalize_xof()
        .fill(&mut pixels[..MAX_NIMG_LZ4_BYTES]);
    let compressed_len = lz4_flex::block::compress(&pixels).len();
    assert!(compressed_len > MAX_NIMG_LZ4_BYTES && compressed_len < pixels.len());
    let image = ImageAsset::new(
        ImageExtent::new(2048, 2048),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let bytes = image
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Lz4,
            ..NimgEncodeOptions::default()
        })
        .unwrap();
    let header = ImageAsset::inspect_cooked(&bytes).unwrap();
    assert_eq!(header.payload_codec(), NimgPayloadCodec::Lz4);
    let mip = header.mip(0).unwrap();
    assert!(!mip.is_compressed());
    assert_eq!(mip.bytes, image.pixels());
}

#[test]
fn large_zstd_mips_keep_the_encoder_window_within_the_budget() {
    let pixels = vec![31; 16 * 1024 * 1024];
    let native = encode_zstd(&pixels).unwrap();
    let portable = encode_portable_zstd(&pixels);
    let mut decoded = vec![0; pixels.len()];
    for frame in [&native, &portable] {
        assert!(frame.len() < pixels.len());
        assert!(zstd_frame_window(frame, pixels.len()).unwrap() <= MAX_NIMG_ZSTD_WINDOW_BYTES);
        assert_eq!(
            decode_portable_zstd(frame, &mut decoded).unwrap(),
            pixels.len()
        );
        assert_eq!(decoded, pixels);
    }
    let oversized_window = b"\x28\xb5\x2f\xfd\x80\x70\x00\x00\x00\x01";
    assert_eq!(
        decode_portable_zstd(oversized_window, &mut decoded)
            .unwrap_err()
            .to_string(),
        "Zstd window exceeds the NIMG 8 MiB limit"
    );
}

#[test]
fn native_and_portable_zstd_frames_interoperate() {
    let pixels = b"NIMG texture pixels".repeat(15_000);
    let mut decoded = vec![0; pixels.len()];
    let mut native = encode_zstd(&pixels).unwrap();
    assert!(native.len() < pixels.len());
    assert_eq!(
        decode_portable_zstd(&native, &mut decoded).unwrap(),
        pixels.len()
    );
    assert_eq!(decoded, pixels);
    *native.last_mut().unwrap() ^= 1;
    assert!(decode_portable_zstd(&native, &mut decoded).is_err());

    let portable = encode_portable_zstd(&pixels);
    assert!(portable.len() < pixels.len());
    assert_eq!(decode_zstd(&portable, &mut decoded).unwrap(), pixels.len());
    assert_eq!(decoded, pixels);
    assert!(decode_portable_zstd(&portable, &mut decoded[..pixels.len() - 1]).is_err());
}

#[test]
fn rejects_overflow_in_packed_mip_chain() {
    assert!(matches!(
        ImageAsset::with_mips(
            ImageExtent::new(u32::MAX - 3, u32::MAX - 3),
            ImageFormat::Bc7,
            ImageColorSpace::Linear,
            2,
            Vec::new(),
        ),
        Err(ImageAssetCreateError::ByteLengthOverflow { .. })
    ));
}

#[test]
fn nimg_v1_rgba16f_round_trips_all_codecs_and_rejects_corrupt_hdr_lanes() {
    use crate::image::{f16_to_f32, f32_to_f16};

    let extent = ImageExtent::new(8, 4);
    let mut base = Vec::with_capacity(extent.pixel_count() as usize * 8);
    for idx in 0..extent.pixel_count() as usize {
        let px = if idx % 2 == 0 {
            [12.5_f32, 4.0, 0.25, 1.0]
        } else {
            [0.125_f32, 0.5, 2.0, 0.5]
        };
        for lane in px {
            base.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let image = ImageAsset::new(
        extent,
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        base,
    )
    .unwrap();
    for compression in [
        NimgCompression::Raw,
        NimgCompression::Lz4,
        NimgCompression::Zstd,
        NimgCompression::Auto,
    ] {
        let encoded = image
            .encode_cooked_with(NimgEncodeOptions {
                compression,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(encoded[6], 15);
        assert_eq!(encoded[7], 2);
        let decoded = ImageAsset::from_cooked(&encoded).unwrap();
        assert_eq!(decoded, image);
        let mip0 = ImageAsset::decode_cooked_mip(&encoded, 0).unwrap();
        assert_eq!(mip0, image.pixels());
        let first_r = f16_to_f32(u16::from_le_bytes([mip0[0], mip0[1]]));
        assert!((first_r - 12.5).abs() < 1e-3);
    }

    // Corrupt a raw NIMG v1 RGBA16F pixel to NaN (0x7E00) and verify both from_cooked and decode_cooked_mip reject it.
    let mut raw = image
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();
    let payload_start = HEADER_BYTES + MIP_ENTRY_BYTES;
    raw[payload_start..payload_start + 2].copy_from_slice(&0x7E00_u16.to_le_bytes());
    assert!(matches!(
        ImageAsset::from_cooked(&raw),
        Err(CookedImageError::InvalidImage(
            ImageAssetCreateError::InvalidHdrPixel
        ))
    ));
    assert!(matches!(
        ImageAsset::decode_cooked_mip(&raw, 0),
        Err(CookedImageError::InvalidImage(
            ImageAssetCreateError::InvalidHdrPixel
        ))
    ));
}
