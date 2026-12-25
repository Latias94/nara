#[cfg(feature = "rapier")]
use std::{
    collections::HashSet,
    f32::consts::{PI, TAU},
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::Color;
#[cfg(feature = "rapier")]
use nara_core::Vec3;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource};
use nara_render_frame::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers,
    DeveloperDebugGeometry,
};
#[cfg(feature = "rapier")]
use rapier3d::{
    math::{Pose, Vector},
    parry::shape::{ConvexPolyhedron, HeightField, Shape, TriMesh, TypedShape},
    prelude::{Collider, RigidBody, RigidBodySet},
};

#[cfg(feature = "rapier")]
use crate::scene_vector;
use crate::{PhysicsWorld3d, backend::WorldInner3d};

#[cfg(feature = "rapier")]
const RING_SEGMENTS: usize = 24;
#[cfg(feature = "rapier")]
const CAP_SEGMENTS: usize = RING_SEGMENTS / 2;

/// Colors and terrain budget for the committed 3D physics geometry.
/// Sensor colors take precedence over body colors.
#[derive(Clone, Copy, Debug, Resource)]
pub struct PhysicsDebugDraw3dConfig {
    pub dynamic_color: Color,
    pub kinematic_color: Color,
    pub static_color: Color,
    pub sleeping_color: Color,
    pub sensor_color: Color,
    pub joint_color: Color,
    /// Maximum lines shared by all heightfields in one draw. Zero hides heightfield outlines.
    /// The queue's remaining capacity further limits this budget.
    pub heightfield_max_lines: usize,
}

impl Default for PhysicsDebugDraw3dConfig {
    fn default() -> Self {
        Self {
            dynamic_color: Color::rgb(0.24, 0.94, 0.54),
            kinematic_color: Color::rgb(0.25, 0.7, 1.0),
            static_color: Color::rgb(0.65, 0.72, 0.8),
            sleeping_color: Color::rgb(0.7, 0.4, 0.15),
            sensor_color: Color::rgb(0.95, 0.35, 0.85),
            joint_color: Color::rgb(1.0, 0.8, 0.2),
            heightfield_max_lines: 4096,
        }
    }
}

#[cfg(feature = "rapier")]
impl PhysicsDebugDraw3dConfig {
    fn collider_color(&self, collider: &Collider, bodies: &RigidBodySet) -> Color {
        if collider.is_sensor() {
            return self.sensor_color;
        }
        let body = collider.parent().and_then(|handle| bodies.get(handle));
        match body {
            Some(body) if body.is_kinematic() => self.kinematic_color,
            Some(body) if body.is_dynamic() && body.is_sleeping() => self.sleeping_color,
            Some(body) if body.is_dynamic() => self.dynamic_color,
            _ => self.static_color,
        }
    }
}

/// Appends collider wireframes and joint anchors from the last completed physics step.
/// Large meshes sample their indexed triangles and heightfields sample a bounded grid.
pub fn draw_physics_world_3d(
    physics: &PhysicsWorld3d,
    config: &PhysicsDebugDraw3dConfig,
    draw: &mut DebugDraw3d,
) {
    match &physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(rapier) => draw_rapier_world_3d(rapier, config, draw),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(baryx) => baryx.debug_draw(config, draw),
    }
}

#[cfg(feature = "rapier")]
fn draw_rapier_world_3d(
    physics: &crate::backend::rapier::RapierWorld3d,
    config: &PhysicsDebugDraw3dConfig,
    draw: &mut DebugDraw3d,
) {
    let native = &physics.native;
    for (_, joint) in native.impulse_joints.iter() {
        if draw.remaining_lines() == 0 {
            return;
        }
        if joint.data.is_enabled()
            && let (Some(first), Some(second)) = (
                native.bodies.get(joint.body1()),
                native.bodies.get(joint.body2()),
            )
        {
            let from = anchor(first, joint.data.local_anchor1());
            let to = anchor(second, joint.data.local_anchor2());
            draw.line(scene_vector(first.translation()), from, config.joint_color);
            draw.line(from, to, config.joint_color);
            draw.line(to, scene_vector(second.translation()), config.joint_color);
        }
    }

    let mut heightfield_remaining = config.heightfield_max_lines;
    for (_, collider) in native.colliders.iter() {
        if draw.remaining_lines() == 0 {
            return;
        }
        if collider.is_enabled() {
            ShapeLines {
                draw,
                pose: *collider.position(),
                color: config.collider_color(collider, &native.bodies),
            }
            .shape(collider.shape(), &mut heightfield_remaining);
        }
    }
}

#[cfg(feature = "rapier")]
fn anchor(body: &RigidBody, local: Vector) -> Vec3 {
    scene_vector(body.position().translation + body.position().rotation * local)
}

#[cfg(feature = "rapier")]
struct ShapeLines<'a> {
    draw: &'a mut DebugDraw3d,
    pose: Pose,
    color: Color,
}

#[cfg(feature = "rapier")]
impl ShapeLines<'_> {
    fn world_point(&self, point: Vector) -> Vec3 {
        scene_vector(self.pose.translation + self.pose.rotation * point)
    }

    fn line(&mut self, a: Vector, b: Vector) {
        self.draw
            .line(self.world_point(a), self.world_point(b), self.color);
    }

    fn outline(&mut self, mut points: impl Iterator<Item = Vector>) {
        let Some(first) = points.next() else {
            return;
        };
        let mut previous = first;
        for point in points {
            if self.draw.remaining_lines() == 0 {
                return;
            }
            self.line(previous, point);
            previous = point;
        }
        self.line(previous, first);
    }

    fn ring(&mut self, center: Vector, x: Vector, y: Vector) {
        self.outline((0..RING_SEGMENTS).map(|i| {
            let (sin, cos) = (TAU * i as f32 / RING_SEGMENTS as f32).sin_cos();
            center + x * cos + y * sin
        }));
    }

    fn shape(&mut self, shape: &dyn Shape, heightfield_remaining: &mut usize) {
        match shape.as_typed_shape() {
            TypedShape::Cuboid(shape) => {
                let corners = [
                    Vector::NEG_ONE,
                    Vector::new(1.0, -1.0, -1.0),
                    Vector::new(1.0, 1.0, -1.0),
                    Vector::new(-1.0, 1.0, -1.0),
                    Vector::new(-1.0, -1.0, 1.0),
                    Vector::new(1.0, -1.0, 1.0),
                    Vector::ONE,
                    Vector::new(-1.0, 1.0, 1.0),
                ]
                .map(|point| self.world_point(point * shape.half_extents));
                self.draw.box_outline(corners, self.color);
            }
            TypedShape::Ball(shape) => {
                let [x, y, z] = [Vector::X, Vector::Y, Vector::Z].map(|axis| axis * shape.radius);
                for (a, b) in [(x, y), (x, z), (y, z)] {
                    self.ring(Vector::ZERO, a, b);
                }
            }
            TypedShape::Capsule(shape) => {
                let mut capsule = ShapeLines {
                    draw: self.draw,
                    pose: self.pose * shape.canonical_transform(),
                    color: self.color,
                };
                let half_height = shape.half_height();
                for axis in [Vector::X, Vector::Z] {
                    let upper = (0..=CAP_SEGMENTS).map(|i| {
                        let (sin, cos) = (PI * i as f32 / CAP_SEGMENTS as f32).sin_cos();
                        axis * (cos * shape.radius) + Vector::Y * (half_height + sin * shape.radius)
                    });
                    capsule.outline(upper.clone().chain(upper.map(|point| -point)));
                }
                let x = Vector::X * shape.radius;
                let z = Vector::Z * shape.radius;
                for height in [-half_height, half_height] {
                    capsule.ring(Vector::Y * height, x, z);
                }
            }
            TypedShape::Cylinder(shape) => {
                let top = Vector::Y * shape.half_height;
                let bottom = -top;
                let x = Vector::X * shape.radius;
                let z = Vector::Z * shape.radius;
                self.ring(top, x, z);
                self.ring(bottom, x, z);
                for side in [x, -x, z, -z] {
                    self.line(top + side, bottom + side);
                }
            }
            TypedShape::Cone(shape) => {
                let tip = Vector::Y * shape.half_height;
                let base = -tip;
                let x = Vector::X * shape.radius;
                let z = Vector::Z * shape.radius;
                self.ring(base, x, z);
                for side in [x, -x, z, -z] {
                    self.line(base + side, tip);
                }
            }
            TypedShape::ConvexPolyhedron(shape) => self.convex_polyhedron(shape),
            TypedShape::TriMesh(shape) => self.trimesh(shape),
            TypedShape::HeightField(shape) => self.heightfield(shape, heightfield_remaining),
            TypedShape::Compound(shape) => {
                for (local, part) in shape.shapes() {
                    if self.draw.remaining_lines() == 0 {
                        break;
                    }
                    ShapeLines {
                        draw: self.draw,
                        pose: self.pose * *local,
                        color: self.color,
                    }
                    .shape(part.as_ref(), heightfield_remaining);
                }
            }
            _ => {}
        }
    }

    fn convex_polyhedron(&mut self, shape: &ConvexPolyhedron) {
        let budget = self.draw.remaining_lines();
        if budget == 0 {
            return;
        }
        let mut seen = HashSet::new();
        // Parry retains triangulation diagonals in its edge table. The merged faces reference
        // only the edges of their polygon perimeters.
        let perimeter: Vec<_> = shape
            .faces()
            .iter()
            .flat_map(|face| {
                let first = face.first_vertex_or_edge as usize;
                let end = first + face.num_vertices_or_edges as usize;
                &shape.edges_adj_to_face()[first..end]
            })
            .copied()
            .filter(|&edge| seen.insert(edge))
            .collect();
        for index in sampled_indices(perimeter.len(), budget) {
            let [a, b] = shape.edges()[perimeter[index] as usize].vertices;
            self.line(shape.points()[a as usize], shape.points()[b as usize]);
        }
    }

    fn trimesh(&mut self, shape: &TriMesh) {
        let triangles = shape.indices();
        let initial_samples = self.draw.remaining_lines().div_ceil(3);
        if initial_samples == 0 {
            return;
        }
        let stride = triangles.len().div_ceil(initial_samples).max(1);
        let mut edges = HashSet::new();
        // Spread the first pass across the mesh, then visit skipped triangles until the actual
        // unique lines fill the queue. Shared edges do not consume additional line budget.
        for &[a, b, c] in
            (0..stride).flat_map(|offset| triangles.iter().skip(offset).step_by(stride))
        {
            for (a, b) in [(a, b), (b, c), (c, a)] {
                if self.draw.remaining_lines() == 0 {
                    return;
                }
                if edges.insert([a.min(b), a.max(b)]) {
                    self.line(shape.vertices()[a as usize], shape.vertices()[b as usize]);
                }
            }
        }
    }

    fn heightfield(&mut self, shape: &HeightField, remaining: &mut usize) {
        let budget = (*remaining).min(self.draw.remaining_lines());
        if budget == 0 {
            return;
        }
        let (rows, columns) = (shape.nrows(), shape.ncols());
        let horizontal_count = (rows + 1) * columns;
        let vertical_count = (columns + 1) * rows;
        let budget = budget.min(horizontal_count + vertical_count);
        let horizontal_budget = budget
            .div_ceil(2)
            .min(horizontal_count)
            .max(budget.saturating_sub(vertical_count));
        let vertical_budget = budget - horizontal_budget;
        let point = |row, column| {
            Vector::new(
                shape.x_at(column),
                shape.heights()[(row, column)] * shape.scale().y,
                shape.z_at(row),
            )
        };
        // Sample edge indices, keeping both endpoints in the same cell. Start the vertical
        // traversal at the opposite column so the first and last samples cover all four corners.
        let horizontal = sampled_indices(horizontal_count, horizontal_budget).map(|index| {
            let row = index / columns;
            let column = index % columns;
            (point(row, column), point(row, column + 1))
        });
        let vertical = sampled_indices(vertical_count, vertical_budget).map(|index| {
            let row = index % rows;
            let column = columns - index / rows;
            (point(row, column), point(row + 1, column))
        });
        let before = self.draw.lines().len();
        for (a, b) in horizontal.chain(vertical) {
            self.line(a, b);
        }
        *remaining -= self.draw.lines().len() - before;
    }
}

#[cfg(feature = "rapier")]
fn sampled_indices(total: usize, budget: usize) -> impl Iterator<Item = usize> {
    let count = total.min(budget);
    let span = total.saturating_sub(1) as u128;
    let intervals = count.saturating_sub(1).max(1) as u128;
    (0..count).map(move |index| (index as u128 * span / intervals) as usize)
}

/// Populates the collider layer in [`DeveloperDebugGeometry`] on every extract.
/// Requires `DebugDrawPlugin`. Draws committed physics geometry when `Physics3dPlugin` is active.
#[derive(Clone, Copy, Debug, Default)]
pub struct PhysicsDebugDraw3dPlugin;

impl Plugin for PhysicsDebugDraw3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.physics3d.debug-draw"),
            PluginCategory::Render,
        )
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
        .requires_plugins(&[DEBUG_DRAW_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<PhysicsDebugDraw3dConfig>()?
            .add_systems(
                CoreStage::Extract,
                populate.in_set(DebugDrawDeveloperSet::Physics3d),
            )?;
        Ok(())
    }
}

fn populate(
    layers: Res<DebugDrawLayers>,
    physics: Option<Res<PhysicsWorld3d>>,
    config: Res<PhysicsDebugDraw3dConfig>,
    mut geometry: ResMut<DeveloperDebugGeometry>,
) {
    if layers.colliders
        && let Some(physics) = physics
    {
        draw_physics_world_3d(&physics, &config, &mut geometry.three_d);
    }
}

#[cfg(all(test, feature = "rapier"))]
mod tests {
    use rapier3d::prelude::ColliderBuilder;

    use super::*;

    // The native dispatcher recognizes cones even though Collider3d currently exposes no cone variant.
    #[test]
    fn native_cone_has_a_base_ring_and_spokes_to_its_tip() {
        let mut physics = PhysicsWorld3d::new_rapier();
        physics.as_rapier_mut().native.colliders.insert(
            ColliderBuilder::cone(2.0, 1.0)
                .translation(Vector::new(3.0, 4.0, 5.0))
                .build(),
        );
        let mut draw = DebugDraw3d::default();
        draw_physics_world_3d(&physics, &PhysicsDebugDraw3dConfig::default(), &mut draw);
        assert_eq!(draw.lines().len(), RING_SEGMENTS + 4);
        let tip = Vec3::new(3.0, 6.0, 5.0);
        let base = Vec3::new(3.0, 2.0, 5.0);
        for line in &draw.lines()[..RING_SEGMENTS] {
            for point in line.points {
                assert!(point.is_finite());
                assert!((point.y - base.y).abs() < 1e-5);
                assert!(((point - base).length() - 1.0).abs() < 1e-5);
            }
        }
        for line in &draw.lines()[RING_SEGMENTS..] {
            assert_eq!(line.points[1], tip);
            assert!(((line.points[0] - base).length() - 1.0).abs() < 1e-5);
        }
    }
}
