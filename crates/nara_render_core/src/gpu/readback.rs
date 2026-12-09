use std::{fmt, io};
#[cfg(not(target_family = "wasm"))]
use std::{fs, path::Path};

/// Failure to encode or write an RGBA8 PNG.
#[derive(Debug)]
pub enum ReadbackError {
    InvalidPngDimensions { width: u32, height: u32 },
    InvalidRgbaLength { expected: usize, actual: usize },
    ImageTooLarge,
    Io(io::Error),
}

impl fmt::Display for ReadbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidPngDimensions { width, height } => {
                write!(f, "invalid PNG dimensions {width}x{height}")
            }
            Self::InvalidRgbaLength { expected, actual } => {
                write!(f, "expected {expected} RGBA8 bytes, received {actual}")
            }
            Self::ImageTooLarge => f.write_str("RGBA8 image exceeds PNG encoder capacity"),
            Self::Io(ref error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ReadbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Encodes tightly packed RGBA8 rows, top to bottom, using stored DEFLATE blocks.
/// The input channels are written as supplied, including alpha.
pub fn encode_rgba8_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ReadbackError> {
    const PNG_MAX_DIMENSION: u32 = i32::MAX as u32;
    const DEFLATE_BLOCK: usize = u16::MAX as usize;
    const IDAT_CHUNK: usize = 1024 * 1024;

    if !(1..=PNG_MAX_DIMENSION).contains(&width) || !(1..=PNG_MAX_DIMENSION).contains(&height) {
        return Err(ReadbackError::InvalidPngDimensions { width, height });
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or(ReadbackError::ImageTooLarge)?;
    if rgba.len() != expected {
        return Err(ReadbackError::InvalidRgbaLength {
            expected,
            actual: rgba.len(),
        });
    }
    let raw_len = expected
        .checked_add(height as usize)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let mut raw = Vec::new();
    raw.try_reserve_exact(raw_len)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0); // PNG filter type None.
        raw.extend_from_slice(row);
    }

    let blocks = raw_len.div_ceil(DEFLATE_BLOCK);
    let zlib_len = raw_len
        .checked_add(blocks * 5 + 6)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let mut zlib = Vec::new();
    zlib.try_reserve_exact(zlib_len)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    zlib.extend_from_slice(&[0x78, 0x01]);
    for (index, block) in raw.chunks(DEFLATE_BLOCK).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    drop(raw);

    let png_len = zlib_len
        .checked_add(45 + zlib_len.div_ceil(IDAT_CHUNK) * 12)
        .ok_or(ReadbackError::ImageTooLarge)?;
    let mut png = Vec::new();
    png.try_reserve_exact(png_len)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0; 13];
    ihdr[..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    for chunk in zlib.chunks(IDAT_CHUNK) {
        write_png_chunk(&mut png, b"IDAT", chunk);
    }
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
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
pub(super) fn unpremultiply_srgb_rgba8(pixels: &mut [u8]) {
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
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(kind.iter().chain(data)).to_be_bytes());
}

fn crc32<'a>(bytes: impl IntoIterator<Item = &'a u8>) -> u32 {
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

fn adler32(data: &[u8]) -> u32 {
    const MODULUS: u32 = 65_521;
    let (mut a, mut b) = (1, 0);
    for &byte in data {
        a = (a + u32::from(byte)) % MODULUS;
        b = (b + a) % MODULUS;
    }
    (b << 16) | a
}

#[cfg(not(target_family = "wasm"))]
pub(super) use native::readback_image_rgba8_timeout;
#[cfg(not(target_family = "wasm"))]
pub use native::{TextureReadback, poll_gpu, readback_rgba8};

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use super::super::{GpuContext, GpuEpoch, WgpuImageOutput, WgpuRenderError};

    const GPU_TIMEOUT: Duration = Duration::from_secs(30);

    /// Owns the staging buffer even after a graph attachment's lifetime ends.
    #[derive(Debug)]
    pub struct TextureReadback {
        buffer: wgpu::Buffer,
        epoch: GpuEpoch,
        row_bytes: usize,
        row_stride: usize,
    }

    impl TextureReadback {
        /// Records a copy of mip zero of a single-layer, single-sample 2D texture.
        /// The source needs `COPY_SRC` and an uncompressed color format with four bytes per texel.
        pub fn record(
            gpu: &GpuContext,
            encoder: &mut wgpu::CommandEncoder,
            texture: &wgpu::Texture,
        ) -> Result<Self, WgpuRenderError> {
            let extent = texture.size();
            let format = texture.format();
            if texture.dimension() != wgpu::TextureDimension::D2
                || extent.depth_or_array_layers != 1
                || texture.sample_count() != 1
                || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
                || format.is_depth_stencil_format()
                || format.block_dimensions() != (1, 1)
                || format.block_copy_size(None) != Some(4)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "readback requires a single-sample 2D COPY_SRC texture with one layer and four-byte color texels",
                ));
            }
            let row_bytes = extent
                .width
                .checked_mul(4)
                .ok_or(WgpuRenderError::Capacity("texture readback row"))?;
            let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let row_stride = row_bytes
                .checked_next_multiple_of(alignment)
                .ok_or(WgpuRenderError::Capacity("texture readback row"))?;
            let size = u64::from(row_stride) * u64::from(extent.height);
            if size > gpu.device().limits().max_buffer_size || usize::try_from(size).is_err() {
                return Err(WgpuRenderError::Capacity("texture readback buffer"));
            }
            let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara texture readback"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(row_stride),
                        ..Default::default()
                    },
                },
                extent,
            );
            Ok(Self {
                buffer,
                epoch: gpu.epoch(),
                row_bytes: row_bytes as usize,
                row_stride: row_stride as usize,
            })
        }

        /// Reads tightly packed bytes in the source format after the caller submits the copy.
        pub fn read(self, gpu: &GpuContext) -> Result<Vec<u8>, WgpuRenderError> {
            self.read_timeout(gpu, GPU_TIMEOUT)
        }

        /// Reads tightly packed bytes with a bound on how long it waits for the copy and map.
        pub fn read_timeout(
            self,
            gpu: &GpuContext,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            self.read_after(gpu, None, timeout)
        }

        /// Reads tightly packed bytes after waiting for a specific submission (or latest work if `None`).
        pub fn read_after(
            self,
            gpu: &GpuContext,
            submission: Option<wgpu::SubmissionIndex>,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            if self.epoch != gpu.epoch() {
                return Err(WgpuRenderError::StaleSubmission);
            }
            let start = Instant::now();
            let (send, receive) = mpsc::channel();
            let slice = self.buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = send.send(result);
            });
            poll_gpu(gpu, submission, timeout.saturating_sub(start.elapsed()))?;
            receive
                .recv_timeout(timeout.saturating_sub(start.elapsed()))
                .map_err(|error| {
                    WgpuRenderError::Device(format!("texture readback callback: {error}"))
                })?
                .map_err(|error| {
                    WgpuRenderError::Device(format!("texture readback map: {error}"))
                })?;
            let mapped = slice.get_mapped_range().map_err(|error| {
                WgpuRenderError::Device(format!("texture readback range: {error}"))
            })?;
            let mut packed = Vec::new();
            packed
                .try_reserve_exact(mapped.len() / self.row_stride * self.row_bytes)
                .map_err(|_| WgpuRenderError::Capacity("packed texture readback"))?;
            for row in mapped.chunks_exact(self.row_stride) {
                packed.extend_from_slice(&row[..self.row_bytes]);
            }
            drop(mapped);
            self.buffer.unmap();
            Ok(packed)
        }
    }

    /// Waits for a native submission, or for the queue's most recent submission if omitted.
    pub fn poll_gpu(
        gpu: &GpuContext,
        submission_index: Option<wgpu::SubmissionIndex>,
        timeout: Duration,
    ) -> Result<(), WgpuRenderError> {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        let result = gpu.device().poll(wgpu::PollType::Wait {
            submission_index,
            timeout: Some(timeout),
        });
        gpu.collect(&owner)?;
        result
            .map(|_| ())
            .map_err(|error| WgpuRenderError::Device(error.to_string()))
    }

    /// Copies a native RGBA8 or BGRA8 texture into tightly packed RGBA8 rows.
    /// Unorm and sRGB texels retain their encoded values and alpha.
    pub fn readback_rgba8(
        gpu: &GpuContext,
        texture: &wgpu::Texture,
    ) -> Result<Vec<u8>, WgpuRenderError> {
        readback_rgba8_timeout(gpu, texture, GPU_TIMEOUT, Vec::new())
    }

    pub(in crate::gpu) fn readback_image_rgba8_timeout(
        gpu: &GpuContext,
        image: &WgpuImageOutput,
        timeout: Duration,
    ) -> Result<Vec<u8>, WgpuRenderError> {
        readback_rgba8_timeout(
            gpu,
            image.texture_for_submission(gpu)?,
            timeout,
            vec![Box::new(image.clone())],
        )
    }

    fn readback_rgba8_timeout(
        gpu: &GpuContext,
        texture: &wgpu::Texture,
        timeout: Duration,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<Vec<u8>, WgpuRenderError> {
        let order = ChannelOrder::from_format(texture.format())?;
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        let readback = TextureReadback::record(gpu, &mut encoder, texture)?;
        let submission = {
            let owner = gpu.owner()?;
            // The submission retains pooled source images even if read_after times out.
            gpu.submit_owned(&owner, [encoder.finish()], retained)?.1
        };
        let mut pixels = readback.read_after(gpu, Some(submission), timeout)?;
        order.into_rgba(&mut pixels);
        Ok(pixels)
    }

    enum ChannelOrder {
        Rgba,
        Bgra,
    }

    impl ChannelOrder {
        fn from_format(format: wgpu::TextureFormat) -> Result<Self, WgpuRenderError> {
            match format {
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => {
                    Ok(Self::Rgba)
                }
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => {
                    Ok(Self::Bgra)
                }
                _ => Err(WgpuRenderError::InvalidTarget(
                    "RGBA8 readback requires an RGBA8 or BGRA8 unorm texture",
                )),
            }
        }

        fn into_rgba(self, pixels: &mut [u8]) {
            if matches!(self, Self::Bgra) {
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn readback_channel_order_preserves_green_and_alpha() {
        use wgpu::TextureFormat::*;
        let bytes = [1, 2, 3, 4, 5, 6, 7, 8];
        for format in [Rgba8Unorm, Rgba8UnormSrgb] {
            let mut pixels = bytes;
            ChannelOrder::from_format(format)
                .unwrap()
                .into_rgba(&mut pixels);
            assert_eq!(pixels, bytes);
        }
        for format in [Bgra8Unorm, Bgra8UnormSrgb] {
            let mut pixels = bytes;
            ChannelOrder::from_format(format)
                .unwrap()
                .into_rgba(&mut pixels);
            assert_eq!(pixels, [3, 2, 1, 4, 7, 6, 5, 8]);
        }
        assert!(ChannelOrder::from_format(R32Uint).is_err());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/readback.rs"]
mod tests;
