//! Shared render-frame data and GPU resource ownership.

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
mod prepare;
#[cfg(test)]
mod prepare_tests;
mod presentation;
mod target;
#[cfg(feature = "runtime")]
mod time;
#[cfg(feature = "runtime")]
pub mod view;
mod view_id;

pub use canvas::{WorldCanvas, WorldCanvasFrame};
#[cfg(feature = "debug-draw")]
pub use debug_draw::{DebugDraw2d, DebugDraw3d, DebugDrawPass};
pub use error::RenderFramePacketError;
#[cfg(feature = "runtime")]
pub use frame::{
    MAX_VIEWS_PER_TARGET, RenderFrame, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImageTargets, RenderTargetDependency,
    build_image_render_frame_packet, build_render_frame_packet,
    build_render_frame_packet_with_world_canvas,
};
pub use nara_core::Color;
pub use prepare::{
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
};
pub use presentation::{DisplayMapping2d, DisplayRect, DisplaySampling, DisplayScale};
pub use target::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderWindowPacket, ViewportRect,
};
#[cfg(feature = "runtime")]
pub use time::CapturedRenderTime;
#[cfg(feature = "runtime")]
pub use view::{
    ExtractedView, ExtractedViews, ViewDimension, ViewLoadOp, ViewMapping, ViewMapping2d,
    ViewMapping3d, viewport_clip_to_physical, viewport_physical_to_clip,
};
pub use view_id::RenderViewId;
