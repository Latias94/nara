use std::marker::PhantomData;

use nara_core::{Affine2, Color, Mat3, Ray3d, Vec2, Vec3};
pub use nara_core::{ViewMapping3d, orthographic_half_extents};
use nara_ecs::{
    Component, Entity, Mut, Resource, SystemSet, World,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_window::{Window, WindowId};

use crate::{
    CapturedRenderTime, Extent2d, RenderImageTargets, RenderTarget, RenderViewId, ViewportRect,
    WorldCanvas,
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
    Camera3d,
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

/// A camera's stable view ID, scoped to the camera component type on its entity.
#[derive(Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraViewIdentity<C: Component>(Option<RenderViewId>, PhantomData<C>);

impl<C: Component> Default for CameraViewIdentity<C> {
    fn default() -> Self {
        Self(None, PhantomData)
    }
}

impl<C: Component> CameraViewIdentity<C> {
    /// The ID assigned on the camera's first eligible extraction.
    #[must_use]
    pub const fn id(&self) -> Option<RenderViewId> {
        self.0
    }

    /// Reuses the camera's ID or acquires one for its first eligible extraction.
    pub fn acquire(mut identity: Mut<'_, Self>) -> Option<RenderViewId> {
        if let Some(id) = identity.0 {
            return Some(id);
        }
        let id = RenderViewId::try_acquire()?;
        identity.0 = Some(id);
        Some(id)
    }

    /// Camera removal hook. The required identity component can outlive its owner.
    pub fn retire(mut world: DeferredWorld<'_>, context: HookContext) {
        if let Some(mut identity) = world.get_mut::<Self>(context.entity) {
            identity.0 = None;
        }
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

/// One validated invertible affine camera/projection mapping, shared by drawing and picking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewMapping2d {
    world_to_clip: Mat3,
    clip_to_world: Mat3,
}

impl ViewMapping2d {
    #[must_use]
    pub fn orthographic(
        world_from_camera: Mat3,
        viewport_height: f32,
        viewport: ViewportRect,
    ) -> Option<Self> {
        let half_extents = orthographic_half_extents(viewport_height, viewport)?;
        Self::from_orthographic_half_extents(world_from_camera, half_extents)
    }

    pub fn from_orthographic_half_extents(
        world_from_camera: Mat3,
        half_extents: Vec2,
    ) -> Option<Self> {
        let determinant = world_from_camera.determinant();
        if !world_from_camera.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let projection = Mat3::from_scale(half_extents.recip());
        let world_to_clip = projection * world_from_camera.inverse();
        let clip_to_world = world_from_camera * Mat3::from_scale(half_extents);
        let determinant = world_to_clip.determinant();
        (world_to_clip.is_finite()
            && clip_to_world.is_finite()
            && determinant.is_finite()
            && determinant != 0.0)
            .then_some(Self {
                world_to_clip,
                clip_to_world,
            })
    }

    #[must_use]
    pub fn world_to_clip(self, point: Vec2) -> Vec2 {
        self.world_to_clip.transform_point2(point)
    }

    #[must_use]
    pub fn world_vector_to_clip(self, vector: Vec2) -> Vec2 {
        self.world_to_clip.transform_vector2(vector)
    }

    #[must_use]
    pub fn clip_to_world(self, point: Vec2) -> Vec2 {
        self.clip_to_world.transform_point2(point)
    }

    /// Returns the captured affine world-to-clip projection for uniform packing.
    #[must_use]
    pub const fn world_to_clip_matrix(self) -> Mat3 {
        self.world_to_clip
    }

    /// Returns the captured inverse projection for uniform packing.
    #[must_use]
    pub const fn clip_to_world_matrix(self) -> Mat3 {
        self.clip_to_world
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

/// Normalized viewport rectangle in `[0, 1]` target coordinates with top-left origin.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct NormalizedViewport {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Default for NormalizedViewport {
    fn default() -> Self {
        Self::FULL
    }
}

impl NormalizedViewport {
    pub const FULL: Self = Self {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };

    /// Clips a finite rectangle to `[0, 1]` and returns it if the intersection is nonempty.
    #[must_use]
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Option<Self> {
        if ![x, y, width, height].into_iter().all(f32::is_finite) {
            return None;
        }
        Self::from_edges(
            x.clamp(0.0, 1.0),
            y.clamp(0.0, 1.0),
            (x + width).clamp(0.0, 1.0),
            (y + height).clamp(0.0, 1.0),
        )
    }

    /// Validates a nonempty normalized rectangle from explicit `[left, right]` and `[top, bottom]`
    /// edges within `[0, 1]`.
    #[must_use]
    pub const fn from_edges(left: f32, top: f32, right: f32, bottom: f32) -> Option<Self> {
        if 0.0 <= left
            && left < right
            && right <= 1.0
            && 0.0 <= top
            && top < bottom
            && bottom <= 1.0
        {
            Some(Self {
                left,
                top,
                right,
                bottom,
            })
        } else {
            None
        }
    }

    #[must_use]
    pub const fn x(self) -> f32 {
        self.left
    }

    #[must_use]
    pub const fn y(self) -> f32 {
        self.top
    }

    #[must_use]
    pub const fn width(self) -> f32 {
        self.right - self.left
    }

    #[must_use]
    pub const fn height(self) -> f32 {
        self.bottom - self.top
    }

    #[must_use]
    pub const fn left(self) -> f32 {
        self.left
    }

    #[must_use]
    pub const fn top(self) -> f32 {
        self.top
    }

    #[must_use]
    pub const fn right(self) -> f32 {
        self.right
    }

    #[must_use]
    pub const fn bottom(self) -> f32 {
        self.bottom
    }

    /// Horizontal split-screen slice (`index` in `0..count`, left-to-right).
    #[must_use]
    pub fn horizontal_split(index: u32, count: u32) -> Option<Self> {
        if count == 0 || index >= count {
            return None;
        }
        let step = 1.0 / count as f32;
        let x = index as f32 * step;
        let end = if index + 1 == count {
            1.0
        } else {
            (index + 1) as f32 * step
        };
        Self::from_edges(x, 0.0, end, 1.0)
    }

    /// Vertical split-screen slice (`index` in `0..count`, top-to-bottom).
    #[must_use]
    pub fn vertical_split(index: u32, count: u32) -> Option<Self> {
        if count == 0 || index >= count {
            return None;
        }
        let step = 1.0 / count as f32;
        let y = index as f32 * step;
        let end = if index + 1 == count {
            1.0
        } else {
            (index + 1) as f32 * step
        };
        Self::from_edges(0.0, y, 1.0, end)
    }

    /// Four-player split-screen quadrant (`0` = top-left, `1` = top-right, `2` = bottom-left, `3` = bottom-right).
    #[must_use]
    pub const fn quadrant(index: u32) -> Option<Self> {
        let (left, top) = match index {
            0 => (0.0, 0.0),
            1 => (0.5, 0.0),
            2 => (0.0, 0.5),
            3 => (0.5, 0.5),
            _ => return None,
        };
        Self::from_edges(left, top, left + 0.5, top + 0.5)
    }

    /// Quantizes each edge independently and returns a rectangle if it covers any pixels.
    #[must_use]
    pub fn resolve(self, extent: Extent2d) -> Option<ViewportRect> {
        let quantize = |edge, size| (f64::from(edge) * f64::from(size)).round() as u32;
        let x0 = quantize(self.left, extent.width);
        let y0 = quantize(self.top, extent.height);
        let x1 = quantize(self.right, extent.width);
        let y1 = quantize(self.bottom, extent.height);
        ViewportRect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for NormalizedViewport {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "NormalizedViewport")]
        struct Edges {
            left: f32,
            top: f32,
            right: f32,
            bottom: f32,
        }

        let Edges {
            left,
            top,
            right,
            bottom,
        } = Edges::deserialize(deserializer)?;
        Self::from_edges(left, top, right, bottom)
            .ok_or_else(|| serde::de::Error::custom("expected nonempty viewport edges in [0, 1]"))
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
    pub fn from_camera(
        id: RenderViewId,
        camera_entity: Entity,
        target: RenderTarget,
        viewport: ViewportRect,
        mapping: impl Into<ViewMapping>,
        order: i32,
        clear_color: Option<Color>,
    ) -> Self {
        Self {
            id,
            camera_entity,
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

/// Projects into physical pixels and reverse-Z depth. Offscreen and beyond-far points
/// extrapolate. Perspective requires positive clip W, orthographic requires depth at or
/// beyond the near plane (with a small tolerance for roundoff).
#[must_use]
pub fn world_to_viewport_3d(
    mapping: ViewMapping3d,
    viewport: ViewportRect,
    point: Vec3,
) -> Option<Vec3> {
    if viewport.extent().is_empty() {
        return None;
    }
    let clip = mapping.project(point)?;
    if clip.z > 1.0 + 1e-5 && mapping.world_to_clip_matrix().row(3).truncate() == Vec3::ZERO {
        return None;
    }
    let pixel = viewport_clip_to_physical(viewport, clip.truncate()).extend(clip.z);
    pixel.is_finite().then_some(pixel)
}

/// Converts target physical pixels to clip space without clamping points outside the viewport.
#[must_use]
pub fn viewport_physical_to_clip(viewport: ViewportRect, point: Vec2) -> Option<Vec2> {
    if !point.is_finite() || viewport.physical_width == 0 || viewport.physical_height == 0 {
        return None;
    }
    let local = point - Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
    Some(Vec2::new(
        local.x / viewport.physical_width as f32 * 2.0 - 1.0,
        1.0 - local.y / viewport.physical_height as f32 * 2.0,
    ))
}

#[must_use]
pub fn viewport_clip_to_physical(viewport: ViewportRect, clip: Vec2) -> Vec2 {
    Vec2::new(
        viewport.physical_x as f32 + (clip.x + 1.0) * 0.5 * viewport.physical_width as f32,
        viewport.physical_y as f32 + (1.0 - clip.y) * 0.5 * viewport.physical_height as f32,
    )
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct ExtractedViews {
    views: Vec<ExtractedView>,
    world_canvas: Option<WorldCanvas>,
    image_targets: RenderImageTargets,
    captured_time: Option<CapturedRenderTime>,
    pub(crate) world_origin_offset: Option<[f64; 3]>,
}

impl ExtractedViews {
    pub fn clear(&mut self) {
        self.views.clear();
        self.world_canvas = None;
        self.image_targets = RenderImageTargets::default();
        self.captured_time = None;
        self.world_origin_offset = None;
    }
    /// Appends a manually supplied view. The caller owns consistency with the explicit frame
    /// builder configuration and retains its identity with the View owner across captures;
    /// ordinary extraction publishes its configuration atomically instead. Appending a manual
    /// view invalidates the captured time and origin samples for the entire collection.
    pub fn push(&mut self, view: ExtractedView) {
        self.views.push(view);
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
