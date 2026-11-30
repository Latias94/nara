use std::time::Duration;

use nara_render_core::gpu::{GpuContext, WgpuImageOutput};

pub(super) fn wait_for_submission(gpu: &GpuContext, submission: wgpu::SubmissionIndex) {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
}

pub(super) fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
    let texture = output.native_texture().unwrap();
    let size = texture.size();
    let row = (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_3d_readback"),
        size: u64::from(row) * u64::from(size.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(row),
                ..Default::default()
            },
        },
        size,
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (mapped, received) = std::sync::mpsc::channel();
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        mapped.send(result).unwrap();
    });
    wait_for_submission(gpu, submission);
    received
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    slice
        .get_mapped_range()
        .unwrap()
        .chunks_exact(row as usize)
        .flat_map(|pixels| pixels[..size.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect()
}
