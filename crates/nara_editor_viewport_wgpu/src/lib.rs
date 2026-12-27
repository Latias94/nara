#![forbid(unsafe_code)]

//! Native offscreen rendering on a host-provided WGPU device.
//!
//! The default scene-preview feature supplies the authoring preview and stock 2D and 3D passes.

#[cfg(feature = "scene-preview")]
pub mod assets;
#[cfg(feature = "scene-preview")]
mod error;
mod gpu;
#[cfg(feature = "scene-preview")]
mod overlay;
#[cfg(feature = "scene-preview")]
mod scene;

#[cfg(feature = "scene-preview")]
use nara_editor_core::DocumentStamp;
#[cfg(feature = "scene-preview")]
use nara_editor_core::viewport::ViewportCamera2D;
#[cfg(feature = "scene-preview")]
use nara_render_core::Extent2d;

#[cfg(feature = "scene-preview")]
pub use assets::PreviewAssets;
#[cfg(feature = "scene-preview")]
pub use error::{
    PreviewError, ViewportImageDecodeError, ViewportKtx2DecodeError, ViewportMaterialError,
};
pub use gpu::{
    RenderedFrame, ViewportDevice, ViewportError, ViewportGpu, ViewportGpuTiming,
    request_viewport_device,
};
#[cfg(feature = "scene-preview")]
pub use nara_render_frame::ai_overlay;
#[cfg(feature = "scene-preview")]
pub use overlay::{
    DebugOverlays3d, OverlaySettings2d, OverlaySettings3d, OverlayTool2d, TileBrushOverlay,
    ViewportLayout, ViewportMode, ViewportSnapshot, ViewportSnapshotRequest,
};
#[cfg(feature = "scene-preview")]
pub use scene::{PreviewScene, SpatialMarker, is_3d};

/// The host's generation of the prepared assets accompanying a preview document.
#[cfg(feature = "scene-preview")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AssetRevision(u64);

#[cfg(feature = "scene-preview")]
impl AssetRevision {
    pub const fn new(revision: u64) -> Self {
        Self(revision)
    }

    pub fn advance(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// Identifies the authoring and asset data that produced a preview.
#[cfg(feature = "scene-preview")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewStamp {
    pub document: DocumentStamp,
    pub assets: AssetRevision,
}

#[cfg(feature = "scene-preview")]
pub fn physical_extent(camera: &ViewportCamera2D, scale: f32) -> Result<Extent2d, PreviewError> {
    let physical = (camera.panel_size().as_vec2() * scale).round();
    if physical.min_element() < 1.0
        || !physical.is_finite()
        || f64::from(physical.max_element()) > f64::from(i32::MAX)
    {
        return Err(PreviewError::InvalidExtent);
    }
    Extent2d::new(physical.x as u32, physical.y as u32).ok_or(PreviewError::InvalidExtent)
}
