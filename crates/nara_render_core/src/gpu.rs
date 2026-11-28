//! Device, surface, and leased GPU resources shared by rendering plugins.

pub use wgpu;

mod cache;
mod device;
mod error;
mod frame_buffer;
mod output;
mod pass;
pub mod post_process;
#[cfg(all(feature = "winit", not(target_family = "wasm")))]
mod surface;
mod texture_cache;
#[cfg(feature = "gpu-timestamps")]
mod timing;
mod work;

pub use cache::{
    GpuImageCache, GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload, RenderPipelineCache,
    SamplerCache,
};
pub use device::{GpuContext, GpuDeviceErrors, GpuDeviceRequirements, validate_custom_pipeline};
pub use error::WgpuRenderError;
pub use frame_buffer::FrameRingBuffer;
pub use output::WgpuImageOutput;
pub use pass::{
    GpuFrameResources, RenderPass, RenderPassContext, RenderPassRegistry, RenderPresentationHook,
    RenderViewPass, begin_color_pass, sampler_layout_entry, texture_layout_entry,
};
#[cfg(all(feature = "winit", not(target_family = "wasm")))]
pub use surface::{DesktopSurface, SurfaceAcquisition, SurfaceError, SurfaceFrame};
pub use texture_cache::{PooledTextureDescriptor, TextureCache, TextureCacheStats, TextureLease};
#[cfg(feature = "gpu-timestamps")]
pub use timing::{GpuFrameTiming, GpuTimestampProfiler};
pub use work::WgpuNativeWorkStats;

use crate::{Color, Extent2d};

/// One texture view supplied as a render attachment.
#[derive(Clone, Copy, Debug)]
pub struct RenderTargetView<'a> {
    pub view: &'a wgpu::TextureView,
    pub format: wgpu::TextureFormat,
    pub extent: Extent2d,
}

/// Converts a linear, straight-alpha color to premultiplied attachment storage.
pub fn premultiplied_clear_color(color: Color) -> wgpu::Color {
    let alpha = f64::from(color.a);
    wgpu::Color {
        r: f64::from(color.r) * alpha,
        g: f64::from(color.g) * alpha,
        b: f64::from(color.b) * alpha,
        a: alpha,
    }
}
