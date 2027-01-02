//! Device, surface, and leased GPU resources shared by rendering plugins.

pub use wgpu;

/// Device-wide allocator totals, including resources held by other users of the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuResidencySnapshot {
    pub active_bytes: u64,
    pub reserved_bytes: u64,
}

mod allocation;
mod bind_group;
mod bindless;
pub use bindless::*;
#[cfg(any(test, feature = "shader-reflect"))]
pub mod adapter_matrix;
mod cache;
mod canvas;
pub mod composite_run;
pub mod compute;
mod debug;
mod descriptor;
mod device;
#[cfg(feature = "render-diagnostics")]
mod diagnostics;
mod error;
mod frame_buffer;
mod frame_graph;
mod fusion;
mod reconstruction;
mod transactions;
pub use transactions::*;
#[cfg(not(target_family = "wasm"))]
pub mod external_upscaler;
#[cfg(not(target_family = "wasm"))]
pub use external_upscaler::NativeReconstructionDispatcher;
pub use fusion::*;
pub use reconstruction::*;
mod hiz;
pub mod mesh_asset;
mod msaa;
mod output;
pub mod pass;
mod pipeline_cache;
mod prewarm;
mod producer;
pub use prewarm::{PsoPrewarmOutcome, PsoPrewarmQueue, PsoPrewarmReport};
pub mod post_process;
pub mod ray_tracing;
pub use ray_tracing::{
    BlasGeometryDesc, RayTracingCapabilities, RayTracingDescriptorError,
    RayTracingDeviceCapabilities, RayTracingFallbackReason, RayTracingGateReason,
    RayTracingLaunchCriteria, RayTracingLaunchDecision, RayTracingUseCase,
    RayTracingWorkloadEvidence, TlasInstanceDesc, evaluate_rt_launch_gate,
};
mod readback;
mod renderer;
mod scissor;
pub use scissor::projected_scissor;
mod scene_color_mips;
#[path = "gpu/graph/submission.rs"]
mod submission;
pub(crate) mod telemetry;
mod texture_cache;
#[cfg(feature = "timestamp-support")]
mod timing;
mod upload;
mod work;

pub use crate::{
    ComputeBindingKind, ComputeBindingReflection, ComputeEntryReflection, ComputeStorageAccess,
};
#[cfg(feature = "debug-draw")]
pub use crate::{DebugDrawDeveloperSet, DebugDrawLayers, DebugDrawPlugin, DeveloperDebugGeometry};
pub use allocation::{
    GpuAllocation, GpuAllocationId, GpuByteBudget, GpuByteReservation, ResidencyBindGroupCache,
    SubmissionSequence,
};
pub use bind_group::{BindGroupKey, BindGroupResource, LayoutEntries};
pub use cache::{
    BindingCache, GpuImageCache, GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload,
    RenderPipelineCache, SamplerCache, gl_safe_d2_array_layers, is_gl_cube_ambiguous_d2_array,
};
#[cfg(not(target_family = "wasm"))]
pub use compute::readback_compute_buffer;
pub use compute::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePingPongBuffer,
    ComputePipelineSpec, ComputeShader, GpuComputeGraph, readback_compute_buffer_async,
};
pub use debug::{
    GpuScopeKind, compute_pass_group, create_command_encoder, encoder_group,
    insert_compute_pass_marker, insert_encoder_marker, insert_render_pass_marker,
    render_pass_group,
};
pub use descriptor::{
    PassEncoder, RasterPipeline, begin_depth_pass_with_load, begin_raster_pass, bind_group,
    bind_group_with_kind, binding, buffer_binding, color_attachment, compute_pipeline,
    depth_attachment, depth_state, dispatch_compute, material_blend_state, sampled_texture_layout,
    sampler_binding, set_viewport, texture_binding, validate_viewport,
};
#[cfg(feature = "timestamp-support")]
pub use device::render_stats_enabled;
pub use device::{
    AdapterFacts, GpuCapabilitiesSummary, GpuContext, GpuDeviceErrors, GpuDeviceRequirements,
    GpuFeatureTier, GpuMapBuffer, MAX_SAMPLER_BINDING_ARRAY_ELEMENTS,
    MAX_TEXTURE_BINDING_ARRAY_ELEMENTS, MIN_SAMPLER_BINDING_ARRAY_ELEMENTS,
    MIN_TEXTURE_BINDING_ARRAY_ELEMENTS, MaterialSubmissionCaps, PipelineDevice,
    PipelineRequirementsExt, PipelineTarget, PlatformLimitProfile, RenderConfigCustomizer,
    SharedGpuErrorObserver, default_memory_hints_for_tier, device_capability_limits,
    recommended_budget_preset, resolve_device_limits, resolve_device_limits_for_contract,
    resolve_device_limits_from_parts, storage_access_supported,
    supports_safe_multi_draw_indirect_count, texture_capabilities_from_features,
    validate_custom_pipeline,
};
#[cfg(not(target_family = "wasm"))]
pub use device::{GpuEnvConfig, NativeDeviceBundle, request_native_device_raw};
#[cfg(feature = "render-diagnostics")]
pub use diagnostics::{RenderDiagnostics, RenderFrameDiagnostics};
pub use error::WgpuRenderError;
pub use frame_buffer::FrameRingBuffer;
#[cfg(not(target_family = "wasm"))]
pub use frame_graph::ParallelCommandEncoder;
pub use frame_graph::{
    AttachmentEscape, AttachmentInitial, AttachmentIntent, AttachmentRole, AttachmentWriteInfo,
    ComputeFeatureSpec, DepthUsage, FEATURE_DEPTH, FeaturePipeline, FullscreenEffectSpec,
    GeometryFeatureSpec, GraphPass, GraphResourceKey, GraphTexture, GraphTextureHandle,
    PhysicalPassCount, RenderGraphEdgeInfo, RenderGraphInspection, RenderGraphPassInfo,
    RenderGraphPassKind, RenderGraphResourceInfo, RenderPhase, ViewGraph, ViewPassResources,
    ViewStepId,
};
pub use hiz::{DepthPyramid, HizPipelines};
pub use msaa::{MsaaPipelines, multisampled_color_descriptor};
pub use nara_render_frame::{
    DeviceCapabilityLimits, PipelineRequirementViolation, PipelineRequirements, PipelineStage,
    StageLimit, StageLimitViolation, StageRequirements,
};
pub use nara_render_settings::{
    GpuDrivenConfig, ImageMipDemand, MipResidencyStats, MipStreamingConfig, PhysicalImageRevision,
    PlatformTier,
};
pub use nara_render_settings::{
    GpuShaderContract, RenderBudgetPreset, RenderQualityTier, ResolvedRenderConfig,
    RuntimeRenderProfile,
};
pub use output::WgpuImageOutput;
pub use pass::{
    GpuFrameResources, MIN_GLYPH_ATLAS_BYTES, PersistentTextureKey, PersistentTexturePair,
    RenderPass, RenderPassContext, RenderPassRegistry, RenderPresentationHook, RenderViewPass,
    SubmissionFieldTexture, TargetPresentation, TargetPresentations, ViewFrameContext3d,
    ViewFrameInputs3d, ViewHistory, ViewResourceMap, ViewTarget, ViewTemporalCamera,
    ViewTemporalContext, ViewTemporalCuts, begin_color_pass, sampler_layout_entry,
    texture_layout_entry,
};
pub use pipeline_cache::{
    PersistentPipelineCache, PipelineCacheConfig, PipelineCacheStats,
    default_pipeline_cache_fingerprint, mix_pipeline_cache_fingerprint, pipeline_cache_filename,
    sanitize_app_key,
};
pub use post_process::{
    BloomMode, BloomSettings, ChromaticAberrationSettings, ColorGradingLut, ColorGradingLutError,
    ColorGradingSettings, FilmGrainSettings, FxaaSettings, HdrSettings, LensDistortionSettings,
    LutDomain, PostProcessInvocation, PostProcessPass, PostProcessShaderDiagnostic,
    PostProcessStage, PostProcessViewScope, ScreenFadeSettings, SharpenSettings, ToneMapping,
    VignetteSettings,
};
pub use producer::{
    ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
    PersistentImageProducer,
};
#[cfg(not(target_family = "wasm"))]
pub use readback::{FrameReadback, TextureReadback, poll_gpu, readback_rgba8};
#[cfg(feature = "gpu-resource-stats")]
pub use renderer::GpuWorkHealth;
pub use renderer::{
    DesktopSubmission, GpuTimingState, HostResolution, PrewarmBudget, RenderFrameOutput,
    RenderInput, RenderMemoryBudget, RenderMemoryPressure, RenderReport, Renderer,
    RendererRecovery, SubmissionFeedback, SurfaceFrameTarget,
};
pub use scene_color_mips::SceneColorMips;
pub use submission::{SubmissionGraph, SubmissionPassContext, SubmissionPassPlan};
pub use telemetry::{
    GpuDrivenMode, GpuDrivenStats, GpuTelemetry, RenderShaderErrors,
    init_resources as init_telemetry_resources,
};
pub use texture_cache::{PooledTextureDescriptor, TextureCache, TextureCacheStats, TextureLease};
#[cfg(feature = "timestamp-support")]
pub use timing::{
    GPU_COUNTER_COUNT, GpuCounterRange, GpuCounterReservationError, GpuCounterSample,
    GpuFrameTiming, GpuPassTiming, GpuPassTimings, GpuProfilerConfig, GpuScopeTimings,
    GpuTimestampProfiler, GpuTimingScope, MAX_PROFILED_SCOPES,
};
pub use upload::{
    BufferGrowth, DirtyRangePolicy, FrameUploadBuilder, FrameUploadSlice, MeteredAllocation,
    PassUploads, ResidentBuffer,
};
pub use work::BindGroupKind;
#[cfg(target_family = "wasm")]
pub use work::ValidationRedraw;
#[cfg(not(target_arch = "wasm32"))]
pub use work::retire_on_worker;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use work::retire_on_worker_with;
pub use work::{
    DeviceLifecycle, DeviceLifecycleState, GpuBoundary, GpuCallbackHub, GpuEpoch, GpuMap,
    GpuSubmission, GpuWorkStatus, ResidentBytes, SubmissionTicket, SurfaceImageLease,
    WgpuNativeWorkStats, create_compute_pipeline, trace_gpu_alloc,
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
