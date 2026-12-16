//! Shared render-frame data and GPU resource ownership.

#[cfg(feature = "material")]
pub use bytemuck::{NoUninit, Pod, Zeroable};

mod canvas;
#[cfg(feature = "debug-draw")]
pub mod debug_draw;
mod error;
#[cfg(feature = "runtime")]
pub mod frame;
#[cfg(feature = "wgpu")]
pub mod gpu;
pub mod graph;
#[cfg(feature = "image")]
pub mod image;
#[cfg(feature = "material")]
pub mod material;
mod prepare;
#[cfg(test)]
#[path = "../tests/unit/prepare.rs"]
mod prepare_tests;
mod presentation;
#[cfg(feature = "runtime")]
mod presented_meshes;
#[cfg(feature = "runtime")]
mod presented_sprites;
#[cfg(feature = "runtime")]
mod runtime;
pub mod shader;
mod target;
#[cfg(feature = "runtime")]
mod time;
#[cfg(feature = "runtime")]
pub mod view;
mod view_id;
#[cfg(feature = "runtime")]
mod world_pointer;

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

/// Frame capture and presentation hooks for renderer hosts.
#[cfg(feature = "runtime")]
pub mod runtime_integration {
    pub use crate::frame::build_window_overlay_frame_packet;
    pub use crate::view::{RenderExtractSet, ViewEntityTransform2d};
    pub use crate::world_pointer::{
        PresentedDepthPanels, WorldPointerHits3d, clear_presented_window_frame,
        clear_presented_world_frame, publish_presented_world_frame,
    };
}

pub use canvas::{WorldCanvas, WorldCanvasFrame};
#[cfg(all(feature = "debug-draw", feature = "wgpu"))]
pub use debug_draw::DebugDrawPass;
#[cfg(feature = "debug-draw")]
pub use debug_draw::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DebugDrawPlugin, DeveloperDebugGeometry,
};
pub use error::RenderFramePacketError;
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
pub use prepare::{
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
};
pub use presentation::{DisplayMapping2d, DisplayRect, DisplaySampling, DisplayScale};
#[cfg(feature = "runtime")]
pub use presented_meshes::{PresentedMeshDraw, PresentedMeshes3d, TargetMeshes, ViewDraws};
#[cfg(feature = "runtime")]
pub use presented_sprites::{
    PresentedSpriteGeometry2d, PresentedSpriteHit2d, PresentedSpritePicks2d, SpritePickPosition2d,
};
#[cfg(feature = "runtime")]
pub use runtime::{ClearColor, RENDER_PLUGIN_DECLARATION, RENDER_PLUGIN_ID, RenderPlugin, plugin};
pub use target::{
    Extent2d, PostProcessMode, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderWindowPacket, ViewportRect,
};
#[cfg(feature = "runtime")]
pub use time::CapturedRenderTime;
#[cfg(feature = "runtime")]
pub use view::{
    ExtractedView, ExtractedViews, NormalizedViewport, ViewDimension, ViewLoadOp, ViewMapping,
    ViewMapping2d, ViewMapping3d, ViewPipelineId, viewport_clip_to_physical,
    viewport_physical_to_clip,
};
pub use view_id::RenderViewId;
#[cfg(feature = "runtime")]
pub use world_pointer::{
    PresentedPoint2d, PresentedRay3d, WorldInputMapping2d, WorldPointer, WorldRayHit3d,
};
