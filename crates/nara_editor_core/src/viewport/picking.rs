use std::{cmp::Ordering, sync::Arc};

use nara_core::{Affine2, EntityUuid, Mat3, Vec2};

use super::{PanelPoint, ViewportCamera2D, WorldPoint};

/// Policy governing unified 2D viewport picking across sprites, tilemaps, masks, and locks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick2dPolicy {
    /// Ignore empty tilemap cells (`cell == 0`) so clicks pass through to lower layers.
    pub skip_empty_tiles: bool,
    /// Minimum effective alpha (`0.0..=1.0`) required to hit a textured sprite when RGBA8 pixel
    /// data is available. `None` tests geometric quad bounds only.
    pub alpha_threshold: Option<f32>,
    /// Reject hits falling outside active clip masks (`ClipMask2d` / `CanvasGroup2d::clip_rect`).
    pub respect_masks: bool,
    /// Skip locked entities so they never intercept viewport clicks.
    pub skip_locked: bool,
}

impl Default for Pick2dPolicy {
    fn default() -> Self {
        Self {
            skip_empty_tiles: true,
            alpha_threshold: Some(0.05),
            respect_masks: true,
            skip_locked: true,
        }
    }
}

impl Pick2dPolicy {
    #[must_use]
    pub const fn bounds_only() -> Self {
        Self {
            skip_empty_tiles: false,
            alpha_threshold: None,
            respect_masks: false,
            skip_locked: true,
        }
    }

    #[must_use]
    pub const fn with_skip_empty_tiles(mut self, skip_empty_tiles: bool) -> Self {
        self.skip_empty_tiles = skip_empty_tiles;
        self
    }

    #[must_use]
    pub const fn with_alpha_threshold(mut self, alpha_threshold: Option<f32>) -> Self {
        self.alpha_threshold = alpha_threshold;
        self
    }

    #[must_use]
    pub const fn with_respect_masks(mut self, respect_masks: bool) -> Self {
        self.respect_masks = respect_masks;
        self
    }

    #[must_use]
    pub const fn with_skip_locked(mut self, skip_locked: bool) -> Self {
        self.skip_locked = skip_locked;
        self
    }
}

/// Canonical 2D draw order matching `nara_render_2d` across sprites and tilemap layers:
/// ascending `layer`, ascending `z`, ascending `sort_key`, descending `sort_y`, then `tie_break`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PickOrder2D {
    pub layer: i32,
    pub z: f32,
    pub sort_key: i32,
    pub sort_y: f32,
    pub tie_break: u64,
}

impl PickOrder2D {
    #[must_use]
    pub fn cmp_draw_order(&self, other: &Self) -> Ordering {
        let norm = |value: f32| if value == 0.0 { 0.0 } else { value };
        self.layer
            .cmp(&other.layer)
            .then_with(|| norm(self.z).total_cmp(&norm(other.z)))
            .then_with(|| self.sort_key.cmp(&other.sort_key))
            .then_with(|| norm(other.sort_y).total_cmp(&norm(self.sort_y)))
            .then_with(|| self.tie_break.cmp(&other.tie_break))
    }
}

/// World-space clip mask matching `ClipMask2d` or `CanvasGroup2d::clip_rect`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickClipMask2D {
    pub world_from_local: Affine2,
    pub size: Vec2,
    pub corner_radius: f32,
    pub inverted: bool,
}

impl PickClipMask2D {
    #[must_use]
    pub fn contains(&self, point: WorldPoint) -> bool {
        if !point.0.is_finite() || !self.world_from_local.is_finite() {
            return self.inverted;
        }
        let half = self.size.as_dvec2() * 0.5;
        let basis = self.world_from_local.matrix2.as_dmat2();
        let determinant = basis.determinant();
        if !half.is_finite()
            || half.min_element() <= 0.0
            || !determinant.is_finite()
            || determinant == 0.0
        {
            return self.inverted;
        }
        let local =
            basis.inverse() * (point.0.as_dvec2() - self.world_from_local.translation.as_dvec2());
        if !local.is_finite() {
            return self.inverted;
        }
        let radius = if self.corner_radius.is_finite() {
            f64::from(self.corner_radius).clamp(0.0, half.min_element())
        } else {
            0.0
        };
        let inner = half - Vec2::ONE.as_dvec2() * radius;
        let q = local.abs() - inner;
        let distance = q.max(Vec2::ZERO.as_dvec2()).length() + q.max_element().min(0.0) - radius;
        (distance <= 0.0) != self.inverted
    }
}

/// CPU RGBA8 pixel buffer and UV window used for sprite alpha-cutoff hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub struct PickAlphaMask2D {
    pub width: u32,
    pub height: u32,
    pub rgba8: Arc<[u8]>,
    pub uv_min: Vec2,
    pub uv_max: Vec2,
    pub flip_x: bool,
    pub flip_y: bool,
    pub tint_alpha: f32,
}

impl PickAlphaMask2D {
    #[must_use]
    pub fn sample_alpha(&self, u_local: f32, v_local: f32) -> Option<f32> {
        if self.width == 0 || self.height == 0 || !u_local.is_finite() || !v_local.is_finite() {
            return None;
        }
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|count| count.checked_mul(4))?;
        if self.rgba8.len() < expected {
            return None;
        }
        let u_norm = if self.flip_x {
            1.0 - u_local.clamp(0.0, 1.0)
        } else {
            u_local.clamp(0.0, 1.0)
        };
        let v_norm = if self.flip_y {
            1.0 - v_local.clamp(0.0, 1.0)
        } else {
            v_local.clamp(0.0, 1.0)
        };
        let u = (self.uv_min.x + u_norm * (self.uv_max.x - self.uv_min.x)).clamp(0.0, 1.0);
        let v = (self.uv_min.y + v_norm * (self.uv_max.y - self.uv_min.y)).clamp(0.0, 1.0);
        let px = ((u * self.width as f32).floor() as i64).clamp(0, i64::from(self.width) - 1)
            as usize;
        let py = ((v * self.height as f32).floor() as i64).clamp(0, i64::from(self.height) - 1)
            as usize;
        let texel = f32::from(self.rgba8[(py * self.width as usize + px) * 4 + 3]) / 255.0;
        let tint = if self.tint_alpha.is_finite() {
            self.tint_alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Some(texel * tint)
    }
}

/// Non-empty cell occupancy grid for a tilemap pick candidate in local coordinates.
/// Cell value `0` is empty; nonzero values denote occupied tiles.
#[derive(Debug, Clone, PartialEq)]
pub struct PickTileGrid2D {
    pub tile_size: Vec2,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub cells: Arc<[u16]>,
}

impl PickTileGrid2D {
    #[must_use]
    pub fn cell_is_occupied(&self, local: Vec2) -> bool {
        if !local.is_finite()
            || !self.tile_size.is_finite()
            || self.tile_size.min_element() <= 0.0
            || self.width == 0
            || self.height == 0
        {
            return false;
        }
        let cx = (f64::from(local.x) / f64::from(self.tile_size.x)).floor() as i64
            - i64::from(self.origin_x);
        let cy = (f64::from(local.y) / f64::from(self.tile_size.y)).floor() as i64
            - i64::from(self.origin_y);
        if !(0..i64::from(self.width)).contains(&cx) || !(0..i64::from(self.height)).contains(&cy) {
            return false;
        }
        let index = cy as usize * self.width as usize + cx as usize;
        self.cells.get(index).copied().is_some_and(|cell| cell != 0)
    }
}

/// Unified 2D viewport pick candidate carrying exact draw order, optional tile occupancy,
/// optional sprite alpha mask, active clip masks, and lock status.
#[derive(Debug, Clone, PartialEq)]
pub struct PickEntry2D {
    pub quad: PickCandidate2D,
    pub bounds: LocalBounds2D,
    pub world_from_local: Affine2,
    pub order: PickOrder2D,
    pub tile_grid: Option<PickTileGrid2D>,
    pub alpha_mask: Option<PickAlphaMask2D>,
    pub clip_masks: Vec<PickClipMask2D>,
    pub locked: bool,
}

impl PickEntry2D {
    #[must_use]
    pub fn new(
        entity: EntityUuid,
        bounds: LocalBounds2D,
        world_from_local: Affine2,
        order: PickOrder2D,
    ) -> Option<Self> {
        let quad = PickCandidate2D::new(entity, bounds, world_from_local)?;
        Some(Self {
            quad,
            bounds,
            world_from_local,
            order,
            tile_grid: None,
            alpha_mask: None,
            clip_masks: Vec::new(),
            locked: false,
        })
    }

    #[must_use]
    pub const fn entity(&self) -> EntityUuid {
        self.quad.entity()
    }

    #[must_use]
    pub fn hits(&self, point: WorldPoint, policy: Pick2dPolicy) -> bool {
        if policy.skip_locked && self.locked {
            return false;
        }
        if !self.quad.contains(point) {
            return false;
        }
        if policy.respect_masks && self.clip_masks.iter().any(|mask| !mask.contains(point)) {
            return false;
        }
        let basis = self.world_from_local.matrix2.as_dmat2();
        let determinant = basis.determinant();
        if !determinant.is_finite() || determinant == 0.0 {
            return false;
        }
        let local = (basis.inverse()
            * (point.0.as_dvec2() - self.world_from_local.translation.as_dvec2()))
        .as_vec2();
        if !local.is_finite() {
            return false;
        }
        if policy.skip_empty_tiles
            && let Some(grid) = &self.tile_grid
            && !grid.cell_is_occupied(local)
        {
            return false;
        }
        if let Some(threshold) = policy.alpha_threshold
            && threshold.is_finite()
            && threshold > 0.0
            && let Some(alpha_mask) = &self.alpha_mask
        {
            let span = self.bounds.max - self.bounds.min;
            let u_local = (local.x - self.bounds.min.x) / span.x;
            let v_local = (self.bounds.max.y - local.y) / span.y;
            if let Some(alpha) = alpha_mask.sample_alpha(u_local, v_local)
                && alpha < threshold
            {
                return false;
            }
        }
        true
    }
}

/// A finite, nonempty rectangle in an entity's local coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalBounds2D {
    min: Vec2,
    max: Vec2,
}

impl LocalBounds2D {
    #[must_use]
    pub fn new(min: Vec2, max: Vec2) -> Option<Self> {
        (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some(Self { min, max })
    }

    fn corners(self) -> [Vec2; 4] {
        [
            self.min,
            Vec2::new(self.max.x, self.min.y),
            self.max,
            Vec2::new(self.min.x, self.max.y),
        ]
    }
}

/// An entity's projected selection quad. Its four corners are also the selection outline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickCandidate2D {
    entity: EntityUuid,
    corners: [WorldPoint; 4],
    winding: f64,
}

impl PickCandidate2D {
    /// Builds the quad from finite affine geometry, including rotations, shears and reflections.
    /// Rejects singular transforms and quads that collapse at world-coordinate precision.
    #[must_use]
    pub fn new(
        entity: EntityUuid,
        bounds: LocalBounds2D,
        world_from_local: Affine2,
    ) -> Option<Self> {
        if !world_from_local.is_finite() {
            return None;
        }
        let x_axis = world_from_local.matrix2.x_axis.as_dvec2();
        let y_axis = world_from_local.matrix2.y_axis.as_dvec2();
        let determinant = x_axis.perp_dot(y_axis);
        if determinant == 0.0 {
            return None;
        }
        let winding = determinant.signum();
        let translation = world_from_local.translation.as_dvec2();
        let corners = bounds.corners().map(|point| {
            let point = x_axis * f64::from(point.x) + y_axis * f64::from(point.y) + translation;
            WorldPoint(point.as_vec2())
        });
        if !corners.iter().all(|point| point.0.is_finite()) {
            return None;
        }
        let convex = (0..corners.len()).all(|index| {
            let start = corners[index];
            let end = corners[(index + 1) % corners.len()];
            let next = corners[(index + 2) % corners.len()];
            winding * edge_cross(start, end, next) > 0.0
        });
        convex.then_some(Self {
            entity,
            corners,
            winding,
        })
    }

    /// Accepts a homogeneous affine matrix with bottom row `[0, 0, 1]`.
    #[must_use]
    pub fn from_matrix(
        entity: EntityUuid,
        bounds: LocalBounds2D,
        world_from_local: Mat3,
    ) -> Option<Self> {
        if world_from_local.x_axis.z != 0.0
            || world_from_local.y_axis.z != 0.0
            || world_from_local.z_axis.z != 1.0
        {
            return None;
        }
        Self::new(entity, bounds, Affine2::from_mat3(world_from_local))
    }

    #[must_use]
    pub const fn entity(self) -> EntityUuid {
        self.entity
    }

    /// Returns the transformed corners in local bottom-left, bottom-right, top-right, top-left
    /// order. Reflections reverse their world-space winding.
    #[must_use]
    pub const fn world_corners(&self) -> [WorldPoint; 4] {
        self.corners
    }

    /// Tests the convex quad, including its boundary.
    #[must_use]
    pub fn contains(&self, point: WorldPoint) -> bool {
        point.0.is_finite()
            && (0..self.corners.len()).all(|index| {
                let start = self.corners[index];
                let end = self.corners[(index + 1) % self.corners.len()];
                self.winding * edge_cross(start, end, point) >= 0.0
            })
    }
}

impl ViewportCamera2D {
    /// Picks the frontmost containing candidate under an in-pane pointer. Supply selectable
    /// candidates in back-to-front paint order. The last containing candidate wins ties.
    #[must_use]
    pub fn pick<'candidate>(
        self,
        cursor: PanelPoint,
        candidates: impl IntoIterator<Item = &'candidate PickCandidate2D>,
    ) -> Option<EntityUuid> {
        if !self.contains(cursor) {
            return None;
        }
        let world = self.panel_to_world(cursor)?;
        candidates
            .into_iter()
            .filter(|candidate| candidate.contains(world))
            .map(|candidate| candidate.entity)
            .last()
    }

    /// Picks the frontmost matching candidate in unified 2D draw order under `policy`.
    #[must_use]
    pub fn pick_with_policy<'entry>(
        self,
        cursor: PanelPoint,
        entries: impl IntoIterator<Item = &'entry PickEntry2D>,
        policy: Pick2dPolicy,
    ) -> Option<EntityUuid> {
        if !self.contains(cursor) {
            return None;
        }
        let world = self.panel_to_world(cursor)?;
        entries
            .into_iter()
            .filter(|entry| entry.hits(world, policy))
            .max_by(|left, right| left.order.cmp_draw_order(&right.order))
            .map(PickEntry2D::entity)
    }
}

fn edge_cross(start: WorldPoint, end: WorldPoint, point: WorldPoint) -> f64 {
    let start = start.0.as_dvec2();
    (end.0.as_dvec2() - start).perp_dot(point.0.as_dvec2() - start)
}

/// Selects intersecting quads in either drag direction, clipped to the pane.
/// Hits include boundary contact and are returned once each in UUID order.
pub fn pick_box_2d<'a>(
    camera: ViewportCamera2D,
    min: PanelPoint,
    max: PanelPoint,
    candidates: impl IntoIterator<Item = &'a PickCandidate2D>,
) -> Vec<EntityUuid> {
    use crate::viewport_common::marquee::{pick_box, polygon_intersects_rect};
    pick_box(
        camera.panel_size(),
        min,
        max,
        candidates,
        |candidate, rect| {
            let mut points = candidate.corners.map(|point| camera.project(point));
            polygon_intersects_rect(&mut points, rect)
        },
        |candidate| candidate.entity,
    )
}
