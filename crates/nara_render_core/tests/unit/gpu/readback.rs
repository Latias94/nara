use super::*;

#[test]
fn png_round_trips_multiple_deflate_blocks_and_idat_chunks() {
    let (width, height) = (1025, 260);
    let rgba: Vec<u8> = (0..width * height * 4)
        .map(|index| (index % 251) as u8)
        .collect();
    let png = encode_rgba8_png(width, height, &rgba).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let mut chunks = &png[8..];
    let mut zlib = Vec::new();
    let mut kinds = Vec::new();
    while !chunks.is_empty() {
        let len = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        let (chunk, rest) = chunks[4..].split_at(len + 8);
        let kind: &[u8; 4] = chunk[..4].try_into().unwrap();
        kinds.push(kind);
        assert_eq!(
            crc32(&chunk[..len + 4]),
            u32::from_be_bytes(chunk[len + 4..].try_into().unwrap())
        );
        match kind {
            b"IHDR" => assert_eq!(&chunk[4..17], &[0, 0, 4, 1, 0, 0, 1, 4, 8, 6, 0, 0, 0]),
            b"IDAT" => zlib.extend_from_slice(&chunk[4..len + 4]),
            b"IEND" => assert_eq!(len, 0),
            _ => panic!("unexpected PNG chunk {kind:?}"),
        }
        chunks = rest;
    }
    assert_eq!(kinds, [b"IHDR", b"IDAT", b"IDAT", b"IEND"]);
    assert_eq!(&zlib[..2], &[0x78, 0x01]);
    let mut stored = &zlib[2..];
    let mut decoded = Vec::new();
    loop {
        let final_block = stored[0];
        assert!(final_block <= 1);
        let len = u16::from_le_bytes(stored[1..3].try_into().unwrap());
        assert_eq!(!len, u16::from_le_bytes(stored[3..5].try_into().unwrap()));
        let (block, rest) = stored[5..].split_at(usize::from(len));
        decoded.extend_from_slice(block);
        stored = rest;
        if final_block == 1 {
            break;
        }
    }
    assert_eq!(stored, adler32(&decoded).to_be_bytes());
    assert_eq!(decoded.len(), rgba.len() + height as usize);
    for (filtered, pixels) in decoded
        .as_chunks::<4101>()
        .0
        .iter()
        .zip(rgba.as_chunks::<4100>().0.iter())
    {
        assert_eq!(filtered[0], 0);
        assert_eq!(&filtered[1..], pixels);
    }
}

#[test]
fn png_checksums_match_reference_values() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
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
