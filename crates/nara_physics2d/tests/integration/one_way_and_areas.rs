use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::App;
use nara_core::Vec2;
use nara_ecs::{Entity, Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::{
    Ccd2d, CharacterMotor2d, CharacterMovement2d, CharacterState2d, Collider2d, CompoundBox2d,
    CompoundCollider2d, OneWayCollider2d, OneWayPassThrough2d, Physics2dPlugin, PhysicsError2d,
    PhysicsPose2d, PhysicsQueryFilter2d, PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter,
    PlatformerConfig, RigidBody2d, Teleport2d, TopDownCharacter, Velocity2d,
};
use nara_reflect::Schema;
use nara_scene::{EntityIdentity, spatial::Transform};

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
    app.world().get::<Transform>(entity).unwrap().xy()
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
            Transform::from_translation((start).extend(0.0)),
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
        Transform::from_translation((start).extend(0.0)),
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
fn replacing_a_polyline_during_passage_retires_the_old_segment() {
    let mut app = app(Vec2::ZERO);
    let platform = app
        .world_mut()
        .unwrap()
        .spawn((
            Collider2d::polyline([0.0, 1.0, 2.0, 3.0, 4.0, 5.0].map(|x| Vec2::new(x, 0.0))),
            OneWayCollider2d::default(),
        ))
        .id();
    let body = ball(&mut app, Vec2::new(4.5, -0.2), Vec2::Y);
    step(&mut app, 5);
    near(position(&app, body).y, -0.15, 1e-5);
    app.world_mut()
        .unwrap()
        .entity_mut(platform)
        .insert(Collider2d::polyline([Vec2::ZERO, Vec2::X]));
    step(&mut app, 50);
    near(position(&app, body).y, 0.35, 1e-5);
    near(velocity(&app, body).linear.y, 1.0, 1e-5);
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(platform), None);
    assert_eq!(physics.body_error(body), None);
    assert!(physics.contacts_with(body).is_empty());
}

#[test]
fn replacing_geometry_clears_natural_passages_but_keeps_explicit_drops() {
    for explicit in [false, true] {
        let mut app = app(Vec2::ZERO);
        let world = app.world_mut().unwrap();
        let platform = world
            .spawn((
                Collider2d::polyline([Vec2::NEG_X, Vec2::X]),
                OneWayCollider2d::default(),
            ))
            .id();
        let body = world.spawn_empty().id();
        step(&mut app, 1);
        let character = PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap();
        let filter = PhysicsQueryFilter2d {
            exclude: Some(body),
            ..Default::default()
        };
        let pass = OneWayPassThrough2d {
            ignored_platforms: vec![platform],
            ..Default::default()
        };
        let rise = app
            .world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .move_platformer_with_pass(
                &character,
                PhysicsPose2d::new(Vec2::NEG_Y * 0.5, 0.0),
                Vec2::Y * 0.74,
                STEP,
                filter,
                explicit.then_some(&pass),
            )
            .unwrap();
        near(rise.translation.y, 0.74, 1e-5);
        // The new segment has the same index and still overlaps the character.
        app.world_mut()
            .unwrap()
            .entity_mut(platform)
            .insert(Collider2d::polyline([Vec2::NEG_X, Vec2::X * 2.0]));
        step(&mut app, 1);
        let reverse = app
            .world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .move_platformer_with_pass(
                &character,
                PhysicsPose2d::new(Vec2::Y * 0.24, 0.0),
                Vec2::NEG_Y * 0.74,
                STEP,
                filter,
                None,
            )
            .unwrap();
        assert_eq!(reverse.grounded, !explicit, "{reverse:?}");
        near(
            reverse.translation.y,
            if explicit { -0.74 } else { 0.0 },
            1e-5,
        );
    }
}

#[test]
fn each_one_way_polyline_segment_tracks_its_own_passage() {
    let mut app = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider2d::polyline([Vec2::NEG_X * 2.0, Vec2::ZERO, Vec2::X * 2.0]),
        OneWayCollider2d::default(),
    ));
    let body = world.spawn_empty().id();
    step(&mut app, 1);
    let character = PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap();
    let filter = PhysicsQueryFilter2d {
        exclude: Some(body),
        ..Default::default()
    };
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut sweep = |x, y, dy| {
        physics
            .move_platformer_with_pass(
                &character,
                PhysicsPose2d::new(Vec2::new(x, y), 0.0),
                Vec2::Y * dy,
                STEP,
                filter,
                None,
            )
            .unwrap()
    };
    for x in [-1.0, 1.0] {
        // Reverse just inside the contact tolerance. Only the latched part is passable.
        let rise = sweep(x, -0.5, 0.74);
        near(rise.translation.y, 0.74, 1e-5);
        let reverse = sweep(x, 0.24, -0.74);
        near(reverse.translation.y, -0.74, 1e-5);
        assert!(!reverse.grounded);
        let landing = sweep(x, 0.5, -1.0);
        assert!(landing.grounded, "{landing:?}");
        near(landing.translation.y, -0.24, 0.001);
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
        .insert(RigidBody2d::KinematicPosition);
    let rider = ball(&mut app, Vec2::new(-1.0, REST_HEIGHT), Vec2::ZERO);
    let jumper = ball(&mut app, Vec2::new(1.0, -1.2), Vec2::Y * 6.5);
    let mut peak_height = -1.0_f32;
    let mut y = 0.0;
    for tick in 1..=140 {
        // Decelerate through the turn so the lift stays under the rider.
        y += ((70 - tick) as f32 * 0.0003).clamp(-0.003, 0.003);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(lift)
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
            Transform::from_xy(0.0, -0.75),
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
        Transform {
            rotation: nara_core::Quat::from_rotation_z(-FRAC_PI_2),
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
            Transform::from_xy(-1.0, 1.0),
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
fn automatic_and_full_ccd_leave_a_horizontal_side_impact_unclamped() {
    for full_ccd in [false, true] {
        let mut app = app(Vec2::ZERO);
        platform(&mut app);
        let body = ball(&mut app, Vec2::new(-4.0, 0.0), Vec2::X * 250.0);
        if full_ccd {
            app.world_mut().unwrap().entity_mut(body).insert(Ccd2d);
        }
        step(&mut app, 1);
        near(position(&app, body).x, -1.5, 0.0001);
        assert_eq!(position(&app, body).y, 0.0);
        assert_eq!(velocity(&app, body).linear, Vec2::X * 250.0);
    }
}

#[test]
fn a_compound_underside_passage_leaves_the_lower_box_solid() {
    let mut app = app(Vec2::NEG_Y * 9.81);
    let boxes = [0.0, 0.6].map(|y| CompoundBox2d {
        center: Vec2::Y * y,
        half_extents: Vec2::new(3.0, 0.1),
    });
    app.world_mut().unwrap().spawn((
        CompoundCollider2d::new(boxes).unwrap(),
        OneWayCollider2d::default(),
    ));
    let body = ball(&mut app, Vec2::Y * 0.31, Vec2::ZERO);
    step(&mut app, 30);
    for _ in 0..60 {
        step(&mut app, 1);
        near(position(&app, body).y, 0.35, 0.008);
        near(velocity(&app, body).linear.y, 0.0, 0.01);
    }
}

fn ignore_platform(app: &mut App, body: Entity, platform: Entity) {
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(OneWayPassThrough2d {
            ignored_platforms: vec![platform],
            ..Default::default()
        });
}

fn ignored(app: &App, body: Entity) -> &[Entity] {
    &app.world()
        .get::<OneWayPassThrough2d>(body)
        .unwrap()
        .ignored_platforms
}

#[test]
fn predictive_contact_does_not_consume_a_pending_ignore_request() {
    let mut app = app(Vec2::ZERO);
    let floor = platform(&mut app);
    let body = ball(&mut app, Vec2::Y * 0.380, Vec2::NEG_Y * 0.1);
    ignore_platform(&mut app, body, floor);
    step(&mut app, 4);
    assert!(position(&app, body).y > REST_HEIGHT);
    assert_eq!(ignored(&app, body), [floor]);
    step(&mut app, 20);
    near(position(&app, body).y, 0.356, 0.0001);
    assert_eq!(ignored(&app, body), [floor]);
    // Finish the crossing at a speed above Rapier's sleep threshold.
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(body)
        .unwrap()
        .linear = Vec2::NEG_Y;
    step(&mut app, 80);
    near(position(&app, body).y, -0.444, 0.0002);
    assert!(ignored(&app, body).is_empty());
}

#[test]
fn dynamic_ccd_consumes_only_executed_drop_through_crossings() {
    for full_ccd in [false, true] {
        for blocked in [false, true] {
            let mut app = app(Vec2::ZERO);
            let floor = thin_platform(&mut app);
            let body = ball(&mut app, Vec2::Y, Vec2::NEG_Y * 250.0);
            if full_ccd {
                app.world_mut().unwrap().entity_mut(body).insert(Ccd2d);
            }
            ignore_platform(&mut app, body, floor);
            if blocked {
                app.world_mut().unwrap().spawn((
                    Collider2d::Box {
                        half_extents: Vec2::new(3.0, 0.01),
                    },
                    Transform::from_xy(0.0, 0.5),
                ));
            }
            step(&mut app, 1);
            if blocked {
                assert!(position(&app, body).y > 0.7);
                assert_eq!(ignored(&app, body), [floor]);
            } else {
                near(position(&app, body).y, -1.5, 0.0001);
                assert!(ignored(&app, body).is_empty());
            }
        }
    }
}

#[test]
fn one_motor_tick_crosses_a_thin_platform_and_completes_the_request() {
    let mut app = app(Vec2::ZERO);
    let floor = thin_platform(&mut app);
    step(&mut app, 1);
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_xy(0.0, 0.65),
            CharacterMotor2d {
                velocity: Vec2::NEG_Y * 150.0,
                ..Default::default()
            },
            PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap(),
        ))
        .id();
    ignore_platform(&mut app, body, floor);
    step(&mut app, 1);
    near(position(&app, body).y, -0.85, 0.0001);
    assert!(ignored(&app, body).is_empty());
    set_motor_velocity(&mut app, body, Vec2::Y * 150.0);
    step(&mut app, 1);
    near(position(&app, body).y, 0.65, 0.0001);
    set_motor_velocity(&mut app, body, Vec2::NEG_Y * 150.0);
    step(&mut app, 1);
    near(position(&app, body).y, 0.27, 0.002);
}

fn thin_platform(app: &mut App) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(3.0, 0.01),
            },
            OneWayCollider2d::default(),
        ))
        .id()
}

fn set_motor_velocity(app: &mut App, body: Entity, velocity: Vec2) {
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterMotor2d>(body)
        .unwrap()
        .velocity = velocity;
}

#[test]
fn retiring_a_platform_clears_active_solver_and_character_requests_only() {
    for despawn in [false, true] {
        let mut app = app(Vec2::ZERO);
        let floor = platform(&mut app);
        let dynamic = ball(&mut app, Vec2::new(-1.0, 0.36), Vec2::NEG_Y);
        let pending = ball(&mut app, Vec2::new(5.0, 0.6), Vec2::ZERO);
        let character = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_xy(1.0, 0.4),
                CharacterMotor2d {
                    velocity: Vec2::NEG_Y * 5.0,
                    ..Default::default()
                },
                PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap(),
            ))
            .id();
        for body in [dynamic, pending, character] {
            ignore_platform(&mut app, body, floor);
        }
        step(&mut app, 2);
        assert!(
            position(&app, dynamic).y < REST_HEIGHT && position(&app, character).y < REST_HEIGHT
        );
        for body in [dynamic, pending, character] {
            assert_eq!(ignored(&app, body), [floor]);
        }
        let world = app.world_mut().unwrap();
        if despawn {
            assert!(world.despawn(floor));
        } else {
            world.entity_mut(floor).remove::<Collider2d>();
        }
        step(&mut app, 1);
        assert!(ignored(&app, dynamic).is_empty());
        assert!(ignored(&app, character).is_empty());
        assert_eq!(ignored(&app, pending), [floor]);
    }
}

#[test]
fn slow_side_entry_keeps_passing_when_the_manifold_turns_upward() {
    let mut app = app(Vec2::ZERO);
    app.world_mut().unwrap().spawn((
        PLATFORM,
        OneWayCollider2d::default(),
        Transform::from_xy(3.0, -0.125),
    ));
    let body = ball(&mut app, Vec2::new(-0.32, 0.05), Vec2::X);
    for _ in 0..120 {
        step(&mut app, 1);
        near(position(&app, body).y, 0.05, 0.0001);
        assert_eq!(velocity(&app, body).linear, Vec2::X);
    }
    assert!(position(&app, body).x > 0.8);
}

#[test]
fn supporting_contact_respects_both_sides_of_the_surface_tolerance() {
    let mut app = app(Vec2::NEG_Y * 9.81);
    platform(&mut app);
    let within = ball(&mut app, Vec2::new(-1.0, 0.125 - 0.019), Vec2::ZERO);
    let beyond = ball(&mut app, Vec2::new(1.0, 0.125 - 0.021), Vec2::ZERO);
    step(&mut app, 80);
    near(position(&app, within).y, REST_HEIGHT, 0.008);
    assert!(position(&app, beyond).y < -0.5);
}

#[test]
fn rotating_platform_keeps_its_rider_supported_as_the_angle_changes() {
    let mut app = app(Vec2::NEG_Y * 9.81);
    let floor = platform(&mut app);
    app.world_mut()
        .unwrap()
        .entity_mut(floor)
        .insert(RigidBody2d::KinematicPosition);
    let rider = ball(&mut app, Vec2::Y * REST_HEIGHT, Vec2::ZERO);
    step(&mut app, 15);
    let control = ball(&mut app, Vec2::new(5.0, REST_HEIGHT), Vec2::NEG_Y * 0.02);
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(floor).unwrap().rotation = nara_core::Quat::from_rotation_z(0.25);
    world.get_mut::<Velocity2d>(rider).unwrap().linear.y = -0.02;
    step(&mut app, 1);
    let supported = velocity(&app, rider).linear.y;
    let free_fall = velocity(&app, control).linear.y;
    assert!(supported > free_fall + 0.02, "{supported} vs {free_fall}");
    assert!(position(&app, rider).y >= REST_HEIGHT - 0.004);
}

#[test]
fn autostep_forward_respects_a_rotated_one_way_wall() {
    let mut app = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(5.0, 0.5),
        },
        Transform::from_xy(0.0, -0.5),
    ));
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(1.5, 0.075),
        },
        Transform::from_xy(1.5, 0.075),
    ));
    let character = PlatformerCharacter::new(
        Collider2d::Box {
            half_extents: Vec2::new(0.2, 0.25),
        },
        PlatformerConfig {
            autostep: Some(PlatformerAutostep {
                max_height: 0.25,
                min_width: 0.35,
                include_dynamic_bodies: false,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let origin = PhysicsPose2d::new(Vec2::new(-1.0, 0.26), 0.0);
    let sweep = |app: &App| {
        app.world()
            .resource::<PhysicsWorld2d>()
            .move_platformer(
                &character,
                origin,
                Vec2::X * 2.0,
                STEP,
                PhysicsQueryFilter2d::default(),
            )
            .unwrap()
    };
    step(&mut app, 1);
    assert!(sweep(&app).translation.x > 1.8);
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(0.4, 0.01),
        },
        Transform {
            rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
            ..Transform::from_xy(0.21, 0.6)
        },
        OneWayCollider2d::default(),
    ));
    step(&mut app, 1);
    let blocked = sweep(&app);
    assert!(
        blocked.translation.x < 0.99 && blocked.translation.y < 0.14,
        "{blocked:?}"
    );
}

#[test]
fn distant_one_way_geometry_preserves_top_down_solid_obstacle_resolution() {
    fn movements(distant: bool) -> [nara_physics2d::CharacterMovement; 2] {
        let mut app = app(Vec2::ZERO);
        let obstacle = app
            .world_mut()
            .unwrap()
            .spawn((
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
                RigidBody2d::KinematicPosition,
            ))
            .id();
        if distant {
            app.world_mut().unwrap().spawn((
                PLATFORM,
                OneWayCollider2d::default(),
                Transform::from_xy(80.0, 80.0),
            ));
        }
        step(&mut app, 1);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(obstacle)
            .unwrap()
            .translation
            .x = 0.15;
        step(&mut app, 1);
        let character = TopDownCharacter::new(BALL, 0.01).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        [Vec2::ZERO, Vec2::new(-0.5, -0.4)].map(|displacement| {
            physics
                .move_top_down_character(
                    &character,
                    PhysicsPose2d::new(Vec2::new(0.85, 0.1), 0.0),
                    displacement,
                    STEP,
                    None,
                )
                .unwrap()
        })
    }
    let ordinary = movements(false);
    assert!(ordinary[0].translation.x > 0.04);
    assert!(ordinary[1].collision_count > 0);
    assert_eq!(movements(true), ordinary);
}

#[test]
fn excluded_platform_crossings_do_not_consume_drop_through() {
    manual_drop_through(true);
}

#[test]
fn manual_sweeps_complete_drop_through_for_both_controllers() {
    manual_drop_through(false);
}

fn manual_drop_through(exclude_floor: bool) {
    for top_down in [false, true] {
        let mut app = app(Vec2::ZERO);
        let floor = thin_platform(&mut app);
        let body = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::KinematicPosition,
                Transform::from_xy(0.0, 0.65),
            ))
            .id();
        ignore_platform(&mut app, body, floor);
        step(&mut app, 1);
        let platformer = PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap();
        let top_down_character = TopDownCharacter::new(BALL, 0.01).unwrap();
        let sweep = |app: &mut App, displacement| {
            let pose = PhysicsPose2d::new(position(app, body), 0.0);
            let pass = app
                .world()
                .get::<OneWayPassThrough2d>(body)
                .unwrap()
                .clone();
            let filter = PhysicsQueryFilter2d {
                exclude: Some(body),
                exclude_entities: [exclude_floor.then_some(floor), None, None, None],
                ..Default::default()
            };
            let world = app.world_mut().unwrap();
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let translation = if top_down {
                physics
                    .move_top_down_character_with_pass(
                        &top_down_character,
                        pose,
                        displacement,
                        STEP,
                        filter,
                        Some(&pass),
                    )
                    .unwrap()
                    .translation
            } else {
                physics
                    .move_platformer_with_pass(
                        &platformer,
                        pose,
                        displacement,
                        STEP,
                        filter,
                        Some(&pass),
                    )
                    .unwrap()
                    .translation
            };
            world.get_mut::<Transform>(body).unwrap().translation += translation.extend(0.0);
            step(app, 1);
        };
        sweep(&mut app, Vec2::NEG_Y * 1.5);
        near(position(&app, body).y, -0.85, 0.0001);
        if exclude_floor {
            assert_eq!(ignored(&app, body), &[floor]);
            continue;
        }
        assert!(ignored(&app, body).is_empty());
        sweep(&mut app, Vec2::Y * 1.5);
        sweep(&mut app, Vec2::NEG_Y * 1.5);
        near(position(&app, body).y, 0.27, 0.002);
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
        Some(PhysicsError2d::InvalidOneWayCollider)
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
            Transform::from_translation((center).extend(0.0)),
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
fn priority_resolves_each_property_and_breaks_ties_by_entity_order() {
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
    let mut tied = [
        area(&mut app, middle, Vec2::ZERO, Vec2::splat(3.0)),
        area(&mut app, middle, Vec2::ZERO, Vec2::splat(3.0)),
    ];
    tied.sort_unstable();
    let [replace, tie] = tied;
    assert_eq!(replace.generation(), tie.generation());
    app.world_mut()
        .unwrap()
        .entity_mut(tie)
        .insert(PhysicsArea2d {
            gravity_mode: Mode::Replace,
            gravity: Some(Vec2::Y * 100.0),
            ..middle
        });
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
fn equal_priority_prefers_entity_order_when_an_earlier_index_is_reused() {
    let mut app = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    let mut slots = [world.spawn_empty().id(), world.spawn_empty().id()];
    slots.sort_unstable_by_key(|entity| entity.index_u32());
    let [reusable, earlier] = slots;
    let reused = world.despawn_no_free(reusable).unwrap();
    world.spawn_empty_at(reused).unwrap();
    for (entity, gravity) in [(earlier, 2.0), (reused, 5.0)] {
        world.entity_mut(entity).insert((
            PhysicsArea2d {
                gravity_mode: Mode::ReplaceAndStop,
                gravity: Some(Vec2::Y * gravity),
                ..Default::default()
            },
            Sensor2d,
            Collider2d::Box {
                half_extents: Vec2::splat(3.0),
            },
        ));
    }
    assert_eq!(reused.index_u32(), reusable.index_u32());
    assert!(reused.index_u32() < earlier.index_u32());
    assert_ne!(reused.generation(), earlier.generation());
    assert!(earlier < reused);
    let body = ball(&mut app, Vec2::ZERO, Vec2::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.y, 0.02, 0.0002);
}

#[test]
fn area_priority_and_equal_distance_queries_follow_live_uuids() {
    let [low_id, high_id, replacement] = [
        "0193a100-1111-7000-8000-000000000001",
        "0193a100-1111-7000-8000-000000000002",
        "0193a100-1111-7000-8000-000000000003",
    ]
    .map(|id| EntityIdentity(id.parse().unwrap()));
    for (reverse, extra) in [(false, false), (true, false), (true, true)] {
        let mut app = app(Vec2::ZERO);
        let center = Vec2::X * 5.0;
        let mut spawn = [(low_id, 2.0), (high_id, 5.0)];
        if reverse {
            spawn.reverse();
        }
        let mut fields = spawn.map(|(id, gravity)| {
            let field = area(
                &mut app,
                PhysicsArea2d {
                    gravity_mode: Mode::ReplaceAndStop,
                    gravity: Some(Vec2::Y * gravity),
                    ..Default::default()
                },
                center,
                Vec2::ONE,
            );
            app.world_mut().unwrap().entity_mut(field).insert(id);
            if extra {
                area(
                    &mut app,
                    PhysicsArea2d::default(),
                    Vec2::Y * 100.0,
                    Vec2::ONE,
                );
            }
            (id.0, field)
        });
        fields.sort_unstable_by_key(|&(id, _)| id);
        let [(_, low), (_, high)] = fields;
        let body = ball(&mut app, center, Vec2::ZERO);
        let filter = PhysicsQueryFilter2d {
            include_sensors: true,
            exclude: Some(body),
            ..Default::default()
        };
        let check = |app: &mut App, winner, other, gravity| {
            *app.world_mut()
                .unwrap()
                .get_mut::<Velocity2d>(body)
                .unwrap() = Velocity2d::default();
            step(app, 1);
            near(
                velocity(app, body).linear.y,
                gravity * STEP.as_secs_f32(),
                0.0002,
            );
            let physics = app.world().resource::<PhysicsWorld2d>();
            let hits = physics
                .cast_ray_all(Vec2::ZERO, Vec2::X, 4.0, filter)
                .unwrap();
            assert_eq!(
                hits.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
                [winner, other]
            );
            assert_eq!(
                physics.cast_ray(Vec2::ZERO, Vec2::X, 4.0, filter).unwrap(),
                Some(hits[0])
            );
            assert_eq!(
                physics
                    .project_point(Vec2::ZERO, true, filter)
                    .unwrap()
                    .unwrap()
                    .entity,
                winner
            );
            assert_eq!(
                physics
                    .cast_shape(BALL, PhysicsPose2d::IDENTITY, Vec2::X * 10.0, filter)
                    .unwrap()
                    .unwrap()
                    .entity,
                winner
            );
        };
        check(&mut app, low, high, 2.0);
        app.world_mut().unwrap().entity_mut(low).insert(replacement);
        check(&mut app, high, low, 5.0);
        app.world_mut()
            .unwrap()
            .entity_mut(high)
            .remove::<EntityIdentity>();
        check(&mut app, low, high, 2.0);
    }
}

#[test]
fn rotated_finite_maximum_point_gravity_offset_keeps_its_direction() {
    let mut app = app(Vec2::ZERO);
    let field = area(
        &mut app,
        PhysicsArea2d {
            gravity_mode: Mode::Replace,
            point_gravity: Some(PointGravity2d {
                center_offset: (Vec2::X + Vec2::Y) * f32::MAX,
                strength: 5.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        Vec2::ZERO,
        Vec2::splat(3.0),
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(field)
        .unwrap()
        .rotation = nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
    let body = ball(&mut app, Vec2::ZERO, Vec2::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, 0.0, 0.00001);
    near(velocity(&app, body).linear.y, 0.05, 0.00001);
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(body),
        None
    );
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
                world.get_mut::<Transform>(body).unwrap().translation = (Vec2::X * 12.0).extend(0.0)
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
    let auto_sensor = app
        .world_mut()
        .unwrap()
        .spawn((PhysicsArea2d::default(), Collider2d::circle(2.0)))
        .id();
    assert!(app.world().get::<Sensor2d>(auto_sensor).is_some());
    let missing_sensor = app
        .world_mut()
        .unwrap()
        .spawn((
            PhysicsArea2d::default(),
            Collider2d::circle(2.0),
            Transform::from_xy(10.0, 0.0),
        ))
        .remove::<Sensor2d>()
        .id();
    let body = ball(&mut app, Vec2::ZERO, Vec2::X);
    step(&mut app, 1);
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.body_error(field),
        Some(PhysicsError2d::InvalidPhysicsArea)
    );
    assert_eq!(physics.body_error(auto_sensor), None);
    assert_eq!(
        physics.body_error(missing_sensor),
        Some(PhysicsError2d::AreaRequiresSensor)
    );
    assert!(
        physics
            .colliders()
            .any(|collider| collider.entity == auto_sensor && collider.sensor)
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

#[test]
fn live_tile_grid_merges_cells_and_reclaims_generated_colliders_on_edit() {
    use nara_physics2d::{TileCollision2d, TilemapColliderGrid2d, TilemapColliders2d};

    let mut app = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    let ground = TileCollision2d::SOLID.with_memberships(1 << 5);
    let ledge = TileCollision2d::ONE_WAY;
    let map = world
        .spawn(TilemapColliderGrid2d::new(
            Vec2::new(4.0, 2.0),
            [
                (-2, -1, ground),
                (-1, -1, ground),
                (0, 0, ledge),
                (1, 0, ledge),
                (0, 1, ledge),
            ],
        ))
        .id();
    step(&mut app, 1);
    let world = app.world();
    let original = world
        .get::<TilemapColliders2d>(map)
        .unwrap()
        .entities()
        .to_vec();
    assert_eq!(original.len(), 3);
    let physics = world.resource::<PhysicsWorld2d>();
    let compound_boxes: Vec<_> = physics
        .compound_colliders()
        .map(|collider| {
            assert_eq!(collider.boxes().len(), 1);
            collider.boxes()[0].half_extents
        })
        .collect();
    assert_eq!(
        compound_boxes
            .iter()
            .filter(|&&half| half == Vec2::new(4.0, 1.0))
            .count(),
        2
    );
    assert!(compound_boxes.contains(&Vec2::new(2.0, 1.0)));
    assert_eq!(
        original
            .iter()
            .filter(|&&entity| world.get::<OneWayCollider2d>(entity).is_some())
            .count(),
        2
    );
    assert_eq!(
        world
            .get::<CollisionGroups2d>(original[0])
            .unwrap()
            .memberships
            .0,
        1 << 5
    );

    app.world_mut()
        .unwrap()
        .entity_mut(map)
        .insert(TilemapColliderGrid2d::new(Vec2::ONE, [(1, 1, ledge)]));
    step(&mut app, 1);
    let world = app.world();
    assert!(
        original
            .into_iter()
            .all(|child| world.get_entity(child).is_err())
    );
    assert_eq!(
        world
            .get::<TilemapColliders2d>(map)
            .unwrap()
            .entities()
            .len(),
        1
    );
    assert_eq!(
        world
            .resource::<PhysicsWorld2d>()
            .compound_colliders()
            .count(),
        1
    );

    app.world_mut()
        .unwrap()
        .entity_mut(map)
        .remove::<TilemapColliderGrid2d>();
    step(&mut app, 1);
    assert!(app.world().get::<TilemapColliders2d>(map).is_none());
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .compound_colliders()
            .count(),
        0
    );
}

#[cfg(feature = "scene-runtime")]
#[derive(nara_ecs::Component)]
struct SuspendedTilemap;

#[cfg(feature = "scene-runtime")]
fn tilemap_app() -> (App, Entity) {
    use nara_asset::{
        AssetAppExt, AssetPlugin, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset},
    };
    use nara_core::AssetId;
    use nara_reflect::{ComponentRegistryPlugin, PackedU16};
    use nara_scene::{ScenePlugin, components::TilemapSource};

    let tileset: AssetId = "72300000-0000-0000-0000-000000000001".parse().unwrap();
    let tiles = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: "72300000-0000-0000-0000-000000000002".parse().unwrap(),
        maps: Default::default(),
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
        terrains: [
            ("water", TileDefinition::default()),
            (
                "stone",
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
            ),
            (
                "ledge",
                TileDefinition {
                    one_way: true,
                    collision_group: 64,
                    ..Default::default()
                },
            ),
        ]
        .map(|(name, collision)| nara_asset::tilemap::TileTerrain {
            name: name.into(),
            default_tile: nara_asset::tilemap::TileIndex(0),
            group_mask: nara_asset::tilemap::TerrainGroupMask(8),
            collision,
        })
        .to_vec(),
        rules: Vec::new(),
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
    world.register_disabling_component::<SuspendedTilemap>();
    load_asset_sync::<TileSetAsset>(world, tileset).unwrap();
    let map = world
        .spawn(TilemapSource {
            projection: Default::default(),
            tileset: nara_asset::AssetProductRef::primary(tileset),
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
    (app, map)
}

#[cfg(feature = "scene-runtime")]
#[test]
fn hydrated_one_way_tiles_enable_solver_contacts_and_keep_their_collision_layer() {
    use nara_physics2d::TilemapColliders2d;

    let (mut app, map) = tilemap_app();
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

#[cfg(feature = "scene-runtime")]
#[test]
fn disabled_live_grid_retires_previously_cooked_colliders() {
    use nara_ecs::Disabled;
    use nara_physics2d::{TileCollision2d, TilemapColliderGrid2d, TilemapColliders2d};

    for custom in [false, true] {
        let (mut app, map) = tilemap_app();
        let original = app
            .world()
            .get::<TilemapColliders2d>(map)
            .unwrap()
            .entities()
            .to_vec();
        let mut map_entity = app.world_mut().unwrap().entity_mut(map);
        map_entity.insert(TilemapColliderGrid2d::new(
            Vec2::ONE,
            [(0, 0, TileCollision2d::SOLID)],
        ));
        if custom {
            map_entity.insert(SuspendedTilemap);
        } else {
            map_entity.insert(Disabled);
        }
        step(&mut app, 1);
        let world = app.world();
        assert!(world.get::<TilemapColliders2d>(map).is_none());
        assert!(
            original
                .iter()
                .all(|&entity| world.get_entity(entity).is_err())
        );
        assert_eq!(
            world
                .resource::<PhysicsWorld2d>()
                .compound_colliders()
                .count(),
            0
        );

        app.world_mut()
            .unwrap()
            .entity_mut(map)
            .remove::<(Disabled, SuspendedTilemap)>();
        step(&mut app, 1);
        assert_eq!(
            app.world()
                .get::<TilemapColliders2d>(map)
                .unwrap()
                .entities()
                .len(),
            1
        );
    }
}

#[cfg(feature = "scene-runtime")]
#[test]
fn externally_discarded_tilemap_colliders_are_reclaimed_before_rebuild() {
    use nara_physics2d::TilemapColliders2d;
    use nara_scene::components::TilemapSource;

    for replace in [false, true] {
        let (mut app, map) = tilemap_app();
        let original = app
            .world()
            .get::<TilemapColliders2d>(map)
            .unwrap()
            .entities()
            .to_vec();
        assert_eq!(original.len(), 2);
        if replace {
            let source = app.world().get::<TilemapSource>(map).unwrap().clone();
            let donor = app.world_mut().unwrap().spawn(source).id();
            step(&mut app, 2);
            let world = app.world_mut().unwrap();
            let replacement = world
                .entity_mut(donor)
                .take::<TilemapColliders2d>()
                .unwrap();
            world.entity_mut(map).insert(replacement);
            world.entity_mut(donor).despawn();
        } else {
            app.world_mut()
                .unwrap()
                .entity_mut(map)
                .remove::<TilemapColliders2d>();
        }
        step(&mut app, 1);

        let world = app.world();
        assert!(
            original
                .iter()
                .all(|&child| world.get_entity(child).is_err())
        );
        let current = world.get::<TilemapColliders2d>(map).unwrap().entities();
        assert_eq!(current.len(), original.len());
        let physics = world.resource::<PhysicsWorld2d>();
        let committed: Vec<_> = physics
            .compound_colliders()
            .map(|shape| shape.entity)
            .collect();
        assert_eq!(committed.len(), current.len());
        assert!(current.iter().all(|child| committed.contains(child)));
    }
}

#[cfg(feature = "scene-runtime")]
#[test]
fn dynamic_wall_opens_on_fixed_step_and_keeps_the_other_chunk() {
    use nara_asset::tilemap::{TileDefinition, TileRect, TilemapMutationLog};
    use nara_physics2d::TilemapColliders2d;
    let (mut app, map) = tilemap_app();
    let log = TilemapMutationLog::new(Vec2::ONE);
    for y in 0..64 {
        log.record(
            (32, y),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
    }
    app.world_mut().unwrap().entity_mut(map).insert(log.clone());
    let blocked = |app: &App| {
        app.world()
            .resource::<PhysicsWorld2d>()
            .cast_ray(Vec2::new(29.5, 32.5), Vec2::X, 6., Default::default())
            .unwrap()
            .is_some()
    };
    step(&mut app, 1);
    assert!(blocked(&app));
    let first = app
        .world()
        .get::<TilemapColliders2d>(map)
        .unwrap()
        .entities()[0];
    log.record((32, 32), TileDefinition::default());
    step(&mut app, 1);
    assert!(!blocked(&app));
    assert_eq!(
        app.world()
            .get::<TilemapColliders2d>(map)
            .unwrap()
            .entities()[0],
        first
    );
    let r = log.revisions();
    assert_eq!(r.physics_rev, r.edit_revision);
    assert_eq!(r.physics.last_dirty_bounds, Some(TileRect::cell(32, 32)));
    assert_eq!(r.physics.last_scanned_cells, 31);
}

#[cfg(feature = "scene-runtime")]
#[test]
fn code_first_tilemap_log_collides_without_asset_storage() {
    use nara_asset::{
        Assets,
        tilemap::{TileDefinition, TileSetAsset, TilemapMutationLog},
    };
    let mut app = app(Vec2::ZERO);
    assert!(!app.world().contains_resource::<Assets<TileSetAsset>>());
    // The physics side of Tilemap::into_synced_bundle reads only the log and transform.
    let log = TilemapMutationLog::new(Vec2::ONE);
    log.record(
        (2, 0),
        TileDefinition {
            solid: true,
            ..Default::default()
        },
    );
    app.world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, log.clone()));
    for solid in [true, false] {
        if !solid {
            log.record((2, 0), TileDefinition::default());
        }
        step(&mut app, 1);
        let hit = app
            .world()
            .resource::<PhysicsWorld2d>()
            .cast_ray(Vec2::new(0., 0.5), Vec2::X, 4., Default::default())
            .unwrap();
        assert_eq!(hit.is_some(), solid);
        assert_eq!(log.revisions().physics_rev, log.revisions().edit_revision);
    }
}

#[cfg(feature = "scene-runtime")]
#[test]
fn tilemap_fixed_intent_overrides_both_empty_and_solid_visual_ids_before_hydration() {
    use nara_asset::tilemap::TileTerrainId;
    use nara_physics2d::TilemapColliders2d;
    use nara_scene::components::{TilemapSource, TilemapTerrainIntent};
    let (mut app, map) = tilemap_app();
    let world = app.world_mut().unwrap();
    world.get_mut::<TilemapSource>(map).unwrap().cells.0[0] = 0;
    world
        .entity_mut(map)
        .insert(TilemapTerrainIntent::from_terrains(
            0,
            &[Some(TileTerrainId(1)), Some(TileTerrainId(0))],
        ));
    for (id, group) in [(1, 8), (2, 64)] {
        app.world_mut()
            .unwrap()
            .get_mut::<TilemapTerrainIntent>(map)
            .unwrap()
            .set_terrain(0, Some(TileTerrainId(id)));
        step(&mut app, 1);
        let world = app.world();
        let children = world.get::<TilemapColliders2d>(map).unwrap().entities();
        assert_eq!(children.len(), 1);
        let child = children[0];
        assert_eq!(world.get::<OneWayCollider2d>(child).is_some(), id == 2);
        assert_eq!(
            world.get::<CollisionGroups2d>(child).unwrap().memberships.0,
            group
        );
        assert_eq!(
            world.get::<CompoundCollider2d>(child).unwrap().boxes()[0].center,
            Vec2::new(1.5, 0.125)
        );
    }
    let original = app
        .world()
        .get::<TilemapColliders2d>(map)
        .unwrap()
        .entities()[0];
    let checkpoint = nara_physics2d::TilemapColliderCheckpoint2d::capture(app.world());
    app.world_mut()
        .unwrap()
        .get_mut::<TilemapTerrainIntent>(map)
        .unwrap()
        .seed = 900;
    step(&mut app, 1);
    assert_eq!(
        app.world()
            .get::<TilemapColliders2d>(map)
            .unwrap()
            .entities(),
        [original]
    );
    app.world_mut()
        .unwrap()
        .entity_mut(map)
        .remove::<TilemapTerrainIntent>();
    step(&mut app, 1);
    let world = app.world();
    let child = world.get::<TilemapColliders2d>(map).unwrap().entities()[0];
    assert_eq!(
        world.get::<CompoundCollider2d>(child).unwrap().boxes()[0].center,
        Vec2::new(4.5, 0.125)
    );
    checkpoint.restore(app.world_mut().unwrap()).unwrap();
    for _ in 0..2 {
        step(&mut app, 1);
        let world = app.world();
        assert_eq!(
            world.get::<TilemapColliders2d>(map).unwrap().entities(),
            [original]
        );
        assert!(world.get::<OneWayCollider2d>(original).is_some());
        assert_eq!(
            world
                .get::<TilemapTerrainIntent>(map)
                .unwrap()
                .terrain_at(0),
            Some(TileTerrainId(2))
        );
    }
}

#[cfg(feature = "scene-runtime")]
#[test]
fn tileset_slot_changes_replace_native_colliders_on_the_next_fixed_step() {
    use nara_asset::{
        AssetServer, AssetStore, Assets,
        tilemap::{HydratedSource, TileDefinition, TileSetAsset, TilemapMutationLog},
    };
    use nara_ecs::{DetectChanges, bevy_ecs::system::SystemState};
    use nara_physics2d::TilemapColliders2d;
    use nara_scene::components::TilemapSource;

    for hydrated in [false, true] {
        let (mut app, entity) = tilemap_app();
        let source = app
            .world()
            .entity(entity)
            .get_ref::<TilemapSource>()
            .unwrap();
        let handle = app
            .world()
            .resource::<AssetServer>()
            .get_product_handle::<TileSetAsset>(source.tileset)
            .unwrap();
        let tick = source.last_changed();
        let log = TilemapMutationLog::new(source.tile_size);
        let mut store = SystemState::<AssetStore<TileSetAsset>>::new(app.world_mut().unwrap());
        for (solid, one_way) in [
            (true, false),
            (true, true),
            (false, false),
            (false, true),
            (true, false),
        ] {
            let world = app.world_mut().unwrap();
            let tile = TileDefinition {
                solid,
                one_way,
                ..Default::default()
            };
            // Publish the changed slot so TaskUpdate cannot reload the original
            // cooked product over an unversioned edit before the fixed tick.
            store
                .get_mut(world)
                .unwrap()
                .get_mut(handle)
                .unwrap()
                .unwrap()
                .tiles
                .copy_from_slice(&[tile, TileDefinition::default()]);
            let revision = world
                .resource::<Assets<TileSetAsset>>()
                .slot_revision(handle);
            if hydrated {
                // The renderer publishes this shared log and source stamp together.
                log.record((0, 0), tile);
                world.entity_mut(entity).insert(
                    log.clone()
                        .with_source(HydratedSource(tick, handle, revision)),
                );
            }
            step(&mut app, 1);
            let world = app.world();
            assert_eq!(
                world
                    .resource::<Assets<TileSetAsset>>()
                    .slot_revision(handle),
                revision
            );
            let children = world.get::<TilemapColliders2d>(entity).unwrap().entities();
            assert_eq!(children.len(), usize::from(solid || one_way));
            if let Some(&id) = children.first() {
                assert_eq!(world.get::<OneWayCollider2d>(id).is_some(), one_way);
            }
            let hit = |x| {
                world
                    .resource::<PhysicsWorld2d>()
                    .cast_ray(Vec2::new(x, 1.), Vec2::NEG_Y, 2., Default::default())
                    .unwrap()
                    .is_some()
            };
            assert_eq!(hit(1.5), solid || one_way);
            assert!(!hit(4.5));
            if hydrated {
                assert_eq!(
                    log.revisions().physics_rev,
                    log.revisions().logical_revision
                );
            }
        }
    }
}

#[test]
fn supported_body_sleeps_under_constant_area_force_until_it_changes() {
    use nara_physics2d::PhysicsBackend;
    let backends: &[PhysicsBackend] = &[
        #[cfg(feature = "rapier")]
        PhysicsBackend::Rapier,
        #[cfg(feature = "baryx")]
        PhysicsBackend::Baryx,
    ];
    for &backend in backends {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::with_backend(backend))
            .unwrap();
        app.world_mut()
            .unwrap()
            .spawn((RigidBody2d::Static, PLATFORM, Transform::IDENTITY));
        let field = area(
            &mut app,
            PhysicsArea2d {
                wind_acceleration: Vec2::NEG_Y * 2.,
                ..Default::default()
            },
            Vec2::ZERO,
            Vec2::splat(3.),
        );
        let body = ball(&mut app, Vec2::Y * REST_HEIGHT, Vec2::ZERO);
        let asleep = |app: &App| {
            app.world()
                .resource::<PhysicsWorld2d>()
                .committed_bodies()
                .into_iter()
                .find(|s| s.entity == body)
                .unwrap()
                .sleeping
        };
        step(&mut app, 300);
        for _ in 0..30 {
            assert!(asleep(&app), "{backend:?} must stay asleep");
            step(&mut app, 1);
        }
        app.world_mut()
            .unwrap()
            .get_mut::<PhysicsArea2d>(field)
            .unwrap()
            .wind_acceleration = Vec2::Y * 30.;
        step(&mut app, 1);
        assert!(!asleep(&app), "{backend:?} must wake when wind changes");
        assert!(velocity(&app, body).linear.y > 0.);
    }
}
