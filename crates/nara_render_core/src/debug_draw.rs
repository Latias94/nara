//! Optional world-space line overlays for game render hosts.
//!
//! Install [`DebugDrawPlugin`] to initialize the resources and register the GPU overlay when
//! available. The drawing queues and developer schedule also work without a GPU host.
//! The queued geometry draws in insertion order in each matching view from the last target
//! clear onward. Call `clear` when replacing the geometry so that every destination can read
//! the same set of lines. Each queue defaults to 16,384 lines and keeps the earliest valid
//! segments when full.

#[cfg(feature = "wgpu")]
mod pass;
#[cfg(feature = "wgpu")]
mod projection;
#[cfg(test)]
mod tests;

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Aabb3d, Color, Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, IntoScheduleConfigs, ResMut, Resource, SystemSet};

use crate::ViewMapping3d;

#[cfg(feature = "wgpu")]
pub use pass::DebugDrawPass;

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
}

/// Stable ID for the debug drawing plugin.
pub const DEBUG_DRAW_PLUGIN_ID: PluginId = PluginId::new("nara.render.debug-draw");

/// Installs the drawing queues and developer schedule, plus the GPU overlay when available.
#[derive(Debug, Default)]
pub struct DebugDrawPlugin;

impl Plugin for DebugDrawPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(DEBUG_DRAW_PLUGIN_ID, PluginCategory::Render);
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
            .add_systems(
                CoreStage::Extract,
                clear_developer_debug_geometry.in_set(DebugDrawDeveloperSet::Clear),
            )?;
        #[cfg(feature = "wgpu")]
        {
            use crate::gpu::RenderPassRegistry;

            let world = app.world_mut()?;
            world.init_non_send::<RenderPassRegistry>();
            DebugDrawPass::default()
                .register(&mut world.non_send_mut::<RenderPassRegistry>())
                .map_err(|error| PluginError::SetupFailed {
                    plugin: DEBUG_DRAW_PLUGIN_ID,
                    message: error.to_string(),
                })?;
        }
        Ok(())
    }
}

fn clear_developer_debug_geometry(mut geometry: ResMut<DeveloperDebugGeometry>) {
    geometry.two_d.clear();
    geometry.three_d.clear();
}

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

    /// Borrows the queued lines in insertion order.
    #[must_use]
    pub fn lines(&self) -> &[Line<Vec2>] {
        &self.lines
    }

    /// Number of additional lines the queue can hold.
    #[must_use]
    pub fn remaining_lines(&self) -> usize {
        self.max_lines - self.lines.len()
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

    /// Borrows the queued lines in insertion order.
    #[must_use]
    pub fn lines(&self) -> &[Line<Vec3>] {
        &self.lines
    }

    /// Number of additional lines the queue can hold.
    #[must_use]
    pub fn remaining_lines(&self) -> usize {
        self.max_lines - self.lines.len()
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

#[cfg(test)]
mod developer_tests {
    use super::*;
    use nara_app::RuntimeTimeSettings;
    use nara_ecs::Res;
    use std::time::Duration;

    #[test]
    fn developer_queues_clear_before_population_without_touching_application_lines() {
        fn populate_2d(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
            if layers.colliders {
                geometry.two_d.line(Vec2::ZERO, Vec2::Y, Color::WHITE);
            }
        }

        fn populate_3d(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
            if layers.navigation {
                geometry.three_d.line(Vec3::ZERO, Vec3::Z, Color::WHITE);
            }
        }

        let mut app = App::new();
        app.add_plugin(DebugDrawPlugin).unwrap();
        app.add_systems(
            CoreStage::Extract,
            (populate_2d, populate_3d).in_set(DebugDrawDeveloperSet::Populate),
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<DebugDraw2d>()
            .line(Vec2::ZERO, Vec2::X, Color::BLACK);
        world
            .resource_mut::<DebugDraw3d>()
            .line(Vec3::ZERO, Vec3::X, Color::BLACK);
        let mut generated = world.resource_mut::<DeveloperDebugGeometry>();
        generated.two_d.set_max_lines(2);
        generated.three_d.set_max_lines(3);
        generated.two_d.line(Vec2::ZERO, Vec2::X, Color::BLACK);
        generated.three_d.line(Vec3::ZERO, Vec3::X, Color::BLACK);
        world.resource_mut::<RuntimeTimeSettings>().set_paused(true);

        for (colliders, navigation) in [
            (false, false),
            (true, true),
            (true, true),
            (false, true),
            (false, false),
        ] {
            let mut layers = app.world_mut().unwrap().resource_mut::<DebugDrawLayers>();
            layers.colliders = colliders;
            layers.navigation = navigation;
            let frame = app.update_with_delta(Duration::ZERO).unwrap();
            assert!(frame.status.simulation_paused);
            let generated = app.world().resource::<DeveloperDebugGeometry>();
            assert_eq!(generated.two_d.lines().len(), usize::from(colliders));
            assert_eq!(generated.three_d.lines().len(), usize::from(navigation));
            assert_eq!(
                generated.two_d.remaining_lines(),
                2 - usize::from(colliders)
            );
            assert_eq!(
                generated.three_d.remaining_lines(),
                3 - usize::from(navigation)
            );
            assert_eq!(app.world().resource::<DebugDraw2d>().lines().len(), 1);
            assert_eq!(app.world().resource::<DebugDraw3d>().lines().len(), 1);
        }
    }
}
