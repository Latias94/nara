//! Exact-length zlib payloads shared by Aseprite cels and TMX layers.
use super::{Import2dError, Invalid};
use flate2::{Decompress, FlushDecompress, Status};

/// Callers validate geometry and charge the expanded byte or cell budget first.
/// Reaching the expected output length alone does not verify the zlib trailer.
pub(super) fn decode_exact(
    input: &[u8],
    length: usize,
    error: &'static str,
) -> Result<Vec<u8>, Import2dError> {
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let start = decoder.total_in() as usize;
        let limit = chunk.len().min(length - output.len() + 1);
        let status = decoder
            .decompress(&input[start..], &mut chunk[..limit], FlushDecompress::None)
            .map_err(|_| Invalid(error))?;
        let consumed = decoder.total_in() as usize;
        let produced = decoder.total_out() as usize;
        if produced > length
            || (produced == output.len() && consumed == start && status != Status::StreamEnd)
        {
            return Err(Invalid(error));
        }
        output.extend_from_slice(&chunk[..produced - output.len()]);
        if status == Status::StreamEnd {
            if consumed != input.len() || produced != length {
                return Err(Invalid(error));
            }
            return Ok(output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, read::ZlibEncoder};
    use std::io::Read;

    #[test]
    fn requires_one_complete_stream_and_exact_bounded_output() {
        let payload = vec![42; 8192 * 2];
        let mut compressed = Vec::new();
        ZlibEncoder::new(payload.as_slice(), Compression::default())
            .read_to_end(&mut compressed)
            .unwrap();
        let decode = |bytes: &[u8], len| decode_exact(bytes, len, "bad stream");
        assert_eq!(decode(&compressed, payload.len()).unwrap(), payload);
        assert!(decode(&compressed, 4).is_err());
        assert!(decode(&compressed, payload.len() + 1).is_err());
        for missing in 1..=4 {
            assert!(decode(&compressed[..compressed.len() - missing], payload.len()).is_err());
        }
        compressed.push(0);
        assert!(decode(&compressed, payload.len()).is_err());
    }
}
