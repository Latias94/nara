//! Optional world-space line overlays for game render hosts.
//!
//! Initialize the resources in the world and register [`DebugDrawPass`] with the render host.
//! The queued geometry draws in insertion order in each matching view from the last target
//! clear onward. Call `clear` when replacing the geometry so that every destination can read
//! the same set of lines. Each queue defaults to 16,384 lines and keeps the earliest valid
//! segments when full.

mod pass;
mod projection;
#[cfg(test)]
mod tests;

use nara_core::{Aabb3d, Color, Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Resource};

use crate::ViewMapping3d;

pub use pass::DebugDrawPass;

const DEFAULT_MAX_LINES: usize = 16_384;
const RECT_EDGES: [[usize; 2]; 4] = [[0, 1], [1, 2], [2, 3], [3, 0]];
const BOX_EDGES: [[usize; 2]; 12] = [
    [0, 1],
    [1, 2],
    [2, 3],
    [3, 0],
    [4, 5],
    [5, 6],
    [6, 7],
    [7, 4],
    [0, 4],
    [1, 5],
    [2, 6],
    [3, 7],
];

#[derive(Debug, Clone, Copy)]
struct Line<Point> {
    points: [Point; 2],
    color: [f32; 4],
    entity: Option<Entity>,
}

/// World-space outlines for 2D views. Colors are linear sRGB with straight alpha.
/// Color channels are clamped to the unit interval. Empty or invalid segments are skipped.
#[derive(Debug, Resource)]
pub struct DebugDraw2d {
    lines: Vec<Line<Vec2>>,
    max_lines: usize,
}

impl Default for DebugDraw2d {
    fn default() -> Self {
        Self::with_max_lines(DEFAULT_MAX_LINES)
    }
}

impl DebugDraw2d {
    /// Creates an empty queue with the given line limit. A limit of zero disables drawing.
    #[must_use]
    pub const fn with_max_lines(max_lines: usize) -> Self {
        Self {
            lines: Vec::new(),
            max_lines,
        }
    }

    /// Changes the line limit, retaining the oldest queued lines up to the new limit.
    pub fn set_max_lines(&mut self, max_lines: usize) {
        self.max_lines = max_lines;
        self.lines.truncate(max_lines);
    }

    /// Removes all queued geometry and retains the allocation and line limit.
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    pub fn line(&mut self, from: Vec2, to: Vec2, color: Color) {
        self.line_in_space(None, from, to, color);
    }

    /// Draws a line in an entity's local space using its per-view presentation transform.
    /// Requires the 2D renderer's entity transform hook.
    pub fn line_attached(&mut self, entity: Entity, from: Vec2, to: Vec2, color: Color) {
        self.line_in_space(Some(entity), from, to, color);
    }

    fn line_in_space(&mut self, entity: Option<Entity>, from: Vec2, to: Vec2, color: Color) {
        if from.is_finite() && to.is_finite() {
            append_lines(
                &mut self.lines,
                self.max_lines,
                &[from, to],
                &[[0, 1]],
                color,
                entity,
            );
        }
    }

    /// Draws a finite ray, measuring `length` in world units along the given direction.
    pub fn ray(&mut self, origin: Vec2, direction: Vec2, length: f32, color: Color) {
        if length.is_finite()
            && length > 0.0
            && let Some(direction) = direction.as_dvec2().try_normalize()
        {
            let end = (origin.as_dvec2() + direction * f64::from(length)).as_vec2();
            self.line(origin, end, color);
        }
    }

    pub fn aabb(&mut self, min: Vec2, max: Vec2, color: Color) {
        if min.cmple(max).all() {
            self.box_outline(
                [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)],
                color,
            );
        }
    }

    /// Connects four world-space perimeter corners in order and closes the loop.
    pub fn box_outline(&mut self, corners: [Vec2; 4], color: Color) {
        if corners.into_iter().all(Vec2::is_finite) {
            append_lines(
                &mut self.lines,
                self.max_lines,
                &corners,
                &RECT_EDGES,
                color,
                None,
            );
        }
    }
}

/// World-space outlines for 3D views. Colors are linear sRGB with straight alpha.
/// Color channels are clamped to the unit interval. Empty or invalid segments are skipped.
#[derive(Debug, Resource)]
pub struct DebugDraw3d {
    lines: Vec<Line<Vec3>>,
    max_lines: usize,
}

impl Default for DebugDraw3d {
    fn default() -> Self {
        Self::with_max_lines(DEFAULT_MAX_LINES)
    }
}

impl DebugDraw3d {
    /// Creates an empty queue with the given line limit. A limit of zero disables drawing.
    #[must_use]
    pub const fn with_max_lines(max_lines: usize) -> Self {
        Self {
            lines: Vec::new(),
            max_lines,
        }
    }

    /// Changes the line limit, retaining the oldest queued lines up to the new limit.
    pub fn set_max_lines(&mut self, max_lines: usize) {
        self.max_lines = max_lines;
        self.lines.truncate(max_lines);
    }

    /// Removes all queued geometry and retains the allocation and line limit.
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    pub fn line(&mut self, from: Vec3, to: Vec3, color: Color) {
        if from.is_finite() && to.is_finite() {
            append_lines(
                &mut self.lines,
                self.max_lines,
                &[from, to],
                &[[0, 1]],
                color,
                None,
            );
        }
    }

    /// Draws `length` world units from the ray's origin.
    pub fn ray(&mut self, ray: Ray3d, length: f32, color: Color) {
        if length.is_finite() && length > 0.0 {
            self.line(ray.origin(), ray.point_at(length), color);
        }
    }

    pub fn aabb(&mut self, bounds: Aabb3d, color: Color) {
        let min = bounds.min();
        let max = bounds.max();
        self.box_outline(
            [
                min,
                Vec3::new(max.x, min.y, min.z),
                Vec3::new(max.x, max.y, min.z),
                Vec3::new(min.x, max.y, min.z),
                Vec3::new(min.x, min.y, max.z),
                Vec3::new(max.x, min.y, max.z),
                max,
                Vec3::new(min.x, max.y, max.z),
            ],
            color,
        );
    }

    /// Connects two loops of four perimeter corners and joins corresponding corners.
    pub fn box_outline(&mut self, corners: [Vec3; 8], color: Color) {
        if corners.into_iter().all(Vec3::is_finite) {
            append_lines(
                &mut self.lines,
                self.max_lines,
                &corners,
                &BOX_EDGES,
                color,
                None,
            );
        }
    }

    /// Outlines a reverse-Z frustum using its near plane at depth one and its far plane at zero.
    /// For an infinite far plane, each corner ray extends `infinite_ray_length` world units from
    /// the near plane. An infinite frustum requires a positive, finite length.
    pub fn frustum(&mut self, mapping: ViewMapping3d, infinite_ray_length: f32, color: Color) {
        let clip_corners = [
            Vec2::NEG_ONE,
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
            Vec2::new(-1.0, 1.0),
        ];
        let inverse = mapping.clip_to_world_matrix();
        let mut corners = [Vec3::ZERO; 8];
        for (index, clip) in clip_corners.into_iter().enumerate() {
            let near = inverse * clip.extend(1.0).extend(1.0);
            let far = inverse * clip.extend(0.0).extend(1.0);
            if !near.is_finite() || !far.is_finite() || near.w <= 0.0 || far.w < 0.0 {
                return;
            }
            let origin = near.truncate() / near.w;
            let end = if far.w == 0.0 {
                if !infinite_ray_length.is_finite() || infinite_ray_length <= 0.0 {
                    return;
                }
                let Some(ray) = Ray3d::new(origin, far.truncate()) else {
                    return;
                };
                ray.point_at(infinite_ray_length)
            } else {
                far.truncate() / far.w
            };
            corners[index] = origin;
            corners[index + 4] = end;
        }
        self.box_outline(corners, color);
    }
}

fn append_lines<Point: Copy + PartialEq>(
    lines: &mut Vec<Line<Point>>,
    max_lines: usize,
    corners: &[Point],
    edges: &[[usize; 2]],
    color: Color,
    entity: Option<Entity>,
) {
    let remaining = max_lines.saturating_sub(lines.len());
    if remaining == 0
        || color.a <= 0.0
        || ![color.r, color.g, color.b, color.a]
            .into_iter()
            .all(f32::is_finite)
    {
        return;
    }
    let alpha = color.a.min(1.0);
    let color = [
        color.r.clamp(0.0, 1.0) * alpha,
        color.g.clamp(0.0, 1.0) * alpha,
        color.b.clamp(0.0, 1.0) * alpha,
        alpha,
    ];
    let segments = edges.iter().filter_map(|&[from, to]| {
        let points = [corners[from], corners[to]];
        (points[0] != points[1]).then_some(Line {
            points,
            color,
            entity,
        })
    });
    lines.extend(segments.take(remaining));
}
