//! CPU-only render-frame packets, views, presentation mappings, debug draw queues, and materials.

#![forbid(unsafe_code)]

#[cfg(feature = "material")]
pub use bytemuck::{NoUninit, Pod, Zeroable};

#[cfg(feature = "debug-draw")]
pub mod ai_overlay;
#[cfg(feature = "debug-draw")]
pub use ai_overlay::{AiOverlayPlane, AiOverlaySnapshot};
#[cfg(feature = "camera-data")]
mod camera_data;
#[cfg(feature = "runtime")]
mod canvas;
#[cfg(feature = "debug-draw")]
pub mod debug_draw;
#[cfg(feature = "runtime")]
mod error;
#[cfg(feature = "runtime")]
pub mod frame;
mod frozen;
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
mod requirements;
mod resolution;
#[cfg(feature = "camera-data")]
pub use camera_data::*;
pub use requirements::*;
pub use resolution::*;
#[cfg(feature = "camera-data")]
mod pixel_art;
#[cfg(feature = "camera-data")]
pub use pixel_art::*;
#[cfg(feature = "runtime")]
mod presented_meshes;
#[cfg(feature = "runtime")]
mod presented_sprites;
#[cfg(feature = "runtime")]
mod presented_targets;
#[cfg(feature = "runtime")]
mod runtime;
pub mod shader;
#[cfg(feature = "runtime")]
mod target;
#[cfg(feature = "runtime")]
mod time;
#[cfg(feature = "runtime")]
pub mod view;
mod view_id;
#[cfg(feature = "camera-bridge")]
mod view_types;
#[cfg(feature = "camera-bridge")]
pub mod view_values;
#[cfg(feature = "runtime")]
pub mod world_pointer;

/// Common render-frame targets and runtime controls.
pub mod prelude {
    #[cfg(feature = "runtime")]
    pub use crate::{ClearColor, RenderPlugin, RenderTarget, WorldPointer};
}

/// Frame capture and presentation hooks for renderer hosts.
#[cfg(feature = "runtime")]
pub mod runtime_integration {
    pub use crate::frame::build_window_overlay_frame_packet;
    pub use crate::presented_meshes::PresentedMeshPick3d;
    pub use crate::view::{RenderExtractSet, ViewEntityTransform2d};
    pub use crate::world_pointer::{
        PresentedDepthPanels, WorldPointerHits3d, clear_presented_window_frame,
        clear_presented_world_frame, publish_presented_world_frame,
    };
}

#[cfg(feature = "runtime")]
pub use canvas::{CanvasCandidate, WorldCanvas, WorldCanvasFrame};
#[cfg(feature = "debug-draw")]
pub use debug_draw::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DebugDrawPlugin, DebugDrawSnapshot, DeveloperDebugGeometry, FrozenDebugDrawFrame,
};
#[cfg(feature = "runtime")]
pub use error::RenderFramePacketError;
#[cfg(feature = "runtime")]
pub use frame::{
    ImageTargetState, MAX_VIEWS_PER_TARGET, RenderFrame, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImageRegistration, RenderImageTargets,
    RenderPresentationStamp, RenderTargetDependency, ViewSettlement,
    build_image_render_frame_packet, build_render_frame_packet,
    build_render_frame_packet_with_world_canvas, composited_views,
};
pub use frozen::{FrozenFeatureFrame, FrozenTargetOutcome, TargetInvalidationReason};
pub use nara_asset_formats::RenderImage2d;
pub use nara_core::{Color, Extent2d, RenderLayerMask, ViewportRect};
pub use prepare::{
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
};
pub use presentation::{DisplayMapping2d, DisplayRect, DisplaySampling, DisplayScale};
#[cfg(feature = "runtime")]
pub use presented_meshes::{
    PresentedMeshDraw, PresentedMeshPick3d, PresentedMeshes3d, TargetMeshes, ViewDraws,
};
#[cfg(feature = "runtime")]
pub use presented_sprites::{
    PresentedSpriteGeometry2d, PresentedSpriteHit2d, PresentedSpritePicks2d, SpritePickPosition2d,
};
#[cfg(feature = "runtime")]
pub use runtime::{ClearColor, RENDER_PLUGIN_DECLARATION, RENDER_PLUGIN_ID, RenderPlugin, plugin};
#[cfg(feature = "runtime")]
pub use target::{PostProcessMode, RenderFrameTarget, RenderImagePacket, RenderWindowPacket};
#[cfg(feature = "runtime")]
pub use time::CapturedRenderTime;
#[cfg(feature = "runtime")]
pub use view::ExtractedViews;
pub use view_id::RenderViewId;
#[cfg(feature = "camera-bridge")]
pub use view_types::{
    AdditionalViews, ExtractedView, RenderExtractSet, RenderWorldOrigin, ViewDimension, ViewLoadOp,
    ViewMapping, ViewPipelineId,
};
#[cfg(feature = "camera-bridge")]
pub use view_values::{
    FlatViewSet, PbrViewSet, PreparedFlatViews, ResolvedViewExtents, ViewOverrides,
};
#[cfg(feature = "runtime")]
pub use world_pointer::{
    PresentedPoint2d, PresentedRay3d, WorldInputMapping2d, WorldPointer, WorldRayHit3d,
};
