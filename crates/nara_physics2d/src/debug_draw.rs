use std::f32::consts::{PI, TAU};

use bevy_ecs::prelude::{IntoScheduleConfigs, Res, ResMut, Resource};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::Color;
use nara_render_core::{
    DEBUG_DRAW_PLUGIN_ID, DebugDraw2d, DebugDrawDeveloperSet, DebugDrawLayers,
    DeveloperDebugGeometry,
};
use rapier2d::{
    math::{Pose, Vector},
    parry::shape::{Shape, TypedShape},
    prelude::{Collider, RigidBody, RigidBodySet},
};

use crate::{PhysicsWorld2d, scene_vector};

/// Colors for the committed 2D physics geometry. Sensor colors take precedence over body colors.
#[derive(Clone, Copy, Debug, Resource)]
pub struct PhysicsDebugDraw2dConfig {
    pub dynamic_color: Color,
    pub kinematic_color: Color,
    pub static_color: Color,
    pub sleeping_color: Color,
    pub sensor_color: Color,
    pub joint_color: Color,
}

impl Default for PhysicsDebugDraw2dConfig {
    fn default() -> Self {
        Self {
            dynamic_color: Color::rgb(0.24, 0.94, 0.54),
            kinematic_color: Color::rgb(0.25, 0.7, 1.0),
            static_color: Color::rgb(0.65, 0.72, 0.8),
            sleeping_color: Color::rgb(0.7, 0.4, 0.15),
            sensor_color: Color::rgb(0.95, 0.35, 0.85),
            joint_color: Color::rgb(1.0, 0.8, 0.2),
        }
    }
}

impl PhysicsDebugDraw2dConfig {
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

/// Appends collider outlines and joint anchors from the last completed physics step.
/// The caller owns the queue's lifetime and line budget.
pub fn draw_physics_world_2d(
    physics: &PhysicsWorld2d,
    config: &PhysicsDebugDraw2dConfig,
    draw: &mut DebugDraw2d,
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
    for (_, collider) in native.colliders.iter() {
        if draw.remaining_lines() == 0 {
            return;
        }
        if collider.is_enabled() {
            draw_shape(
                draw,
                collider.position(),
                collider.shape(),
                config.collider_color(collider, &native.bodies),
            );
        }
    }
}

fn anchor(body: &RigidBody, local: Vector) -> nara_core::Vec2 {
    scene_vector(body.position().translation + body.position().rotation * local)
}

fn draw_shape(draw: &mut DebugDraw2d, pose: &Pose, shape: &dyn Shape, color: Color) {
    const CIRCLE_SEGMENTS: usize = 24;
    const CAP_SEGMENTS: usize = CIRCLE_SEGMENTS / 2;

    match shape.as_typed_shape() {
        TypedShape::Cuboid(shape) => {
            let corners = [
                Vector::NEG_ONE,
                Vector::new(1.0, -1.0),
                Vector::ONE,
                Vector::new(-1.0, 1.0),
            ];
            draw.box_outline(
                corners.map(|point| world_point(pose, point * shape.half_extents)),
                color,
            );
        }
        TypedShape::Ball(shape) => outline(
            draw,
            pose,
            (0..CIRCLE_SEGMENTS).map(|i| {
                Vector::from_angle(TAU * i as f32 / CIRCLE_SEGMENTS as f32) * shape.radius
            }),
            color,
        ),
        TypedShape::Capsule(shape) => {
            let pose = *pose * shape.canonical_transform();
            let upper = (0..=CAP_SEGMENTS).map(|i| {
                Vector::from_angle(PI * i as f32 / CAP_SEGMENTS as f32) * shape.radius
                    + Vector::Y * shape.half_height()
            });
            outline(draw, &pose, upper.clone().chain(upper.map(|p| -p)), color);
        }
        TypedShape::Segment(shape) => {
            draw.line(
                world_point(pose, shape.a),
                world_point(pose, shape.b),
                color,
            );
        }
        TypedShape::ConvexPolygon(shape) => {
            outline(draw, pose, shape.points().iter().copied(), color);
        }
        TypedShape::Polyline(shape) => {
            for segment in shape.segments() {
                if draw.remaining_lines() == 0 {
                    break;
                }
                draw.line(
                    world_point(pose, segment.a),
                    world_point(pose, segment.b),
                    color,
                );
            }
        }
        TypedShape::Compound(shape) => {
            for (local, part) in shape.shapes() {
                if draw.remaining_lines() == 0 {
                    break;
                }
                draw_shape(draw, &(*pose * *local), part.as_ref(), color);
            }
        }
        _ => {}
    }
}

fn world_point(pose: &Pose, point: Vector) -> nara_core::Vec2 {
    scene_vector(pose.translation + pose.rotation * point)
}

fn outline(
    draw: &mut DebugDraw2d,
    pose: &Pose,
    mut points: impl Iterator<Item = Vector>,
    color: Color,
) {
    let Some(first) = points.next() else {
        return;
    };
    let first = world_point(pose, first);
    let mut previous = first;
    for point in points {
        if draw.remaining_lines() == 0 {
            return;
        }
        let next = world_point(pose, point);
        draw.line(previous, next, color);
        previous = next;
    }
    draw.line(previous, first, color);
}

/// Populates the collider layer in [`DeveloperDebugGeometry`] on every extract.
/// Requires `DebugDrawPlugin`. Draws committed physics geometry when `Physics2dPlugin` is active.
#[derive(Clone, Copy, Debug, Default)]
pub struct PhysicsDebugDraw2dPlugin;

impl Plugin for PhysicsDebugDraw2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.physics2d.debug-draw"),
            PluginCategory::Render,
        )
        .requires_plugins(&[DEBUG_DRAW_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<PhysicsDebugDraw2dConfig>()?
            .add_systems(
                CoreStage::Extract,
                populate.in_set(DebugDrawDeveloperSet::Populate),
            )?;
        Ok(())
    }
}

fn populate(
    layers: Res<DebugDrawLayers>,
    physics: Option<Res<PhysicsWorld2d>>,
    config: Res<PhysicsDebugDraw2dConfig>,
    mut geometry: ResMut<DeveloperDebugGeometry>,
) {
    if layers.colliders
        && let Some(physics) = physics
    {
        draw_physics_world_2d(&physics, &config, &mut geometry.two_d);
    }
}
