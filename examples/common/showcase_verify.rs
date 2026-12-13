//! Verification limits shared by the native and software Vulkan showcases.

use std::time::Duration;

use nara::render_wgpu::wgpu;

pub fn submission_timeout(device_type: wgpu::DeviceType, hardware_timeout: Duration) -> Duration {
    if device_type == wgpu::DeviceType::Cpu {
        // Software Vulkan can compile several LLVM shader variants on the first submission.
        Duration::from_secs(90)
    } else {
        hardware_timeout
    }
}
