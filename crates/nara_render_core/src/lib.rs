//! Shared render-frame data and GPU resource ownership.

#[cfg(feature = "material")]
pub use nara_render_frame::{NoUninit, Pod, Zeroable};

#[cfg(feature = "debug-draw")]
pub mod debug_draw;
#[cfg(feature = "runtime")]
pub mod frame;
#[cfg(feature = "wgpu")]
pub mod gpu;
pub use nara_render_frame::graph;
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

/// Headless rendering, submission reports and native readback helpers.
#[cfg(feature = "wgpu")]
pub mod offscreen {
    #[cfg(not(target_family = "wasm"))]
    pub use crate::gpu::offscreen::*;
    pub use crate::gpu::{GpuContext, GpuResidencySnapshot, RenderFrameOutput, Renderer};
    pub use crate::gpu::{WgpuNativeWorkStats, WgpuRenderError};
    pub use crate::{Extent2d, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket};
}

/// Common render settings, fullscreen effects, and scene controls.
pub mod prelude {
    pub use crate::RenderTarget;
    #[cfg(feature = "wgpu")]
    pub use crate::frame::RenderFramePacketExt;
    #[cfg(feature = "gpu-timestamps")]
    pub use crate::gpu::GpuProfilerConfig;
    #[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
    pub use crate::gpu::OffscreenRunner;
    #[cfg(feature = "wgpu")]
    pub use crate::gpu::post_process::{
        CustomPostProcess, CustomPostProcessStack, FullscreenMaterial, FullscreenMaterialAppExt,
        FullscreenShader, PostProcessStage, SelectionOutline,
    };
    #[cfg(feature = "wgpu")]
    pub use crate::gpu::{GpuTelemetry, RenderMemoryBudget, RenderShaderErrors};
    #[cfg(feature = "runtime")]
    pub use crate::{ClearColor, RenderPlugin, WorldPointer};
    #[cfg(feature = "wgpu")]
    pub use nara_render_settings::{
        BloomMode, BloomSettings, ColorGradingLut, ColorGradingSettings, FxaaSettings, HdrSettings,
        LutDomain, RenderQualityTier, ScreenFadeSettings, SharpenSettings, ToneMapping,
        VignetteSettings,
    };
}

#[cfg(all(feature = "debug-draw", feature = "wgpu"))]
pub use debug_draw::DebugDrawPass;
#[cfg(feature = "debug-draw")]
pub use debug_draw::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DebugDrawPlugin, DeveloperDebugGeometry,
};
#[cfg(feature = "wgpu")]
pub use frame::RenderFramePacketExt;
#[cfg(feature = "runtime")]
pub use frame::{
    MAX_VIEWS_PER_TARGET, RenderFrame, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImageRegistration, RenderImageTargets,
    RenderPresentationStamp, RenderTargetDependency, build_image_render_frame_packet,
    build_render_frame_packet, build_render_frame_packet_with_world_canvas,
};
#[cfg(feature = "wgpu")]
pub use gpu::{FullscreenMaterial, FullscreenMaterialAppExt, FullscreenShader};
pub use nara_core::{Color, RenderLayerMask};
#[cfg(feature = "runtime")]
pub use nara_render_frame::{
    CapturedRenderTime, ExtractedView, ExtractedViews, NormalizedViewport, PresentedMeshDraw,
    PresentedMeshes3d, PresentedPoint2d, PresentedRay3d, PresentedSpriteGeometry2d,
    PresentedSpriteHit2d, PresentedSpritePicks2d, SpritePickPosition2d, TargetMeshes,
    ViewDimension, ViewDraws, ViewLoadOp, ViewMapping, ViewMapping2d, ViewMapping3d,
    ViewPipelineId, WorldInputMapping2d, WorldPointer, WorldRayHit3d, viewport_clip_to_physical,
    viewport_physical_to_clip,
};
pub use nara_render_frame::{
    DisplayMapping2d, DisplayRect, DisplaySampling, DisplayScale, Extent2d, PostProcessMode,
    RenderFramePacketError, RenderFrameTarget, RenderImage2d, RenderImagePacket,
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
    RenderTarget, RenderViewId, RenderWindowPacket, ViewportRect, WorldCanvas, WorldCanvasFrame,
};
#[cfg(feature = "runtime")]
pub use runtime::{ClearColor, RENDER_PLUGIN_DECLARATION, RENDER_PLUGIN_ID, RenderPlugin, plugin};
