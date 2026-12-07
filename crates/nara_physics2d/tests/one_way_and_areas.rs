use std::{f32::consts::FRAC_PI_2, time::Duration};

use bevy_ecs::prelude::Entity;
use nara_app::App;
use nara_core::Vec2;
use nara_physics2d::{
    Ccd2d, CharacterMotor2d, CharacterMovement2d, CharacterState2d, Collider2d, OneWayCollider2d,
    OneWayPassThrough2d, Physics2dPlugin, PhysicsError, PhysicsWorld2d, PlatformerCharacter,
    PlatformerConfig, RigidBody2d, Teleport2d, TopDownCharacter, Velocity2d,
};
use nara_reflect::Schema;
use nara_scene::spatial::Transform2d;

use bevy_ecs::{message::MessageCursor, prelude::Messages};
use nara_physics2d::{
    Buoyancy2d, CollisionGroups2d, CollisionLayerMask, Damping2d, ExternalForce2d, GravityScale2d,
    MassProperties2d, PhysicsArea2d, PhysicsAreaEvent2d, PhysicsAreaOverrideMode as Mode,
    PointGravity2d, Sensor2d,
};

const STEP: Duration = Duration::from_millis(10);
const BALL: Collider2d = Collider2d::Circle { radius: 0.25 };
const PLATFORM: Collider2d = Collider2d::Box {
    half_extents: Vec2::new(3.0, 0.125),
};
const REST_HEIGHT: f32 = 0.375;

fn app(gravity: Vec2) -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(gravity)
        .unwrap();
    app
}

fn step(app: &mut App, count: usize) {
    for _ in 0..count {
        app.step_fixed(STEP).unwrap();
    }
}

fn position(app: &App, entity: Entity) -> Vec2 {
    app.world().get::<Transform2d>(entity).unwrap().translation
}

fn velocity(app: &App, entity: Entity) -> Velocity2d {
    *app.world().get::<Velocity2d>(entity).unwrap()
}

fn near(actual: f32, expected: f32, tolerance: f32) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "expected {expected} ± {tolerance}, got {actual}"
    );
}

fn ball(app: &mut App, start: Vec2, linear: Vec2) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            Transform2d::from_translation(start),
            BALL,
            RigidBody2d::Dynamic,
            Velocity2d {
                linear,
                angular: 0.0,
            },
        ))
        .id()
}

fn platform(app: &mut App) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((PLATFORM, OneWayCollider2d::default()))
        .id()
}

fn reset_ball(app: &mut App, entity: Entity, start: Vec2, linear: Vec2) {
    app.world_mut().unwrap().entity_mut(entity).insert((
        Transform2d::from_translation(start),
        Teleport2d,
        Velocity2d {
            linear,
            angular: 0.0,
        },
    ));
}

#[test]
fn dynamic_jump_crosses_then_lands_and_stays_supported_in_both_collider_orders() {
    for (platform_first, ccd) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut app = app(Vec2::NEG_Y * 9.81);
        if platform_first {
            platform(&mut app);
        }
        let body = ball(&mut app, Vec2::Y * -1.25, Vec2::Y * 6.5);
        if !platform_first {
            platform(&mut app);
        }
        if ccd {
            app.world_mut().unwrap().entity_mut(body).insert(Ccd2d);
        }
        for tick in 1..=40 {
            step(&mut app, 1);
            near(
                velocity(&app, body).linear.y,
                6.5 - 9.81 * tick as f32 * STEP.as_secs_f32(),
                0.015,
            );
            near(position(&app, body).x, 0.0, 1.0e-6);
        }
        assert!(position(&app, body).y > 0.5);
        step(&mut app, 100);
        for _ in 0..60 {
            step(&mut app, 1);
            near(position(&app, body).y, REST_HEIGHT, 0.008);
            near(velocity(&app, body).linear.y, 0.0, 0.01);
        }
    }
}

#[test]
fn reversing_while_halfway_through_keeps_the_pair_passable_until_separation() {
    let mut app = app(Vec2::ZERO);
    platform(&mut app);
    let body = ball(&mut app, Vec2::new(0.0, -0.45), Vec2::Y * 3.0);
    step(&mut app, 27);
    near(position(&app, body).y, 0.36, 0.001);
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(body)
        .unwrap()
        .linear = Vec2::NEG_Y * 3.0;
    for _ in 0..27 {
        step(&mut app, 1);
        near(velocity(&app, body).linear.y, -3.0, 1.0e-5);
        near(position(&app, body).x, 0.0, 1.0e-6);
    }
    near(position(&app, body).y, -0.45, 0.001);
}

#[test]
fn timed_and_named_drop_through_clear_after_contact_and_reland() {
    for timed in [true, false] {
        let mut app = app(Vec2::NEG_Y * 9.81);
        let floor = platform(&mut app);
        let body = ball(&mut app, Vec2::Y * 0.65, Vec2::ZERO);
        step(&mut app, 140);
        near(position(&app, body).y, REST_HEIGHT, 0.008);
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .insert(OneWayPassThrough2d {
                remaining_seconds: if timed { 0.02 } else { 0.0 },
                ignored_platforms: if timed { Vec::new() } else { vec![floor] },
            });
        step(&mut app, 6);
        let pass = app.world().get::<OneWayPassThrough2d>(body).unwrap();
        assert_eq!(pass.remaining_seconds, 0.0);
        if !timed {
            assert_eq!(pass.ignored_platforms, [floor]);
        }
        assert!(position(&app, body).y < REST_HEIGHT - 0.01);
        step(&mut app, 60);
        assert!(position(&app, body).y < -0.5);
        assert!(
            app.world()
                .get::<OneWayPassThrough2d>(body)
                .unwrap()
                .ignored_platforms
                .is_empty()
        );
        reset_ball(&mut app, body, Vec2::Y, Vec2::NEG_Y);
        step(&mut app, 80);
        near(position(&app, body).y, REST_HEIGHT, 0.008);
    }
}

#[test]
fn kinematic_lift_carries_a_rider_while_a_ball_jumps_through_it() {
    let mut app = app(Vec2::NEG_Y * 9.81);
    let lift = platform(&mut app);
    app.world_mut()
        .unwrap()
        .entity_mut(lift)
        .insert(RigidBody2d::Kinematic);
    let rider = ball(&mut app, Vec2::new(-1.0, REST_HEIGHT), Vec2::ZERO);
    let jumper = ball(&mut app, Vec2::new(1.0, -1.2), Vec2::Y * 6.5);
    let mut peak_height = -1.0_f32;
    let mut y = 0.0;
    for tick in 1..=140 {
        // Decelerate through the turn so the lift stays under the rider.
        y += ((70 - tick) as f32 * 0.0003).clamp(-0.003, 0.003);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform2d>(lift)
            .unwrap()
            .translation
            .y = y;
        step(&mut app, 1);
        near(position(&app, rider).y - y, REST_HEIGHT, 0.013);
        peak_height = peak_height.max(position(&app, jumper).y - y);
        if tick <= 40 {
            near(
                velocity(&app, jumper).linear.y,
                6.5 - 9.81 * tick as f32 * STEP.as_secs_f32(),
                0.015,
            );
        }
    }
    assert!(peak_height > REST_HEIGHT + 0.2);
    near(position(&app, jumper).y - y, REST_HEIGHT, 0.015);
}

#[test]
fn platformer_motor_jumps_lands_and_drops_using_the_solver_platform() {
    let mut app = app(Vec2::NEG_Y * 9.81);
    let floor = platform(&mut app);
    step(&mut app, 1);
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            CharacterMotor2d {
                velocity: Vec2::Y * 3.0,
                ..Default::default()
            },
            PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap(),
            Transform2d::from_xy(0.0, -0.75),
        ))
        .id();
    step(&mut app, 50);
    near(position(&app, body).y, 0.75, 0.001);
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterMotor2d>(body)
        .unwrap()
        .velocity = Vec2::NEG_Y * 2.0;
    step(&mut app, 35);
    near(position(&app, body).y, REST_HEIGHT + 0.01, 0.002);
    let grounded = |app: &App| {
        let movement = app
            .world()
            .get::<CharacterState2d>(body)
            .unwrap()
            .movement
            .unwrap()
            .unwrap();
        matches!(movement, CharacterMovement2d::Platformer(movement) if movement.grounded)
    };
    assert!(grounded(&app));
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(OneWayPassThrough2d {
            remaining_seconds: 0.015,
            ignored_platforms: vec![floor],
        });
    step(&mut app, 45);
    assert!(position(&app, body).y < -0.5 && !grounded(&app));
    assert!(
        app.world()
            .get::<OneWayPassThrough2d>(body)
            .unwrap()
            .ignored_platforms
            .is_empty()
    );
}

#[test]
fn rotated_platform_uses_its_world_normal_for_the_solver_and_top_down_motor() {
    let mut app = app(Vec2::ZERO);
    app.world_mut().unwrap().spawn((
        PLATFORM,
        OneWayCollider2d::default(),
        Transform2d {
            rotation: -FRAC_PI_2,
            ..Default::default()
        },
    ));
    let body = ball(&mut app, Vec2::NEG_X, Vec2::X * 4.0);
    step(&mut app, 50);
    near(position(&app, body).x, 1.0, 0.003);
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(body)
        .unwrap()
        .linear = Vec2::NEG_X * 4.0;
    step(&mut app, 35);
    near(position(&app, body).x, REST_HEIGHT, 0.008);

    let character = app
        .world_mut()
        .unwrap()
        .spawn((
            TopDownCharacter::new(BALL, 0.01).unwrap(),
            CharacterMotor2d {
                velocity: Vec2::X * 4.0,
                ..Default::default()
            },
            Transform2d::from_xy(-1.0, 1.0),
        ))
        .id();
    step(&mut app, 50);
    near(position(&app, character).x, 1.0, 0.003);
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterMotor2d>(character)
        .unwrap()
        .velocity = Vec2::NEG_X * 4.0;
    step(&mut app, 35);
    near(position(&app, character).x, REST_HEIGHT + 0.01, 0.003);
}

#[test]
fn fast_ccd_round_trip_does_not_stop_on_the_underside() {
    for full_ccd in [false, true] {
        let mut app = app(Vec2::ZERO);
        platform(&mut app);
        let body = ball(&mut app, Vec2::NEG_Y, Vec2::Y * 250.0);
        if full_ccd {
            app.world_mut().unwrap().entity_mut(body).insert(Ccd2d);
        }
        step(&mut app, 1);
        assert!(position(&app, body).y > 1.0);
        app.world_mut()
            .unwrap()
            .get_mut::<Velocity2d>(body)
            .unwrap()
            .linear = Vec2::NEG_Y * 250.0;
        step(&mut app, 2);
        assert!(position(&app, body).y > 0.3);
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::NEG_Y * 9.81)
            .unwrap();
        step(&mut app, 60);
        near(position(&app, body).y, REST_HEIGHT, 0.008);
    }
}

#[test]
fn an_invalid_one_way_normal_is_reported_and_a_live_edit_repairs_it() {
    let mut app = app(Vec2::ZERO);
    let entity = platform(&mut app);
    let surface = OneWayCollider2d {
        normal: Vec2::ZERO,
        ..Default::default()
    };
    app.world_mut().unwrap().entity_mut(entity).insert(surface);
    step(&mut app, 1);
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(entity),
        Some(PhysicsError::InvalidOneWayCollider)
    );
    let surface = OneWayCollider2d {
        normal: Vec2::Y * 4.0,
        ..Default::default()
    };
    let bytes = surface.encode_postcard().unwrap();
    assert_eq!(OneWayCollider2d::decode_postcard(&bytes).unwrap(), surface);
    app.world_mut().unwrap().entity_mut(entity).insert(surface);
    step(&mut app, 1);
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(entity),
        None
    );
}

fn area(app: &mut App, settings: PhysicsArea2d, center: Vec2, half_extents: Vec2) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            settings,
            Sensor2d,
            Collider2d::Box { half_extents },
            Transform2d::from_translation(center),
        ))
        .id()
}

fn area_events(
    app: &App,
    reader: &mut MessageCursor<PhysicsAreaEvent2d>,
) -> Vec<PhysicsAreaEvent2d> {
    reader
        .read(app.world().resource::<Messages<PhysicsAreaEvent2d>>())
        .copied()
        .collect()
}

#[test]
fn priority_resolves_each_property_and_breaks_ties_by_entity_index() {
    let mut app = app(Vec2::NEG_Y * 10.0);
    let high = PhysicsArea2d {
        priority: 20,
        gravity: Some(Vec2::Y * 2.0),
        angular_damping: Some(2.0),
        ..Default::default()
    };
    area(&mut app, high, Vec2::ZERO, Vec2::splat(3.0));
    let middle = PhysicsArea2d {
        priority: 10,
        gravity: Some(Vec2::Y * 5.0),
        angular_damping_mode: Mode::ReplaceAndStop,
        angular_damping: Some(3.0),
        ..Default::default()
    };
    let replace = area(&mut app, middle, Vec2::ZERO, Vec2::splat(3.0));
    let tie = area(
        &mut app,
        PhysicsArea2d {
            gravity_mode: Mode::Replace,
            gravity: Some(Vec2::Y * 100.0),
            ..middle
        },
        Vec2::ZERO,
        Vec2::splat(3.0),
    );
    assert!(replace.index_u32() < tie.index_u32());
    area(
        &mut app,
        PhysicsArea2d {
            gravity: Some(Vec2::Y * 7.0),
            angular_damping: Some(40.0),
            ..Default::default()
        },
        Vec2::ZERO,
        Vec2::splat(3.0),
    );
    let body = ball(&mut app, Vec2::ZERO, Vec2::ZERO);
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(GravityScale2d(2.0));
    for (mode, expected) in [
        (Mode::ReplaceAndStop, 7.0),
        (Mode::Replace, 14.0),
        (Mode::Combine, -6.0),
    ] {
        let world = app.world_mut().unwrap();
        world
            .get_mut::<PhysicsArea2d>(replace)
            .unwrap()
            .gravity_mode = mode;
        if mode == Mode::Combine {
            world.get_mut::<PhysicsArea2d>(tie).unwrap().gravity = None;
        }
        *world.get_mut::<Velocity2d>(body).unwrap() = Velocity2d {
            linear: Vec2::ZERO,
            angular: 1.0,
        };
        step(&mut app, 1);
        near(
            velocity(&app, body).linear.y,
            expected * STEP.as_secs_f32(),
            0.0002,
        );
        near(
            velocity(&app, body).angular,
            1.0 / (1.0 + 5.0 * STEP.as_secs_f32()),
            0.0002,
        );
    }
}

#[test]
fn local_gravity_flips_and_point_gravity_attracts_or_repels_with_a_distance_floor() {
    let mut app = app(Vec2::NEG_Y * 10.0);
    let field = area(
        &mut app,
        PhysicsArea2d {
            gravity_mode: Mode::Replace,
            gravity: Some(Vec2::Y * 3.0),
            point_gravity: Some(PointGravity2d {
                center_offset: Vec2::X * 0.25,
                strength: 2.0,
                unit_distance: 1.0,
                min_distance: 0.5,
            }),
            ..Default::default()
        },
        Vec2::ZERO,
        Vec2::splat(3.0),
    );
    let body = ball(&mut app, Vec2::X * 0.5, Vec2::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, -0.08, 0.0002);
    near(velocity(&app, body).linear.y, 0.03, 0.0002);
    app.world_mut()
        .unwrap()
        .get_mut::<PhysicsArea2d>(field)
        .unwrap()
        .point_gravity
        .as_mut()
        .unwrap()
        .strength = -2.0;
    reset_ball(&mut app, body, Vec2::X * 0.5, Vec2::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, 0.08, 0.0002);
    reset_ball(&mut app, body, Vec2::X * 0.25, Vec2::ZERO);
    step(&mut app, 1);
    assert_eq!(velocity(&app, body).linear.x, 0.0);
}

#[test]
fn authored_damping_gravity_and_external_force_are_restored_bit_exactly_on_the_exit_step() {
    for exit in [Exit::Teleport, Exit::Disable, Exit::Remove, Exit::Despawn] {
        let mut app = app(Vec2::NEG_Y * 10.0);
        let field = area(
            &mut app,
            PhysicsArea2d {
                gravity_mode: Mode::Replace,
                gravity: Some(Vec2::Y * 10.0),
                linear_damping_mode: Mode::Replace,
                linear_damping: Some(40.0),
                angular_damping_mode: Mode::Replace,
                angular_damping: Some(30.0),
                ..Default::default()
            },
            Vec2::ZERO,
            Vec2::splat(4.0),
        );
        let body = ball(&mut app, Vec2::ZERO, Vec2::X);
        let control = ball(&mut app, Vec2::X * 30.0, Vec2::X);
        let mut reader = MessageCursor::default();
        step(&mut app, 1);
        assert_eq!(
            area_events(&app, &mut reader),
            [PhysicsAreaEvent2d::Entered { area: field, body }]
        );
        assert!(velocity(&app, body).linear.y > 0.0);
        assert!(velocity(&app, body).linear.x < 0.8);
        let damping = Damping2d {
            linear: 3.25,
            angular: 2.125,
        };
        let gravity = GravityScale2d(1.75);
        let force = ExternalForce2d {
            force: Vec2::X * 0.5,
            torque: 0.0,
        };
        for entity in [body, control] {
            app.world_mut()
                .unwrap()
                .entity_mut(entity)
                .insert((damping, gravity, force));
        }
        step(&mut app, 1);
        assert!(velocity(&app, body).linear.y > 0.0);
        let control_start = position(&app, control);
        let body_start = position(&app, body);
        reset_ball(&mut app, control, control_start, Vec2::X);
        reset_ball(&mut app, body, body_start, Vec2::X);
        for entity in [body, control] {
            app.world_mut()
                .unwrap()
                .get_mut::<Velocity2d>(entity)
                .unwrap()
                .angular = 1.0;
        }
        let world = app.world_mut().unwrap();
        match exit {
            Exit::Teleport => {
                world.get_mut::<Transform2d>(body).unwrap().translation = Vec2::X * 12.0
            }
            Exit::Disable => world.get_mut::<PhysicsArea2d>(field).unwrap().enabled = false,
            Exit::Remove => {
                world.entity_mut(field).remove::<PhysicsArea2d>();
            }
            Exit::Despawn => {
                assert!(world.despawn(field));
            }
        }
        step(&mut app, 1);
        assert_eq!(
            area_events(&app, &mut reader),
            [PhysicsAreaEvent2d::Exited { area: field, body }]
        );
        assert_eq!(
            velocity_bits(velocity(&app, body)),
            velocity_bits(velocity(&app, control))
        );
        assert_eq!(app.world().get::<Damping2d>(body), Some(&damping));
        assert_eq!(app.world().get::<GravityScale2d>(body), Some(&gravity));
        assert_eq!(app.world().get::<ExternalForce2d>(body), Some(&force));
        step(&mut app, 4);
        assert!(area_events(&app, &mut reader).is_empty());
        assert_eq!(
            velocity_bits(velocity(&app, body)),
            velocity_bits(velocity(&app, control))
        );
    }
}

#[derive(Clone, Copy)]
enum Exit {
    Teleport,
    Disable,
    Remove,
    Despawn,
}

#[test]
fn natural_motion_publishes_exit_on_the_crossing_tick() {
    let mut app = app(Vec2::ZERO);
    let field = area(
        &mut app,
        PhysicsArea2d {
            wind_acceleration: Vec2::X,
            ..Default::default()
        },
        Vec2::ZERO,
        Vec2::splat(0.5),
    );
    let body = ball(&mut app, Vec2::X * 0.6, Vec2::X * 30.0);
    let mut reader = MessageCursor::default();
    step(&mut app, 1);
    assert!(position(&app, body).x > 0.75);
    assert_eq!(
        area_events(&app, &mut reader),
        [
            PhysicsAreaEvent2d::Entered { area: field, body },
            PhysicsAreaEvent2d::Exited { area: field, body },
        ]
    );
    let crossing_velocity = velocity_bits(velocity(&app, body));
    step(&mut app, 1);
    assert_eq!(velocity_bits(velocity(&app, body)), crossing_velocity);
    assert!(area_events(&app, &mut reader).is_empty());
}

#[test]
fn wind_and_messages_follow_exact_sensor_overlap_and_membership() {
    let mut app = app(Vec2::ZERO);
    let field = app
        .world_mut()
        .unwrap()
        .spawn((
            Sensor2d,
            Collider2d::Circle { radius: 1.0 },
            PhysicsArea2d {
                affected_layers: CollisionLayerMask(1),
                wind_acceleration: Vec2::X * 8.0,
                ..Default::default()
            },
        ))
        .id();
    let included = ball(&mut app, Vec2::X * -0.75, Vec2::ZERO);
    let excluded = ball(&mut app, Vec2::X * 0.5, Vec2::ZERO);
    let aabb_only = ball(&mut app, Vec2::X + Vec2::Y, Vec2::ZERO);
    let world = app.world_mut().unwrap();
    for entity in [included, aabb_only] {
        world
            .entity_mut(entity)
            .insert(CollisionGroups2d::new(1, u32::MAX));
    }
    world
        .entity_mut(excluded)
        .insert(CollisionGroups2d::new(2, u32::MAX));
    world
        .entity_mut(included)
        .insert(MassProperties2d::mass(3.0));
    step(&mut app, 1);
    near(velocity(&app, included).linear.x, 0.08, 0.0002);
    assert_eq!(velocity(&app, excluded).linear, Vec2::ZERO);
    assert_eq!(velocity(&app, aabb_only).linear, Vec2::ZERO);
    let mut reader = MessageCursor::default();
    assert_eq!(
        area_events(&app, &mut reader),
        [PhysicsAreaEvent2d::Entered {
            area: field,
            body: included
        }]
    );
    app.world_mut()
        .unwrap()
        .entity_mut(included)
        .insert(CollisionGroups2d::new(2, u32::MAX));
    step(&mut app, 1);
    assert_eq!(
        area_events(&app, &mut reader),
        [PhysicsAreaEvent2d::Exited {
            area: field,
            body: included
        }]
    );
    near(velocity(&app, included).linear.x, 0.08, 0.0002);
}

#[test]
fn buoyancy_floats_light_bodies_and_slows_spin_while_dense_bodies_sink() {
    let mut app = app(Vec2::Y * -10.0);
    area(
        &mut app,
        PhysicsArea2d {
            buoyancy: Some(Buoyancy2d {
                linear_drag: 14.0,
                angular_drag: 4.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        Vec2::Y * -2.0,
        Vec2::splat(2.0),
    );
    let light = ball(&mut app, Vec2::X * -1.0 + Vec2::Y * -0.75, Vec2::ZERO);
    let dense = ball(&mut app, Vec2::X + Vec2::Y * -0.75, Vec2::ZERO);
    let world = app.world_mut().unwrap();
    world
        .entity_mut(light)
        .insert(MassProperties2d::density(0.5));
    world
        .entity_mut(dense)
        .insert(MassProperties2d::density(2.0));
    world.get_mut::<Velocity2d>(light).unwrap().angular = 1.0;
    step(&mut app, 450);
    near(position(&app, light).y, 0.0, 0.015);
    near(velocity(&app, light).linear.y, 0.0, 0.02);
    near(velocity(&app, light).angular, 0.0, 0.002);
    assert!(position(&app, dense).y < -2.0);
}

#[test]
fn invalid_areas_report_diagnostics_and_repair_without_poisoning_the_world() {
    let mut app = app(Vec2::ZERO);
    let settings = PhysicsArea2d {
        linear_damping: Some(f32::NAN),
        ..Default::default()
    };
    let field = area(&mut app, settings, Vec2::ZERO, Vec2::splat(3.0));
    let missing_sensor = app
        .world_mut()
        .unwrap()
        .spawn(PhysicsArea2d::default())
        .id();
    let body = ball(&mut app, Vec2::ZERO, Vec2::X);
    step(&mut app, 1);
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.body_error(field),
        Some(PhysicsError::InvalidPhysicsArea)
    );
    assert_eq!(
        physics.body_error(missing_sensor),
        Some(PhysicsError::AreaRequiresSensor)
    );
    assert_eq!(velocity(&app, body).linear, Vec2::X);
    let repaired = PhysicsArea2d {
        linear_damping: Some(10.0),
        buoyancy: Some(Buoyancy2d {
            surface_y: Some(0.1),
            ..Default::default()
        }),
        point_gravity: Some(PointGravity2d::default()),
        ..Default::default()
    };
    let bytes = repaired.encode_postcard().unwrap();
    assert_eq!(PhysicsArea2d::decode_postcard(&bytes).unwrap(), repaired);
    app.world_mut().unwrap().entity_mut(field).insert(repaired);
    step(&mut app, 1);
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(field),
        None
    );
    assert!(velocity(&app, body).linear.x < 0.95);
}

#[test]
fn overlapping_area_runs_repeat_bit_for_bit() {
    fn run() -> Vec<([u32; 2], [u32; 3], Vec<PhysicsAreaEvent2d>)> {
        let mut app = app(Vec2::NEG_Y * 10.0);
        let mut reader = MessageCursor::default();
        for (priority, mode, acceleration) in [
            (5, Mode::Combine, 1.25),
            (3, Mode::Replace, 7.0),
            (3, Mode::Replace, -6.0),
            (1, Mode::Combine, 0.75),
        ] {
            area(
                &mut app,
                PhysicsArea2d {
                    priority,
                    gravity_mode: mode,
                    gravity: Some(Vec2::Y * acceleration),
                    point_gravity: Some(PointGravity2d {
                        center_offset: Vec2::Y,
                        strength: acceleration,
                        unit_distance: 1.0,
                        ..Default::default()
                    }),
                    buoyancy: Some(Buoyancy2d {
                        surface_y: Some(0.25),
                        linear_drag: 1.0,
                        ..Default::default()
                    }),
                    wind_acceleration: Vec2::X * -2.0,
                    ..Default::default()
                },
                Vec2::ZERO,
                Vec2::splat(2.0),
            );
        }
        let body = ball(&mut app, Vec2::X * -3.0, Vec2::X * 5.0);
        (0..160)
            .map(|_| {
                step(&mut app, 1);
                (
                    position(&app, body).to_array().map(f32::to_bits),
                    velocity_bits(velocity(&app, body)),
                    area_events(&app, &mut reader),
                )
            })
            .collect()
    }
    let trajectory = run();
    assert!(trajectory.iter().any(|(_, _, events)| {
        events
            .iter()
            .any(|event| matches!(event, PhysicsAreaEvent2d::Entered { .. }))
    }));
    assert!(trajectory.iter().any(|(_, _, events)| {
        events
            .iter()
            .any(|event| matches!(event, PhysicsAreaEvent2d::Exited { .. }))
    }));
    assert_eq!(trajectory, run());
}

fn velocity_bits(velocity: Velocity2d) -> [u32; 3] {
    let Vec2 { x, y } = velocity.linear;
    [x, y, velocity.angular].map(f32::to_bits)
}

#[cfg(feature = "scene-runtime")]
#[test]
fn hydrated_one_way_tiles_enable_solver_contacts_and_keep_their_collision_layer() {
    use nara_asset::{
        AssetAppExt, AssetPlugin, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset},
    };
    use nara_core::AssetId;
    use nara_physics2d::TilemapColliders2d;
    use nara_reflect::{ComponentRegistryPlugin, PackedU16};
    use nara_scene::{ScenePlugin, components::TilemapSource};

    let tileset: AssetId = "72300000-0000-0000-0000-000000000001".parse().unwrap();
    let tiles = TileSetAsset {
        image: "72300000-0000-0000-0000-000000000002".parse().unwrap(),
        layout: TileAtlasLayout::new(Vec2::splat(16.0), 2, 1).unwrap(),
        sampler: Default::default(),
        tiles: vec![
            TileDefinition {
                one_way: true,
                collision_group: 1 << 5,
                ..Default::default()
            },
            TileDefinition {
                solid: true,
                collision_group: 1 << 5,
                ..Default::default()
            },
        ],
    };
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(tileset), tiles.encode_cooked().unwrap())
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        Physics2dPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(tileset, NpakEntryKind::TileSet)],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    load_asset_sync::<TileSetAsset>(world, tileset).unwrap();
    let map = world
        .spawn(TilemapSource {
            tileset,
            tile_size: Vec2::new(3.0, 0.25),
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: PackedU16(vec![1, 2]),
        })
        .id();
    step(&mut app, 3);
    let world = app.world();
    let children = world.get::<TilemapColliders2d>(map).unwrap().entities();
    assert_eq!(children.len(), 2);
    assert_eq!(
        children
            .iter()
            .filter(|&&entity| world.get::<OneWayCollider2d>(entity).is_some())
            .count(),
        1
    );
    assert!(children.iter().all(|&entity| {
        world
            .get::<CollisionGroups2d>(entity)
            .unwrap()
            .memberships
            .0
            == 1 << 5
    }));
    let jumper = ball(&mut app, Vec2::new(1.5, -1.0), Vec2::Y * 6.5);
    let solid = ball(&mut app, Vec2::new(4.5, -1.0), Vec2::Y * 6.5);
    step(&mut app, 50);
    assert!(position(&app, jumper).y > 0.75);
    assert!(position(&app, solid).y < 0.0);
    step(&mut app, 110);
    near(position(&app, jumper).y, 0.5, 0.008);
}
