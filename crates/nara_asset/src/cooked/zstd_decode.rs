use std::io;

use crate::{AssetProductRef, zstd_frame};

use super::{NpakError, resize_bytes};

#[cfg(all(not(target_family = "wasm"), feature = "cooked"))]
pub(super) fn decode(
    encoded: &[u8],
    expected: usize,
    reference: AssetProductRef,
) -> Result<Vec<u8>, NpakError> {
    frame_window(encoded, expected, reference)?;
    let mut decoded = Vec::new();
    resize_bytes(&mut decoded, expected)?;
    let actual = zstd_frame::decode_native(encoded, &mut decoded)
        .map_err(|source| NpakError::DecompressZstd { reference, source })?;
    check_decoded_size(actual, expected, reference)?;
    Ok(decoded)
}

#[cfg(any(target_family = "wasm", not(feature = "cooked")))]
pub(super) use portable::decode;

fn frame_window(
    encoded: &[u8],
    expected: usize,
    reference: AssetProductRef,
) -> Result<usize, NpakError> {
    let header = zstd_frame::header(encoded)
        .map_err(|source| NpakError::DecompressZstd { reference, source })?;
    let declared = header
        .content_size
        .ok_or_else(|| decompress_error(reference, "Zstd frame has no content size"))?;
    check_declared_size(declared, expected, reference)?;
    let limit = expected.max(1024) as u64;
    let window = header.window;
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

#[cfg(any(target_family = "wasm", not(feature = "cooked"), test))]
mod portable {
    use super::*;

    pub(in crate::cooked) fn decode(
        encoded: &[u8],
        expected: usize,
        reference: AssetProductRef,
    ) -> Result<Vec<u8>, NpakError> {
        let window = frame_window(encoded, expected, reference)?;
        let mut decoded = Vec::new();
        resize_bytes(&mut decoded, expected)?;
        let actual = zstd_frame::decode_portable(encoded, &mut decoded, window as u64)
            .map_err(|source| NpakError::DecompressZstd { reference, source })?;
        check_decoded_size(actual, expected, reference)?;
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
#[path = "../../tests/unit/zstd_decode.rs"]
mod tests;
