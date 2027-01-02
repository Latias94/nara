use crate::*;
use nara_core::{Vec2, Vec3};
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_sprite_anim::{SpriteFrameState, TextureRegion};

fn horizontal(v: Vec3) -> Option<Vec3> {
    Vec3::new(v.x, 0., v.z)
        .as_dvec3()
        .try_normalize()
        .map(|v| v.as_vec3())
}

impl Sprite3dDirectionalSet {
    /// Resolve using a world-space vector pointing from the sprite toward the observer.
    pub fn resolve_for_view(
        &self,
        transform: &GlobalTransform,
        toward_view: Vec3,
    ) -> ResolvedSprite3dDirection<'_> {
        let front = horizontal(self.logical_facing)
            .or_else(|| horizontal(transform.affine().matrix3.z_axis.into()))
            .unwrap_or(Vec3::Z);
        let look = horizontal(toward_view).unwrap_or(front);
        let angle = front.cross(look).y.atan2(front.dot(look));
        let count = match self.mode {
            Sprite3dDirectionMode::FourWay => 4,
            Sprite3dDirectionMode::EightWay => 8,
        };
        let index = ((angle * count as f32 / std::f32::consts::TAU).round() as i32)
            .rem_euclid(count) as usize;
        ResolvedSprite3dDirection {
            index,
            slice: self.slices.get(index),
            grid_row: self.grid.as_ref().and_then(|g| g.direction_rows.get(index)),
        }
    }
}

impl Sprite3dDirectionalGrid {
    /// Computes the normalized UV cell for `(row_slot, active_frame)` in O(1) without allocation.
    #[must_use]
    pub fn resolve_region(
        &self,
        row: u32,
        frame: Option<&SpriteFrameState>,
        base_uv: TextureRegion,
    ) -> TextureRegion {
        let cols = self.cols.max(1);
        let rows = self.rows.max(1);
        let col_start = self.col_start.min(cols - 1);
        let remaining = cols - col_start;
        let effective_col_count = if self.col_count == 0 {
            remaining
        } else {
            self.col_count.min(remaining).max(1)
        };
        let active_frame_index = frame.map_or(self.frame_col, |f| f.frame_index);
        let col = col_start + (active_frame_index % effective_col_count);
        let resolved_row = self.row_offset.saturating_add(row).min(rows - 1);
        let (base_min, base_size, base_max) =
            if base_uv == TextureRegion::FULL || !base_uv.is_valid_uv() {
                (Vec2::ZERO, Vec2::ONE, Vec2::ONE)
            } else {
                (base_uv.min, base_uv.size, base_uv.max().min(Vec2::ONE))
            };
        let (min_x, size_x) = grid_axis_span(col, cols, base_min.x, base_size.x, base_max.x);
        let (min_y, size_y) =
            grid_axis_span(resolved_row, rows, base_min.y, base_size.y, base_max.y);
        TextureRegion::new(Vec2::new(min_x, min_y), Vec2::new(size_x, size_y))
    }
}

fn grid_axis_span(
    index: u32,
    count: u32,
    base_min: f32,
    base_size: f32,
    base_max: f32,
) -> (f32, f32) {
    let t0 = f64::from(index) / f64::from(count);
    let t1 = if index + 1 == count {
        1.0
    } else {
        f64::from(index + 1) / f64::from(count)
    };
    let min_f64 = f64::from(base_min) + t0 * f64::from(base_size);
    let max_f64 = if index + 1 == count {
        f64::from(base_max)
    } else {
        f64::from(base_min) + t1 * f64::from(base_size)
    };
    let min = (min_f64 as f32).clamp(base_min, base_max);
    let max = (max_f64 as f32).clamp(min, base_max);
    let mut size = max - min;
    if min + size > base_max {
        size = f32::from_bits(size.to_bits().saturating_sub(1));
    }
    (min, size)
}

#[derive(Clone, Copy, Debug)]
pub struct Pose {
    pub anchor: Vec3,
    pub local_center_offset: Vec3,
    pub right: Vec3,
    pub up: Vec3,
}

impl Pose {
    pub(crate) fn from_axes(
        anchor: Vec3,
        [x, y]: [Vec3; 2],
        offset: [f64; 2],
        extent: Vec2,
    ) -> Self {
        let (x, y) = (x.as_dvec3(), y.as_dvec3());
        Self {
            anchor,
            local_center_offset: (x * offset[0] + y * offset[1]).as_vec3(),
            right: (x * (f64::from(extent.x) * 0.5)).as_vec3(),
            up: (y * (f64::from(extent.y) * 0.5)).as_vec3(),
        }
    }
    // Keep the f32 Gram matrix used by ray picking and shader normals representable.
    pub(crate) fn checked_center(self, origin: Vec3) -> Option<Vec3> {
        let center = self.relative_center(origin);
        let (x, y) = (self.right.as_dvec3(), self.up.as_dvec3());
        (center.is_finite()
            && crate::basis::usable(x.length_squared(), y.length_squared(), x.dot(y)))
        .then_some(center)
    }

    pub fn relative_center(self, origin: Vec3) -> Vec3 {
        ((self.anchor.as_dvec3() - origin.as_dvec3()) + self.local_center_offset.as_dvec3())
            .as_vec3()
    }
}

#[derive(Clone, Copy)]
pub struct Card<'a> {
    pub pose: Pose,
    pub foot_y: f32,
    pub region: TextureRegion,
    pub flip_x: bool,
    pub flip_y: bool,
    pub slice: Option<&'a Sprite3dSlice>,
    pub grid_row: Option<&'a Sprite3dDirectionalRow>,
    axes: [Vec3; 2],
    #[cfg(feature = "wgpu")]
    pub offset: Vec2,
    #[cfg(feature = "wgpu")]
    pub extent: Vec2,
}

// A local Z reflection does not mirror the card. Remove it from global
// parity before assigning any inherited reflection to a texture axis.
pub(crate) fn card_scale(transform: &GlobalTransform, local: Option<&Transform>) -> Vec2 {
    let basis = transform.affine().matrix3;
    let x = basis.x_axis.as_dvec3();
    let y = basis.y_axis.as_dvec3();
    let lengths = Vec2::new(x.length() as f32, y.length() as f32);
    let diagonal = x.y == 0. && x.z == 0. && y.x == 0. && y.z == 0.;
    let Some(local) = local else {
        if diagonal {
            return lengths * mirror(x.x < 0., y.y < 0.);
        }
        return lengths * mirror(x.cross(y).dot(basis.z_axis.as_dvec3()) < 0., false);
    };
    let mut signs = mirror(local.scale.x < 0., local.scale.y < 0.);
    let determinant = x.cross(y).dot(basis.z_axis.as_dvec3());
    let reflected = (determinant < 0.) ^ (local.scale.z < 0.);
    if determinant != 0. && reflected != (signs.x != signs.y) {
        // A rotated affine alone cannot identify the reflected parent axis.
        // Prefer X unless the aligned basis identifies a Y reflection.
        if diagonal && (y.y < 0.) != (signs.y < 0.) {
            signs.y = -signs.y;
        } else {
            signs.x = -signs.x;
        }
    }
    lengths * signs
}

// Azimuth becomes undefined at the poles. Ease its angular contribution
// to zero over the last 0.1 of horizontal reach on the unit sphere.
fn pole_right(normal: Vec3, camera_right: Vec3) -> Vec3 {
    let horizontal = Vec3::Y.cross(normal);
    let reach = horizontal.length();
    if reach >= 0.1 {
        return horizontal / reach;
    }
    let reference = self::horizontal(camera_right).unwrap_or(Vec3::X);
    let angle = reference
        .cross(horizontal)
        .y
        .atan2(reference.dot(horizontal));
    let t = reach / 0.1;
    nara_core::Quat::from_rotation_y(angle * t * t * (3. - 2. * t)) * reference
}

fn axes(
    transform: &GlobalTransform,
    mode: Sprite3dFacingMode,
    toward: Vec3,
    scale: Vec2,
    camera_right: Option<Vec3>,
) -> [Vec3; 2] {
    if mode == Sprite3dFacingMode::Fixed {
        return [transform.right() * scale.x, transform.up() * scale.y];
    }
    let scale = scale.abs();
    let normal = toward
        .as_dvec3()
        .try_normalize()
        .map_or(Vec3::Z, |n| n.as_vec3());
    if mode == Sprite3dFacingMode::Spherical {
        // Project camera right onto the card plane to preserve camera roll
        // even when the eye passes directly above or below the anchor.
        let reference = camera_right.unwrap_or_else(|| pole_right(normal, Vec3::X));
        let up = normal
            .cross(reference)
            .try_normalize()
            .unwrap_or_else(|| normal.any_orthonormal_vector());
        return [up.cross(normal) * scale.x, up * scale.y];
    }
    let right = pole_right(normal, camera_right.unwrap_or(Vec3::X));
    let pitch = if let Sprite3dFacingMode::TiltedCylindrical { pitch_compensation } = mode {
        let elevation = normal.y.atan2(normal.x.hypot(normal.z));
        elevation * pitch_compensation.clamp(0., 1.)
    } else {
        0.
    };
    let (sin, cos) = pitch.sin_cos();
    [
        right * scale.x,
        (Vec3::Y * cos - right.cross(Vec3::Y) * sin) * scale.y,
    ]
}

impl Sprite3d {
    fn canvas_pivot(&self, scale: Vec2) -> Vec2 {
        let pivot = self.pivot.clamp(Vec2::splat(-0.5), Vec2::splat(0.5));
        if self.facing_mode == Sprite3dFacingMode::Fixed {
            pivot * mirror(scale.x < 0., scale.y < 0.)
        } else {
            pivot
        }
    }

    /// Preserve local mirror signs even under rotated or scaled parents.
    pub fn resolve_card<'a>(
        &self,
        transform: &GlobalTransform,
        local: Option<&Transform>,
        toward: Vec3,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        self.sanitized().resolve(
            transform,
            card_scale(transform, local),
            toward,
            directions,
            frame,
        )
    }
    pub(crate) fn resolve<'a>(
        &self,
        transform: &GlobalTransform,
        scale: Vec2,
        toward: Vec3,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        self.resolve_with_basis(transform, scale, toward, None, directions, frame)
    }

    pub(crate) fn resolve_with_basis<'a>(
        &self,
        transform: &GlobalTransform,
        scale: Vec2,
        toward: Vec3,
        camera_right: Option<Vec3>,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        let toward = if toward.is_finite() { toward } else { Vec3::Z };
        let resolved_dir = directions.map(|d| d.resolve_for_view(transform, toward));
        let grid_pair = directions
            .and_then(|d| d.grid.as_ref())
            .zip(resolved_dir.and_then(|r| r.grid_row));
        let slice = if grid_pair.is_some() {
            None
        } else {
            resolved_dir.and_then(|r| r.slice)
        };
        let grid_row = grid_pair.map(|(_, row)| row);
        let active = frame.and_then(|frame| frame.region);
        let region = if let Some((grid, row)) = grid_pair {
            grid.resolve_region(row.row, frame, self.uv_rect)
        } else {
            match (active, slice) {
                (Some(base), Some(s)) => TextureRegion::new(
                    base.min + s.uv_rect.min * base.size,
                    s.uv_rect.size * base.size,
                ),
                (_, Some(s)) => s.uv_rect,
                (_, None) => active.unwrap_or(self.uv_rect),
            }
        };
        let dir_flip_x = grid_row.map_or_else(|| slice.is_some_and(|s| s.flip_x), |row| row.flip_x);
        let flip_x = self.flip_x ^ dir_flip_x ^ (scale.x < 0.0);
        let flip_y = self.flip_y ^ (scale.y < 0.0);
        let pivot = self.canvas_pivot(scale);
        let (offset, extent, foot_local) =
            if let Some(layout) = frame.and_then(|f| f.layout.as_ref()) {
                let canvas = layout.canvas();
                let center = Vec2::new(
                    layout.sprite_source_offset[0] as f32,
                    layout.sprite_source_offset[1] as f32,
                ) + layout.extent() * 0.5;
                let foot = layout.local_point(
                    Vec2::new(canvas.x * 0.5, if flip_y { 0.0 } else { canvas.y }),
                    self.size,
                    pivot,
                    flip_x,
                    flip_y,
                );
                (
                    layout.local_point(center, self.size, pivot, flip_x, flip_y),
                    self.size * layout.extent() / canvas,
                    foot,
                )
            } else {
                (
                    -pivot * self.size,
                    self.size,
                    Vec2::new(-pivot.x * self.size.x, -(pivot.y + 0.5) * self.size.y),
                )
            };
        let offset = offset + self.trim_offset * self.size * mirror(flip_x, flip_y);
        let [x, y] = axes(transform, self.facing_mode, toward, scale, camera_right);
        Card {
            // Untrimmed canvas foot stays stable across animation frames.
            foot_y: (f64::from(transform.translation().y)
                + f64::from(x.y) * f64::from(foot_local.x)
                + f64::from(y.y) * f64::from(foot_local.y)) as f32,
            pose: Pose::from_axes(
                transform.translation(),
                [x, y],
                offset.as_dvec2().to_array(),
                extent,
            ),
            region,
            flip_x,
            flip_y,
            slice,
            grid_row,
            axes: [x, y],
            #[cfg(feature = "wgpu")]
            offset,
            #[cfg(feature = "wgpu")]
            extent,
        }
    }

    /// Resolve a slice socket or a named animation canvas point without changing the ECS pose.
    /// Use the same sprite-to-eye direction as for directional selection.
    #[must_use]
    pub fn resolve_socket_world_position(
        &self,
        name: &str,
        transform: &GlobalTransform,
        toward_view: Vec3,
        directions: Option<&Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Option<Vec3> {
        self.resolve_socket_with_local(name, transform, None, toward_view, directions, frame)
    }
    pub fn resolve_socket_with_local(
        &self,
        name: &str,
        transform: &GlobalTransform,
        local: Option<&Transform>,
        toward_view: Vec3,
        directions: Option<&Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Option<Vec3> {
        let sprite = self.sanitized();
        let scale = card_scale(transform, local);
        let card = sprite.resolve(transform, scale, toward_view, directions, frame);
        let dir_sockets = card
            .grid_row
            .map(|r| r.sockets.as_slice())
            .or_else(|| card.slice.map(|s| s.sockets.as_slice()));
        if let Some(socket) = dir_sockets.and_then(|s| s.iter().find(|p| p.name == name)) {
            let p = socket.offset * 2. * mirror(card.flip_x, card.flip_y);
            return Some(
                card.pose.anchor
                    + (card.pose.local_center_offset + card.pose.right * p.x + card.pose.up * p.y),
            );
        }
        let p = frame?.socket_local_point(
            name,
            sprite.size,
            sprite.canvas_pivot(scale),
            card.flip_x,
            card.flip_y,
        )? + sprite.trim_offset * sprite.size * mirror(card.flip_x, card.flip_y);
        Some(transform.translation() + card.axes[0] * p.x + card.axes[1] * p.y)
    }
}
fn mirror(x: bool, y: bool) -> Vec2 {
    Vec2::new(if x { -1. } else { 1. }, if y { -1. } else { 1. })
}
