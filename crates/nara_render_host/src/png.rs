//! Lossless RGBA8 PNG encoding and sRGB unpremultiplication for frame captures.

use std::io;
#[cfg(not(target_family = "wasm"))]
use std::{fs, io::Write, path::Path};

/// Failure to encode or write an RGBA8 PNG.
#[derive(Debug, thiserror::Error)]
pub enum ReadbackError {
    #[error("invalid PNG dimensions {width}x{height}")]
    InvalidPngDimensions { width: u32, height: u32 },
    #[error("expected {expected} RGBA8 bytes, received {actual}")]
    InvalidRgbaLength { expected: usize, actual: usize },
    #[error("RGBA8 image exceeds PNG encoder capacity")]
    ImageTooLarge,
    #[error("{0}")]
    Io(#[source] io::Error),
}

/// Encodes tightly packed RGBA8 rows, top to bottom, preserving all channels including alpha.
pub fn encode_rgba8_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ReadbackError> {
    const DIMENSIONS: std::ops::RangeInclusive<u32> = 1..=i32::MAX as u32;
    const IDAT_CHUNK: usize = 1024 * 1024;
    if !DIMENSIONS.contains(&width) || !DIMENSIONS.contains(&height) {
        return Err(ReadbackError::InvalidPngDimensions { width, height });
    }
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let expected = stride
        .checked_mul(height as usize)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let actual = rgba.len();
    if actual != expected {
        return Err(ReadbackError::InvalidRgbaLength { expected, actual });
    }

    let mut raw = png_buffer(expected, height as usize, 1, 0)?;
    for row in rgba.chunks_exact(stride) {
        raw.push(1); // Sub predicts each channel from the pixel to its left.
        raw.extend_from_slice(&row[..4]);
        let pairs = row[4..].iter().zip(row);
        raw.extend(pairs.map(|(x, left)| x.wrapping_sub(*left)));
    }
    #[cfg(not(target_family = "wasm"))]
    let zlib = {
        use flate2::{Compression, write::ZlibEncoder};
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(4));
        encoder.write_all(&raw).map_err(ReadbackError::Io)?;
        encoder.finish().map_err(ReadbackError::Io)?
    };
    #[cfg(target_family = "wasm")]
    let zlib = stored_zlib(&raw)?;
    drop(raw);

    let mut png = png_buffer(zlib.len(), zlib.len().div_ceil(IDAT_CHUNK), 12, 45)?;
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0; 13];
    ihdr[..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8..10].copy_from_slice(&[8, 6]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    for chunk in zlib.chunks(IDAT_CHUNK) {
        write_png_chunk(&mut png, b"IDAT", chunk);
    }
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn png_buffer(
    payload: usize,
    count: usize,
    per_item: usize,
    fixed: usize,
) -> Result<Vec<u8>, ReadbackError> {
    let len = count
        .checked_mul(per_item)
        .and_then(|overhead| payload.checked_add(overhead))
        .and_then(|len| len.checked_add(fixed))
        .ok_or(ReadbackError::ImageTooLarge)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    Ok(bytes)
}

#[cfg(any(test, target_family = "wasm"))]
fn stored_zlib(raw: &[u8]) -> Result<Vec<u8>, ReadbackError> {
    const BLOCK: usize = u16::MAX as usize;
    let mut zlib = png_buffer(raw.len(), raw.len().div_ceil(BLOCK), 5, 6)?;
    zlib.extend([0x78, 0x01]);
    let mut blocks = raw.chunks(BLOCK).peekable();
    while let Some(block) = blocks.next() {
        let len = block.len() as u16;
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend(len.to_le_bytes());
        zlib.extend((!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1_u32, 0_u32);
    for &byte in raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend(((b << 16) | a).to_be_bytes());
    Ok(zlib)
}

/// Encodes and writes tightly packed RGBA8 pixels to a PNG file.
#[cfg(not(target_family = "wasm"))]
pub fn write_rgba8_png(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), ReadbackError> {
    fs::write(path, encode_rgba8_png(width, height, rgba)?).map_err(ReadbackError::Io)
}

#[cfg(not(target_family = "wasm"))]
/// Converts premultiplied sRGB readback pixels to straight alpha for PNG encoding.
pub fn unpremultiply_srgb_rgba8(pixels: &mut [u8]) {
    let linear = std::array::from_fn::<_, 256, _>(|channel| {
        nara_core::Color::from_srgb_u8(channel as u8, 0, 0, 255).r
    });
    for [red, green, blue, alpha] in pixels.as_chunks_mut::<4>().0 {
        let opacity = f32::from(*alpha) / 255.0;
        for channel in [red, green, blue] {
            match *alpha {
                0 => *channel = 0,
                255 => (),
                _ => {
                    let value = (linear[usize::from(*channel)] / opacity).clamp(0.0, 1.0);
                    let encoded = if value <= 0.0031308 {
                        value * 12.92
                    } else {
                        1.055 * value.powf(1.0 / 2.4) - 0.055
                    };
                    *channel = (encoded * 255.0).round() as u8;
                }
            }
        }
    }
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend(crc32(&out[start..]).to_be_bytes());
}

#[cfg(not(target_family = "wasm"))]
use crc32fast::hash as crc32;
#[cfg(target_family = "wasm")]
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let polynomial = 0xEDB8_8320 & 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ polynomial;
        }
    }
    !crc
}

#[cfg(test)]
#[path = "../tests/unit/png.rs"]
mod tests;
