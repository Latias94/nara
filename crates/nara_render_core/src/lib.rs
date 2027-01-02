//! Shared render-frame data and GPU resource ownership.

// Cargo exposes this dependency's shader root to build.rs via its links metadata.
use nara_render_shaders as _;

#[cfg(feature = "material")]
pub use nara_render_frame::{NoUninit, Pod, Zeroable};

#[cfg(feature = "debug-draw")]
pub mod debug_draw;
#[cfg(feature = "runtime")]
pub mod frame;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "wgpu")]
pub use compute_reflection::{
    ComputeBindingKind, ComputeBindingReflection, ComputeEntryReflection, ComputeStorageAccess,
};

#[cfg(feature = "wgpu")]
mod compute_reflection {
    /// Static resource contract generated alongside a stock WGSL entry point.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ComputeEntryReflection {
        pub entry_point: &'static str,
        pub workgroup_size: [u32; 3],
        pub workgroup_storage_bytes: u32,
        pub bindings: &'static [ComputeBindingReflection],
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ComputeBindingReflection {
        pub group: u32,
        pub binding: u32,
        pub kind: ComputeBindingKind,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ComputeBindingKind {
        UniformBuffer { min_size: u32 },
        StorageBuffer { read_only: bool, min_size: u32 },
        SampledTexture,
        StorageTexture(ComputeStorageAccess),
        Sampler,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ComputeStorageAccess {
        ReadOnly,
        WriteOnly,
        ReadWrite,
    }
}
/// Frame graph declarations and renderer registration errors.
pub mod graph {
    pub use nara_render_frame::graph::{
        CompiledPass, CompiledRenderGraph, GraphError as FrameGraphError, PassId, PassIndex,
        RenderGraph, ResourceId,
    };

    #[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
    pub enum GraphError {
        #[error(transparent)]
        Frame(#[from] FrameGraphError),
        #[error("duplicate render pass {:?}", .0.0)]
        DuplicatePass(PassId),
        #[error(
            "atlas owner {owner:?} is already registered by {existing:?}, requested by {incoming:?}"
        )]
        AtlasOwnerConflict {
            owner: (usize, u64),
            existing: PassId,
            incoming: PassId,
        },
    }
}
#[cfg(feature = "image")]
pub use nara_render_frame::image;
#[cfg(feature = "material")]
pub use nara_render_frame::material;
#[cfg(test)]
#[path = "../tests/unit/prepare.rs"]
mod prepare_tests;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub use nara_render_frame::runtime_integration;
pub mod shader;
#[cfg(feature = "runtime")]
pub use nara_render_frame::view;
#[cfg(feature = "runtime")]
pub use nara_render_frame::world_pointer;
#[cfg(feature = "runtime")]
pub use nara_render_frame::{
    PixelArtPreset2d,
    view_values::{CameraCanvasInputs, CameraCanvasSet, OverrideSnapshot},
};

/// Headless rendering, submission reports and native readback helpers.
#[cfg(feature = "wgpu")]
pub mod offscreen {
    pub use crate::gpu::{GpuContext, GpuResidencySnapshot, RenderFrameOutput, Renderer};
    pub use crate::gpu::{WgpuNativeWorkStats, WgpuRenderError};
    pub use crate::{Extent2d, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket};
}

/// Common render settings, fullscreen effects, and scene controls.
pub mod prelude {
    #[cfg(feature = "wgpu")]
    pub use crate::frame::RenderFramePacketExt;
    #[cfg(feature = "gpu-timestamps")]
    pub use crate::gpu::GpuProfilerConfig;
    #[cfg(feature = "wgpu")]
    pub use crate::gpu::post_process::PostProcessStage;
    #[cfg(feature = "wgpu")]
    pub use crate::gpu::{GpuTelemetry, RenderMemoryBudget, RenderShaderErrors};
    #[cfg(feature = "runtime")]
    pub use crate::{ClearColor, RenderPlugin, RenderTarget, WorldPointer};
    #[cfg(feature = "wgpu")]
    pub use nara_render_settings::{
        BloomMode, BloomSettings, ChromaticAberrationSettings, ColorGradingLut,
        ColorGradingSettings, DynamicResolutionConfig, DynamicResolutionController,
        FilmGrainSettings, FramePacingConfig, FxaaSettings, HdrSettings,
        HostDynamicResolutionPolicy, LensDistortionSettings, LutDomain, RenderQualityTier,
        ResolutionTimingSource, ScreenFadeSettings, SharpenSettings, ToneMapping, VignetteSettings,
    };
}

#[cfg(all(feature = "debug-draw", feature = "wgpu"))]
pub use debug_draw::DebugDrawPass;
#[cfg(feature = "debug-draw")]
pub use debug_draw::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DebugDrawPlugin, DebugDrawSnapshot, DeveloperDebugGeometry, FrozenDebugDrawFrame,
};
#[cfg(feature = "wgpu")]
pub use frame::RenderFramePacketExt;
#[cfg(feature = "runtime")]
pub use frame::{
    ImageTargetState, MAX_VIEWS_PER_TARGET, RenderFrame, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImageRegistration, RenderImageTargets,
    RenderPresentationStamp, RenderTargetDependency, build_image_render_frame_packet,
    build_render_frame_packet, build_render_frame_packet_with_world_canvas,
};
pub use nara_core::{Color, RenderLayerMask};
#[cfg(feature = "runtime")]
pub use nara_render_frame::{
    CanvasCandidate, CapturedRenderTime, ExtractedView, ExtractedViews, NormalizedViewport,
    PostProcessMode, PresentedMeshDraw, PresentedMeshes3d, PresentedPoint2d, PresentedRay3d,
    PresentedSpriteGeometry2d, PresentedSpriteHit2d, PresentedSpritePicks2d,
    RenderFramePacketError, RenderFrameTarget, RenderImagePacket, RenderTarget, RenderWindowPacket,
    SpritePickPosition2d, TargetMeshes, ViewDimension, ViewDraws, ViewLoadOp, ViewMapping,
    ViewMapping2d, ViewMapping3d, ViewOverrides, ViewPipelineId, WorldCanvas, WorldCanvasFrame,
    WorldInputMapping2d, WorldPointer, WorldRayHit3d, viewport_clip_to_physical,
    viewport_physical_to_clip,
};
pub use nara_render_frame::{
    DisplayMapping2d, DisplayRect, DisplaySampling, DisplayScale, Extent2d, FrozenFeatureFrame,
    FrozenTargetOutcome, RenderImage2d, RenderResourceContentHash, RenderResourceKey,
    RenderResourceKind, RenderResourceSnapshot, RenderViewId, TargetInvalidationReason,
    ViewportRect,
};
pub use nara_render_frame::{
    ImageRegion, SamplingPoint, TemporalSampling, ViewResolution, ViewResolutionRequest,
    ViewTargetRole, quantize_render_axis, quantize_render_extent, temporal_mip_lod_bias,
    temporal_phase_count,
};
#[cfg(feature = "runtime")]
pub use runtime::{ClearColor, RENDER_PLUGIN_DECLARATION, RENDER_PLUGIN_ID, RenderPlugin, plugin};
