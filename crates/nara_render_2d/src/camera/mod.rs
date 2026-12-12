//! Orthographic camera tracking and presentation effects.

#[cfg(feature = "camera-scene")]
mod authored;
mod extract;
pub(crate) mod parallax;
mod rig;
mod virtual_camera;
#[cfg(feature = "camera-scene")]
pub use authored::CameraSourceHydrationSet;
pub(crate) use extract::CameraLayers2d;
pub use extract::{CAMERA_2D_PLUGIN_ID, Camera2dPlugin};
pub use nara_render_data::{
    CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d, ParallaxLayer2d,
};
pub use rig::{CameraShake2dState, CameraTarget2d, CameraTargetGroup2d, CameraTracking2d};
pub use virtual_camera::{CameraBrain2d, VirtualCamera2d};

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_render_core::{
    NormalizedViewport, RenderTarget, ViewMapping2d, ViewportRect, view::CameraViewIdentity,
    viewport_clip_to_physical, viewport_physical_to_clip,
};
use nara_scene::spatial::{GlobalTransform2d, Transform2d};

type CameraIdentity = CameraViewIdentity<Camera2d>;

/// An orthographic scene camera.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(CameraIdentity, Transform2d)]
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
    #[must_use]
    pub const fn with_normalized_viewport(mut self, viewport: NormalizedViewport) -> Self {
        self.normalized_viewport = Some(viewport);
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
        transform: &GlobalTransform2d,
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
        transform: &GlobalTransform2d,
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
        transform: &GlobalTransform2d,
        viewport: ViewportRect,
    ) -> Option<ViewMapping2d> {
        let shot = virtual_camera::CameraShot2d::new(transform.affine(), self);
        ViewMapping2d::from_orthographic_half_extents(transform.matrix(), shot.half_view(viewport)?)
    }
}

const ID: PluginId = PluginId::new("nara.camera-rig-2d");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ID, PluginCategory::Render).requires_plugins(&[CAMERA_2D_PLUGIN_ID]);

/// Enables rig tracking, shake, and virtual cameras during view extraction.
/// With `camera-scene` it also hydrates
/// authored cameras in `TaskUpdate` after ready scene switches.
/// Later source edits update camera fields that still match their last applied values.
#[derive(Debug, Default, Clone, Copy)]
pub struct CameraRig2dPlugin;

impl Plugin for CameraRig2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<rig::CameraRigsEnabled>()?;
        extract::install_brains(app)?;
        #[cfg(feature = "camera-scene")]
        authored::install(app)?;
        Ok(())
    }
}
