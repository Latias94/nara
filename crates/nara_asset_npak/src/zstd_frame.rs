use std::io;

pub struct Header {
    pub content_size: Option<u64>,
    pub window: u64,
}

pub fn header(encoded: &[u8]) -> io::Result<Header> {
    // RFC 8878 frame header. Inspect it before constructing a decoder or reserving its history.
    let fields = encoded
        .strip_prefix(b"\x28\xb5\x2f\xfd")
        .ok_or_else(|| invalid("expected one standard Zstd frame"))?;
    let Some((&descriptor, mut fields)) = fields.split_first() else {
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
    let content_size = if size_len == 0 {
        None
    } else {
        let size = fields
            .get(..size_len)
            .ok_or_else(|| invalid("truncated Zstd frame content size"))?;
        let mut field = [0; 8];
        field[..size_len].copy_from_slice(size);
        Some(u64::from_le_bytes(field) + if size_len == 2 { 256 } else { 0 })
    };
    Ok(Header {
        content_size,
        window: window
            .or(content_size)
            .ok_or_else(|| invalid("missing Zstd frame window and content size"))?,
    })
}

#[cfg(all(not(target_family = "wasm"), feature = "cooked"))]
pub fn decode_native(encoded: &[u8], output: &mut [u8]) -> io::Result<usize> {
    use zstd::zstd_safe;

    let error = |code| invalid(zstd_safe::get_error_name(code));
    if zstd_safe::find_frame_compressed_size(encoded).map_err(error)? != encoded.len() {
        return Err(invalid("expected one standard Zstd frame"));
    }
    // The native decoder uses the checked output slice as its history buffer.
    zstd_safe::decompress(output, encoded).map_err(error)
}

pub fn decode_portable(encoded: &[u8], output: &mut [u8], window: u64) -> io::Result<usize> {
    use ruzstd::decoding::StreamingDecoder;
    use std::io::Read;

    let mut decoder =
        StreamingDecoder::new_with_max_window_size(encoded, window).map_err(io::Error::other)?;
    let mut actual = 0;
    while actual < output.len() {
        // Drain output in chunks to bound the portable decoder's buffered history.
        let end = actual.saturating_add(64 * 1024).min(output.len());
        let read = decoder.read(&mut output[actual..end])?;
        if read == 0 {
            break;
        }
        actual += read;
    }
    if decoder.read(&mut [0])? != 0 {
        return Err(invalid("Zstd frame exceeds the declared output size"));
    }
    if !decoder.get_ref().is_empty() {
        return Err(invalid("expected one standard Zstd frame"));
    }
    if decoder
        .decoder
        .get_checksum_from_data()
        .is_some_and(|checksum| decoder.decoder.get_calculated_checksum() != Some(checksum))
    {
        return Err(invalid("invalid Zstd frame checksum"));
    }
    Ok(actual)
}

pub fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Compress a frame with an explicit upper bound on its decoding window.
#[cfg(all(not(target_family = "wasm"), feature = "cooked"))]
pub fn encode_native(input: &[u8], window_log: u32) -> io::Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(3)?;
    compressor.window_log(window_log)?;
    compressor.include_checksum(true)?;
    compressor.compress(input)
}

pub fn encode_portable(input: &[u8]) -> Vec<u8> {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    compress_to_vec(input, CompressionLevel::Fastest)
}
