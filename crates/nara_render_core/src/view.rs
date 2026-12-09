use std::marker::PhantomData;

use nara_core::{Affine2, Color, Mat3, Mat4, Ray3d, Vec2, Vec3};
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
}

#[derive(Debug, Default)]
struct ViewContribution {
    views: Vec<ExtractedView>,
    failed: bool,
}

impl AdditionalViews {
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

pub fn orthographic_half_extents(viewport_height: f32, viewport: ViewportRect) -> Option<Vec2> {
    if !viewport_height.is_finite() || viewport_height <= 0.0 || viewport.extent().is_empty() {
        return None;
    }
    let half_height = f64::from(viewport_height) * 0.5;
    let half_width =
        half_height * f64::from(viewport.physical_width) / f64::from(viewport.physical_height);
    let extents = Vec2::new(half_width as f32, half_height as f32);
    (extents.is_finite() && extents.min_element() > 0.0).then_some(extents)
}

/// Invertible projective mapping using WGPU's reverse-Z depth range from one to zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewMapping3d {
    world_to_clip: Mat4,
    clip_to_world: Mat4,
    world_to_view_normal: Option<Mat3>,
    camera_world_position: Option<Vec3>,
    relative_world_to_clip: Option<Mat4>,
    relative_clip_to_world: Option<Mat4>,
    view_to_clip: Option<Mat4>,
}

impl ViewMapping3d {
    /// Constructs a 3D mapping from a combined `world_to_clip` matrix.
    ///
    /// Callers changing projection parameters while moving the camera should prefer
    /// [`Self::from_camera`] or attach the projection matrix via [`Self::with_projection`]
    /// (or bump `CameraCut3d`) so temporal effects reset history cleanly.
    #[must_use]
    pub fn new(world_to_clip: Mat4) -> Option<Self> {
        let determinant = world_to_clip.determinant();
        if !world_to_clip.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let clip_to_world = world_to_clip.inverse();
        clip_to_world.is_finite().then_some(Self {
            world_to_clip,
            clip_to_world,
            world_to_view_normal: None,
            camera_world_position: None,
            relative_world_to_clip: None,
            relative_clip_to_world: None,
            view_to_clip: None,
        })
    }

    /// Attaches the explicit pure view-to-clip projection matrix to a manually constructed
    /// mapping so temporal reprojection detects FOV/projection changes across moving frames.
    #[must_use]
    pub fn with_projection(mut self, projection: Mat4) -> Option<Self> {
        if !projection.is_finite() {
            return None;
        }
        self.view_to_clip = Some(projection);
        Some(self)
    }

    /// Combines the camera's world transform and projection, retaining its normal transform,
    /// pure projection, and origin-free camera-relative clip matrix.
    #[must_use]
    pub fn from_camera(world_from_camera: Mat4, projection: Mat4) -> Option<Self> {
        let linear = Mat3::from_mat4(world_from_camera);
        let determinant = linear.determinant();
        if !world_from_camera.is_finite()
            || !projection.is_finite()
            || !determinant.is_finite()
            || determinant == 0.0
        {
            return None;
        }
        let linear_inv = Mat4::from_mat3(linear.inverse());
        let relative_world_to_clip = projection * linear_inv;
        let rel_det = relative_world_to_clip.determinant();
        if !relative_world_to_clip.is_finite() || !rel_det.is_finite() || rel_det == 0.0 {
            return None;
        }
        let relative_clip_to_world = relative_world_to_clip.inverse();
        if !relative_clip_to_world.is_finite() {
            return None;
        }
        let origin = world_from_camera.w_axis.truncate();
        let mut mapping = Self::new(projection * world_from_camera.inverse())?;
        mapping.world_to_view_normal = Some(linear.transpose());
        mapping.camera_world_position = Some(origin);
        mapping.relative_world_to_clip = Some(relative_world_to_clip);
        mapping.relative_clip_to_world = Some(relative_clip_to_world);
        mapping.view_to_clip = Some(projection);
        Some(mapping)
    }

    /// The world-space origin of the captured camera affine, when supplied to `from_camera`.
    #[must_use]
    pub const fn camera_world_position(self) -> Option<Vec3> {
        self.camera_world_position
    }

    /// Camera-relative `world_to_clip` built directly from `projection * linear_inv` without
    /// introducing large-coordinate translation cancellation, when supplied to `from_camera`.
    #[must_use]
    pub const fn relative_world_to_clip_matrix(self) -> Option<Mat4> {
        self.relative_world_to_clip
    }

    /// Pure view-to-clip projection matrix, when supplied to `from_camera`.
    #[must_use]
    pub const fn view_to_clip_matrix(self) -> Option<Mat4> {
        self.view_to_clip
    }

    /// The inverse transpose of the world-to-view linear transform, when the mapping
    /// was built from its separate camera and projection matrices.
    #[must_use]
    pub const fn world_to_view_normal_matrix(self) -> Option<Mat3> {
        self.world_to_view_normal
    }

    #[must_use]
    pub const fn world_to_clip_matrix(self) -> Mat4 {
        self.world_to_clip
    }

    #[must_use]
    pub const fn clip_to_world_matrix(self) -> Mat4 {
        self.clip_to_world
    }

    /// Returns normalized device coordinates for a point in front of the camera.
    #[must_use]
    pub fn project(self, point: Vec3) -> Option<Vec3> {
        let clip = self.world_to_clip * point.extend(1.0);
        if clip.w <= 0.0 || !clip.is_finite() {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        ndc.is_finite().then_some(ndc)
    }

    /// Starts on the near plane and supports both finite and infinite far planes.
    #[must_use]
    pub fn ray(self, clip: Vec2) -> Option<Ray3d> {
        self.ray_range(clip).map(|(ray, _)| ray)
    }

    pub(crate) fn ray_range(self, clip: Vec2) -> Option<(Ray3d, Option<f32>)> {
        // When built via `from_camera`, unproject in camera-relative space before adding the
        // world-space camera origin so large coordinates (e.g. Z = 2^26 orthographic near/far)
        // never suffer f32 endpoint cancellation.
        let (clip_to_space, origin_offset) =
            match (self.relative_clip_to_world, self.camera_world_position) {
                (Some(rel_c2w), Some(cam_origin)) => (rel_c2w, cam_origin),
                _ => (self.clip_to_world, Vec3::ZERO),
            };
        let near = clip_to_space * clip.extend(1.0).extend(1.0);
        let far = clip_to_space * clip.extend(0.0).extend(1.0);
        let local_origin = near.truncate() / near.w;
        // The far plane can be at infinity, in which case far.w is zero.
        let direction = far.truncate() - local_origin * far.w;
        let ray = Ray3d::new(local_origin + origin_offset, direction)?;
        let distance = if far.w == 0.0 {
            None
        } else {
            let distance =
                (direction.as_dvec3() / f64::from(far.w)).dot(ray.direction().as_dvec3());
            if !distance.is_finite() || distance < 0.0 {
                return None;
            }
            (distance <= f64::from(f32::MAX)).then_some(distance as f32)
        };
        Some((ray, distance))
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
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NormalizedViewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Default for NormalizedViewport {
    fn default() -> Self {
        Self::FULL
    }
}

impl NormalizedViewport {
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// Validates a nonempty normalized rectangle within `[0, 1]`.
    #[must_use]
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Option<Self> {
        let valid = x.is_finite()
            && y.is_finite()
            && width.is_finite()
            && height.is_finite()
            && x >= 0.0
            && y >= 0.0
            && width > 0.0
            && height > 0.0
            && x + width <= 1.0 + 1e-6
            && y + height <= 1.0 + 1e-6;
        valid.then_some(Self {
            x,
            y,
            width: width.min(1.0 - x),
            height: height.min(1.0 - y),
        })
    }

    /// Validates a nonempty normalized rectangle from explicit `[left, right]` and `[top, bottom]`
    /// edges within `[0, 1]`.
    #[must_use]
    pub fn from_edges(left: f32, top: f32, right: f32, bottom: f32) -> Option<Self> {
        let valid = left.is_finite()
            && top.is_finite()
            && right.is_finite()
            && bottom.is_finite()
            && left >= 0.0
            && top >= 0.0
            && right <= 1.0
            && bottom <= 1.0
            && right > left
            && bottom > top;
        valid.then_some(Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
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
        match index {
            0 => Some(Self {
                x: 0.0,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            }),
            1 => Some(Self {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            }),
            2 => Some(Self {
                x: 0.0,
                y: 0.5,
                width: 0.5,
                height: 0.5,
            }),
            3 => Some(Self {
                x: 0.5,
                y: 0.5,
                width: 0.5,
                height: 0.5,
            }),
            _ => None,
        }
    }

    /// Resolves this normalized rectangle to physical pixel coordinates inside `extent`.
    #[must_use]
    pub fn resolve(self, extent: Extent2d) -> Option<ViewportRect> {
        if extent.is_empty() || Self::new(self.x, self.y, self.width, self.height).is_none() {
            return None;
        }
        let w = extent.width as f64;
        let h = extent.height as f64;
        let x0 = (f64::from(self.x) * w).round().clamp(0.0, w) as u32;
        let y0 = (f64::from(self.y) * h).round().clamp(0.0, h) as u32;
        let x1 = (f64::from((self.x + self.width).clamp(0.0, 1.0)) * w)
            .round()
            .clamp(0.0, w) as u32;
        let y1 = (f64::from((self.y + self.height).clamp(0.0, 1.0)) * h)
            .round()
            .clamp(0.0, h) as u32;
        let pw = x1.saturating_sub(x0);
        let ph = y1.saturating_sub(y0);
        ViewportRect::new(x0, y0, pw, ph)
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

impl ExtractedView {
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
        let clip = self.mapping_3d()?.project(point)?;
        Some(viewport_clip_to_physical(self.viewport, clip.truncate()).extend(clip.z))
    }

    #[must_use]
    pub fn viewport_to_ray(&self, point: Vec2) -> Option<Ray3d> {
        self.mapping_3d()?
            .ray(viewport_physical_to_clip(self.viewport, point)?)
    }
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
}

impl ExtractedViews {
    pub fn clear(&mut self) {
        self.views.clear();
        self.world_canvas = None;
        self.image_targets = RenderImageTargets::default();
        self.captured_time = None;
    }
    /// Appends a manually supplied view. The caller owns consistency with the explicit frame
    /// builder configuration and retains its identity with the View owner across captures;
    /// ordinary extraction publishes its configuration atomically instead. Appending a manual
    /// view invalidates the captured time sample for the entire collection.
    pub fn push(&mut self, view: ExtractedView) {
        self.views.push(view);
        self.captured_time = None;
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
mod tests {
    use super::*;

    #[test]
    fn reverse_z_perspective_projects_physical_pixels_and_unprojects_infinite_rays() {
        let projection =
            nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 2.0, 0.25);
        let mapping = ViewMapping3d::new(projection).unwrap();
        let view = ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(25, 30, 200, 100).unwrap(),
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let pixel = view
            .world_to_viewport_3d(Vec3::new(0.0, 0.0, -0.25))
            .unwrap();
        assert_eq!(pixel, Vec3::new(125.0, 80.0, 1.0));
        let ray = view.viewport_to_ray(pixel.truncate()).unwrap();
        assert_eq!(ray.origin(), Vec3::new(0.0, 0.0, -0.25));
        assert_eq!(ray.direction(), Vec3::NEG_Z);
        assert!(view.world_to_viewport(Vec2::ZERO).is_none());
        assert!(view.world_to_viewport_3d(Vec3::Z).is_none());
        assert!(ViewMapping3d::new(Mat4::ZERO).is_none());
    }

    #[test]
    fn orthographic_ray_at_2_pow_26_preserves_direction_and_distance() {
        let origin = Vec3::new(0.0, 0.0, 67_108_864.0);
        let world_from_camera = Mat4::from_translation(origin);
        // Reverse-Z orthographic projection with near = 0.0 and far = 1.0 (ULP at 2^26 is 4.0).
        // Maps camera-space z = 0 -> clip.z = 1.0 (near) and z = -1.0 -> clip.z = 0.0 (far).
        let projection = Mat4::from_cols(
            nara_core::Vec4::new(0.1, 0.0, 0.0, 0.0),
            nara_core::Vec4::new(0.0, 0.1, 0.0, 0.0),
            nara_core::Vec4::new(0.0, 0.0, 1.0, 0.0),
            nara_core::Vec4::new(0.0, 0.0, 1.0, 1.0),
        );
        let mapping = ViewMapping3d::from_camera(world_from_camera, projection).unwrap();
        let (ray, distance) = mapping.ray_range(Vec2::ZERO).unwrap();
        assert_eq!(ray.origin(), origin);
        assert!(
            ray.direction().abs_diff_eq(Vec3::NEG_Z, 1e-6),
            "expected -Z ray direction at Z=2^26, got {:?}",
            ray.direction()
        );
        assert!(
            (distance.unwrap() - 1.0).abs() < 1e-5,
            "expected distance 1.0, got {distance:?}"
        );
    }

    #[test]
    fn normalized_viewport_from_edges_partitions_odd_extents_without_gap_or_overlap() {
        assert!(NormalizedViewport::from_edges(-0.1, 0.0, 0.5, 1.0).is_none());
        assert!(NormalizedViewport::from_edges(0.5, 0.0, 0.5, 1.0).is_none());
        assert!(NormalizedViewport::from_edges(0.0, 0.0, 1.1, 1.0).is_none());
        assert!(NormalizedViewport::from_edges(0.0, f32::NAN, 1.0, 1.0).is_none());

        for (width, height) in [(101, 77), (127, 99), (1919, 1079), (1366, 768)] {
            let extent = Extent2d::new(width, height).unwrap();
            for count in 2..=7u32 {
                let mut cursor = 0u32;
                for index in 0..count {
                    let vp = NormalizedViewport::horizontal_split(index, count)
                        .unwrap()
                        .resolve(extent)
                        .unwrap();
                    assert_eq!(
                        vp.physical_x, cursor,
                        "gap/overlap at {width}x{height} split {index}/{count}"
                    );
                    assert_eq!(vp.physical_y, 0);
                    assert_eq!(vp.physical_height, height);
                    cursor += vp.physical_width;
                }
                assert_eq!(cursor, width);
            }

            let left = NormalizedViewport::from_edges(0.0, 0.0, 0.3, 1.0)
                .unwrap()
                .resolve(extent)
                .unwrap();
            let mid = NormalizedViewport::from_edges(0.3, 0.0, 0.7, 1.0)
                .unwrap()
                .resolve(extent)
                .unwrap();
            let right = NormalizedViewport::from_edges(0.7, 0.0, 1.0, 1.0)
                .unwrap()
                .resolve(extent)
                .unwrap();
            assert_eq!(left.physical_x, 0);
            assert_eq!(left.physical_width, mid.physical_x);
            assert_eq!(mid.physical_x + mid.physical_width, right.physical_x);
            assert_eq!(right.physical_x + right.physical_width, width);
        }
    }
}
