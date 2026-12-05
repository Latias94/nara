use std::io;

use crate::AssetProductRef;

use super::{NpakError, resize_bytes};

#[cfg(not(target_family = "wasm"))]
pub(super) fn decode(
    encoded: &[u8],
    expected: usize,
    reference: AssetProductRef,
) -> Result<Vec<u8>, NpakError> {
    use zstd::zstd_safe;

    let zstd_error = |code| decompress_error(reference, zstd_safe::get_error_name(code));
    if !encoded.starts_with(b"\x28\xb5\x2f\xfd")
        || zstd_safe::find_frame_compressed_size(encoded).map_err(zstd_error)? != encoded.len()
    {
        return Err(decompress_error(
            reference,
            "expected one standard Zstd frame",
        ));
    }
    let declared = zstd_safe::get_frame_content_size(encoded)
        .map_err(|_| decompress_error(reference, "invalid Zstd frame content size"))?
        .ok_or_else(|| decompress_error(reference, "Zstd frame has no content size"))?;
    check_declared_size(declared, expected, reference)?;
    frame_window(encoded, expected, reference)?;
    let mut decoded = Vec::new();
    resize_bytes(&mut decoded, expected)?;
    // The native decoder uses the checked output slice as its history buffer.
    let actual = zstd_safe::decompress(decoded.as_mut_slice(), encoded).map_err(zstd_error)?;
    check_decoded_size(actual, expected, reference)?;
    Ok(decoded)
}

#[cfg(target_family = "wasm")]
pub(super) use portable::decode;

fn frame_window(
    encoded: &[u8],
    expected: usize,
    reference: AssetProductRef,
) -> Result<usize, NpakError> {
    // RFC 8878 frame header. Inspect it before constructing a decoder or reserving its history.
    let invalid = |reason| decompress_error(reference, reason);
    if !encoded.starts_with(b"\x28\xb5\x2f\xfd") {
        return Err(invalid("expected one standard Zstd frame"));
    }
    let Some((&descriptor, mut fields)) = encoded[4..].split_first() else {
        return Err(invalid("truncated Zstd frame header"));
    };
    if descriptor & 0x08 != 0 {
        return Err(invalid("reserved Zstd frame header bit is set"));
    }
    let single_segment = descriptor & 0x20 != 0;
    let window = if single_segment {
        None
    } else {
        let (&byte, rest) = fields
            .split_first()
            .ok_or_else(|| invalid("missing Zstd window"))?;
        fields = rest;
        let base = 1u64 << (10 + (byte >> 3));
        Some(base + (base / 8) * u64::from(byte & 7))
    };
    let dictionary_len = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let (dictionary, fields) = fields
        .split_at_checked(dictionary_len)
        .ok_or_else(|| invalid("truncated Zstd dictionary ID"))?;
    if dictionary.iter().any(|&byte| byte != 0) {
        return Err(invalid("Zstd dictionaries are unsupported"));
    }
    let size_len = [usize::from(single_segment), 2, 4, 8][usize::from(descriptor >> 6)];
    if size_len == 0 {
        return Err(invalid("Zstd frame has no content size"));
    }
    let size = fields
        .get(..size_len)
        .ok_or_else(|| invalid("truncated Zstd frame content size"))?;
    let mut field = [0; 8];
    field[..size_len].copy_from_slice(size);
    let declared = u64::from_le_bytes(field) + if size_len == 2 { 256 } else { 0 };
    check_declared_size(declared, expected, reference)?;
    let limit = expected.max(1024) as u64;
    let window = window.unwrap_or(declared);
    if window > limit {
        return Err(decompress_error(
            reference,
            format_args!("Zstd window exceeds the entry limit. Requested: {window}, Max: {limit}"),
        ));
    }
    Ok(window as usize)
}

#[cfg(feature = "runtime")]
pub(super) fn staged_workspace(
    encoded: &[u8],
    expected: usize,
    reference: AssetProductRef,
) -> Result<usize, NpakError> {
    let window = frame_window(encoded, expected, reference)?;
    // Cover ruzstd's ring, including both allocations during growth and an oversized block
    // before its sequence checks. The fixed allowance covers entropy tables, literals (up to
    // 20-bit sizes in block headers), sequence records and encoded blocks as their Vecs grow.
    // Reserve the same ceiling on native so the configured segment limits are portable.
    let workspace = 4 * (window + 2 * 1024 * 1024).next_power_of_two() + 8 * 1024 * 1024;
    Ok(workspace.max(expected))
}

#[cfg(any(target_family = "wasm", test))]
mod portable {
    use std::io::Read;

    use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

    use super::*;

    pub(in crate::cooked) fn decode(
        encoded: &[u8],
        expected: usize,
        reference: AssetProductRef,
    ) -> Result<Vec<u8>, NpakError> {
        let window = frame_window(encoded, expected, reference)?;
        let mut frame = FrameDecoder::new();
        frame.set_max_window_size(window as u64);
        let mut decoder = StreamingDecoder::new_with_decoder(encoded, frame)
            .map_err(|error| decompress_error(reference, error))?;

        let mut decoded = Vec::new();
        resize_bytes(&mut decoded, expected)?;
        let mut actual = 0;
        while actual < expected {
            // Keep each read small so the decoder drains output as it consumes the frame.
            let end = (actual + 64 * 1024).min(expected);
            let read = decoder
                .read(&mut decoded[actual..end])
                .map_err(|error| decompress_error(reference, error))?;
            if read == 0 {
                break;
            }
            actual += read;
        }
        check_decoded_size(actual, expected, reference)?;
        if decoder
            .read(&mut [0])
            .map_err(|error| decompress_error(reference, error))?
            != 0
        {
            return Err(decompress_error(
                reference,
                "Zstd frame exceeds the declared NPAK entry size",
            ));
        }
        if !decoder.get_ref().is_empty() {
            return Err(decompress_error(
                reference,
                "expected one standard Zstd frame",
            ));
        }
        if decoder
            .decoder
            .get_checksum_from_data()
            .is_some_and(|checksum| decoder.decoder.get_calculated_checksum() != Some(checksum))
        {
            return Err(decompress_error(reference, "invalid Zstd frame checksum"));
        }
        Ok(decoded)
    }
}

fn check_declared_size(
    declared: u64,
    expected: usize,
    reference: AssetProductRef,
) -> Result<(), NpakError> {
    if declared > expected as u64 {
        return Err(decompress_error(
            reference,
            "Zstd frame exceeds the declared NPAK entry size",
        ));
    }
    check_decoded_size(declared as usize, expected, reference)
}

fn check_decoded_size(
    actual: usize,
    expected: usize,
    reference: AssetProductRef,
) -> Result<(), NpakError> {
    if actual != expected {
        return Err(NpakError::DecodedLength {
            reference,
            actual,
            expected,
        });
    }
    Ok(())
}

fn decompress_error(reference: AssetProductRef, error: impl std::fmt::Display) -> NpakError {
    NpakError::DecompressZstd {
        reference,
        source: io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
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
}
