use nara_app::{App, FixedTime};
use nara_asset::source::content_digest;
use nara_core::{EntityUuid, Quat, Vec3};
use nara_ecs::{Entity, World};
use nara_input::replay::CanonicalDigest;
use nara_physics3d::{
    Collider3d, ExternalForce3d, MassProperties3d, Physics3dPlugin, PhysicsQueryFilter3d,
    PhysicsWorld3d, RigidBody3d, Sensor3d, Sleeping3d, StepForce3d, Velocity3d,
    builtin_physics3d_schemas,
    vehicle::{RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d},
};
use nara_reflect::{ComponentRegistryPlugin, Schema, component_registry};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    components::Collider3dSource,
    cooked::{CookedRegistry, CookedScene},
    spatial::{ChildOf, GlobalTransform, OriginExempt, SpatialPlugin, Transform},
};

const MASS: f32 = 1_200.0;
const FLOOR: Collider3d = Collider3d::Cuboid {
    half_extents: Vec3::new(100.0, 0.5, 100.0),
};

struct Car {
    chassis: Entity,
    wheels: [Entity; 4],
}

impl Car {
    fn spawn(world: &mut World, anti_roll_stiffness: f32, height: f32) -> Self {
        let chassis = world
            .spawn((
                RaycastVehicle3d {
                    anti_roll_stiffness,
                    ..Default::default()
                },
                Collider3d::Cuboid {
                    half_extents: Vec3::new(0.9, 0.2, 1.5),
                },
                Transform::from_xyz(0.0, height, 0.0),
                MassProperties3d::mass(MASS),
                Velocity3d::default(),
            ))
            .id();
        let wheels = [(-0.75, -1.25), (0.75, -1.25), (-0.75, 1.25), (0.75, 1.25)].map(|(x, z)| {
            let front = z < 0.0;
            world
                .spawn((
                    ChildOf(chassis),
                    VehicleWheel3d {
                        mount: Vec3::new(x, 0.0, z),
                        axle: if front { 0 } else { 1 },
                        steerable: front,
                        drive_force: if front { 0.0 } else { 2_600.0 },
                        handbrake_force: if front { 0.0 } else { 5_000.0 },
                        ..Default::default()
                    },
                    Transform::from_scale(Vec3::splat(1.1)),
                ))
                .id()
        });
        Self { chassis, wheels }
    }

    fn set_input(&self, app: &mut App, input: VehicleInput3d) {
        app.world_mut()
            .unwrap()
            .entity_mut(self.chassis)
            .insert(input);
    }

    fn velocity(&self, app: &App) -> Velocity3d {
        *app.world().get::<Velocity3d>(self.chassis).unwrap()
    }

    fn transform<'a>(&self, app: &'a App) -> &'a Transform {
        app.world().get::<Transform>(self.chassis).unwrap()
    }

    fn wheel_states(&self, app: &App) -> [VehicleWheelState3d; 4] {
        self.wheels
            .map(|wheel| *app.world().get::<VehicleWheelState3d>(wheel).unwrap())
    }
}

fn tick(app: &mut App, ticks: usize) {
    for _ in 0..ticks {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
}

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app
}

fn setup(anti_roll_stiffness: f32) -> (App, Car, Entity) {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((FLOOR, Transform::from_xyz(0.0, -0.5, 0.0)))
        .id();
    let car = Car::spawn(world, anti_roll_stiffness, 0.9);
    (app, car, floor)
}

#[test]
fn suspension_supports_the_chassis_at_its_spring_equilibrium() {
    let (mut app, car, floor) = setup(9_000.0);
    assert_eq!(
        app.world().get::<RigidBody3d>(car.chassis),
        Some(&RigidBody3d::Dynamic)
    );
    tick(&mut app, 180);

    let physics = app.world().resource::<PhysicsWorld3d>();
    let wheel = VehicleWheel3d::default();
    let weight = -physics.gravity().y * MASS;
    let expected_length = wheel.rest_length - weight / (4.0 * wheel.spring_stiffness);
    let height = car.transform(&app).translation.y;
    assert!(
        (height - expected_length - wheel.radius).abs() < 0.012,
        "{height}"
    );
    assert!(car.velocity(&app).linear.length() < 0.03);
    for state in car.wheel_states(&app) {
        assert_eq!(state.contact.unwrap().entity, floor);
        assert!(
            (state.suspension_length - expected_length).abs() < 0.01,
            "{state:?}"
        );
        assert!((state.normal_load - weight / 4.0).abs() < 30.0, "{state:?}");
    }
}

#[test]
fn default_suspension_arrests_a_light_chassis_drop_without_launching_it() {
    let (mut app, car, _) = setup(0.0);
    let wheel = VehicleWheel3d::default();
    let rest_height = wheel.rest_length + wheel.radius;
    // The chassis cuboid has a volume of 2.16 m³ and uses unit density.
    app.world_mut()
        .unwrap()
        .entity_mut(car.chassis)
        .remove::<MassProperties3d>()
        .insert((
            Transform::from_xyz(0.0, rest_height, 0.0),
            Velocity3d {
                linear: Vec3::Y * -0.1,
                ..Default::default()
            },
        ));

    for _ in 0..120 {
        tick(&mut app, 1);
        let velocity = car.velocity(&app);
        assert!(velocity.linear.y.abs() < 0.2, "{velocity:?}");
        assert!(car.transform(&app).translation.y > rest_height - 0.01);
    }
    assert!(car.velocity(&app).linear.y.abs() < 0.01);
}

#[test]
fn wheel_rays_see_same_tick_geometry_edits_and_ignore_chassis_and_sensors() {
    let (mut app, car, floor) = setup(0.0);
    app.world_mut()
        .unwrap()
        .spawn((FLOOR, Sensor3d, Transform::from_xyz(0.0, -0.2, 0.0)));
    tick(&mut app, 1);
    for state in car.wheel_states(&app) {
        assert_eq!(state.contact.unwrap().entity, floor);
    }

    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(floor).unwrap().translation.y = -9.0;
    tick(&mut app, 1);
    let wheel = VehicleWheel3d::default();
    for state in car.wheel_states(&app) {
        assert!(state.contact.is_none());
        assert_eq!(state.normal_load, 0.0);
        assert_eq!(state.suspension_length, wheel.rest_length + wheel.max_droop);
    }
}

#[test]
fn rebase_keeps_wheel_contacts_only_when_the_support_moves_with_the_wheel() {
    for (floor_exempt, car_exempt) in [(false, false), (true, true), (false, true), (true, false)] {
        let (mut app, car, floor) = setup(0.0);
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let wheel = VehicleWheel3d::default();
        world
            .get_mut::<Transform>(car.chassis)
            .unwrap()
            .translation
            .y = wheel.rest_length + wheel.radius - 0.05;
        if floor_exempt {
            world.entity_mut(floor).insert(OriginExempt);
        }
        if car_exempt {
            world.entity_mut(car.chassis).insert(OriginExempt);
        }
        tick(&mut app, 1);
        let before = car.wheel_states(&app);
        assert!(
            before
                .iter()
                .all(|wheel| wheel.contact.unwrap().entity == floor && wheel.normal_load > 0.0)
        );

        let delta = Vec3::X * 8192.0;
        app.world_mut()
            .unwrap()
            .spawn((FloatingOrigin3d, Transform::from_translation(delta)));
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<WorldOriginOffset3d>().last_delta,
            delta
        );
        for (before, after) in before.into_iter().zip(car.wheel_states(&app)) {
            if floor_exempt == car_exempt {
                let mut hit = before.contact.unwrap();
                if !floor_exempt {
                    hit.point -= delta;
                }
                assert_eq!(after.contact, Some(hit));
                assert_eq!(after.normal_load, before.normal_load);
            } else {
                assert_eq!(after.contact, None);
                assert_eq!(after.normal_load, 0.0);
            }
        }
    }
}

#[test]
fn wheel_rays_find_support_below_steep_and_interior_hits() {
    let (mut app, car, floor) = setup(0.0);
    let world = app.world_mut().unwrap();
    let steep = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.2, 0.004, 0.1),
            },
            Transform::from_xyz(-0.75, 0.48, -1.25).with_rotation(Quat::from_rotation_z(1.47)),
        ))
        .id();
    let interior = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.01),
            },
            Transform::from_xyz(0.75, 0.9, -1.25),
        ))
        .id();
    tick(&mut app, 1);

    let physics = app.world().resource::<PhysicsWorld3d>();
    for (x, obstruction) in [(-0.75, steep), (0.75, interior)] {
        let hit = physics
            .cast_ray(
                Vec3::new(x, 0.9, -1.25),
                Vec3::NEG_Y,
                0.94,
                PhysicsQueryFilter3d {
                    exclude: Some(car.chassis),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, obstruction);
        assert!(hit.normal.y < 0.2, "{hit:?}");
    }
    assert!(
        car.wheel_states(&app)
            .iter()
            .all(|state| { state.contact.is_some_and(|hit| hit.entity == floor) })
    );
}

#[test]
fn throttle_accelerates_and_brakes_stop_without_driving_in_reverse() {
    let (mut app, car, _) = setup(9_000.0);
    tick(&mut app, 100);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 0.9,
            ..Default::default()
        },
    );
    tick(&mut app, 90);
    assert!(
        car.velocity(&app).linear.z < -4.0,
        "{:?}",
        car.velocity(&app)
    );
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 1.0,
            brake: 1.0,
            ..Default::default()
        },
    );
    for _ in 0..100 {
        tick(&mut app, 1);
        // Suspension pitch can still move a contact patch after the chassis stops rolling.
        assert!(
            car.velocity(&app).linear.z < 0.001,
            "{:?}",
            car.velocity(&app)
        );
    }
    assert!(
        car.velocity(&app).linear.length() < 0.08,
        "{:?}",
        car.velocity(&app)
    );
}

#[test]
fn brakes_keep_a_stationary_chassis_from_creeping_as_it_pitches() {
    for pitch_speed in [-0.3, 0.3] {
        let (mut app, car, _) = setup(0.0);
        tick(&mut app, 100);
        app.world_mut()
            .unwrap()
            .entity_mut(car.chassis)
            .insert(Velocity3d {
                linear: Vec3::ZERO,
                angular: Vec3::X * pitch_speed,
            });
        car.set_input(
            &mut app,
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
        );
        tick(&mut app, 1);

        assert!(
            car.wheel_states(&app)
                .iter()
                .all(|state| { state.normal_load > 0.0 && state.angular_speed.abs() > 0.3 })
        );
        let velocity = car.velocity(&app);
        assert!(velocity.linear.z.abs() < 1e-5, "{velocity:?}");
    }
}

#[test]
fn small_brake_input_preserves_throttle_at_launch() {
    let (mut app, car, _) = setup(0.0);
    tick(&mut app, 100);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 1.0,
            brake: 0.001,
            ..Default::default()
        },
    );
    tick(&mut app, 12);
    assert!(
        car.velocity(&app).linear.z < -0.3,
        "{:?}",
        car.velocity(&app)
    );
}

#[test]
fn brakes_damp_longitudinal_slip_from_pure_yaw() {
    let (mut app, car, _) = setup(0.0);
    let world = app.world_mut().unwrap();
    for wheel in &car.wheels[..2] {
        let mut wheel = world.get_mut::<VehicleWheel3d>(*wheel).unwrap();
        wheel.mount.z = 0.0;
        wheel.lateral_grip = 0.0;
    }
    for wheel in &car.wheels[2..] {
        world.despawn(*wheel);
    }
    tick(&mut app, 100);
    app.world_mut().unwrap().entity_mut(car.chassis).insert((
        Velocity3d {
            linear: Vec3::ZERO,
            angular: Vec3::Y * 0.7,
        },
        VehicleInput3d {
            brake: 1.0,
            ..Default::default()
        },
    ));
    tick(&mut app, 1);
    let velocity = car.velocity(&app);
    assert!(velocity.angular.y < 0.69, "{velocity:?}");
    assert!(velocity.linear.z.abs() < 1e-5, "{velocity:?}");
}

#[test]
fn rear_handbrake_stops_a_coasting_vehicle() {
    let speed_after_coast = |handbrake| {
        let (mut app, car, _) = setup(0.0);
        tick(&mut app, 100);
        car.set_input(
            &mut app,
            VehicleInput3d {
                throttle: 0.8,
                ..Default::default()
            },
        );
        tick(&mut app, 80);
        car.set_input(
            &mut app,
            VehicleInput3d {
                handbrake,
                ..Default::default()
            },
        );
        tick(&mut app, 100);
        car.velocity(&app).linear.z.abs()
    };
    let coasting = speed_after_coast(0.0);
    let braking = speed_after_coast(1.0);
    assert!(coasting > 3.0 && braking < 0.1, "{coasting} vs {braking}");
}

#[test]
fn ackermann_steering_turns_the_chassis_and_spins_and_moves_wheel_visuals() {
    let (mut app, car, _) = setup(9_000.0);
    tick(&mut app, 100);
    let resting = car.wheel_states(&app);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 0.65,
            ..Default::default()
        },
    );
    tick(&mut app, 75);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 0.25,
            steering: 0.58,
            ..Default::default()
        },
    );
    tick(&mut app, 54);
    assert!((car.transform(&app).rotation * Vec3::NEG_Z).x < -0.2);
    assert!(car.transform(&app).translation.x < -0.25);
    let [left, right, rear_left, rear_right] = car.wheel_states(&app);
    assert!(left.steering_angle > right.steering_angle && right.steering_angle > 0.0);
    assert_eq!(
        [rear_left.steering_angle, rear_right.steering_angle],
        [0.0; 2]
    );
    let states = [left, right, rear_left, rear_right];
    assert!(
        states.iter().zip(resting).any(|(state, rest)| {
            (state.suspension_length - rest.suspension_length).abs() > 0.005
        })
    );
    for (entity, state) in car.wheels.into_iter().zip(states) {
        let world = app.world();
        let wheel = world.get::<VehicleWheel3d>(entity).unwrap();
        let local = world.get::<Transform>(entity).unwrap();
        let global = world.get::<GlobalTransform>(entity).unwrap();
        let center = wheel.mount - Vec3::Y * state.suspension_length;
        assert!(local.translation.abs_diff_eq(center, 1e-6));
        assert_eq!(local.scale, Vec3::splat(1.1));
        assert!(state.angular_speed < -1.0, "{state:?}");
        let orientation =
            Quat::from_rotation_y(state.steering_angle) * Quat::from_rotation_x(state.spin_angle);
        assert!(local.rotation.dot(orientation).abs() > 0.99999);
        assert!(
            global
                .translation()
                .abs_diff_eq(car.transform(&app).transform_point(center), 1e-5)
        );
    }
}

#[test]
fn rear_steering_turns_left_for_positive_input() {
    let (mut app, car, _) = setup(9_000.0);
    let world = app.world_mut().unwrap();
    for (index, entity) in car.wheels.into_iter().enumerate() {
        world.get_mut::<VehicleWheel3d>(entity).unwrap().steerable = index >= 2;
    }
    tick(&mut app, 100);
    app.world_mut().unwrap().entity_mut(car.chassis).insert((
        Velocity3d {
            linear: Vec3::NEG_Z * 7.0,
            ..Default::default()
        },
        VehicleInput3d {
            steering: 0.55,
            ..Default::default()
        },
    ));
    tick(&mut app, 30);
    let [front_left, front_right, rear_left, rear_right] = car.wheel_states(&app);
    assert_eq!(
        [front_left.steering_angle, front_right.steering_angle],
        [0.0; 2]
    );
    assert!(
        rear_left.steering_angle < rear_right.steering_angle && rear_right.steering_angle < 0.0
    );
    let forward = car.transform(&app).rotation * Vec3::NEG_Z;
    assert!(forward.x < -0.15, "{forward:?}");
}

#[test]
fn scaled_chassis_preserves_the_world_wheel_center_and_axle() {
    let (mut app, car, _) = setup(0.0);
    let world = app.world_mut().unwrap();
    let mut chassis = world.get_mut::<Transform>(car.chassis).unwrap();
    chassis.scale = Vec3::new(1.9, 0.7, 0.45);
    chassis.rotation = Quat::from_rotation_y(0.4);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 0.5,
            steering: 0.55,
            ..Default::default()
        },
    );
    tick(&mut app, 30);

    let chassis = car.transform(&app);
    let entity = car.wheels[0];
    let world = app.world();
    let settings = world.get::<VehicleWheel3d>(entity).unwrap();
    let state = world.get::<VehicleWheelState3d>(entity).unwrap();
    let wheel = world.get::<GlobalTransform>(entity).unwrap();
    let center = chassis.translation
        + chassis.rotation * (settings.mount - Vec3::Y * state.suspension_length);
    assert!(wheel.translation().abs_diff_eq(center, 1e-5));

    let rotation = chassis.rotation
        * Quat::from_rotation_y(state.steering_angle)
        * Quat::from_rotation_x(state.spin_angle);
    let axle = rotation * Vec3::X;
    let visual_axle = (wheel.transform_point(Vec3::X) - wheel.translation()).normalize();
    let spoke = wheel.transform_point(Vec3::Y) - wheel.translation();
    let visual_spoke = (spoke - axle * spoke.dot(axle)).normalize();
    assert!(
        visual_axle.abs_diff_eq(axle, 1e-5),
        "{visual_axle:?} vs {axle:?}"
    );
    assert!(visual_spoke.abs_diff_eq(rotation * Vec3::Y, 1e-5));
    assert_eq!(
        world.get::<Transform>(entity).unwrap().scale,
        Vec3::splat(1.1)
    );
}

#[test]
fn parked_chassis_sleeps_and_wakes_for_controls_or_lost_support() {
    let (mut app, car, floor) = setup(0.0);
    app.world_mut()
        .unwrap()
        .entity_mut(car.chassis)
        .insert(Sleeping3d::default());
    let sleeping = |app: &App| app.world().get::<Sleeping3d>(car.chassis).unwrap().sleeping;
    tick(&mut app, 240);
    assert!(sleeping(&app));
    tick(&mut app, 20);
    assert!(sleeping(&app));

    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 1.0,
            ..Default::default()
        },
    );
    tick(&mut app, 1);
    assert!(!sleeping(&app));
    assert!(car.velocity(&app).linear.z < -0.02);
    car.set_input(
        &mut app,
        VehicleInput3d {
            brake: 1.0,
            ..Default::default()
        },
    );
    tick(&mut app, 300);
    assert!(sleeping(&app));

    app.world_mut().unwrap().despawn(floor);
    tick(&mut app, 1);
    assert!(!sleeping(&app));
    assert!(car.velocity(&app).linear.y < -0.1);
}

#[test]
fn anti_roll_limits_chassis_tilt_with_bounded_wheel_loads() {
    let tilt = |anti_roll_stiffness| {
        let (mut app, car, _) = setup(anti_roll_stiffness);
        tick(&mut app, 100);
        app.world_mut()
            .unwrap()
            .entity_mut(car.chassis)
            .insert(ExternalForce3d {
                torque: Vec3::Z * 3_000.0,
                ..Default::default()
            });
        tick(&mut app, 120);
        let wheel = VehicleWheel3d::default();
        for state in car.wheel_states(&app) {
            assert!(state.contact.is_some());
            assert!((0.0..=wheel.max_suspension_force).contains(&state.normal_load));
        }
        (car.transform(&app).rotation * Vec3::Y).x.abs()
    };
    let unassisted = tilt(0.0);
    let assisted = tilt(24_000.0);
    assert!(
        unassisted > 0.015 && assisted < unassisted * 0.8,
        "{assisted} vs {unassisted}"
    );
}

#[test]
fn tire_forces_use_ground_motion_and_kinematic_targets() {
    let (mut app, car, floor) = setup(0.0);
    app.world_mut()
        .unwrap()
        .entity_mut(floor)
        .insert(RigidBody3d::KinematicPosition);
    tick(&mut app, 100);
    let before = car.velocity(&app).linear.x;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(floor)
        .unwrap()
        .translation
        .x += 0.1;
    tick(&mut app, 1);
    let during = car.velocity(&app).linear.x;
    assert!(during > before + 0.02, "{before} to {during}");
    tick(&mut app, 1);
    assert!(
        car.velocity(&app).linear.x < during,
        "{:?}",
        car.velocity(&app)
    );
}

#[test]
fn suspension_applies_an_equal_and_opposite_load_to_dynamic_ground() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let platform = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(4.0, 0.25, 4.0),
            },
            Transform::from_xyz(0.0, -0.25, 0.0),
            MassProperties3d::mass(2.0 * MASS),
            Velocity3d::default(),
        ))
        .id();
    let car = Car::spawn(world, 0.0, 0.62);
    tick(&mut app, 1);

    let up = car.velocity(&app).linear.y;
    let down = app.world().get::<Velocity3d>(platform).unwrap().linear.y;
    assert!(up > 0.1 && down < -0.05, "{up} and {down}");
    assert!((up + 2.0 * down).abs() < 1e-5, "{up} and {down}");
}

#[test]
fn invalid_and_detached_wheels_clear_readback_and_can_rejoin() {
    let (mut app, car, floor) = setup(0.0);
    tick(&mut app, 1);
    let [invalid, detached, ..] = car.wheels;
    let world = app.world_mut().unwrap();
    world.get_mut::<VehicleWheel3d>(invalid).unwrap().radius = f32::NAN;
    world.entity_mut(detached).remove::<ChildOf>();
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: f32::NAN,
            steering: f32::INFINITY,
            ..Default::default()
        },
    );
    tick(&mut app, 1);
    let [first, second, third, fourth] = car.wheel_states(&app);
    assert_eq!([first, second], [VehicleWheelState3d::default(); 2]);
    for state in [third, fourth] {
        assert_eq!(state.contact.unwrap().entity, floor);
        assert!(state.normal_load.is_finite());
    }

    let world = app.world_mut().unwrap();
    world.get_mut::<VehicleWheel3d>(invalid).unwrap().radius = VehicleWheel3d::default().radius;
    world.entity_mut(detached).insert(ChildOf(car.chassis));
    tick(&mut app, 1);
    assert!(car.wheel_states(&app).iter().all(|state| state.active));
}

#[test]
fn removing_and_readding_a_wheel_clears_readback_and_spin_history() {
    let (mut app, car, floor) = setup(0.0);
    tick(&mut app, 100);
    car.set_input(
        &mut app,
        VehicleInput3d {
            throttle: 1.0,
            ..Default::default()
        },
    );
    tick(&mut app, 20);
    assert!(car.wheel_states(&app)[0].angular_speed.abs() > 0.1);
    let wheel = car.wheels[0];
    let world = app.world_mut().unwrap();
    let settings = *world.get::<VehicleWheel3d>(wheel).unwrap();
    world.entity_mut(wheel).remove::<VehicleWheel3d>();
    assert_eq!(
        *world.get::<VehicleWheelState3d>(wheel).unwrap(),
        VehicleWheelState3d::default()
    );
    world.entity_mut(wheel).insert(settings);
    world.get_mut::<Transform>(floor).unwrap().translation.y = -9.0;
    tick(&mut app, 1);
    let state = car.wheel_states(&app)[0];
    assert!(state.active && state.contact.is_none());
    assert_eq!([state.angular_speed, state.spin_angle], [0.0; 2]);
}

#[test]
fn temporary_wheel_forces_compose_with_persistent_and_one_step_forces() {
    let (mut app, car, _) = setup(0.0);
    tick(&mut app, 100);
    let authored = ExternalForce3d {
        force: Vec3::Z * 900.0,
        ..Default::default()
    };
    app.world_mut().unwrap().entity_mut(car.chassis).insert((
        authored,
        StepForce3d {
            force: Vec3::Z * 1_500.0,
            ..Default::default()
        },
    ));
    let before = car.velocity(&app).linear.z;
    tick(&mut app, 1);
    let first = car.velocity(&app).linear.z;
    tick(&mut app, 1);
    let second = car.velocity(&app).linear.z;
    tick(&mut app, 1);
    let third = car.velocity(&app).linear.z;
    let dt = FixedTime::DEFAULT_TIMESTEP.as_secs_f32();
    assert!((first - before - 2_400.0 / MASS * dt).abs() < 1e-4);
    assert!((second - first - 900.0 / MASS * dt).abs() < 1e-4);
    assert!((third - second - 900.0 / MASS * dt).abs() < 1e-4);
    assert_eq!(
        app.world().get::<ExternalForce3d>(car.chassis),
        Some(&authored)
    );
    assert_eq!(
        app.world().get::<StepForce3d>(car.chassis),
        Some(&StepForce3d::default())
    );

    app.world_mut()
        .unwrap()
        .get_mut::<RaycastVehicle3d>(car.chassis)
        .unwrap()
        .enabled = false;
    tick(&mut app, 1);
    assert!(car.velocity(&app).linear.y < -0.12);
    assert_eq!(car.wheel_states(&app), [VehicleWheelState3d::default(); 4]);
}

fn push_bits(digest: &mut CanonicalDigest, values: impl IntoIterator<Item = f32>) {
    for value in values {
        assert!(value.is_finite());
        digest.push_u32(value.to_bits());
    }
}

fn replay() -> Vec<[u8; 32]> {
    let (mut app, car, _) = setup(9_000.0);
    (0..220)
        .map(|step| {
            match step {
                30 => car.set_input(
                    &mut app,
                    VehicleInput3d {
                        throttle: 0.85,
                        ..Default::default()
                    },
                ),
                100 => car.set_input(
                    &mut app,
                    VehicleInput3d {
                        throttle: 0.45,
                        steering: -0.48,
                        ..Default::default()
                    },
                ),
                165 => car.set_input(
                    &mut app,
                    VehicleInput3d {
                        handbrake: 1.0,
                        ..Default::default()
                    },
                ),
                _ => {}
            }
            tick(&mut app, 1);
            let mut digest = CanonicalDigest::new("nara.physics3d.vehicle-test.v1");
            let pose = car.transform(&app);
            let velocity = car.velocity(&app);
            push_bits(&mut digest, pose.translation.to_array());
            push_bits(&mut digest, pose.rotation.to_array());
            push_bits(&mut digest, velocity.linear.to_array());
            push_bits(&mut digest, velocity.angular.to_array());
            for (wheel, state) in car.wheels.into_iter().zip(car.wheel_states(&app)) {
                let visual = app.world().get::<Transform>(wheel).unwrap();
                push_bits(&mut digest, visual.translation.to_array());
                push_bits(&mut digest, visual.rotation.to_array());
                push_bits(
                    &mut digest,
                    [
                        state.suspension_length,
                        state.normal_load,
                        state.steering_angle,
                        state.spin_angle,
                        state.angular_speed,
                    ],
                );
                digest.push_bool(state.active);
                digest.push_bool(state.contact.is_some());
                if let Some(hit) = state.contact {
                    digest.push_u64(hit.entity.to_bits());
                    push_bits(&mut digest, [hit.distance]);
                    push_bits(&mut digest, hit.point.to_array());
                    push_bits(&mut digest, hit.normal.to_array());
                }
            }
            digest.finish()
        })
        .collect()
}

#[test]
fn identical_inputs_produce_identical_fixed_step_digests() {
    assert_eq!(replay(), replay());
}

fn scene_column<T: Schema>(row: u32, value: &T) -> (u64, [u8; 32], Vec<u8>) {
    let mut name = b"nara.nscn.component-id.v1\0".to_vec();
    name.extend(T::COMPONENT_ID.as_bytes());
    let type_hash = u64::from_le_bytes(*content_digest(&name).first_chunk().unwrap());
    let schema_hash = *T::type_schema().unwrap().postcard_schema_hash().as_bytes();
    let bytes = value.encode_postcard().unwrap();
    let mut data = row.to_le_bytes().to_vec();
    data.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
    data.extend(bytes);
    (type_hash, schema_hash, data)
}

fn cooked_vehicle(wheel: &VehicleWheel3d, input: &VehicleInput3d) -> Vec<u8> {
    // Construct the small NSCN fixture with native Schema codecs so the test runs without Cook.
    let mut columns = [
        scene_column(0, &RaycastVehicle3d::default()),
        scene_column(0, input),
        scene_column(1, wheel),
        scene_column(0, &Transform::from_xyz(0.0, 0.8, 0.0)),
        scene_column(
            0,
            &Collider3dSource {
                half_extents: Vec3::new(0.9, 0.2, 1.5),
                ..Default::default()
            },
        ),
        scene_column(0, &MassProperties3d::mass(MASS)),
    ];
    columns.sort_unstable_by_key(|(hash, _, _)| *hash);
    let mut digest_input = b"nara.nscn.schema-set.v1\0".to_vec();
    for (type_hash, schema_hash, _) in &columns {
        digest_input.extend(type_hash.to_le_bytes());
        digest_input.extend(schema_hash);
    }
    let mut bytes = b"NSCN\x01\0\0\0".to_vec();
    bytes.extend(2_u32.to_le_bytes());
    bytes.extend(u32::try_from(columns.len()).unwrap().to_le_bytes());
    bytes.extend(&content_digest(&digest_input)[..16]);
    bytes.extend([0; 8]); // Empty immediate and deferred asset tables.
    bytes.extend(1_u128.to_be_bytes());
    bytes.extend((-1_i32).to_le_bytes());
    bytes.extend(2_u128.to_be_bytes());
    bytes.extend(0_i32.to_le_bytes());
    for (type_hash, schema_hash, data) in columns {
        bytes.extend(type_hash.to_le_bytes());
        bytes.extend(schema_hash);
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        bytes.extend(data);
    }
    bytes.extend([0; 8]); // Empty animation binding tables.
    bytes
}

#[test]
fn headless_schemas_and_cooked_hierarchies_preserve_wheel_bindings() {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, Physics3dPlugin))
        .unwrap();
    let catalog = component_registry(app.world()).unwrap();
    let builtin = builtin_physics3d_schemas().unwrap();
    for id in [
        RaycastVehicle3d::COMPONENT_ID,
        VehicleInput3d::COMPONENT_ID,
        VehicleWheel3d::COMPONENT_ID,
        VehicleWheelState3d::COMPONENT_ID,
    ] {
        assert!(
            catalog
                .components()
                .iter()
                .any(|schema| schema.id().as_str() == id)
        );
        assert!(builtin.iter().any(|schema| schema.id().as_str() == id));
    }
    let authored_wheel = VehicleWheel3d {
        mount: Vec3::new(0.7, 0.0, -1.0),
        axle: 4,
        steerable: true,
        ..Default::default()
    };
    let authored_input = VehicleInput3d {
        steering: 0.25,
        ..Default::default()
    };
    let value = authored_wheel.encode_component().unwrap();
    assert_eq!(
        VehicleWheel3d::decode_component((&value).into()).unwrap(),
        authored_wheel
    );
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<MassProperties3d>()
        .unwrap()
        .register::<RaycastVehicle3d>()
        .unwrap()
        .register::<VehicleInput3d>()
        .unwrap()
        .register::<VehicleWheel3d>()
        .unwrap()
        .register::<VehicleWheelState3d>()
        .unwrap();

    let bytes = cooked_vehicle(&authored_wheel, &authored_input);
    let scene = CookedScene::parse(&bytes).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((FLOOR, Transform::from_xyz(0.0, -0.5, 0.0)))
        .id();
    let chassis_id: EntityUuid = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let wheel_id: EntityUuid = "00000000-0000-0000-0000-000000000002".parse().unwrap();
    let mut spawned = [(Entity::PLACEHOLDER, Entity::PLACEHOLDER); 2];
    for (pair, offset) in spawned.iter_mut().zip([0.0, 8.0]) {
        let entities = scene.instantiate(world, &registry).unwrap();
        let chassis = entities[&chassis_id];
        let wheel = entities[&wheel_id];
        world.get_mut::<Transform>(chassis).unwrap().translation.x = offset;
        assert_eq!(world.get::<VehicleInput3d>(chassis), Some(&authored_input));
        assert_eq!(world.get::<VehicleWheel3d>(wheel), Some(&authored_wheel));
        assert_eq!(world.get::<ChildOf>(wheel).unwrap().parent(), chassis);
        *pair = (chassis, wheel);
    }
    tick(&mut app, 1);
    for (chassis, wheel) in spawned {
        let world = app.world();
        let state = world.get::<VehicleWheelState3d>(wheel).unwrap();
        assert_eq!(state.contact.unwrap().entity, floor);
        let chassis = world.get::<Transform>(chassis).unwrap();
        let wheel = world.get::<GlobalTransform>(wheel).unwrap();
        let center = authored_wheel.mount - Vec3::Y * state.suspension_length;
        assert!(
            wheel
                .translation()
                .abs_diff_eq(chassis.transform_point(center), 1e-5)
        );
    }
}
