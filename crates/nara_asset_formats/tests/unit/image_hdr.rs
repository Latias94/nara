#[cfg(any(feature = "image-import", feature = "mip-bake", feature = "hdr-import"))]
use super::*;

#[cfg(any(feature = "image-import", feature = "mip-bake"))]
fn pack_hdr(pixels: &[[f32; 4]]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pixels.len() * 8);
    for &[r, g, b, a] in pixels {
        for lane in [r, g, b, a] {
            bytes.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    bytes
}

#[cfg(any(feature = "image-import", feature = "mip-bake", feature = "hdr-import"))]
fn unpack_hdr(bytes: &[u8]) -> Vec<[f32; 4]> {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|px| {
            [
                f16_to_f32(u16::from_le_bytes([px[0], px[1]])),
                f16_to_f32(u16::from_le_bytes([px[2], px[3]])),
                f16_to_f32(u16::from_le_bytes([px[4], px[5]])),
                f16_to_f32(u16::from_le_bytes([px[6], px[7]])),
            ]
        })
        .collect()
}

#[cfg(feature = "image-import")]
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(feature = "image-import")]
fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    let mut crc_input = Vec::with_capacity(4 + payload.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    out
}

#[cfg(feature = "image-import")]
#[test]
fn from_encoded_rejects_apng_and_unknown_magic() {
    let base_png = encode_rgba8_png(2, 2, &[255; 16]).unwrap();
    // Insert a valid acTL chunk (2 frames, 0 plays) right after IHDR (byte 8 + 25 = 33).
    let mut apng = Vec::new();
    apng.extend_from_slice(&base_png[..33]);
    apng.extend_from_slice(&png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
    apng.extend_from_slice(&base_png[33..]);

    assert!(matches!(
        ImageAsset::from_png(&apng, ImageColorSpace::Srgb),
        Err(ImageDecodeError::AnimatedNotSupported { format: "APNG" })
    ));
    assert!(matches!(
        ImageAsset::from_encoded(&apng, ImageColorSpace::Srgb),
        Err(ImageDecodeError::AnimatedNotSupported { format: "APNG" })
    ));
    assert!(matches!(
        ImageAsset::from_encoded(b"not an image", ImageColorSpace::Srgb),
        Err(ImageDecodeError::UnsupportedFormat)
    ));
    assert!(matches!(
        ImageAsset::from_encoded(&base_png, ImageColorSpace::Linear),
        Ok(img) if img.extent() == ImageExtent::new(2, 2) && img.color_space() == ImageColorSpace::Linear
    ));
}

#[cfg(feature = "image-import-raster")]
#[test]
fn from_encoded_decodes_jpeg_and_webp_and_rejects_animated_webp_and_bombs() {
    use ::image::{
        ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder, codecs::webp::WebPEncoder,
    };

    // Static JPEG round-trip.
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 95)
        .write_image(&[240, 20, 40].repeat(16), 4, 4, ExtendedColorType::Rgb8)
        .unwrap();
    let decoded_jpeg = ImageAsset::from_encoded(&jpeg, ImageColorSpace::Srgb).unwrap();
    assert_eq!(decoded_jpeg.extent(), ImageExtent::new(4, 4));
    assert_eq!(decoded_jpeg.format(), ImageFormat::Rgba8);
    assert_eq!(decoded_jpeg.color_space(), ImageColorSpace::Srgb);
    let first_px = &decoded_jpeg.pixels()[..4];
    assert!(first_px[0] > 210 && first_px[1] < 50 && first_px[2] < 70 && first_px[3] == 255);

    // Static WebP (lossless RGBA) round-trip.
    let webp_pixels = [12, 180, 99, 200].repeat(16);
    let mut webp = Vec::new();
    WebPEncoder::new_lossless(&mut webp)
        .write_image(&webp_pixels, 4, 4, ExtendedColorType::Rgba8)
        .unwrap();
    let decoded_webp = ImageAsset::from_encoded(&webp, ImageColorSpace::Linear).unwrap();
    assert_eq!(decoded_webp.extent(), ImageExtent::new(4, 4));
    assert_eq!(decoded_webp.pixels(), webp_pixels);

    // Truncated JPEG / WebP rejected cleanly.
    assert!(ImageAsset::from_encoded(&jpeg[..jpeg.len() / 2], ImageColorSpace::Srgb).is_err());
    assert!(ImageAsset::from_encoded(&webp[..16], ImageColorSpace::Srgb).is_err());

    // Valid animated WebP (RIFF + WEBP + VP8X[ANIM|ALPHA] + ANIM + ANMF wrapping the 4x4 VP8L)
    // must be explicitly rejected by has_animation() BEFORE pixel decoding!
    let vp8l_chunk = &webp[12..];
    let mut anmf_payload = Vec::with_capacity(16 + vp8l_chunk.len());
    // Frame X=0, Y=0, width-1=3, height-1=3, duration=100ms, flags=0
    anmf_payload.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 0, 0, 3, 0, 0, 100, 0, 0, 0]);
    anmf_payload.extend_from_slice(vp8l_chunk);
    let mut anim_body = Vec::new();
    anim_body.extend_from_slice(b"WEBP");
    // VP8X chunk: flags = 0x12 (alpha + animation), canvas 4x4 (3 encoded as 24-bit LE).
    anim_body.extend_from_slice(b"VP8X");
    anim_body.extend_from_slice(&10u32.to_le_bytes());
    anim_body.extend_from_slice(&[0x12, 0, 0, 0, 3, 0, 0, 3, 0, 0]);
    // ANIM chunk: 4-byte bg color + 2-byte loop count.
    anim_body.extend_from_slice(b"ANIM");
    anim_body.extend_from_slice(&6u32.to_le_bytes());
    anim_body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    // ANMF chunk.
    anim_body.extend_from_slice(b"ANMF");
    anim_body.extend_from_slice(&(anmf_payload.len() as u32).to_le_bytes());
    anim_body.extend_from_slice(&anmf_payload);
    if !anmf_payload.len().is_multiple_of(2) {
        anim_body.push(0);
    }
    let mut anim_webp = Vec::with_capacity(8 + anim_body.len());
    anim_webp.extend_from_slice(b"RIFF");
    anim_webp.extend_from_slice(&(anim_body.len() as u32).to_le_bytes());
    anim_webp.extend_from_slice(&anim_body);
    assert!(matches!(
        ImageAsset::from_encoded(&anim_webp, ImageColorSpace::Srgb),
        Err(ImageDecodeError::AnimatedNotSupported { format: "WebP" })
    ));

    // Crafted WebP VP8X claiming 16385x16385 (exceeds dimension limit) rejected BEFORE pixel alloc!
    let mut huge_webp = Vec::new();
    huge_webp.extend_from_slice(b"RIFF");
    let body_len: u32 = 4 + 18 + 12;
    huge_webp.extend_from_slice(&body_len.to_le_bytes());
    huge_webp.extend_from_slice(b"WEBP");
    huge_webp.extend_from_slice(b"VP8X");
    huge_webp.extend_from_slice(&10u32.to_le_bytes());
    let dim_minus_one: u32 = 16_384; // 16385 - 1
    huge_webp.extend_from_slice(&[
        0x00,
        0,
        0,
        0,
        (dim_minus_one & 0xFF) as u8,
        ((dim_minus_one >> 8) & 0xFF) as u8,
        ((dim_minus_one >> 16) & 0xFF) as u8,
        (dim_minus_one & 0xFF) as u8,
        ((dim_minus_one >> 8) & 0xFF) as u8,
        ((dim_minus_one >> 16) & 0xFF) as u8,
    ]);
    huge_webp.extend_from_slice(b"VP8L");
    huge_webp.extend_from_slice(&4u32.to_le_bytes());
    huge_webp.extend_from_slice(&[0x2f, 0, 0, 0]);
    assert!(ImageAsset::from_encoded(&huge_webp, ImageColorSpace::Srgb).is_err());

    // Crafted JPEG SOF0 claiming 20000x20000 rejected before pixel allocation!
    let huge_jpeg: Vec<u8> = vec![
        0xFF, 0xD8, // SOI
        0xFF, 0xC0, 0x00, 0x11, // SOF0 len 17
        0x08, // precision 8
        0x4E, 0x20, // height = 20000
        0x4E, 0x20, // width = 20000
        0x03, // 3 components
        0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, // component specs
        0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3F, 0x00, 0xFF,
        0xD9,
    ];
    assert!(matches!(
        ImageAsset::from_encoded(&huge_jpeg, ImageColorSpace::Srgb),
        Err(ImageDecodeError::Decode(_))
    ));
}

#[cfg(feature = "hdr-import")]
#[test]
fn decodes_radiance_hdr_and_openexr_preserving_linear_hdr_radiance_above_one() {
    let width = 8;
    let height = 4;
    let mut rgb = Vec::with_capacity((width * height) as usize);
    let mut rgba = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let sun = x < width / 2;
            let px = if sun {
                [12.0_f32, 6.5, 1.25]
            } else {
                [0.15, 0.25, 0.45]
            };
            rgb.push(px);
            rgba.push([px[0], px[1], px[2], if y == 0 { 0.5 } else { 1.0 }]);
        }
    }

    // Radiance #?RADIANCE
    let hdr_bytes = encode_rgb32f_hdr(width, height, &rgb).unwrap();
    let decoded_hdr = ImageAsset::from_hdr_encoded(&hdr_bytes).unwrap();
    assert_eq!(decoded_hdr.extent(), ImageExtent::new(width, height));
    assert_eq!(decoded_hdr.format(), ImageFormat::Rgba16Float);
    assert_eq!(decoded_hdr.color_space(), ImageColorSpace::Linear);
    assert_eq!(decoded_hdr.flags(), ImageFlags::empty());
    let hdr_px = unpack_hdr(decoded_hdr.pixels());
    assert!((hdr_px[0][0] - 12.0).abs() < 0.2, "sun R: {:?}", hdr_px[0]);
    assert!((hdr_px[0][1] - 6.5).abs() < 0.15, "sun G: {:?}", hdr_px[0]);
    assert_eq!(hdr_px[0][3], 1.0);
    assert!((hdr_px[4][2] - 0.45).abs() < 0.02, "sky B: {:?}", hdr_px[4]);

    // Radiance #?RGBE variant
    let mut rgbe_bytes = b"#?RGBE".to_vec();
    rgbe_bytes.extend_from_slice(&hdr_bytes[b"#?RADIANCE".len()..]);
    let decoded_rgbe = ImageAsset::from_hdr_encoded(&rgbe_bytes).unwrap();
    assert_eq!(decoded_rgbe, decoded_hdr);

    // OpenEXR RGBA
    let exr_bytes = encode_rgba32f_exr(width, height, &rgba).unwrap();
    let decoded_exr = ImageAsset::from_hdr_encoded(&exr_bytes).unwrap();
    assert_eq!(decoded_exr.extent(), ImageExtent::new(width, height));
    assert_eq!(decoded_exr.format(), ImageFormat::Rgba16Float);
    assert_eq!(decoded_exr.color_space(), ImageColorSpace::Linear);
    let exr_px = unpack_hdr(decoded_exr.pixels());
    assert!(
        (exr_px[0][0] - 12.0).abs() < 0.02,
        "exr sun: {:?}",
        exr_px[0]
    );
    assert!((exr_px[0][3] - 0.5).abs() < 0.01);
    assert!((exr_px[width as usize][3] - 1.0).abs() < 0.01);
}

#[cfg(feature = "hdr-import")]
#[test]
fn hdr_decoders_validate_values_clamping_and_reject_nan_inf_negative_and_bombs() {
    // Tiny -0.0 / -1e-5 normalizes to 0.0; finite > 65504 clamps to 65504.0.
    let clamped_exr = encode_rgba32f_exr(
        2,
        1,
        &[[-0.0, -5e-5, 100_000.0, 1.0], [65_504.0, 0.0, 0.5, -5e-5]],
    )
    .unwrap();
    let decoded = ImageAsset::from_exr(&clamped_exr).unwrap();
    let px = unpack_hdr(decoded.pixels());
    assert_eq!(px[0], [0.0, 0.0, 65_504.0, 1.0]);
    assert_eq!(px[1], [65_504.0, 0.0, 0.5, 0.0]);

    // Reject NaN, +Inf, negative RGB < -1e-4, and out-of-range alpha.
    let nan_exr = encode_rgba32f_exr(1, 1, &[[f32::NAN, 1.0, 1.0, 1.0]]).unwrap();
    assert!(matches!(
        ImageAsset::from_exr(&nan_exr),
        Err(HdrDecodeError::NonFinitePixel { channel: "R", .. })
    ));

    let inf_exr = encode_rgba32f_exr(1, 1, &[[1.0, f32::INFINITY, 1.0, 1.0]]).unwrap();
    assert!(matches!(
        ImageAsset::from_exr(&inf_exr),
        Err(HdrDecodeError::NonFinitePixel { channel: "G", .. })
    ));

    let neg_exr = encode_rgba32f_exr(1, 1, &[[1.0, 1.0, -0.5, 1.0]]).unwrap();
    assert!(matches!(
        ImageAsset::from_exr(&neg_exr),
        Err(HdrDecodeError::NegativeRadiance { channel: "B", .. })
    ));

    let bad_alpha_exr = encode_rgba32f_exr(1, 1, &[[1.0, 1.0, 1.0, 1.5]]).unwrap();
    assert!(matches!(
        ImageAsset::from_exr(&bad_alpha_exr),
        Err(HdrDecodeError::InvalidAlpha { .. })
    ));

    // Reject Radiance HDR bomb header BEFORE allocation.
    let hdr_bomb = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 20000 +X 20000\n";
    assert!(matches!(
        ImageAsset::from_hdr(hdr_bomb),
        Err(HdrDecodeError::DimensionsExceedLimit { .. })
    ));
    let hdr_pixel_bomb = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 5000 +X 5000\n";
    assert!(matches!(
        ImageAsset::from_hdr(hdr_pixel_bomb),
        Err(HdrDecodeError::TooManyPixels { .. })
    ));

    // Reject OpenEXR bomb with small displayWindow (4x4) but huge dataWindow (100000x100000) BEFORE allocation!
    let mut exr_bomb = Vec::new();
    exr_bomb.extend_from_slice(&[0x76, 0x2f, 0x31, 0x01]);
    exr_bomb.extend_from_slice(&2u32.to_le_bytes());
    // displayWindow = (0,0)-(3,3)
    exr_bomb.extend_from_slice(b"displayWindow\0box2i\0");
    exr_bomb.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 3, 3] {
        exr_bomb.extend_from_slice(&v.to_le_bytes());
    }
    // dataWindow = (0,0)-(99999,99999)
    exr_bomb.extend_from_slice(b"dataWindow\0box2i\0");
    exr_bomb.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 99_999, 99_999] {
        exr_bomb.extend_from_slice(&v.to_le_bytes());
    }
    exr_bomb.push(0); // end header
    assert!(matches!(
        ImageAsset::from_exr(&exr_bomb),
        Err(HdrDecodeError::DimensionsExceedLimit { .. })
    ));

    // Reject deep EXR header flag.
    let mut deep_exr = vec![0x76, 0x2f, 0x31, 0x01];
    deep_exr.extend_from_slice(&(2u32 | 0x800).to_le_bytes());
    assert!(matches!(
        ImageAsset::from_exr(&deep_exr),
        Err(HdrDecodeError::UnsupportedExr(_))
    ));
}

#[cfg(feature = "hdr-import")]
#[test]
fn exr_prevalidation_rejects_window_overflow_channel_stride_and_tile_chunk_bombs() {
    fn push_attr(buf: &mut Vec<u8>, name: &[u8], kind: &[u8], payload: &[u8]) {
        buf.extend_from_slice(name);
        buf.push(0);
        buf.extend_from_slice(kind);
        buf.push(0);
        buf.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        buf.extend_from_slice(payload);
    }
    fn box2i_bytes(coords: [i32; 4]) -> [u8; 16] {
        let mut out = [0u8; 16];
        for (i, v) in coords.into_iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }
    fn chlist_bytes(count: usize, pixel_type: i32) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..count {
            out.extend_from_slice(format!("c{i}").as_bytes());
            out.push(0);
            out.extend_from_slice(&pixel_type.to_le_bytes());
            out.push(0); // pLinear
            out.extend_from_slice(&[0, 0, 0]); // reserved
            out.extend_from_slice(&1i32.to_le_bytes()); // xSampling
            out.extend_from_slice(&1i32.to_le_bytes()); // ySampling
        }
        out.push(0);
        out
    }
    fn tiledesc_bytes(x_size: u32, y_size: u32, level_mode: u8, rounding_mode: u8) -> [u8; 9] {
        let mut out = [0u8; 9];
        out[0..4].copy_from_slice(&x_size.to_le_bytes());
        out[4..8].copy_from_slice(&y_size.to_le_bytes());
        out[8] = (level_mode & 0x0F) | ((rounding_mode & 0x0F) << 4);
        out
    }
    fn build_header(
        version: u32,
        display: [i32; 4],
        data: [i32; 4],
        channels: &[u8],
        compression: u8,
        tiles: Option<[u8; 9]>,
    ) -> Vec<u8> {
        let mut buf = vec![0x76, 0x2f, 0x31, 0x01];
        buf.extend_from_slice(&version.to_le_bytes());
        push_attr(&mut buf, b"displayWindow", b"box2i", &box2i_bytes(display));
        push_attr(&mut buf, b"dataWindow", b"box2i", &box2i_bytes(data));
        push_attr(&mut buf, b"channels", b"chlist", channels);
        push_attr(&mut buf, b"compression", b"compression", &[compression]);
        if let Some(tile) = tiles {
            push_attr(&mut buf, b"tiles", b"tiledesc", &tile);
        }
        buf.push(0);
        buf
    }

    let rgba_f32 = chlist_bytes(4, 2);

    // (a) `data_max - display_min` i32 overflow while `data_min - display_min` still fits in i32.
    let overflow_x = build_header(
        2,
        [-2_000_000_000, 0, -1_999_999_997, 3],
        [147_483_646, 0, 147_483_649, 3],
        &rgba_f32,
        0,
        None,
    );
    assert!(matches!(
        ImageAsset::from_exr(&overflow_x),
        Err(HdrDecodeError::InvalidHeader(msg)) if msg.contains("overflows i32")
    ));
    let overflow_y = build_header(
        2,
        [0, -2_000_000_000, 3, -1_999_999_997],
        [0, 147_483_646, 3, 147_483_649],
        &rgba_f32,
        0,
        None,
    );
    assert!(matches!(
        ImageAsset::from_exr(&overflow_y),
        Err(HdrDecodeError::InvalidHeader(msg)) if msg.contains("overflows i32")
    ));

    // (b1) Excessive channel count (> 64 channels) rejected before OpenExrDecoder.
    let too_many_channels = build_header(
        2,
        [0, 0, 3, 3],
        [0, 0, 3, 3],
        &chlist_bytes(65, 1), // 65 HALF channels (130 bpp, > 64 channels)
        0,
        None,
    );
    assert!(matches!(
        ImageAsset::from_exr(&too_many_channels),
        Err(HdrDecodeError::UnsupportedExr(msg)) if msg.contains("channel count")
    ));

    // (b2) Single-chunk uncompressed byte budget (> 64 MiB): 64 FLOAT channels (256 bpp) with
    // DWAB (256 lines) on a 4096x256 window = 4096 * 256 * 256 = 256 MiB per chunk!
    let huge_scanline_chunk = build_header(
        2,
        [0, 0, 4095, 255],
        [0, 0, 4095, 255],
        &chlist_bytes(64, 2),
        9, // DWAB (256 scanlines/chunk)
        None,
    );
    assert!(matches!(
        ImageAsset::from_exr(&huge_scanline_chunk),
        Err(HdrDecodeError::UnsupportedExr(msg)) if msg.contains("single-chunk")
    ));

    // (b3) Oversized tile chunk uncompressed size (> 64 MiB): 4096x4096 tile * 16 bpp = 256 MiB!
    let huge_tile_chunk = build_header(
        2 | 0x200,
        [0, 0, 3, 3],
        [0, 0, 3, 3],
        &rgba_f32,
        0,
        Some(tiledesc_bytes(4096, 4096, 0, 0)),
    );
    assert!(matches!(
        ImageAsset::from_exr(&huge_tile_chunk),
        Err(HdrDecodeError::UnsupportedExr(msg)) if msg.contains("single-chunk")
    ));

    // (c1) Zero tile dimensions rejected immediately.
    for (tx, ty) in [(0, 16), (16, 0)] {
        let zero_tile = build_header(
            2 | 0x200,
            [0, 0, 15, 15],
            [0, 0, 15, 15],
            &rgba_f32,
            0,
            Some(tiledesc_bytes(tx, ty, 0, 0)),
        );
        assert!(matches!(
            ImageAsset::from_exr(&zero_tile),
            Err(HdrDecodeError::InvalidHeader(msg)) if msg.contains("tile dimensions")
        ));
    }

    // (c2) Tiny 1x1 tile chunk_count bomb on 512x512 ONE_LEVEL (262,144 chunks > 65,536).
    let tiny_tile_one_level = build_header(
        2 | 0x200,
        [0, 0, 511, 511],
        [0, 0, 511, 511],
        &rgba_f32,
        0,
        Some(tiledesc_bytes(1, 1, 0, 0)),
    );
    assert!(matches!(
        ImageAsset::from_exr(&tiny_tile_one_level),
        Err(HdrDecodeError::UnsupportedExr(msg)) if msg.contains("chunk count")
    ));

    // (c3) RIPMAP level-mode chunk bomb: 512x512 ONE_LEVEL with 4x4 tiles is 16,384 chunks (<= 65,536),
    // but RIPMAP_LEVELS (mode 2) expands to 66,049 chunks (> MAX_EXR_CHUNKS = 65,536)!
    let ripmap_chunk_bomb = build_header(
        2 | 0x200,
        [0, 0, 511, 511],
        [0, 0, 511, 511],
        &rgba_f32,
        0,
        Some(tiledesc_bytes(4, 4, 2, 1)),
    );
    assert!(matches!(
        ImageAsset::from_exr(&ripmap_chunk_bomb),
        Err(HdrDecodeError::UnsupportedExr(msg)) if msg.contains("chunk count")
    ));
}

#[cfg(all(feature = "authoring", feature = "hdr-import"))]
#[test]
fn hdr_import_settings_enforce_importer_panorama_and_mipmaps() {
    use crate::AssetMeta;

    let hdr = encode_rgb32f_hdr(8, 4, &[[4.0, 2.0, 1.0]; 32]).unwrap();
    let meta_default = AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000010",importer:"nara.hdr-image",settings:())"#,
    )
    .unwrap();
    let img = decode_hdr_source(&hdr, &meta_default).unwrap();
    assert_eq!(img.mip_level_count(), 1);
    assert_eq!(img.format(), ImageFormat::Rgba16Float);

    let meta_mips = AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000010",importer:"nara.hdr-image",settings:(mipmaps: true, panorama: true, container_compression: Zstd))"#,
    )
    .unwrap();
    let settings = HdrImageImportSettings::from_meta(&meta_mips).unwrap();
    assert!(settings.mipmaps && settings.panorama);
    assert_eq!(
        settings.container_compression,
        ImageContainerCompression::Zstd
    );
    let mipped = decode_hdr_source(&hdr, &meta_mips).unwrap();
    assert_eq!(mipped.mip_level_count(), 4);

    // Non-2:1 rejected when panorama: true.
    let non_pano = encode_rgb32f_hdr(4, 4, &[[2.0, 2.0, 2.0]; 16]).unwrap();
    assert!(matches!(
        decode_hdr_source(&non_pano, &meta_mips),
        Err(HdrImageImportError::InvalidPanoramaExtent { .. })
    ));

    // Wrong importer rejected.
    let wrong = AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000010",importer:"nara.image",settings:())"#,
    )
    .unwrap();
    assert!(matches!(
        HdrImageImportSettings::from_meta(&wrong),
        Err(HdrImageImportError::WrongImporter(_))
    ));
}

#[cfg(any(feature = "image-import", feature = "mip-bake"))]
#[test]
fn hdr_mipmaps_cover_1x1_strips_odd_extents_radiance_and_reject_unsupported_filters() {
    // 1x1 stays single mip.
    let one = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pack_hdr(&[[12.0, 3.5, 0.25, 1.0]]),
    )
    .unwrap();
    assert_eq!(
        one.clone().generate_mips(ImageMipFilter::Color).unwrap(),
        one
    );
    // Reject Normal and AlphaCoverage filters on HDR.
    assert!(matches!(
        one.clone().generate_mips(ImageMipFilter::Normal),
        Err(ImageAssetCreateError::InvalidMipSource)
    ));
    assert!(matches!(
        one.generate_mips(ImageMipFilter::AlphaCoverage { cutoff: 0.5 }),
        Err(ImageAssetCreateError::InvalidMipSource)
    ));

    // 1xN and Nx1 strips + odd 5x3 extent + constant radiance preservation.
    for (w, h) in [(1, 5), (5, 1), (5, 3)] {
        let constant = [18.5_f32, 0.25, 400.0, 0.75];
        let img = ImageAsset::new(
            ImageExtent::new(w, h),
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            pack_hdr(&vec![constant; (w * h) as usize]),
        )
        .unwrap()
        .generate_mips(ImageMipFilter::Color)
        .unwrap();
        assert_eq!(
            img.mip_level_count(),
            ImageExtent::new(w, h).mip_level_count()
        );
        for mip in img.mips() {
            for px in unpack_hdr(mip.bytes) {
                for c in 0..4 {
                    assert!(px[c].is_finite(), "{w}x{h} non-finite {px:?}");
                    assert!(
                        (px[c] - constant[c]).abs() <= 0.5,
                        "{w}x{h} constant drift: {px:?} vs {constant:?}"
                    );
                }
            }
        }
    }

    // Bright/dark boundary (12.0 vs 0.0) averages linearly to 6.0 (NOT sRGB-encoded!).
    let split = ImageAsset::new(
        ImageExtent::new(4, 2),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pack_hdr(&[
            [12.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 0.0],
            [12.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 0.0],
            [12.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 0.0],
            [12.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 0.0],
        ]),
    )
    .unwrap()
    .generate_mips(ImageMipFilter::Color)
    .unwrap();
    assert_eq!(split.mip_level_count(), 3);
    let mips: Vec<_> = split.mips().collect();
    assert_eq!(mips[0].extent, ImageExtent::new(4, 2));
    assert_eq!(mips[1].extent, ImageExtent::new(2, 1));
    assert_eq!(mips[2].extent, ImageExtent::new(1, 1));
    let mip1 = unpack_hdr(mips[1].bytes);
    assert_eq!(mip1, vec![[6.0, 0.0, 0.0, 0.5], [6.0, 0.0, 0.0, 0.5]]);
    let mip2 = unpack_hdr(mips[2].bytes);
    assert_eq!(mip2, vec![[6.0, 0.0, 0.0, 0.5]]);
}
