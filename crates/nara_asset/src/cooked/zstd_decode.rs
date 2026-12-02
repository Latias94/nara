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
    let mut decoded = Vec::new();
    resize_bytes(&mut decoded, expected)?;
    // The native decoder uses the checked output slice as its history buffer.
    let actual = zstd_safe::decompress(decoded.as_mut_slice(), encoded).map_err(zstd_error)?;
    check_decoded_size(actual, expected, reference)?;
    Ok(decoded)
}

#[cfg(target_family = "wasm")]
pub(super) use portable::decode;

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
        // RFC 8878 reserves bit 3 of the frame header descriptor.
        if encoded
            .get(4)
            .is_some_and(|descriptor| descriptor & 0x08 != 0)
        {
            return Err(decompress_error(
                reference,
                "reserved Zstd frame header bit is set",
            ));
        }
        let mut frame = FrameDecoder::new();
        let max_window = (expected as u64).clamp(1024, super::super::MAX_NPAK_ENTRY_BYTES as u64);
        frame.set_max_window_size(max_window);
        let mut decoder = StreamingDecoder::new_with_decoder(encoded, frame)
            .map_err(|error| decompress_error(reference, error))?;
        let declared = decoder.decoder.content_size();
        // A compressed NPAK entry must have a positive decoded size, so ruzstd's sentinel
        // for a missing content size is invalid as well.
        if declared == 0 {
            return Err(decompress_error(
                reference,
                "Zstd frame has no content size",
            ));
        }
        check_declared_size(declared, expected, reference)?;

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
    }
}
