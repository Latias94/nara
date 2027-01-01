use super::*;

#[cfg(not(target_family = "wasm"))]
#[test]
fn png_round_trips_rgba_and_is_deterministic() {
    let (width, height) = (1025, 260);
    let mut state = 1_u32;
    let rgba: Vec<u8> = (0..width * height * 4)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let png = encode_rgba8_png(width, height, &rgba).unwrap();
    assert_eq!(png, encode_rgba8_png(width, height, &rgba).unwrap());
    let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
    let pixels = decoded.as_rgba8().unwrap();
    assert_eq!(pixels.dimensions(), (width, height));
    assert_eq!(pixels.as_raw(), &rgba);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn png_compresses_structured_rgba() {
    let rgba: Vec<u8> = (0..512)
        .flat_map(|y| (0..512).flat_map(move |x| [x as u8, y as u8, (x + y) as u8, (x ^ y) as u8]))
        .collect();
    let png = encode_rgba8_png(512, 512, &rgba).unwrap();
    assert!(png.len() < rgba.len() / 4, "{} bytes", png.len());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn wasm_stored_zlib_round_trips_across_block_boundaries() {
    use std::io::Read;
    for len in [65_535, 65_536, 131_070] {
        let raw: Vec<_> = (0..len).map(|index| (index % 251) as u8).collect();
        let encoded = stored_zlib(&raw).unwrap();
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(encoded.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, raw);
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn png_reports_write_errors() {
    assert!(matches!(
        write_rgba8_png("", 1, 1, &[0; 4]),
        Err(ReadbackError::Io(_))
    ));
}

#[cfg(target_pointer_width = "32")]
#[test]
fn png_rejects_unaddressable_rgba() {
    assert!(matches!(
        encode_rgba8_png(65_536, 65_536, &[]),
        Err(ReadbackError::ImageTooLarge)
    ));
}

#[test]
fn png_crc_matches_reference_value() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn png_rejects_invalid_dimensions_and_mismatched_lengths() {
    for (width, height) in [(0, 1), (1, 0), (u32::MAX, 1), (1, u32::MAX)] {
        assert!(matches!(
            encode_rgba8_png(width, height, &[]),
            Err(ReadbackError::InvalidPngDimensions { .. })
        ));
    }
    for actual in [7, 9] {
        assert!(
            matches!(encode_rgba8_png(2, 1, &vec![0; actual]), Err(ReadbackError::InvalidRgbaLength { expected: 8, actual: count }) if count == actual)
        );
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn readback_png_converts_premultiplied_srgb_to_straight_alpha() {
    let mut pixels = [188, 0, 0, 128, 4, 5, 6, 0, 17, 65, 188, 255];
    unpremultiply_srgb_rgba8(&mut pixels);
    assert_eq!(pixels, [255, 0, 0, 128, 0, 0, 0, 0, 17, 65, 188, 255]);
}

#[test]
fn oversized_scanlines_blocks_and_chunks_fail_before_allocation() {
    for result in [
        png_buffer(usize::MAX, 1, 1, 0),
        png_buffer(1, usize::MAX / 5 + 1, 5, 6),
        png_buffer(usize::MAX - 12, 1, 12, 45),
    ] {
        assert!(matches!(result, Err(ReadbackError::ImageTooLarge)));
    }
}
