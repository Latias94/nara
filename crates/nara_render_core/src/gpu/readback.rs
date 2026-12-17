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
    // PNG dimensions are 31-bit, so the RGBA byte count fits in u64.
    let expected = usize::try_from(u64::from(width) * u64::from(height) * 4)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    let actual = rgba.len();
    if actual != expected {
        return Err(ReadbackError::InvalidRgbaLength { expected, actual });
    }

    let mut raw = png_buffer(expected + height as usize)?;
    for row in rgba.chunks_exact(width as usize * 4) {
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

    let mut png = png_buffer(45 + zlib.len() + zlib.len().div_ceil(IDAT_CHUNK) * 12)?;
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

fn png_buffer(len: usize) -> Result<Vec<u8>, ReadbackError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| ReadbackError::ImageTooLarge)?;
    Ok(bytes)
}

#[cfg(any(test, target_family = "wasm"))]
fn stored_zlib(raw: &[u8]) -> Result<Vec<u8>, ReadbackError> {
    const BLOCK: usize = u16::MAX as usize;
    let mut zlib = png_buffer(raw.len() + raw.len().div_ceil(BLOCK) * 5 + 6)?;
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

#[cfg(not(target_family = "wasm"))]
pub(super) use native::readback_image_rgba8_timeout;
#[cfg(not(target_family = "wasm"))]
pub use native::{FrameReadback, TextureReadback, poll_gpu, readback_rgba8};

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use super::super::{
        DEFAULT_GPU_TIMEOUT, GpuContext, GpuEpoch, WgpuImageOutput, WgpuRenderError,
    };

    /// Owns the staging buffer even after a graph attachment's lifetime ends.
    #[derive(Debug)]
    pub struct TextureReadback {
        buffer: wgpu::Buffer,
        epoch: GpuEpoch,
        format: wgpu::TextureFormat,
        extent: wgpu::Extent3d,
        row_bytes: usize,
        row_stride: usize,
    }

    /// Reuses one unmapped staging allocation across synchronous captures. Failed or timed
    /// out maps retire the allocation. Submitted commands retain their source lease.
    #[derive(Default)]
    pub struct FrameReadback(Option<TextureReadback>);

    impl FrameReadback {
        pub fn read_image(
            &mut self,
            gpu: &GpuContext,
            image: &WgpuImageOutput,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            self.capture(
                gpu,
                image.texture_for_submission(gpu)?,
                timeout,
                vec![Box::new(image.clone())],
            )
        }

        /// Returns tightly packed mip-zero blocks in native channel order, including HDR.
        pub fn read_texture(
            &mut self,
            gpu: &GpuContext,
            texture: &wgpu::Texture,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            self.capture(gpu, texture, timeout, Vec::new())
        }

        fn capture(
            &mut self,
            gpu: &GpuContext,
            texture: &wgpu::Texture,
            timeout: Duration,
            retained: Vec<Box<dyn Send + Sync>>,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            let mut encoder = gpu.device().create_command_encoder(&Default::default());
            let staging =
                TextureReadback::record_reusing(gpu, &mut encoder, texture, self.0.take())?;
            let submission = {
                let owner = gpu.owner()?;
                gpu.submit_owned(&owner, [encoder.finish()], retained)?.1
            };
            let pixels = staging.map(gpu, Some(submission), timeout)?;
            self.0 = Some(staging);
            Ok(pixels)
        }
    }

    impl TextureReadback {
        /// Records a copy of mip zero of a single-layer, single-sample 2D texture.
        /// The source needs `COPY_SRC` and a buffer-copyable single-aspect format.
        pub fn record(
            gpu: &GpuContext,
            encoder: &mut wgpu::CommandEncoder,
            texture: &wgpu::Texture,
        ) -> Result<Self, WgpuRenderError> {
            Self::record_reusing(gpu, encoder, texture, None)
        }
        fn record_reusing(
            gpu: &GpuContext,
            encoder: &mut wgpu::CommandEncoder,
            texture: &wgpu::Texture,
            previous: Option<Self>,
        ) -> Result<Self, WgpuRenderError> {
            let extent = texture.size().physical_size(texture.format());
            let format = texture.format();
            let texel_bytes = format.block_copy_size(None).unwrap_or_default();
            if texture.dimension() != wgpu::TextureDimension::D2
                || extent.depth_or_array_layers != 1
                || texture.sample_count() != 1
                || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
                || texel_bytes == 0
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "readback requires a single-sample 2D COPY_SRC texture with one layer and a copyable aspect",
                ));
            }
            let (bw, bh) = format.block_dimensions();
            let row_bytes = (extent.width / bw)
                .checked_mul(texel_bytes)
                .ok_or(WgpuRenderError::Capacity("texture readback row"))?;
            let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let row_stride = row_bytes
                .checked_next_multiple_of(alignment)
                .ok_or(WgpuRenderError::Capacity("texture readback row"))?;
            let size = u64::from(row_stride) * u64::from(extent.height / bh);
            if size > gpu.device().limits().max_buffer_size || usize::try_from(size).is_err() {
                return Err(WgpuRenderError::Capacity("texture readback buffer"));
            }
            let buffer = previous
                .filter(|old| {
                    old.epoch == gpu.epoch()
                        && old.format == format
                        && old.extent == extent
                        && old.row_stride == row_stride as usize
                })
                .map(|old| old.buffer)
                .unwrap_or_else(|| {
                    gpu.device().create_buffer(&wgpu::BufferDescriptor {
                        label: Some("nara texture readback"),
                        size,
                        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    })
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
                format,
                extent,
                row_bytes: row_bytes as usize,
                row_stride: row_stride as usize,
            })
        }

        /// Reads tightly packed bytes in the source format after the caller submits the copy.
        pub fn read(self, gpu: &GpuContext) -> Result<Vec<u8>, WgpuRenderError> {
            self.read_timeout(gpu, DEFAULT_GPU_TIMEOUT)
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
            self.map(gpu, submission, timeout)
        }
        fn map(
            &self,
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
        readback_rgba8_timeout(gpu, texture, DEFAULT_GPU_TIMEOUT, Vec::new())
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
        let mut pixels = FrameReadback::default().capture(gpu, texture, timeout, retained)?;
        order.into_rgba(&mut pixels);
        Ok(pixels)
    }

    pub(super) enum ChannelOrder {
        Rgba,
        Bgra,
    }

    impl ChannelOrder {
        pub(super) fn from_format(format: wgpu::TextureFormat) -> Result<Self, WgpuRenderError> {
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

        pub(super) fn into_rgba(self, pixels: &mut [u8]) {
            if matches!(self, Self::Bgra) {
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/readback_native.rs"]
mod native_tests;

#[cfg(test)]
#[path = "../../tests/unit/gpu/readback.rs"]
mod tests;
