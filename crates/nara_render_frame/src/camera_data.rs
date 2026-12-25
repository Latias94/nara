use crate::RenderViewId;
use nara_asset_core::Handle;
use nara_asset_formats::RenderImage2d;
use nara_core::{Extent2d, Mat3, Vec2, Vec3, ViewportRect, WindowId};
pub use nara_core::{ViewMapping3d, orthographic_half_extents};
use nara_ecs::{
    Component, Mut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use std::marker::PhantomData;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderTarget {
    #[default]
    PrimaryWindow,
    Window(WindowId),
    Image(Handle<RenderImage2d>),
}

impl RenderTarget {
    #[cfg(feature = "runtime")]
    pub(crate) fn canonical(self, primary: Option<WindowId>) -> Self {
        if self == Self::PrimaryWindow {
            Self::Window(primary.unwrap_or(WindowId::PRIMARY))
        } else {
            self
        }
    }

    #[must_use]
    pub fn window_id(self, primary_window_id: Option<WindowId>) -> Option<WindowId> {
        match self {
            Self::PrimaryWindow => Some(primary_window_id.unwrap_or(WindowId::PRIMARY)),
            Self::Window(window_id) => Some(window_id),
            Self::Image(_) => None,
        }
    }
}

/// A camera's stable view ID, scoped to the camera component type on its entity.
#[derive(Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraViewIdentity<C: Component>(Option<RenderViewId>, Option<u8>, u64, PhantomData<C>);

impl<C: Component> Default for CameraViewIdentity<C> {
    fn default() -> Self {
        Self(None, None, 0, PhantomData)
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

    pub fn observe_pipeline(&mut self, tag: u8) -> bool {
        let changed = self.1.is_some_and(|previous| previous != tag);
        if changed {
            self.0 = None;
        }
        self.1 = Some(tag);
        changed
    }
    pub fn pipeline_tag(&self) -> Option<u8> {
        self.1
    }
    pub fn incarnation(&self) -> u64 {
        self.2
    }
    /// Camera removal hook. The required identity component can outlive its owner.
    pub fn retire(mut world: DeferredWorld<'_>, context: HookContext) {
        if let Some(mut identity) = world.get_mut::<Self>(context.entity) {
            identity.0 = None;
            identity.1 = None;
            identity.2 = identity.2.wrapping_add(1);
        }
    }
}

/// One validated invertible affine camera/projection mapping, shared by drawing and picking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewMapping2d {
    world_from_camera: Mat3,
    viewport_height: f32,
    zoom: f32,
    world_to_clip: Mat3,
    clip_to_world: Mat3,
}

impl ViewMapping2d {
    /// Validated pose and effective lens frozen before projection and affine composition.
    pub fn camera(self) -> (Mat3, f32, f32) {
        (self.world_from_camera, self.viewport_height, self.zoom)
    }
    pub fn orthographic_lens(
        world_from_camera: Mat3,
        height: f32,
        zoom: f32,
        viewport: ViewportRect,
    ) -> Option<Self> {
        if !zoom.is_finite() || zoom <= 0. {
            return None;
        }
        let mut mapping = Self::orthographic(world_from_camera, height / zoom, viewport)?;
        mapping.zoom = zoom;
        Some(mapping)
    }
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
                world_from_camera,
                viewport_height: half_extents.y * 2.,
                zoom: 1.,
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
