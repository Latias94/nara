use super::{AssetProductRef, NpakError, portable};

fn product() -> AssetProductRef {
    AssetProductRef::primary("01a2291b-30cc-7290-9751-9ef99a58743f".parse().unwrap())
}

#[test]
fn portable_decoder_reads_native_frames_and_rejects_invalid_sizes() {
    let reference = product();
    let data = b"Nara cooked assets".repeat(25_000);
    let mut frame = zstd::bulk::compress(&data, 3).unwrap();
    assert_eq!(
        portable::decode(&frame, data.len(), reference).unwrap(),
        data
    );
    assert!(matches!(
        portable::decode(&frame, data.len() - 1, reference),
        Err(NpakError::DecompressZstd { .. })
    ));
    assert!(matches!(
        portable::decode(&frame, data.len() + 1, reference),
        Err(NpakError::DecodedLength { .. })
    ));
    assert!(portable::decode(&frame[..frame.len() - 1], data.len(), reference).is_err());
    let mut reserved = frame.clone();
    reserved[4] |= 0x08;
    assert!(portable::decode(&reserved, data.len(), reference).is_err());
    assert!(super::decode(&reserved, data.len(), reference).is_err());
    frame.push(0);
    assert!(portable::decode(&frame, data.len(), reference).is_err());
}

#[test]
fn portable_decoder_rejects_a_window_larger_than_the_entry() {
    let reference = product();
    let expected = 65536;
    // 256 MiB window, 64 KiB content size, and a final RLE block of 64 KiB.
    let frame = b"\x28\xb5\x2f\xfd\x80\x90\x00\x00\x01\x00\x03\x00\x08\x00";
    assert!(matches!(
        portable::decode(frame, expected, reference),
        Err(NpakError::DecompressZstd { source, .. })
            if source.to_string().contains("Requested: 268435456, Max: 65536")
    ));
    assert!(matches!(
        super::decode(frame, expected, reference),
        Err(NpakError::DecompressZstd { source, .. })
            if source.to_string().contains("Requested: 268435456, Max: 65536")
    ));
    // Single-segment 0-byte frame with a 1-byte non-zero dictionary ID (descriptor = 0x21).
    let dict_frame = b"\x28\xb5\x2f\xfd\x21\x01\x00\x01\x00\x00";
    assert!(matches!(
        portable::decode(dict_frame, 0, reference),
        Err(NpakError::DecompressZstd { source, .. })
            if source.to_string().contains("Zstd dictionaries are unsupported")
    ));
    assert!(matches!(
        super::decode(dict_frame, 0, reference),
        Err(NpakError::DecompressZstd { source, .. })
            if source.to_string().contains("Zstd dictionaries are unsupported")
    ));
}
