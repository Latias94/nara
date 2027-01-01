//! Transactional, main-thread video outputs for the shared renderer.
#![forbid(unsafe_code)]
mod texture;
mod upload;
pub use nara_render_core::gpu::WgpuRenderError;
use nara_render_core::gpu::*;
use nara_video::VideoLimits;
pub use texture::{ExternalFrameCopy, VideoTexture, VideoTextureObserver};
mod stream;
pub use stream::*;
mod cutscene;
pub use cutscene::*;
type Result<T> = std::result::Result<T, WgpuRenderError>;

/// Match player queue depth to the upload ring. Encoded input uses a quarter,
/// half or all of the platform packet and byte ceilings, independently of overrides.
#[must_use]
pub fn video_limits_for_budget(budget: &RenderMemoryBudget) -> VideoLimits {
    let platform = VideoLimits::default();
    let divisor = match budget.preset {
        RenderBudgetPreset::CompactTbdr => 4,
        RenderBudgetPreset::BalancedUma => 2,
        RenderBudgetPreset::Desktop => 1,
    };
    VideoLimits {
        max_decoded_frames: budget.resolved_video_upload_slots(),
        decoded_bytes: usize::try_from(budget.resolved_video_decoded_budget_bytes())
            .unwrap_or(usize::MAX),
        max_encoded_packets: platform.max_encoded_packets / divisor,
        encoded_bytes: platform.encoded_bytes / divisor,
    }
}

/// No staging slot can replace the committed image. The current input is retained for retry.
#[derive(Debug)]
pub struct VideoUploadExhausted;
impl std::fmt::Display for VideoUploadExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video upload pool exhausted")
    }
}
impl std::error::Error for VideoUploadExhausted {}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStats {
    pub created_texture_calls: u64,
    pub created_buffer_calls: u64,
    pub video_pipeline_creations: u64,
    pub video_bind_group_creations: u64,
    pub cutscene_pipeline_creations: u64,
    pub cutscene_buffer_creations: u64,
    pub cutscene_rect_uploads: u64,
    pub remap_failures: u64,
    pub upload_rebuilds: u64,
    pub commits: u64,
    pub backpressure: u64,
}
fn pipeline(
    d: &wgpu::Device,
    shader: &'static str,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("video"),
        source: wgpu::ShaderSource::Wgsl(shader.into()),
    });
    let colors = [Some(format.into())];
    let mut desc = RasterPipeline::fullscreen("video", &module, "fs_main", &colors);
    desc.vertex = (&module, "vs_main");
    desc.create(d)
}
fn buffer(d: &wgpu::Device, size: u64, usage: wgpu::BufferUsages, mapped: bool) -> wgpu::Buffer {
    d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("video"),
        size,
        usage,
        mapped_at_creation: mapped,
    })
}

// Keep the native entry points in the GPU group selected by the workspace runner.
#[cfg(all(test, feature = "reference-codec", not(target_family = "wasm")))]
mod gpu_tests {
    use super::texture::tests::gpu_tests as cases;
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn pressure_retires_mapping_slots_and_rebuilds_lazily() {
        cases::pressure_retires_mapping_slots_and_rebuilds_lazily();
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn double_buffer_exhaustion_recovers_the_pending_frame_exactly_once() {
        cases::double_buffer_exhaustion_recovers_the_pending_frame_exactly_once();
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn all_remap_retries_exhausted_can_start_a_new_repair_cycle() {
        cases::all_remap_retries_exhausted_can_start_a_new_repair_cycle();
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn failed_remap_is_skipped_then_repaired_without_rebuilding_the_pool() {
        cases::failed_remap_is_skipped_then_repaired_without_rebuilding_the_pool();
    }
}
