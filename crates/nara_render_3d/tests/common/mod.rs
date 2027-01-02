#![allow(dead_code)]

use std::time::Duration;

use nara_render_core::{
    Extent2d,
    gpu::{GpuContext, WgpuImageOutput},
};

use nara_render_3d::MsaaSamples;

// Some replacements need more than one frame to finish validation. Wake on
// completion, with a bounded fallback so the renderer can continue polling.
#[cfg(feature = "shader-reflect")]
pub(super) fn redraw_waiter(
    renderer: &mut nara_render_core::gpu::Renderer,
) -> impl Fn(std::time::Instant) + use<> {
    use std::sync::{Arc, mpsc};
    struct Redraw(mpsc::SyncSender<()>);
    impl std::task::Wake for Redraw {
        fn wake(self: Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }
    let (tx, rx) = mpsc::sync_channel(1);
    renderer
        .passes_mut()
        .view_pass_mut::<nara_render_3d::Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .set_redraw_waker(Some(Arc::new(Redraw(tx)).into()));
    move |deadline| {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let _ = rx.recv_timeout(remaining.min(Duration::from_millis(2)));
    }
}

fn submission_timeout(gpu: &GpuContext) -> Duration {
    if gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu {
        // Software Vulkan (llvmpipe) lazily LLVM-JIT-compiles bound shader variants
        // inside vkQueueSubmit, so multi-material MSAA/CoarseLighting frames exceed 10s.
        Duration::from_secs(90)
    } else {
        Duration::from_secs(10)
    }
}

pub(super) fn wait_for_submission(gpu: &GpuContext, submission: Option<wgpu::SubmissionIndex>) {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(submission_timeout(gpu)),
        })
        .unwrap();
}

pub(super) fn read_image(gpu: &GpuContext, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
    let size = output.native_texture().unwrap().size();
    ImageReadback::new(gpu, Extent2d::new(size.width, size.height).unwrap()).read(gpu, output)
}

pub(super) fn capture_pixels(
    name: &str,
    samples: MsaaSamples,
    extent: Extent2d,
    pixels: &[[u8; 4]],
) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let path = std::path::PathBuf::from(directory).join(format!(
            "{name}-{samples:?}-{}x{}.rgba",
            extent.width, extent.height
        ));
        std::fs::write(path, bytemuck::cast_slice(pixels)).unwrap();
    }
}

pub(super) struct ImageReadback {
    buffer: wgpu::Buffer,
    row: u32,
    extent: Extent2d,
}

impl ImageReadback {
    pub(super) fn new(gpu: &GpuContext, extent: Extent2d) -> Self {
        let row = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_readback"),
            size: u64::from(row) * u64::from(extent.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            row,
            extent,
        }
    }

    pub(super) fn read(&self, gpu: &GpuContext, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
        let texture = output.native_texture().unwrap();
        let size = texture.size();
        assert_eq!(
            (size.width, size.height),
            (self.extent.width, self.extent.height)
        );
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(self.row),
                    ..Default::default()
                },
            },
            size,
        );
        let submission = gpu.queue().submit([encoder.finish()]);
        let (mapped, received) = std::sync::mpsc::channel();
        let slice = self.buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap();
        });
        wait_for_submission(gpu, submission);
        received
            .recv_timeout(submission_timeout(gpu))
            .unwrap()
            .unwrap();
        let pixels = slice
            .get_mapped_range()
            .unwrap()
            .chunks_exact(self.row as usize)
            .flat_map(|pixels| pixels[..size.width as usize * 4].as_chunks::<4>().0.iter())
            .copied()
            .collect();
        self.buffer.unmap();
        pixels
    }
}
