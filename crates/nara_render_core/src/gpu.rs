//! Device, surface, and leased GPU resources shared by rendering plugins.

pub use wgpu;

mod allocation;
mod cache;
mod canvas;
mod compute;
#[cfg(feature = "debug-draw")]
mod debug;
mod descriptor;
#[cfg(all(
    feature = "winit",
    any(
        all(target_arch = "wasm32", target_os = "unknown"),
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod desktop;
mod device;
#[cfg(feature = "render-diagnostics")]
mod diagnostics;
mod error;
mod frame_buffer;
mod frame_graph;
mod hiz;
pub mod mesh_asset;
mod msaa;
#[cfg(not(target_family = "wasm"))]
mod offscreen;
mod output;
pub mod pass;
mod pipeline_cache;
pub mod post_process;
mod ray_tracing;
pub use ray_tracing::{
    BlasGeometryDesc, RayTracingCapabilities, RayTracingDescriptorError, TlasInstanceDesc,
};
mod readback;
mod renderer;
mod scissor;
pub use scissor::projected_scissor;
mod scene_color_mips;
#[path = "gpu/graph/submission.rs"]
mod submission;
#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
mod surface;
pub(crate) mod telemetry;
mod texture_cache;
#[cfg(feature = "timestamp-support")]
mod timing;
mod work;

pub use allocation::{
    GpuAllocation, GpuAllocationId, GpuByteBudget, GpuByteReservation, ResidencyBindGroupCache,
    SubmissionSequence,
};
pub use cache::{
    GpuImageCache, GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload, RenderPipelineCache,
    SamplerCache,
};
#[cfg(not(target_family = "wasm"))]
pub use compute::readback_compute_buffer;
pub use compute::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePingPongBuffer,
    ComputePipelineSpec, ComputeShader, GpuComputeGraph, readback_compute_buffer_async,
};
#[cfg(feature = "debug-draw")]
pub use debug::{DebugDrawDeveloperSet, DebugDrawLayers, DebugDrawPlugin, DeveloperDebugGeometry};
pub use descriptor::{
    RasterPipeline, begin_depth_pass_with_load, begin_raster_pass, bind_group,
    bind_group_with_kind, binding, buffer_binding, color_attachment, compute_pipeline,
    depth_attachment, depth_state, dispatch_compute, material_blend_state, sampled_texture_layout,
    sampler_binding, set_viewport, texture_binding, validate_viewport,
};
pub use device::{
    GpuContext, GpuDeviceErrors, GpuDeviceRequirements, GpuMapBuffer, SharedGpuErrorObserver,
    supports_safe_multi_draw_indirect_count, validate_custom_pipeline,
};
#[cfg(feature = "render-diagnostics")]
pub use diagnostics::{RenderDiagnostics, RenderFrameDiagnostics};
pub use error::WgpuRenderError;
pub use frame_buffer::FrameRingBuffer;
pub use frame_graph::{
    GraphPass, GraphResourceKey, GraphTexture, GraphTextureHandle, ViewGraph, ViewPassResources,
    ViewStepId,
};
pub use hiz::{DepthPyramid, HizPipelines};
pub use msaa::{MsaaPipelines, multisampled_color_descriptor};
pub use nara_render_settings::GpuDrivenConfig;
#[cfg(all(not(target_family = "wasm"), feature = "timestamp-support"))]
pub use offscreen::OffscreenPassSummary;
#[cfg(not(target_family = "wasm"))]
pub use offscreen::{
    OffscreenDurationSummary, OffscreenFrame, OffscreenRunner, OffscreenRunnerBuilder,
    OffscreenRunnerConfig, OffscreenRunnerError, OffscreenTimingSummary, SteadyStateBudget,
    render_offscreen_frame,
};
pub use output::WgpuImageOutput;
pub use pass::{
    GpuFrameResources, PersistentTextureKey, PersistentTexturePair, RenderPass, RenderPassContext,
    RenderPassRegistry, RenderPresentationHook, RenderViewPass, SubmissionFieldTexture,
    TargetPresentation, TargetPresentations, ViewFrameContext3d, ViewHistory, ViewResourceMap,
    ViewTarget, ViewTemporalCamera, ViewTemporalContext, ViewTemporalCuts, begin_color_pass,
    sampler_layout_entry, texture_layout_entry,
};
pub use pipeline_cache::PersistentPipelineCache;
pub use post_process::{
    BloomMode, BloomSettings, ColorGradingLut, ColorGradingLutError, ColorGradingSettings,
    CustomPostProcess, CustomPostProcessStack, FullscreenMaterial, FullscreenMaterialAppExt,
    FullscreenShader, FxaaSettings, HdrSettings, LutDomain, PostProcessInvocation, PostProcessPass,
    PostProcessShaderDiagnostic, PostProcessStage, PostProcessViewScope, ScreenFadeSettings,
    SelectionOutline, SharpenSettings, ToneMapping, VignetteSettings,
};
pub use readback::{ReadbackError, encode_rgba8_png};
#[cfg(not(target_family = "wasm"))]
pub use readback::{TextureReadback, poll_gpu, readback_rgba8, write_rgba8_png};
pub use renderer::{
    GpuTimingState, RenderFrameOutput, RenderInput, RenderMemoryBudget, RenderReport, Renderer,
};
pub use scene_color_mips::SceneColorMips;
pub use submission::{SubmissionGraph, SubmissionPassContext, SubmissionPassPlan};
#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub use surface::{
    DesktopSurface, SurfaceAcquisition, SurfaceError, SurfaceFrame, SurfaceFrameView,
};
pub use telemetry::{GpuDrivenMode, GpuDrivenStats, GpuTelemetry, RenderShaderErrors};
pub use texture_cache::{PooledTextureDescriptor, TextureCache, TextureCacheStats, TextureLease};
#[cfg(feature = "timestamp-support")]
pub use timing::{
    GPU_COUNTER_COUNT, GpuCounterRange, GpuCounterReservationError, GpuCounterSample,
    GpuFrameTiming, GpuPassTiming, GpuPassTimings, GpuProfilerConfig, GpuScopeKind,
    GpuScopeTimings, GpuTimestampProfiler, GpuTimingScope, MAX_PROFILED_SCOPES,
};
pub use work::BindGroupKind;
pub use work::{
    DeviceLifecycle, DeviceLifecycleState, GpuCallbackHub, GpuEpoch, GpuMap, GpuSubmission,
    GpuWorkStatus, SubmissionTicket, WgpuNativeWorkStats, create_compute_pipeline,
};

use std::time::Duration;

use crate::{Color, Extent2d};

/// Default deadline for native GPU work and readbacks.
pub const DEFAULT_GPU_TIMEOUT: Duration = Duration::from_secs(30);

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
