//! Buoyant hulls, fixed-step steering, mooring and wake effects.

use nara::prelude::*;
use std::sync::Arc;

use crate::DemoResult;

use super::{
    Island,
    coast::MOORING_ANCHOR,
    parts::{Primitives, matte},
    vessels::{SKIFF_SCALE, build_vessels},
};

#[derive(Component)]
pub(super) struct SprayAnchor;

const SKIFF_MOORING: Vec3 = Vec3::new(8.15, 0.0, 34.5);

const SAILBOAT_MASS: f32 = 330.0;

#[derive(Clone, Copy)]
enum Route {
    Lagoon,
    Moored,
}

impl Route {
    fn target(self, seconds: f32) -> (Vec3, Vec3, Vec3) {
        match self {
            Self::Lagoon => {
                let omega = 0.255;
                let (sin_phase, cos_phase) = (1.31 + omega * seconds).sin_cos();
                let radius = Vec2::new(17.0, 15.0);
                let velocity = Vec3::new(radius.x * cos_phase, 0.0, -radius.y * sin_phase) * omega;
                (
                    Vec3::new(-3.0 + radius.x * sin_phase, 0.0, 8.0 + radius.y * cos_phase),
                    velocity,
                    velocity.normalize(),
                )
            }
            Self::Moored => (SKIFF_MOORING, Vec3::ZERO, Vec3::Z),
        }
    }
}

#[derive(Component)]
pub(super) struct Boat {
    route: Route,
    mass: f32,
    size: f32,
}

#[derive(Component)]
pub(super) struct MooringLine(Entity);

pub(super) fn spawn_boats(
    world: &mut World,
    props: &Primitives,
    water: Water3d,
) -> DemoResult<(Entity, Entity)> {
    let (sailboat, skiff) = (
        spawn_boat(world, water, Route::Lagoon),
        spawn_boat(world, water, Route::Moored),
    );
    build_vessels(world, props, sailboat, skiff)?;
    world.entity_mut(sailboat).insert(WorldInteractor3d {
        shape: InteractorShape3d::Capsule {
            half_height: 3.2,
            radius: 1.13,
            axis: Vec3::Z,
        },
        radius_falloff: 0.45,
        bend_strength: 0.0,
        wake_strength: 1.9,
        ..Default::default()
    });
    let mut emitter = water.default_spray_emitter();
    emitter.start_size = 0.16;
    emitter.start_color.a = 0.56;
    world.spawn((
        Name::new("Stern spray"),
        SprayAnchor,
        emitter,
        ChildOf(sailboat),
        Transform::from_xyz(0.0, 0.20, -3.65),
    ));
    world.spawn((
        Name::new("Skiff mooring line"),
        MooringLine(skiff),
        Mesh3d::from_mesh(Arc::clone(&props.post)),
        matte([0.58, 0.45, 0.26], 0.95),
        ShadowMobility3d::Dynamic,
        Transform::IDENTITY,
    ));
    Ok((sailboat, skiff))
}

fn spawn_boat(world: &mut World, water: Water3d, route: Route) -> Entity {
    let (name, size, mass) = match route {
        Route::Lagoon => ("Tern | lagoon cutter", 1.0, SAILBOAT_MASS),
        Route::Moored => ("Cove skiff", SKIFF_SCALE, 97.0),
    };
    let (mut position, velocity, heading) = route.target(0.0);
    let world_wind = WorldWind3d::from_world(world);
    let sample = water
        .sample_transformed_surface_with_wind(
            nara::core::Affine3A::IDENTITY,
            Vec2::new(position.x, position.z),
            0.0,
            world_wind,
        )
        .unwrap_or_else(|| water.sample_surface(Vec2::new(position.x, position.z), 0.0));
    position.y = sample.height + 0.07 * size;
    world
        .spawn((
            Name::new(name),
            Boat { route, mass, size },
            Transform {
                rotation: Quat::from_rotation_y(heading.x.atan2(heading.z)),
                ..Transform::from_translation(position)
            },
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(1.18, 0.40, 2.96) * size,
            },
            MassProperties3d::mass(mass).with_center_of_mass(Vec3::new(
                0.0,
                -0.64 * size,
                -0.10 * size,
            )),
            Velocity3d {
                linear: velocity,
                angular: Vec3::ZERO,
            },
            ExternalForce3d::default(),
            StepForce3d::default(),
            Damping3d {
                linear: 0.24,
                angular: 0.78,
            },
            WaterFloater3d {
                fluid_density: WaterFloater3d::SEAWATER_DENSITY,
                linear_drag: 0.35,
                quadratic_drag: 0.45,
                angular_drag: 1.8,
                ..WaterFloater3d::from_pontoons(
                    [
                        (-0.85, -2.54),
                        (0.85, -2.54),
                        (-1.18, 0.0),
                        (1.18, 0.0),
                        (-0.68, 2.45),
                        (0.68, 2.45),
                    ]
                    .map(|(x, z)| BuoyancyPontoon3d {
                        offset: Vec3::new(x, -0.18, z) * size,
                        radius: 0.34 * size,
                    })
                    .to_vec(),
                )
            },
        ))
        .id()
}

pub(super) fn steer_boats(
    time: Res<FixedTime>,
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut boats: Query<(&Boat, &Transform, &Velocity3d, &mut ExternalForce3d)>,
) {
    let seconds = time.elapsed().as_secs_f32();
    let center = island.local_center(&origin);
    for (boat, pose, velocity, mut drive) in &mut boats {
        let (target, course_velocity, heading) = boat.route.target(seconds);
        let horizontal = Vec3::new(1.0, 0.0, 1.0);
        let correction = (center + target - pose.translation) * horizontal;
        let desired = (course_velocity + correction * 1.38).clamp_length_max(6.4);
        let slow = if matches!(boat.route, Route::Moored) {
            0.63
        } else {
            1.0
        };
        drive.force = (3.6 * (desired * slow - velocity.linear * horizontal)
            + 0.48 * course_velocity)
            * boat.mass;
        let forward = pose.rotation * Vec3::Z;
        let error = forward.cross(heading).y.atan2(forward.dot(heading));
        drive.torque =
            Vec3::Y * (9.2 * error - 6.3 * velocity.angular.y) * boat.mass * boat.size.powi(2);
    }
}

pub(super) fn follow_boats(
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut hulls: Query<(&Velocity3d, &mut WorldInteractor3d), nara::ecs::With<Boat>>,
    boat_poses: Query<&Transform, nara::ecs::With<Boat>>,
    mut lines: Query<(&MooringLine, &mut Transform), nara::ecs::Without<Boat>>,
) {
    for (velocity, mut wake) in &mut hulls {
        if wake.velocity_override != Some(velocity.linear) {
            wake.velocity_override = Some(velocity.linear);
        }
    }
    let anchor = island.local_center(&origin) + MOORING_ANCHOR;
    for (line, mut pose) in &mut lines {
        if let Ok(boat) = boat_poses.get(line.0) {
            let cleat = boat.translation + boat.rotation * Vec3::new(-0.57, 0.33, 0.43);
            let delta = cleat - anchor;
            pose.set_if_neq(Transform {
                translation: (anchor + cleat) * 0.5,
                rotation: Quat::from_rotation_arc(Vec3::Y, delta.normalize_or(Vec3::Y)),
                scale: Vec3::new(0.047, delta.length().max(0.01), 0.047),
            });
        }
    }
}

pub(super) fn update_spray(
    wind: Query<(Entity, &WorldWind3d)>,
    interactors: Res<WorldInteractorState3d>,
    ocean: Query<&Water3d>,
    mut spray: Query<(&GlobalTransform, &mut GpuParticleEmitter3d), nara::ecs::With<SprayAnchor>>,
) {
    if let (Ok(ocean), Ok((anchor, mut emitter))) = (ocean.single(), spray.single_mut()) {
        let mut next = *emitter;
        ocean.sync_spray_emitter(
            anchor,
            &WorldWind3d::select(wind.iter()).unwrap_or_default(),
            &interactors,
            &mut next,
        );
        // Keep the stock wind and speed response, concentrating it in the stern wash.
        next.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(0.70, 0.13, 1.05),
        };
        next.spawn_rate *= 0.30;
        next.initial_velocity.z -= 1.35;
        if emitter.spawn_rate != next.spawn_rate
            || emitter.spawn_shape != next.spawn_shape
            || emitter.initial_velocity != next.initial_velocity
            || emitter.velocity_spread != next.velocity_spread
        {
            *emitter = next;
        }
    }
}

#[test]
fn lagoon_course_matches_its_velocity_and_heading() {
    let dt = 0.01;
    for second in 0..=25 {
        let time = second as f32;
        let (_, velocity, heading) = Route::Lagoon.target(time);
        let before = Route::Lagoon.target(time - dt).0;
        let after = Route::Lagoon.target(time + dt).0;
        let tangent = (after - before) / (2.0 * dt);
        assert!(tangent.distance(velocity) < 0.002);
        assert!(heading.is_normalized());
        assert!(heading.dot(tangent.normalize()) > 0.9999);
        assert_eq!(
            Route::Moored.target(time),
            (SKIFF_MOORING, Vec3::ZERO, Vec3::Z)
        );
    }
}
