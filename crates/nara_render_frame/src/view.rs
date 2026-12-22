pub use crate::camera_data::*;
use nara_core::{Affine2, Color, Ray3d, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource, SystemSet, World};
use nara_window::{Window, WindowId};

use crate::{
    CapturedRenderTime, Extent2d, RenderImageTargets, RenderViewId, ViewportRect, WorldCanvas,
};

/// Resolves entity-local geometry into the world coordinates presented by a 2D view.
/// The 2D renderer provides this hook for passes that draw entity-attached geometry.
#[derive(Resource)]
pub struct ViewEntityTransform2d(pub fn(&World, Entity, &ExtractedView) -> Option<Affine2>);

/// Schedule order for renderers that contribute views and systems that consume completed views.
/// Write shared view inputs before [`Self::AdditionalViews`] so producers and the frame host
/// read the same target configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum RenderExtractSet {
    /// Camera and other view producers run here after their spatial inputs are ready.
    AdditionalViews,
    /// The 3D producer writes its contribution before the 2D producer.
    PbrViews,
    /// The frame host combines contributions for view consumers.
    Views,
}

/// Independent camera contributions for the shared frame extractor.
/// Each producer owns one dimension and publishes its complete list during extraction.
#[derive(Debug, Default, Resource)]
pub struct AdditionalViews {
    two_d: ViewContribution,
    three_d: ViewContribution,
    world_origin_offset: Option<[f64; 3]>,
}

#[derive(Debug, Default)]
struct ViewContribution {
    views: Vec<ExtractedView>,
    failed: bool,
}

impl AdditionalViews {
    /// Records the origin shared by the views from this extraction.
    pub fn set_world_origin_offset(&mut self, offset: [f64; 3]) {
        self.world_origin_offset = Some(offset);
    }

    pub(crate) const fn world_origin_offset(&self) -> Option<[f64; 3]> {
        self.world_origin_offset
    }

    /// Replaces one dimension's contribution, including when it has no views this frame.
    /// A failed capture marks that contribution unavailable until the next successful capture.
    pub fn capture<E>(
        &mut self,
        dimension: ViewDimension,
        extract: impl FnOnce(&mut Vec<ExtractedView>) -> Result<(), E>,
    ) -> Result<(), E> {
        let contribution = match dimension {
            ViewDimension::TwoD => &mut self.two_d,
            ViewDimension::ThreeD => &mut self.three_d,
        };
        contribution.failed = true;
        contribution.views.clear();
        extract(&mut contribution.views)?;
        contribution.failed = false;
        Ok(())
    }

    /// Appends auxiliary views to a dimension whose primary capture succeeded this frame.
    pub fn extend(
        &mut self,
        dimension: ViewDimension,
        extra: impl IntoIterator<Item = ExtractedView>,
    ) {
        let contribution = match dimension {
            ViewDimension::TwoD => &mut self.two_d,
            ViewDimension::ThreeD => &mut self.three_d,
        };
        if !contribution.failed {
            contribution.views.extend(extra);
        }
    }

    /// Returns a contribution, or `None` when its most recent capture failed.
    #[must_use]
    pub fn views(&self, dimension: ViewDimension) -> Option<&[ExtractedView]> {
        let contribution = match dimension {
            ViewDimension::TwoD => &self.two_d,
            ViewDimension::ThreeD => &self.three_d,
        };
        (!contribution.failed).then_some(contribution.views.as_slice())
    }
}

/// Samples the world origin for frames assembled without a captured view collection.
#[derive(Resource)]
pub struct RenderWorldOrigin(pub fn(&World) -> [f64; 3]);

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

/// A view's spatial mapping, independent of its destination and pass order.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::large_enum_variant)] // ViewMapping is Copy; boxing ViewMapping3d would break Copy.
pub enum ViewMapping {
    TwoD(ViewMapping2d),
    ThreeD(ViewMapping3d),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewDimension {
    TwoD,
    ThreeD,
}

impl From<ViewMapping2d> for ViewMapping {
    fn from(mapping: ViewMapping2d) -> Self {
        Self::TwoD(mapping)
    }
}

impl From<ViewMapping3d> for ViewMapping {
    fn from(mapping: ViewMapping3d) -> Self {
        Self::ThreeD(mapping)
    }
}

/// Color attachment operation.
///
/// [`Self::Clear`] affects the entire target, including outside the viewport.
/// [`Self::ClearViewport`] preserves pixels outside the view's viewport and clears only inside it,
/// enabling split-screen and picture-in-picture cameras with independent clear colors and MSAA.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewLoadOp {
    Clear(Color),
    ClearViewport(Color),
    Load,
}

impl ViewLoadOp {
    /// Returns whether pixels outside the view's viewport must be preserved across this view.
    #[must_use]
    pub const fn preserves_outside(self) -> bool {
        matches!(self, Self::Load | Self::ClearViewport(_))
    }

    /// Returns the explicit clear color for full-target or viewport-scoped clears.
    #[must_use]
    pub const fn clear_color(self) -> Option<Color> {
        match self {
            Self::Clear(color) | Self::ClearViewport(color) => Some(color),
            Self::Load => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedView {
    pub id: RenderViewId,
    pub camera_entity: Entity,
    pub view_layers: crate::RenderLayerMask,
    pub target: RenderTarget,
    pub viewport: ViewportRect,
    pub mapping: ViewMapping,
    pub order: i32,
    pub load: ViewLoadOp,
}

/// Selects a renderer for a camera. Attach this component to select a custom pipeline.
/// Cameras without a selection use the stock pipeline for their projection dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Component)]
pub struct ViewPipelineId(&'static str);

impl ViewPipelineId {
    pub const RENDER_2D: Self = Self::new("nara.render.2d");
    pub const RENDER_3D: Self = Self::new("nara.render.3d");

    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    pub const fn for_dimension(dimension: ViewDimension) -> Self {
        match dimension {
            ViewDimension::TwoD => Self::RENDER_2D,
            ViewDimension::ThreeD => Self::RENDER_3D,
        }
    }
}

impl ExtractedView {
    /// Resolves the pipeline selected by the camera in the submission's world.
    pub fn pipeline(&self, world: &World) -> ViewPipelineId {
        world
            .get::<ViewPipelineId>(self.camera_entity)
            .copied()
            .unwrap_or_else(|| ViewPipelineId::for_dimension(self.dimension()))
    }

    /// Assembles a view once its camera identity, viewport, and projection are resolved.
    #[allow(clippy::too_many_arguments)]
    pub fn from_camera(
        id: RenderViewId,
        camera_entity: Entity,
        view_layers: crate::RenderLayerMask,
        target: RenderTarget,
        viewport: ViewportRect,
        mapping: impl Into<ViewMapping>,
        order: i32,
        clear_color: Option<Color>,
    ) -> Self {
        Self {
            id,
            camera_entity,
            view_layers,
            target,
            viewport,
            mapping: mapping.into(),
            order,
            load: clear_color.map_or(ViewLoadOp::Load, ViewLoadOp::Clear),
        }
    }

    #[must_use]
    pub const fn dimension(&self) -> ViewDimension {
        match self.mapping {
            ViewMapping::TwoD(_) => ViewDimension::TwoD,
            ViewMapping::ThreeD(_) => ViewDimension::ThreeD,
        }
    }

    #[must_use]
    pub const fn mapping_2d(&self) -> Option<ViewMapping2d> {
        match self.mapping {
            ViewMapping::TwoD(mapping) => Some(mapping),
            ViewMapping::ThreeD(_) => None,
        }
    }

    #[must_use]
    pub const fn mapping_3d(&self) -> Option<ViewMapping3d> {
        match self.mapping {
            ViewMapping::TwoD(_) => None,
            ViewMapping::ThreeD(mapping) => Some(mapping),
        }
    }

    #[must_use]
    pub fn world_to_viewport(&self, point: Vec2) -> Option<Vec2> {
        Some(viewport_clip_to_physical(
            self.viewport,
            self.mapping_2d()?.world_to_clip(point),
        ))
    }

    #[must_use]
    pub fn viewport_to_world(&self, point: Vec2) -> Option<Vec2> {
        let clip = viewport_physical_to_clip(self.viewport, point)?;
        Some(self.mapping_2d()?.clip_to_world(clip))
    }

    /// Projects a 3D point to physical pixels and reverse-Z depth.
    #[must_use]
    pub fn world_to_viewport_3d(&self, point: Vec3) -> Option<Vec3> {
        world_to_viewport_3d(self.mapping_3d()?, self.viewport, point)
    }

    #[must_use]
    pub fn viewport_to_ray(&self, point: Vec2) -> Option<Ray3d> {
        self.mapping_3d()?
            .ray(viewport_physical_to_clip(self.viewport, point)?)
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
pub use crate::view_values::ViewOverrides;
