//! Optional world-space line overlays for game render hosts.
//!
//! Install [`DebugDrawPlugin`] to initialize the resources and register the GPU overlay when
//! available. The drawing queues and developer schedule also work without a GPU host.
//! The queued geometry draws in insertion order in each matching view from the last target
//! clear onward. Call `clear` when replacing the geometry so that every destination can read
//! the same set of lines. Each queue defaults to 16,384 lines and keeps the earliest valid
//! segments when full.

#[cfg(test)]
#[path = "../tests/unit/debug_draw.rs"]
mod tests;

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Aabb3d, Affine2, Color, Mat4, Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, IntoScheduleConfigs, ResMut, Resource, SystemSet, World};
use std::collections::HashMap;

use crate::{
    FrozenFeatureFrame, RenderFramePacket, RenderViewId, ViewMapping3d, view::ViewEntityTransform2d,
};

/// Visibility switches for the developer geometry supplied by game plugins.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
pub struct DebugDrawLayers {
    pub colliders: bool,
    pub skeletons: bool,
    pub navigation: bool,
    pub shadow_frustums: bool,
}

/// Engine-generated geometry rebuilt on every extract, independently of application-owned queues.
#[derive(Default, Resource)]
pub struct DeveloperDebugGeometry {
    pub two_d: DebugDraw2d,
    pub three_d: DebugDraw3d,
}

/// Ordered developer-overlay systems in [`CoreStage::Extract`], including paused frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum DebugDrawDeveloperSet {
    /// Clears both developer queues before any layer contributes geometry.
    Clear,
    /// Appends the geometry for enabled layers.
    Populate,
    /// Ordered contributors to Populate share a single geometry resource.
    Physics2d,
    Physics3d,
}

/// Stable ID for the debug drawing plugin.
pub const DEBUG_DRAW_PLUGIN_ID: PluginId = PluginId::new("nara.render.debug-draw");

/// Installs the drawing queues and developer schedule, plus the GPU overlay when available.
#[derive(Debug, Default)]
pub struct DebugDrawPlugin;

impl Plugin for DebugDrawPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(DEBUG_DRAW_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<DebugDraw2d>()?
            .init_resource::<DebugDraw3d>()?
            .init_resource::<DebugDrawLayers>()?
            .init_resource::<DeveloperDebugGeometry>()?
            .configure_sets(
                CoreStage::Extract,
                (
                    DebugDrawDeveloperSet::Clear,
                    DebugDrawDeveloperSet::Populate,
                )
                    .chain(),
            )?
            .configure_sets(
                CoreStage::Extract,
                (
                    DebugDrawDeveloperSet::Physics2d,
                    DebugDrawDeveloperSet::Physics3d,
                )
                    .chain()
                    .in_set(DebugDrawDeveloperSet::Populate),
            )?
            .add_systems(
                CoreStage::Extract,
                clear_developer_debug_geometry.in_set(DebugDrawDeveloperSet::Clear),
            )?;
        Ok(())
    }
}

fn clear_developer_debug_geometry(mut geometry: ResMut<DeveloperDebugGeometry>) {
    geometry.two_d.clear();
    geometry.three_d.clear();
}

const DEFAULT_MAX_LINES: usize = 16_384;
/// One queued debug line, available for headless geometry inspection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Line<Point> {
    /// World-space endpoints, or entity-local endpoints for an attached 2D line.
    pub points: [Point; 2],
    /// Linear sRGB channels with premultiplied alpha.
    pub color: [f32; 4],
    /// Optional entity whose presentation transform positions the line.
    pub entity: Option<Entity>,
}

/// World-space outlines for 2D views.
pub type DebugDraw2d = DebugLines<Vec2>;
/// World-space outlines for 3D views.
pub type DebugDraw3d = DebugLines<Vec3>;

pub type FrozenDebugDrawFrame = FrozenFeatureFrame<DebugDrawSnapshot>;

/// A single copy of each queue, shared across all camera projections for this target.
pub struct DebugDrawSnapshot {
    pub frame: RenderFramePacket,
    pub two_d: Vec<Line<Vec2>>,
    pub three_d: Vec<Line<Vec3>>,
    pub developer_2d: Vec<Line<Vec2>>,
    pub developer_3d: Vec<Line<Vec3>>,
    attachments: HashMap<(RenderViewId, Entity), Option<Affine2>>,
}

impl DebugDrawSnapshot {
    pub fn extract(
        world: &World,
        frame: &RenderFramePacket,
        gpu_epoch: u64,
    ) -> FrozenDebugDrawFrame {
        let generated = world.get_resource::<DeveloperDebugGeometry>();
        let mut snapshot = Self {
            frame: frame.clone(),
            two_d: world
                .get_resource::<DebugDraw2d>()
                .map(|queue| queue.lines.clone())
                .unwrap_or_default(),
            three_d: world
                .get_resource::<DebugDraw3d>()
                .map(|queue| queue.lines.clone())
                .unwrap_or_default(),
            developer_2d: generated
                .map(|draw| draw.two_d.lines.clone())
                .unwrap_or_default(),
            developer_3d: generated
                .map(|draw| draw.three_d.lines.clone())
                .unwrap_or_default(),
            attachments: HashMap::new(),
        };
        if let Some(resolve) = world.get_resource::<ViewEntityTransform2d>() {
            for entity in snapshot
                .two_d
                .iter()
                .chain(&snapshot.developer_2d)
                .filter_map(|line| line.entity)
            {
                for view in frame
                    .composited_views()
                    .iter()
                    .filter(|view| view.mapping_2d().is_some())
                {
                    snapshot
                        .attachments
                        .entry((view.id, entity))
                        .or_insert_with(|| resolve.0(world, entity, view));
                }
            }
        }
        frame.freeze_feature(snapshot, gpu_epoch)
    }

    /// Resolve an entity-local line using the transform captured for this specific view.
    pub fn attachment(&self, view: RenderViewId, entity: Entity) -> Option<Affine2> {
        self.attachments.get(&(view, entity)).copied().flatten()
    }
}

/// Bounded debug geometry queue. Colors are linear sRGB with straight alpha.
/// Color channels are clamped to the unit interval. Empty or invalid segments are skipped.
#[derive(Debug, Resource)]
pub struct DebugLines<P> {
    lines: Vec<Line<P>>,
    max_lines: usize,
}

impl<P> Default for DebugLines<P> {
    fn default() -> Self {
        Self::with_max_lines(DEFAULT_MAX_LINES)
    }
}

impl<P> DebugLines<P> {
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

    /// Borrows the queued lines in insertion order.
    #[must_use]
    pub fn lines(&self) -> &[Line<P>] {
        &self.lines
    }

    /// Number of additional lines the queue can hold.
    #[must_use]
    pub fn remaining_lines(&self) -> usize {
        self.max_lines - self.lines.len()
    }
}

macro_rules! line_methods {
    ($point:ty) => {
        pub fn line(&mut self, from: $point, to: $point, color: Color) {
            self.line_in_space(None, from, to, color);
        }

        fn line_in_space(
            &mut self,
            entity: Option<Entity>,
            from: $point,
            to: $point,
            color: Color,
        ) {
            if self.remaining_lines() == 0 || from == to || !from.is_finite() || !to.is_finite() {
                return;
            }
            let channels = [color.r, color.g, color.b, color.a];
            if color.a > 0.0 && channels.into_iter().all(f32::is_finite) {
                let color = [color.r, color.g, color.b, 1.0]
                    .map(|value| value.clamp(0.0, 1.0) * color.a.min(1.0));
                self.lines.push(Line {
                    points: [from, to],
                    color,
                    entity,
                });
            }
        }

        /// Connects adjacent points without closing the path or bridging invalid points.
        pub fn polyline(&mut self, points: impl AsRef<[$point]>, color: Color) {
            for &[from, to] in points.as_ref().array_windows() {
                if self.remaining_lines() == 0 {
                    break;
                }
                self.line(from, to, color);
            }
        }

        fn perimeter(&mut self, corners: &[$point], color: Color) {
            self.polyline(corners, color);
            self.line(corners[3], corners[0], color);
        }
    };
}

impl DebugDraw2d {
    line_methods!(Vec2);

    /// Draws a line in an entity's local space using its per-view presentation transform.
    pub fn line_attached(&mut self, entity: Entity, from: Vec2, to: Vec2, color: Color) {
        self.line_in_space(Some(entity), from, to, color);
    }

    /// Draws a plus sign with full width and height `size`.
    pub fn cross(&mut self, center: Vec2, size: f32, color: Color) {
        if size > 0.0 {
            for offset in [Vec2::X, Vec2::Y].map(|axis| axis * (size * 0.5)) {
                self.line(center - offset, center + offset, color);
            }
        }
    }

    pub fn arrow(&mut self, start: Vec2, end: Vec2, head_size: f32, color: Color) {
        let delta = end.as_dvec2() - start.as_dvec2();
        let Some(direction) = delta.try_normalize() else {
            return;
        };
        self.line(start, end, color);
        if head_size > 0.0 && head_size.is_finite() {
            let back = direction * f64::from(head_size).min(delta.length());
            let side = back.perp() * 0.5;
            let base = end.as_dvec2() - back;
            self.polyline(
                [(base + side).as_vec2(), end, (base - side).as_vec2()],
                color,
            );
        }
    }

    /// Draws `cols` by `rows` cells from the minimum corner, including the perimeter.
    pub fn grid(&mut self, origin: Vec2, cell_size: f32, cols: u32, rows: u32, color: Color) {
        if cols == 0 || rows == 0 || !(cell_size > 0.0 && cell_size.is_finite()) {
            return;
        }
        for (axis, count, span) in [(Vec2::X, cols, rows), (Vec2::Y, rows, cols)] {
            for index in (0..=count).take(self.remaining_lines()) {
                let start = origin + axis * (index as f32 * cell_size);
                self.line(
                    start,
                    start + (Vec2::ONE - axis) * (span as f32 * cell_size),
                    color,
                );
            }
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

    /// Appends the outline of a world-space circle.
    pub fn circle(&mut self, center: Vec2, radius: f32, color: Color) {
        if radius.is_finite() && radius > 0.0 {
            circle_segments(|from, to| {
                self.line(center + from * radius, center + to * radius, color)
            });
        }
    }

    /// Connects four world-space perimeter corners in order and closes the loop.
    pub fn box_outline(&mut self, corners: [Vec2; 4], color: Color) {
        if corners.into_iter().all(Vec2::is_finite) {
            self.perimeter(&corners, color);
        }
    }
}

impl DebugDraw3d {
    line_methods!(Vec3);

    /// Draws the transformed X, Y and Z axes in red, green and blue, ignoring scale.
    pub fn axes(&mut self, transform: Mat4, length: f32) {
        let origin = transform.transform_point3(Vec3::ZERO);
        for (axis, color) in [
            (Vec3::X, Color::RED),
            (Vec3::Y, Color::GREEN),
            (Vec3::Z, Color::BLUE),
        ] {
            if let Some(ray) = Ray3d::new(origin, transform.transform_vector3(axis)) {
                self.ray(ray, length, color);
            }
        }
    }

    pub fn arrow(&mut self, start: Vec3, end: Vec3, head_length: f32, color: Color) {
        let delta = end.as_dvec3() - start.as_dvec3();
        let Some(direction) = delta.try_normalize() else {
            return;
        };
        self.line(start, end, color);
        if head_length > 0.0 && head_length.is_finite() {
            let length = f64::from(head_length).min(delta.length());
            let base = end.as_dvec3() - direction * length;
            let (right, up) = direction.any_orthonormal_pair();
            for side in [right, up, -right, -up] {
                self.line(end, (base + side * (length * 0.5)).as_vec3(), color);
            }
        }
    }

    pub fn wire_box(&mut self, bounds: Aabb3d, color: Color) {
        self.aabb(bounds, color);
    }

    pub fn wire_sphere(&mut self, center: Vec3, radius: f32, color: Color) {
        if radius > 0.0 && radius.is_finite() {
            self.ellipsoid(
                center,
                [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| axis * radius),
                color,
            );
        }
    }

    /// Centers a square grid at `origin` with `half_cells` cells on either side.
    pub fn grid_xz(&mut self, origin: Vec3, cell_size: f32, half_cells: u32, color: Color) {
        let extent = half_cells as f32 * cell_size;
        if extent > 0.0 && extent.is_finite() {
            let half = i64::from(half_cells);
            for index in (-half..=half).take(self.remaining_lines().div_ceil(2)) {
                let offset = index as f32 * cell_size;
                for (axis, across) in [(Vec3::X, Vec3::Z), (Vec3::Z, Vec3::X)] {
                    let center = origin + axis * offset;
                    self.line(center - across * extent, center + across * extent, color);
                }
            }
        }
    }

    /// Draws `length` world units from the ray's origin.
    pub fn ray(&mut self, ray: Ray3d, length: f32, color: Color) {
        if length.is_finite() && length > 0.0 {
            self.line(ray.origin(), ray.point_at(length), color);
        }
    }

    pub fn aabb(&mut self, bounds: Aabb3d, color: Color) {
        self.transformed_aabb(bounds, |point| point, color);
    }

    /// Outlines a local AABB after mapping its eight corners to world space.
    pub fn transformed_aabb(
        &mut self,
        bounds: Aabb3d,
        map: impl FnMut(Vec3) -> Vec3,
        color: Color,
    ) {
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
            ]
            .map(map),
            color,
        );
    }

    /// Outlines an ellipse using two world-space radius vectors.
    pub fn ellipse(&mut self, center: Vec3, x: Vec3, y: Vec3, color: Color) {
        let point = |p: Vec2| center + p.x * x + p.y * y;
        circle_segments(|from, to| self.line(point(from), point(to), color));
    }

    /// Appends three orthogonal outlines of an ellipsoid using its world-space axes.
    pub fn ellipsoid(&mut self, center: Vec3, [x, y, z]: [Vec3; 3], color: Color) {
        self.ellipse(center, x, y, color);
        self.ellipse(center, x, z, color);
        self.ellipse(center, y, z, color);
    }

    /// Connects two loops of four perimeter corners and joins corresponding corners.
    pub fn box_outline(&mut self, corners: [Vec3; 8], color: Color) {
        if corners.into_iter().all(Vec3::is_finite) {
            self.perimeter(&corners[..4], color);
            self.perimeter(&corners[4..], color);
            for index in 0..4 {
                self.line(corners[index], corners[index + 4], color);
            }
        }
    }

    /// Outlines a reverse-Z frustum using its near plane at depth one and its far plane at zero.
    /// For an infinite far plane, each corner ray extends `infinite_ray_length` world units from
    /// the near plane. An infinite frustum requires a positive, finite length.
    pub fn frustum(&mut self, mapping: ViewMapping3d, infinite_ray_length: f32, color: Color) {
        self.draw_frustum(mapping.clip_to_world_matrix(), infinite_ray_length, color);
    }

    /// Draws an inverse reverse-Z view-projection, extending infinite rays by 128 world units.
    pub fn frustum_from_inverse(&mut self, inv_view_proj: Mat4, color: Color) {
        let det = inv_view_proj.as_dmat4().determinant();
        if !det.is_finite() || det == 0.0 {
            return;
        }
        self.draw_frustum(inv_view_proj, 128.0, color);
    }

    fn draw_frustum(&mut self, inverse: Mat4, infinite_ray_length: f32, color: Color) {
        let clip_corners = [
            Vec2::NEG_ONE,
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
            Vec2::new(-1.0, 1.0),
        ];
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

fn circle_segments(mut line: impl FnMut(Vec2, Vec2)) {
    const SEGMENTS: usize = 24;
    let mut previous = Vec2::X;
    for i in 1..SEGMENTS {
        let next = Vec2::from_angle(i as f32 * (std::f32::consts::TAU / SEGMENTS as f32));
        line(previous, next);
        previous = next;
    }
    line(previous, Vec2::X);
}

#[cfg(test)]
#[path = "../tests/unit/debug_draw_developer_tests.rs"]
mod developer_tests;
