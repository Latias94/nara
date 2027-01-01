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

#[test]
fn inspect_prefix_validates_large_multi_mip_small_under_280b_and_rejects_corrupt_inputs() {
    // 1. Large 10-mip 512x512 RGBA8 NIMG v1 across Raw, Lz4, Zstd, and Auto.
    let extent = ImageExtent::new(512, 512);
    let count = extent.mip_level_count();
    assert_eq!(count, 10);
    let mut pixels = Vec::new();
    for level in 0..count {
        let ext = extent.mip_extent(level).unwrap();
        let len = (ext.width * ext.height * 4) as usize;
        // Make high mips compressible and the smallest level incompressible to exercise mixed storage.
        if level + 1 == count {
            pixels.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        } else {
            pixels.extend((0..len).map(|i| ((i / 64) as u8).wrapping_add(level as u8 * 17)));
        }
    }
    let full = ImageAsset::with_mips(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        count,
        pixels,
    )
    .unwrap();
    for compression in [
        NimgCompression::Raw,
        NimgCompression::Lz4,
        NimgCompression::Zstd,
        NimgCompression::Auto,
    ] {
        let encoded = full
            .encode_cooked_with(NimgEncodeOptions {
                compression,
                ..Default::default()
            })
            .unwrap();
        let prefix_len = NIMG_MAX_PREFIX_BYTES.min(encoded.len());
        let layout =
            CookedImageLayout::inspect_prefix(&encoded[..prefix_len], encoded.len() as u64)
                .unwrap();
        assert_eq!(layout.extent(), extent);
        assert_eq!(layout.format(), ImageFormat::Rgba8);
        assert_eq!(layout.color_space(), ImageColorSpace::Srgb);
        assert_eq!(layout.mip_level_count(), 10);
        assert_eq!(
            layout.data_start(),
            (NIMG_HEADER_BYTES + 10 * NIMG_MIP_ENTRY_BYTES) as u64
        );
        assert_eq!(layout.tail_base_mip(64), 3); // 512 -> 256 -> 128 -> 64
        assert_eq!(layout.tail_base_mip(32), 4);

        let expected_mips: Vec<_> = full.mips().collect();
        for level in 0..count {
            let range = layout.mip_file_range(level).unwrap();
            let stored = &encoded[range.start as usize..range.end as usize];
            let decoded = layout.decode_mip_slice(level, stored).unwrap();
            assert_eq!(decoded.as_slice(), expected_mips[level as usize].bytes);
        }
        // Wrong slice length and missing mip level are rejected.
        let r0 = layout.mip_file_range(0).unwrap();
        assert!(matches!(
            layout.decode_mip_slice(0, &encoded[r0.start as usize..(r0.end - 1) as usize]),
            Err(CookedImageError::InvalidMip { level: 0, .. })
        ));
        assert!(matches!(
            layout.decode_mip_slice(10, &[]),
            Err(CookedImageError::MissingMip { level: 10 })
        ));
        // Truncated and trailing product_len are rejected even from prefix alone.
        assert!(matches!(
            CookedImageLayout::inspect_prefix(&encoded[..prefix_len], encoded.len() as u64 - 1),
            Err(CookedImageError::InvalidMip { .. })
        ));
        assert!(matches!(
            CookedImageLayout::inspect_prefix(&encoded[..prefix_len], encoded.len() as u64 + 1),
            Err(CookedImageError::InvalidHeader("trailing mip data"))
        ));
    }

    // 2. Small < 280 B product (1x1 RGBA8 = 24 + 16 + 4 = 44 bytes total).
    let tiny = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![10, 20, 30, 255],
    )
    .unwrap();
    let tiny_encoded = tiny.encode_cooked().unwrap();
    assert!(tiny_encoded.len() < NIMG_MAX_PREFIX_BYTES);
    let tiny_layout =
        CookedImageLayout::inspect_prefix(&tiny_encoded, tiny_encoded.len() as u64).unwrap();
    assert_eq!(tiny_layout.mip_level_count(), 1);
    assert_eq!(tiny_layout.tail_base_mip(64), 0);
    let r0 = tiny_layout.mip_file_range(0).unwrap();
    assert_eq!(
        tiny_layout
            .decode_mip_slice(0, &tiny_encoded[r0.start as usize..r0.end as usize])
            .unwrap(),
        vec![10, 20, 30, 255]
    );

    // 3. Corrupt header / truncated prefix rejections.
    assert!(matches!(
        CookedImageLayout::inspect_prefix(&tiny_encoded[..8], tiny_encoded.len() as u64),
        Err(CookedImageError::InvalidHeader("truncated header"))
    ));
    let mut bad_magic = tiny_encoded.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        CookedImageLayout::inspect_prefix(&bad_magic, bad_magic.len() as u64),
        Err(CookedImageError::InvalidHeader("incorrect magic"))
    ));
    assert!(matches!(
        CookedImageLayout::inspect_prefix(
            &tiny_encoded[..NIMG_HEADER_BYTES],
            tiny_encoded.len() as u64
        ),
        Err(CookedImageError::InvalidHeader("truncated mip directory"))
    ));
}

#[test]
fn plan_mip_base_handles_uncompressed_hdr_bc7_etc2_and_astc6x6_edges() {
    use crate::image::{MipBasePlan, plan_mip_base};

    // Uncompressed Rgba8 & Rgba16Float always support any requested mip level directly.
    assert_eq!(
        plan_mip_base(ImageExtent::new(512, 512), ImageFormat::Rgba8, 10, 3, true),
        MipBasePlan::NativeBase {
            base_mip: 3,
            physical_extent: ImageExtent::new(64, 64),
        }
    );
    assert_eq!(
        plan_mip_base(
            ImageExtent::new(257, 131),
            ImageFormat::Rgba16Float,
            9,
            4,
            false
        ),
        MipBasePlan::NativeBase {
            base_mip: 4,
            physical_extent: ImageExtent::new(16, 8),
        }
    );

    // BC7 pow2 512x512: 64x64 is aligned; 1x1 tail (mip 9) walks finer to 4x4 (mip 7).
    assert_eq!(
        plan_mip_base(ImageExtent::new(512, 512), ImageFormat::Bc7, 10, 3, true),
        MipBasePlan::NativeBase {
            base_mip: 3,
            physical_extent: ImageExtent::new(64, 64),
        }
    );
    assert_eq!(
        plan_mip_base(ImageExtent::new(512, 512), ImageFormat::Bc7, 10, 9, true),
        MipBasePlan::NativeBase {
            base_mip: 7,
            physical_extent: ImageExtent::new(4, 4),
        }
    );

    // BC7 narrow 16384x4: mip 1 is 8192x2 (height not multiple of 4) -> walks back to mip 0.
    assert_eq!(
        plan_mip_base(ImageExtent::new(16384, 4), ImageFormat::Bc7, 15, 2, true),
        MipBasePlan::NativeBase {
            base_mip: 0,
            physical_extent: ImageExtent::new(16384, 4),
        }
    );
    // BC7 without native GPU support expands to RGBA8 at requested mip.
    assert_eq!(
        plan_mip_base(ImageExtent::new(512, 512), ImageFormat::Bc7, 10, 3, false),
        MipBasePlan::ExpandToRgba8 { base_mip: 3 }
    );

    // ETC2 NPOT 12x8: mip 2 is 3x2, mip 1 is 6x4 (width not mult of 4), mip 0 is 12x8 (aligned).
    assert_eq!(
        plan_mip_base(
            ImageExtent::new(12, 8),
            ImageFormat::Etc2Rgb8UnormSrgb,
            4,
            2,
            true
        ),
        MipBasePlan::NativeBase {
            base_mip: 0,
            physical_extent: ImageExtent::new(12, 8),
        }
    );

    // ASTC 6x6 1024x1024: NO mip level is a multiple of 6 on both axes -> expand to RGBA8
    // at any requested mip (including 0) so the texture remains valid and streamable!
    assert_eq!(
        plan_mip_base(
            ImageExtent::new(1024, 1024),
            ImageFormat::Astc6x6UnormSrgb,
            11,
            0,
            true
        ),
        MipBasePlan::ExpandToRgba8 { base_mip: 0 }
    );
    assert_eq!(
        plan_mip_base(
            ImageExtent::new(1024, 1024),
            ImageFormat::Astc6x6UnormSrgb,
            11,
            4,
            true
        ),
        MipBasePlan::ExpandToRgba8 { base_mip: 4 }
    );
    // ASTC 6x6 96x96: mip 4 is 6x6 (valid native multiple of 6).
    assert_eq!(
        plan_mip_base(
            ImageExtent::new(96, 96),
            ImageFormat::Astc6x6Unorm,
            7,
            5,
            true
        ),
        MipBasePlan::NativeBase {
            base_mip: 4,
            physical_extent: ImageExtent::new(6, 6),
        }
    );
}

#[test]
fn streamable_image_descriptor_separates_identical_tails_and_materializes_bit_identically() {
    use crate::image::{
        ImageContentHash, ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountingProvider {
        encoded: Vec<u8>,
        layout: CookedImageLayout,
        calls: Arc<AtomicUsize>,
    }

    impl ImageMipProvider for CountingProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            let range = self
                .layout
                .mip_file_range(level)
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.layout.mip_level_count(),
                })?;
            self.layout
                .decode_mip_slice(
                    level,
                    &self.encoded[range.start as usize..range.end as usize],
                )
                .map_err(|error| ImageMipLoadError::Decode {
                    level,
                    message: error.to_string(),
                })
        }

        fn stored_mip_bytes(&self, level: u32) -> Option<u64> {
            self.layout.mip(level).map(|m| u64::from(m.stored_len))
        }
    }

    let make_texture = |mip0_fill: u8| {
        let extent = ImageExtent::new(256, 256);
        let count = extent.mip_level_count();
        let mut pixels = Vec::new();
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            let len = (ext.width * ext.height * 4) as usize;
            // Identical tail for levels >= 2 (<= 64x64), distinct high-res mip 0!
            let byte = if level == 0 { mip0_fill } else { 0x5A };
            pixels.extend(std::iter::repeat_n(byte, len));
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            count,
            pixels,
        )
        .unwrap()
    };

    let tex_a = make_texture(0x11);
    let tex_b = make_texture(0xEE);
    let enc_a = tex_a
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();
    let enc_b = tex_b
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();

    let build_streamable = |encoded: Vec<u8>, source_id: &[u8]| {
        let layout = CookedImageLayout::inspect_prefix(
            &encoded[..NIMG_MAX_PREFIX_BYTES.min(encoded.len())],
            encoded.len() as u64,
        )
        .unwrap();
        let tail_base = layout.tail_base_mip(64);
        assert_eq!(tail_base, 2);
        let mut tail_pixels = Vec::new();
        for level in tail_base..layout.mip_level_count() {
            let r = layout.mip_file_range(level).unwrap();
            tail_pixels.extend_from_slice(
                &layout
                    .decode_mip_slice(level, &encoded[r.start as usize..r.end as usize])
                    .unwrap(),
            );
        }
        let stable_id = ImageContentHash::for_streamable(
            layout.extent(),
            layout.format(),
            layout.color_space(),
            layout.flags(),
            layout.mip_level_count(),
            layout.directory_digest(),
            source_id,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            encoded,
            layout: layout.clone(),
            calls: Arc::clone(&calls),
        });
        assert!(matches!(
            StreamableImageDescriptor::new(
                layout.extent(),
                layout.format(),
                layout.color_space(),
                layout.flags(),
                layout.mip_level_count(),
                u32::MAX,
                stable_id,
                Vec::new(),
                provider.clone(),
            ),
            Err(crate::image::ImageAssetCreateError::InvalidMipCount {
                count: u32::MAX,
                ..
            })
        ));
        let desc = StreamableImageDescriptor::new(
            layout.extent(),
            layout.format(),
            layout.color_space(),
            layout.flags(),
            layout.mip_level_count(),
            tail_base,
            stable_id,
            tail_pixels,
            provider,
        )
        .unwrap();
        (ImageAsset::from_streamable(desc), calls)
    };

    {
        use crate::image::{
            ImageFlags, TextureProfile,
            selection::{ImageUsage, select_format},
        };
        let mut pixels = [128, 128, 255, 255].repeat(tex_a.mips().map(|m| m.bytes.len() / 4).sum());
        pixels[..4].copy_from_slice(&[128, 128, 0, 127]);
        let normal = ImageAsset::with_mips(
            tex_a.extent(),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            tex_a.mip_level_count(),
            pixels,
        )
        .unwrap()
        .with_flags(ImageFlags::NORMAL_MAP);
        let (stream, calls) = build_streamable(normal.encode_cooked().unwrap(), b"negative-z");
        assert_eq!(
            select_format(TextureProfile::Bc, &stream, ImageUsage::Standard),
            ImageFormat::Bc7
        );
        assert_eq!(
            select_format(TextureProfile::Etc2, &stream, ImageUsage::Occlusion),
            ImageFormat::Etc2Rgba8Unorm
        );
        assert_eq!(calls.load(Ordering::Acquire), 0);
    }
    let (stream_a, calls_a) = build_streamable(enc_a, b"product-a-rev-1");
    let (stream_b, _) = build_streamable(enc_b, b"product-b-rev-1");

    // Identical 64x64 tails MUST NOT collide in content_hash!
    assert_eq!(stream_a.pixels(), stream_b.pixels());
    assert_ne!(stream_a.content_hash(), stream_b.content_hash());
    assert!(stream_a.is_streamable());
    assert_eq!(stream_a.extent(), ImageExtent::new(256, 256));
    assert_eq!(stream_a.tail_base_mip(), 2);
    assert!(stream_a.try_resident_base_pixels().is_none());
    assert_eq!(stream_a.resident_mips().len(), 7); // levels 2..9

    // Reading a resident tail mip performs ZERO provider calls.
    let tail_mip = stream_a.decode_mip(2).unwrap();
    assert_eq!(calls_a.load(Ordering::Acquire), 0);
    assert_eq!(tail_mip, tex_a.decode_mip(2).unwrap());

    // Reading mip 0 invokes provider exactly once and matches full decode bit-for-bit.
    let mip0 = stream_a.decode_mip(0).unwrap();
    assert_eq!(calls_a.load(Ordering::Acquire), 1);
    assert_eq!(mip0, tex_a.decode_mip(0).unwrap());

    // materialize_full decodes levels 0..2 via provider and matches tex_a identically.
    let materialized = stream_a.materialize_full().unwrap();
    assert!(!materialized.is_streamable());
    assert_eq!(materialized, tex_a);
    assert_eq!(calls_a.load(Ordering::Acquire), 3); // 1 earlier + 2 for levels 0,1

    // try_with_flags preserves streamable identity separation and is round-trip idempotent.
    let flagged = stream_a
        .clone()
        .try_with_flags(ImageFlags::PREMULTIPLIED_ALPHA)
        .unwrap();
    assert!(flagged.is_streamable());
    assert_ne!(flagged.content_hash(), stream_a.content_hash());
    let round_tripped = flagged.clone().try_with_flags(ImageFlags::empty()).unwrap();
    assert_eq!(round_tripped.content_hash(), stream_a.content_hash());
    let reflagged = round_tripped
        .try_with_flags(ImageFlags::PREMULTIPLIED_ALPHA)
        .unwrap();
    assert_eq!(reflagged.content_hash(), flagged.content_hash());

    // Streamable Rgba8 without resident mip 0 MUST fail decode_base_rgba8 cleanly (no OOB panic),
    // while resident_base_mip returns the 64x64 tail extent and materialize_base_rgba8 decodes
    // ONLY mip 0.
    assert!(matches!(
        stream_a.clone().decode_base_rgba8(),
        Err(crate::image::ImageAssetCreateError::InvalidMipSource)
    ));
    let tail = stream_a.resident_base_mip();
    assert_eq!(tail.extent, ImageExtent::new(64, 64));
    assert_eq!(tail.bytes.len(), 64 * 64 * 4);

    let before_base = calls_a.load(Ordering::Acquire);
    let base_rgba = stream_a.materialize_base_rgba8().unwrap();
    assert!(!base_rgba.is_streamable());
    assert_eq!(base_rgba.extent(), ImageExtent::new(256, 256));
    assert_eq!(base_rgba.mip_level_count(), 1);
    assert_eq!(base_rgba.pixels(), tex_a.pixels());
    assert_eq!(calls_a.load(Ordering::Acquire), before_base + 1);

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    {
        assert!(matches!(
            stream_a
                .clone()
                .generate_mips(crate::image::ImageMipFilter::Color),
            Err(crate::image::ImageAssetCreateError::InvalidMipSource)
        ));
        assert!(matches!(
            stream_a.clone().generate_alpha_coverage_mips(0.5),
            Err(crate::image::ImageAssetCreateError::InvalidMipSource)
        ));
    }
    #[cfg(feature = "mip-bake")]
    {
        assert!(matches!(
            stream_a.clone().compress(ImageFormat::Bc7),
            Err(crate::image::ImageAssetCreateError::InvalidMipSource)
        ));
        assert!(matches!(
            stream_a.clone().compress(ImageFormat::Rgba8),
            Err(crate::image::ImageAssetCreateError::InvalidMipSource)
        ));
    }
}

#[test]
fn prefix_and_whole_blob_agree_on_the_entire_directory() {
    let valid = ImageAsset::new(
        ImageExtent::new(2, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![42; 16],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let check = |bytes: &[u8]| {
        let prefix = &bytes[..bytes.len().min(HEADER_BYTES + MIP_ENTRY_BYTES)];
        assert_eq!(
            CookedImageLayout::inspect_prefix(prefix, bytes.len() as u64)
                .map(|layout| layout.mip_level_count())
                .map_err(|e| e.to_string()),
            ImageAsset::inspect_cooked(bytes)
                .map(|header| header.mip_level_count())
                .map_err(|e| e.to_string())
        );
    };
    assert!(ImageAsset::inspect_cooked(&valid).is_ok());
    for len in 0..=valid.len() {
        check(&valid[..len]);
    }
    for index in 0..HEADER_BYTES + MIP_ENTRY_BYTES {
        for tag in [0, 1, 2, 15, 16, 255] {
            let mut changed = valid.clone();
            changed[index] = tag;
            check(&changed);
        }
    }
    let mut trailing = valid;
    trailing.push(0);
    check(&trailing);
}
