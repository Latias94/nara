//! Verification limits shared by the native and software Vulkan showcases.

use std::time::Duration;

use nara::render_wgpu::{
    GpuContext, OffscreenRunner, OffscreenRunnerConfig, WgpuRenderError, wgpu,
};

// Some showcases include this module for submission_timeout alone.
#[allow(dead_code)]
pub fn request_offscreen() -> Result<(GpuContext, OffscreenRunnerConfig), WgpuRenderError> {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let timeout = submission_timeout(
        gpu.adapter().get_info().device_type,
        Duration::from_secs(30),
    );
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    Ok((gpu, config))
}

pub fn submission_timeout(device_type: wgpu::DeviceType, hardware_timeout: Duration) -> Duration {
    if device_type == wgpu::DeviceType::Cpu {
        // Software Vulkan can compile several LLVM shader variants and rasterize full-res MSAA
        // frames slowly on contended CI runners.
        Duration::from_secs(180)
    } else {
        hardware_timeout
    }
}
