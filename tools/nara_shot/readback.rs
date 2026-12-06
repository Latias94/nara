use std::{sync::mpsc, time::Duration};

use nara::render_wgpu::{GpuContext, wgpu};

use crate::capture::CaptureError;

const GPU_TIMEOUT: Duration = Duration::from_secs(30);

/// Owns the copy destination after a graph transient's lifetime ends.
pub struct TextureReadback {
    buffer: wgpu::Buffer,
    row_bytes: usize,
    row_stride: usize,
}

impl TextureReadback {
    /// The caller supplies a single-sample texture whose texels each occupy four bytes.
    pub fn record(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> Self {
        let extent = texture.size();
        let row = extent.width * 4;
        let stride = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara-shot readback"),
            size: u64::from(stride) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            extent,
        );
        Self {
            buffer,
            row_bytes: row as usize,
            row_stride: stride as usize,
        }
    }

    pub fn read(self, gpu: &GpuContext) -> Result<Vec<u8>, CaptureError> {
        let (send, receive) = mpsc::channel();
        let slice = self.buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
        poll(gpu, None)?;
        receive
            .recv_timeout(GPU_TIMEOUT)
            .map_err(|error| CaptureError::Readback(Box::new(error)))?
            .map_err(|error| CaptureError::Readback(Box::new(error)))?;
        let bytes = slice
            .get_mapped_range()
            .map_err(|error| CaptureError::Readback(Box::new(error)))?;
        let mut packed = Vec::with_capacity(bytes.len() / self.row_stride * self.row_bytes);
        for row in bytes.chunks_exact(self.row_stride) {
            packed.extend_from_slice(&row[..self.row_bytes]);
        }
        drop(bytes);
        self.buffer.unmap();
        Ok(packed)
    }
}

pub fn image(gpu: &GpuContext, texture: &wgpu::Texture) -> Result<Vec<u8>, CaptureError> {
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let buffer = TextureReadback::record(gpu.device(), &mut encoder, texture);
    gpu.queue().submit([encoder.finish()]);
    buffer.read(gpu)
}

pub fn poll(
    gpu: &GpuContext,
    submission_index: Option<wgpu::SubmissionIndex>,
) -> Result<(), CaptureError> {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index,
            timeout: Some(GPU_TIMEOUT),
        })
        .map_err(|error| CaptureError::Readback(Box::new(error)))?;
    Ok(())
}
