pub use crate::camera_data::*;
pub use crate::view_types::{
    AdditionalViews, ExtractedView, RenderExtractSet, RenderWorldOrigin, ViewDimension, ViewLoadOp,
    ViewMapping, ViewPipelineId,
};
use nara_core::{Affine2, Vec2};
#[cfg(test)]
use nara_core::{Color, Vec3};
use nara_ecs::{Entity, Resource, World};
use nara_window::{Window, WindowId};

#[cfg(test)]
use crate::RenderViewId;
use crate::{CapturedRenderTime, Extent2d, RenderImageTargets, ViewportRect, WorldCanvas};

/// Resolves entity-local geometry into the world coordinates presented by a 2D view.
/// The 2D renderer provides this hook for passes that draw entity-attached geometry.
#[derive(Resource)]
pub struct ViewEntityTransform2d(pub fn(&World, Entity, &ExtractedView) -> Option<Affine2>);

/// Normalized edges require a known target extent.
pub fn resolve_camera_viewport<'a>(
    target: RenderTarget,
    viewport: Option<ViewportRect>,
    normalized: Option<NormalizedViewport>,
    primary: Option<WindowId>,
    windows: impl IntoIterator<Item = &'a Window>,
    canvas: Option<WorldCanvas>,
    images: Option<&RenderImageTargets>,
) -> Option<ViewportRect> {
    if normalized.is_some() && viewport.is_some() {
        return None;
    }
    let rect = resolve_viewport(target, viewport, primary, windows, canvas, images)?;
    match normalized {
        Some(edges) => edges.resolve(rect.extent()),
        None => Some(rect),
    }
}

/// Resolves a camera's viewport against its window raster or registered image extent.
/// A manual offscreen host can supply an explicit viewport without registering a destination.
pub fn resolve_viewport<'a>(
    target: RenderTarget,
    viewport: Option<ViewportRect>,
    primary: Option<WindowId>,
    windows: impl IntoIterator<Item = &'a Window>,
    canvas: Option<WorldCanvas>,
    images: Option<&RenderImageTargets>,
) -> Option<ViewportRect> {
    let extent = match target {
        RenderTarget::Image(handle) => images
            .and_then(|images| images.get(handle))
            .map(|image| image.extent()),
        target => {
            let id = target.window_id(primary)?;
            let resolution = windows
                .into_iter()
                .find(|window| window.id == id)
                .map(|window| window.resolution);
            if resolution.is_some_and(|resolution| resolution.is_zero_sized()) {
                return None;
            }
            resolution.map(|resolution| {
                canvas.map_or(
                    Extent2d {
                        width: resolution.physical_width,
                        height: resolution.physical_height,
                    },
                    WorldCanvas::extent,
                )
            })
        }
    };
    match (extent, viewport) {
        (Some(extent), Some(rect)) => ViewportRect::new(
            rect.physical_x,
            rect.physical_y,
            rect.physical_width
                .min(extent.width.saturating_sub(rect.physical_x)),
            rect.physical_height
                .min(extent.height.saturating_sub(rect.physical_y)),
        ),
        (Some(extent), None) => ViewportRect::from_extent(extent),
        (None, viewport) => viewport.filter(|viewport| !viewport.extent().is_empty()),
    }
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct ExtractedViews {
    pub(crate) overrides: crate::view_values::OverrideSnapshot,
    views: Vec<ExtractedView>,
    world_canvas: Option<WorldCanvas>,
    image_targets: RenderImageTargets,
    captured_time: Option<CapturedRenderTime>,
    pub(crate) world_origin_offset: Option<[f64; 3]>,
}

impl ExtractedViews {
    pub fn set_overrides(&mut self, snapshot: crate::view_values::OverrideSnapshot) {
        self.overrides = snapshot;
    }
    pub fn clear(&mut self) {
        self.views.clear();
        self.world_canvas = None;
        self.image_targets = RenderImageTargets::default();
        self.overrides = Default::default();
        self.captured_time = None;
        self.world_origin_offset = None;
    }
    /// Appends a manually supplied view. The caller owns consistency with the explicit frame
    /// builder configuration and retains its identity with the View owner across captures;
    /// ordinary extraction publishes its configuration atomically instead. Appending a manual
    /// view invalidates the captured time and origin samples for the entire collection.
    pub fn push(&mut self, view: ExtractedView) {
        self.views.push(view);
        self.overrides = Default::default();
        self.captured_time = None;
        self.world_origin_offset = None;
    }

    /// Freezes the origin for a manually assembled view collection. Call after adding its views.
    pub fn set_world_origin_offset(&mut self, offset: [f64; 3]) {
        self.world_origin_offset = Some(offset);
    }

    pub fn replace(
        &mut self,
        candidate: &mut Vec<ExtractedView>,
        world_canvas: Option<WorldCanvas>,
        image_targets: &RenderImageTargets,
        captured_time: CapturedRenderTime,
    ) {
        std::mem::swap(&mut self.views, candidate);
        self.world_canvas = world_canvas;
        self.image_targets.clone_from(image_targets);
        self.overrides = Default::default();
        self.captured_time = Some(captured_time);
        self.world_origin_offset = None;
    }
    /// The original Extract sample, unavailable for cleared or manually supplied views.
    #[must_use]
    pub const fn captured_time(&self) -> Option<CapturedRenderTime> {
        self.captured_time
    }
    /// Exact canvas configuration used to derive this extracted camera projection.
    /// First-party capture must use this value rather than a subsequently changed resource.
    #[must_use]
    pub const fn world_canvas(&self) -> Option<WorldCanvas> {
        self.world_canvas
    }
    /// Image destinations and dependencies captured with these camera projections.
    #[must_use]
    pub const fn image_targets(&self) -> &RenderImageTargets {
        &self.image_targets
    }
    #[must_use]
    pub fn as_slice(&self) -> &[ExtractedView] {
        &self.views
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.views.len()
    }
}

#[cfg(test)]
#[path = "../tests/unit/view.rs"]
mod tests;

/// Tests half-open bounds in target raster pixels.
pub fn viewport_contains_pixel(viewport: ViewportRect, screen_position: Vec2) -> bool {
    let x = f64::from(screen_position.x) - f64::from(viewport.physical_x);
    let y = f64::from(screen_position.y) - f64::from(viewport.physical_y);
    (0.0..f64::from(viewport.physical_width)).contains(&x)
        && (0.0..f64::from(viewport.physical_height)).contains(&y)
}

#[cfg(feature = "camera-bridge")]
pub use crate::view_values::{
    FlatViewSet, PbrViewSet, PreparedFlatViews, ResolvedViewExtents, ViewOverrides,
};
