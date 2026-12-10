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
