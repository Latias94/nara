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

        /// Reads a native RGBA8 or BGRA8 image output into tightly packed RGBA8 rows, reusing the
        /// cached staging buffer when compatible. Failed or timed-out captures discard it.
        pub fn read_image_rgba8(
            &mut self,
            gpu: &GpuContext,
            image: &WgpuImageOutput,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            self.read_rgba8_inner(
                gpu,
                image.texture_for_submission(gpu)?,
                timeout,
                vec![Box::new(image.clone())],
            )
        }

        /// Reads a native RGBA8 or BGRA8 texture into tightly packed RGBA8 rows, reusing the
        /// cached staging buffer when compatible. Failed or timed-out captures discard it.
        pub fn read_texture_rgba8(
            &mut self,
            gpu: &GpuContext,
            texture: &wgpu::Texture,
            timeout: Duration,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            self.read_rgba8_inner(gpu, texture, timeout, Vec::new())
        }

        /// Returns whether a reusable staging buffer is currently cached.
        pub const fn has_staging_buffer(&self) -> bool {
            self.0.is_some()
        }

        #[cfg(test)]
        pub(super) fn staging_buffer(&self) -> Option<wgpu::Buffer> {
            self.0.as_ref().map(|staging| staging.buffer.clone())
        }

        fn read_rgba8_inner(
            &mut self,
            gpu: &GpuContext,
            texture: &wgpu::Texture,
            timeout: Duration,
            retained: Vec<Box<dyn Send + Sync>>,
        ) -> Result<Vec<u8>, WgpuRenderError> {
            let order = ChannelOrder::from_format(texture.format())?;
            let mut pixels = self.capture(gpu, texture, timeout, retained)?;
            order.into_rgba(&mut pixels);
            Ok(pixels)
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
        FrameReadback::default().read_texture_rgba8(gpu, texture, DEFAULT_GPU_TIMEOUT)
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
