//! Orthographic cameras and viewpoint extraction.

#[cfg(feature = "camera-scene")]
mod authored;
mod extract;
pub mod parallax;
#[cfg(feature = "camera-scene")]
pub use authored::CameraSourceHydrationSet;
pub use extract::{
    CAMERA_2D_PLUGIN_ID, Camera2dExtractSet, Camera2dPlugin, CameraLayers2d, CameraShotOverrides2d,
    CameraViews2d,
};
pub use nara_render_data::ParallaxLayer2d;

use nara_core::{Affine2, Color, Vec2};
use nara_ecs::Component;
use nara_render_core::{
    NormalizedViewport, RenderTarget, ViewMapping2d, ViewportRect,
    view::{CameraViewIdentity, orthographic_half_extents},
    viewport_clip_to_physical, viewport_physical_to_clip,
};
use nara_scene::spatial::{GlobalTransform, Transform};

type CameraIdentity = CameraViewIdentity<Camera2d>;

/// An orthographic scene camera.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(CameraIdentity, Transform)]
#[component(on_remove = CameraIdentity::retire)]
pub struct Camera2d {
    pub target: RenderTarget,
    /// Authored raster rectangle, in canvas pixels with a fixed canvas or target pixels otherwise.
    /// Extraction clips explicit rectangles to the available raster.
    pub viewport: Option<ViewportRect>,
    /// Resolves against the current raster when `viewport` is `None`.
    /// With neither viewport set, the camera fills the available raster.
    pub normalized_viewport: Option<NormalizedViewport>,
    /// Overrides the target clear. Otherwise the first view clears and later views load.
    pub clear_color: Option<Color>,
    /// Restricts the explicit `clear_color` to the camera's viewport.
    pub viewport_clear: bool,
    pub viewport_height: f32,
    pub order: i32,
    /// Whether to extract a view for this camera.
    pub enabled: bool,
    /// Positive, finite magnification. A value of `2.0` halves the world-space view height.
    pub zoom: f32,
}

impl Default for Camera2d {
    fn default() -> Self {
        Self {
            target: RenderTarget::PrimaryWindow,
            viewport: None,
            normalized_viewport: None,
            clear_color: None,
            viewport_clear: false,
            viewport_height: 720.0,
            order: 0,
            enabled: true,
            zoom: 1.0,
        }
    }
}

impl Camera2d {
    /// Finishes the builder with a render-layer component for spawning the entity.
    #[must_use]
    pub fn into_layered_bundle(self, layers: crate::RenderLayers) -> (Self, crate::RenderLayers) {
        (self, layers)
    }

    #[must_use]
    pub const fn without_clear_color(mut self) -> Self {
        self.clear_color = None;
        self
    }

    #[must_use]
    pub const fn with_viewport(mut self, viewport: ViewportRect) -> Self {
        self.normalized_viewport = None;
        self.viewport = Some(viewport);
        self
    }

    #[must_use]
    pub const fn with_normalized_viewport(mut self, viewport: NormalizedViewport) -> Self {
        self.viewport = None;
        self.normalized_viewport = Some(viewport);
        self
    }

    /// Restores the full available raster, clearing both viewport overrides.
    #[must_use]
    pub const fn without_viewport(mut self) -> Self {
        self.viewport = None;
        self.normalized_viewport = None;
        self
    }

    #[must_use]
    pub const fn with_viewport_clear(mut self, enabled: bool) -> Self {
        self.viewport_clear = enabled;
        self
    }

    #[must_use]
    pub const fn with_viewport_height(mut self, height: f32) -> Self {
        self.viewport_height = height;
        self
    }

    /// Sets magnification independently of the authored viewport height. Use a positive,
    /// finite factor; `2.0` halves the visible world-space height.
    #[must_use]
    pub const fn with_zoom(mut self, zoom: f32) -> Self {
        self.zoom = zoom;
        self
    }

    #[must_use]
    pub fn with_clear_color(mut self, color: impl Into<Option<Color>>) -> Self {
        self.clear_color = color.into();
        self
    }

    #[must_use]
    pub const fn with_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    #[must_use]
    pub const fn with_target(mut self, target: RenderTarget) -> Self {
        self.target = target;
        self
    }

    /// Unprojects target raster pixels with the supplied camera pose and resolved viewport.
    /// Coordinates outside the viewport are extrapolated. For a rigged view, use
    /// [`ExtractedView::viewport_to_world`](nara_render_core::ExtractedView::viewport_to_world).
    /// For logical window pointer positions, use [`WorldPointer::window_to_world`](nara_render_core::WorldPointer::window_to_world)
    /// instead; it accounts for window scaling and the presented viewport.
    #[must_use]
    pub fn screen_to_world(
        &self,
        screen_pos: Vec2,
        transform: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let clip = viewport_physical_to_clip(viewport, screen_pos)?;
        let world = self.mapping(transform, viewport)?.clip_to_world(clip);
        world.is_finite().then_some(world)
    }

    /// Projects a point to target raster pixels with the supplied pose and resolved viewport.
    #[must_use]
    pub fn world_to_screen(
        &self,
        world_pos: Vec2,
        transform: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<Vec2> {
        let screen = viewport_clip_to_physical(
            viewport,
            self.mapping(transform, viewport)?.world_to_clip(world_pos),
        );
        screen.is_finite().then_some(screen)
    }

    fn mapping(
        &self,
        transform: &GlobalTransform,
        viewport: ViewportRect,
    ) -> Option<ViewMapping2d> {
        CameraShot2d::new(crate::projected_affine(transform)?, self).mapping(viewport)
    }
}

/// An orthographic view pose and lens, in world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraShot2d {
    pub pose: Affine2,
    pub viewport_height: f32,
    pub zoom: f32,
}

impl CameraShot2d {
    #[must_use]
    pub const fn new(pose: Affine2, camera: &Camera2d) -> Self {
        Self {
            pose,
            viewport_height: camera.viewport_height,
            zoom: camera.zoom,
        }
    }

    #[must_use]
    pub fn half_view(self, viewport: ViewportRect) -> Option<Vec2> {
        (self.zoom.is_finite() && self.zoom > 0.0).then_some(())?;
        orthographic_half_extents(self.viewport_height / self.zoom, viewport)
    }

    #[must_use]
    pub fn mapping(self, viewport: ViewportRect) -> Option<ViewMapping2d> {
        ViewMapping2d::from_orthographic_half_extents(self.pose.into(), self.half_view(viewport)?)
    }
}
