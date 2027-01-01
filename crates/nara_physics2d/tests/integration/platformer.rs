use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_6, PI},
    hint::black_box,
    time::{Duration, Instant},
};

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_physics2d::{
    Collider2d, CollisionGroups2d, CompoundBox2d, CompoundCollider2d, GridRect, JumpTimers,
    OneWayCollider2d, Physics2dPlugin, PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter, PlatformerConfig, PlatformerMovement,
    RigidBody2d, merge_solid_grid_rects,
};
use nara_scene::spatial::{ChildOf, Transform};

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const CIRCLE: Collider2d = Collider2d::Circle { radius: 0.25 };
const ONE_WAY: u32 = 1 << 5;

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app
}

fn move_at(
    app: &App,
    character: &PlatformerCharacter,
    position: Vec2,
    displacement: Vec2,
) -> PlatformerMovement {
    app.world()
        .resource::<PhysicsWorld2d>()
        .move_platformer(
            character,
            PhysicsPose2d::new(position, 0.0),
            displacement,
            STEP,
            PhysicsQueryFilter2d::default(),
        )
        .unwrap()
}

#[test]
fn ground_prediction_scales_with_pixels_per_meter() {
    for scale in [1.0, 100.0] {
        let mut app = physics_app();
        let world = app.world_mut().unwrap();
        world.insert_resource(
            nara_physics2d::Physics2dConfig::with_pixels_per_meter(scale).unwrap(),
        );
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::new(2.0, 0.5) * scale,
            },
            Transform::from_xy(0.0, -0.5 * scale),
        ));
        app.step_fixed(STEP).unwrap();
        let character = PlatformerCharacter::new(
            Collider2d::Circle {
                radius: 0.25 * scale,
            },
            PlatformerConfig::for_pixels_per_meter(scale),
        )
        .unwrap();
        for (distance, expected) in [(0.04, true), (0.08, false)] {
            let result = move_at(
                &app,
                &character,
                Vec2::Y * (0.25 + distance) * scale,
                Vec2::ZERO,
            );
            assert_eq!(
                result.grounded, expected,
                "{scale} units per meter at {distance} m"
            );
        }
    }
}

#[test]
fn grid_merging_keeps_contiguous_runs_and_preserves_holes() {
    let rows = [b"####..", b"####.#", b"##...#", b"..#..."];
    let mut cells = Vec::new();
    let merged = merge_solid_grid_rects(6, 4, |x, y| {
        cells.push((x, y));
        rows[y as usize][x as usize] == b'#'
    });
    let row_major: Vec<_> = (0..4).flat_map(|y| (0..6).map(move |x| (x, y))).collect();
    assert_eq!(cells, row_major);
    assert_eq!(
        merged,
        [
            GridRect {
                x: 0,
                y: 0,
                width: 4,
                height: 2
            },
            GridRect {
                x: 5,
                y: 1,
                width: 1,
                height: 2
            },
            GridRect {
                x: 0,
                y: 2,
                width: 2,
                height: 1
            },
            GridRect {
                x: 2,
                y: 3,
                width: 1,
                height: 1
            },
        ]
    );
    assert!(merge_solid_grid_rects(0, 8, |_, _| unreachable!()).is_empty());
}

#[test]
#[ignore = "run explicitly with --release to measure tilemap collider generation"]
fn benchmark_greedy_collision_rectangles_for_sixty_four_chunks() {
    const SIDE: u32 = 32;
    const CHUNKS: u32 = 64;
    const MAPS: u32 = 200;
    let is_solid = |x, y| x == 0 || x == SIDE - 1 || y == 0 || y >= SIDE - 3;
    let solid = (0..SIDE)
        .flat_map(|y| (0..SIDE).map(move |x| (x, y)))
        .filter(|&(x, y)| is_solid(x, y))
        .count();
    let start = Instant::now();
    for _ in 0..MAPS {
        for _ in 0..CHUNKS {
            let rectangles = black_box(merge_solid_grid_rects(black_box(SIDE), SIDE, is_solid));
            assert_eq!(rectangles.len(), 4);
        }
    }
    let per_map = start.elapsed() / MAPS;
    println!(
        "grid_merge_64_chunks: {:.1} µs per map, {} solid tiles -> {} rectangles",
        per_map.as_secs_f64() * 1.0e6,
        solid * CHUNKS as usize,
        4 * CHUNKS,
    );
    assert!(per_map < Duration::from_millis(5));
}

#[test]
fn compound_geometry_uses_parent_pose_and_updates_the_committed_world() {
    let mut app = physics_app();
    let parent = app
        .world_mut()
        .unwrap()
        .spawn(Transform {
            rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
            ..Transform::from_xy(3.0, 0.0)
        })
        .id();
    let boxes = [
        CompoundBox2d {
            center: Vec2::X * 2.0,
            half_extents: Vec2::splat(0.5),
        },
        CompoundBox2d {
            center: Vec2::NEG_X * 2.0,
            half_extents: Vec2::splat(0.5),
        },
    ];
    let compound = CompoundCollider2d::new(boxes).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((compound.clone(), ChildOf(parent)))
        .id();
    let filter = PhysicsQueryFilter2d::default();
    let upper = Vec2::new(3.0, 2.0);
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let geometry = physics.compound_colliders().next().unwrap();
    assert_eq!(geometry.entity, entity);
    assert_eq!(geometry.pose.translation, Vec2::new(3.0, 0.0));
    assert!((geometry.pose.rotation - FRAC_PI_2).abs() < 0.001);
    assert_eq!(geometry.boxes(), &boxes);
    assert_eq!(
        physics.overlap_circle(upper, 0.1, filter).unwrap(),
        [entity]
    );
    assert_eq!(
        physics
            .overlap_circle(geometry.pose.translation, 3.0, filter)
            .unwrap(),
        [entity]
    );

    let moved = CompoundCollider2d::new([CompoundBox2d {
        center: Vec2::ZERO,
        half_extents: Vec2::splat(0.5),
    }])
    .unwrap();
    app.world_mut().unwrap().entity_mut(entity).insert(moved);
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(
        physics
            .overlap_circle(upper, 0.1, filter)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        physics
            .overlap_circle(Vec2::new(3.0, 0.0), 0.1, filter)
            .unwrap(),
        [entity]
    );

    app.world_mut().unwrap().entity_mut(entity).insert(CIRCLE);
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.body_error(entity),
        Some(PhysicsError2d::ConflictingColliders)
    );
    assert_eq!(physics.compound_colliders().count(), 0);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<CompoundCollider2d>();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .colliders()
            .next()
            .unwrap()
            .entity,
        entity
    );
}

#[test]
fn platformer_distinguishes_climbable_and_sliding_slopes() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(5.0, 0.25),
        },
        Transform {
            rotation: nara_core::Quat::from_rotation_z(FRAC_PI_6),
            ..Transform::IDENTITY
        },
    ));
    app.step_fixed(STEP).unwrap();
    let tangent = Vec2::new(FRAC_PI_6.cos(), FRAC_PI_6.sin());
    let normal = Vec2::new(-tangent.y, tangent.x);
    let start = normal * 0.51 - tangent;
    let climbable = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let steep = PlatformerCharacter::new(
        CIRCLE,
        PlatformerConfig {
            max_slope_climb_angle: PI / 12.0,
            min_slope_slide_angle: PI / 12.0,
            ..Default::default()
        },
    )
    .unwrap();

    let uphill = Vec2::new(1.5, -0.1);
    let climbed = move_at(&app, &climbable, start, uphill);
    assert!(
        climbed.translation.x > 0.9 && climbed.translation.y > 0.5,
        "{climbed:?}"
    );
    assert!(climbed.grounded, "{climbed:?}");
    assert!(
        (climbed.slope_angle.unwrap() - FRAC_PI_6).abs() < 0.02,
        "{climbed:?}"
    );
    assert_eq!(climbed.wall_normal, None);
    let blocked = move_at(&app, &steep, start, uphill);
    assert!(blocked.translation.x < 0.02, "{blocked:?}");
    assert!(
        blocked.wall_normal.unwrap().dot(normal) > 0.99,
        "{blocked:?}"
    );

    let down = Vec2::NEG_Y * 0.5;
    let held = move_at(&app, &climbable, start, down);
    let slid = move_at(&app, &steep, start, down);
    assert!(held.translation.x.abs() < 0.02, "{held:?}");
    assert!(
        slid.translation.x < -0.1 && slid.translation.y < -0.05,
        "{slid:?}"
    );
}

#[test]
fn platformer_launch_step_does_not_refresh_coyote_time() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(2.0, 0.5),
        },
        Transform::from_xy(0.0, -0.5),
    ));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let start = Vec2::new(0.0, 0.26);
    let standing = move_at(&app, &character, start, Vec2::ZERO);
    assert!(standing.grounded, "{standing:?}");
    let physics = app.world().resource::<PhysicsWorld2d>();

    for (step, speed) in [(STEP, 0.006), (Duration::from_nanos(8_333_333), 5.0)] {
        let mut timers = JumpTimers::new(step * 4, step * 2);
        assert!(timers.tick(step, standing.grounded, true));
        let launch = physics
            .move_platformer(
                &character,
                PhysicsPose2d::new(start, 0.0),
                Vec2::Y * speed * step.as_secs_f32(),
                step,
                PhysicsQueryFilter2d::default(),
            )
            .unwrap();
        assert!(launch.translation.y > 0.0, "{step:?}: {launch:?}");
        assert!(!launch.grounded, "{step:?}: {launch:?}");
        assert_eq!(launch.slope_angle, None, "{step:?}: {launch:?}");
        assert!(!timers.tick(step, launch.grounded, false));
        assert!(!timers.tick(step, false, true), "{step:?}");
    }
}

#[test]
fn platformer_slope_probe_and_snap_agree_across_repeated_slides() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(5.0, 0.25),
        },
        Transform {
            rotation: nara_core::Quat::from_rotation_z(FRAC_PI_6),
            ..Transform::IDENTITY
        },
    ));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(
        CIRCLE,
        PlatformerConfig {
            snap_to_ground: Some(0.2),
            ..Default::default()
        },
    )
    .unwrap();
    let tangent = Vec2::new(FRAC_PI_6.cos(), FRAC_PI_6.sin());
    let normal = Vec2::new(-tangent.y, tangent.x);
    let mut position = normal * 0.53 + tangent;

    let standing = move_at(&app, &character, position, Vec2::ZERO);
    assert!(standing.grounded, "{standing:?}");
    assert!(
        standing
            .slope_angle
            .is_some_and(|angle| (angle - FRAC_PI_6).abs() < 0.02),
        "{standing:?}"
    );
    for _ in 0..6 {
        let downhill = move_at(&app, &character, position, Vec2::new(-0.24, -0.01));
        assert!(downhill.translation.y < -0.1, "{downhill:?}");
        position += downhill.translation;
        assert!((position.dot(normal) - 0.51).abs() < 0.002, "{position:?}");

        let uphill = move_at(&app, &character, position, Vec2::new(0.2, -0.02));
        assert!(uphill.translation.y > 0.04, "{uphill:?}");
        position += uphill.translation;
        for movement in [downhill, uphill] {
            assert!(movement.grounded, "{movement:?}");
            assert!(
                movement
                    .slope_angle
                    .is_some_and(|angle| (angle - FRAC_PI_6).abs() < 0.02),
                "{movement:?}"
            );
        }
    }
}

#[test]
fn platformer_steps_up_a_small_solid_ledge() {
    let mut app = physics_app();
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
    app.step_fixed(STEP).unwrap();
    let shape = Collider2d::Box {
        half_extents: Vec2::new(0.2, 0.25),
    };
    let blocked = PlatformerCharacter::new(shape.clone(), PlatformerConfig::default()).unwrap();
    let stepping = PlatformerCharacter::new(
        shape,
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
    let start = Vec2::new(-1.0, 0.26);
    let displacement = Vec2::X * 2.0;
    let wall = move_at(&app, &blocked, start, displacement);
    assert!(
        wall.translation.x < 0.85 && wall.wall_normal.is_some(),
        "{wall:?}"
    );
    let step = move_at(&app, &stepping, start, displacement);
    assert!(
        step.translation.x > 1.8 && step.translation.y > 0.14,
        "{step:?}"
    );
    assert!(step.grounded, "{step:?}");
}

#[test]
fn platformer_jumps_through_one_way_shapes_and_lands_from_above() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let platform = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(2.0, 0.125),
            },
            CollisionGroups2d::new(ONE_WAY, u32::MAX),
            OneWayCollider2d::default(),
        ))
        .id();
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(2.0, 0.125),
        },
        Transform::from_xy(0.0, 2.0),
    ));
    app.step_fixed(STEP).unwrap();
    let config = PlatformerConfig::default();
    let character = PlatformerCharacter::new(CIRCLE, config).unwrap();

    let jumping = move_at(&app, &character, Vec2::NEG_Y, Vec2::Y * 2.0);
    assert_eq!(jumping.translation, Vec2::Y * 2.0);
    assert!(!jumping.grounded && !jumping.hit_ceiling);
    let ceiling = move_at(&app, &character, Vec2::Y, Vec2::Y * 2.0);
    assert!(
        ceiling.hit_ceiling && ceiling.translation.y < 0.65,
        "{ceiling:?}"
    );

    let landing = move_at(&app, &character, Vec2::Y, Vec2::NEG_Y * 2.0);
    assert!(
        landing.grounded && !landing.hit_ceiling && landing.collision_count == 1,
        "{landing:?}"
    );
    assert!((landing.translation.y + 0.615).abs() < 0.005, "{landing:?}");
    let position = Vec2::Y + landing.translation;
    let standing = move_at(&app, &character, position, Vec2::ZERO);
    assert!(
        standing.grounded && standing.slope_angle.unwrap() < 0.01,
        "{standing:?}"
    );
    assert_eq!(standing.translation, Vec2::ZERO);
    let uphill = move_at(&app, &character, position, Vec2::Y * 0.001);
    assert!(!uphill.grounded, "{uphill:?}");

    let side = Vec2::new(2.0, -0.25);
    let passing = move_at(&app, &character, Vec2::new(-3.0, 0.1), side);
    assert!(
        (passing.translation - side).length() < 0.001 && !passing.grounded,
        "{passing:?}"
    );
    let physics = app.world().resource::<PhysicsWorld2d>();
    let ignored = physics
        .move_platformer(
            &character,
            PhysicsPose2d::new(Vec2::Y, 0.0),
            Vec2::NEG_Y * 2.0,
            STEP,
            PhysicsQueryFilter2d {
                groups: Some(CollisionGroups2d::new(1, 1)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ignored.translation, Vec2::NEG_Y * 2.0);

    app.world_mut()
        .unwrap()
        .get_mut::<OneWayCollider2d>(platform)
        .unwrap()
        .normal = Vec2::NEG_Y;
    app.step_fixed(STEP).unwrap();
    let reversed = PlatformerCharacter::new(
        CIRCLE,
        PlatformerConfig {
            up: Vec2::NEG_Y * 2.0,
            ..config
        },
    )
    .unwrap();
    let landing = move_at(&app, &reversed, Vec2::NEG_Y, Vec2::Y * 2.0);
    assert!(
        landing.grounded && (landing.translation.y - 0.615).abs() < 0.005,
        "{landing:?}"
    );
}

fn one_way_floor(half_width: f32) -> (Collider2d, Transform, OneWayCollider2d) {
    (
        Collider2d::Box {
            half_extents: Vec2::new(half_width, 0.125),
        },
        Transform::from_xy(0.0, -0.125),
        OneWayCollider2d::default(),
    )
}

#[test]
fn platformer_carries_solid_and_one_way_support_velocity_once() {
    for one_way in [false, true] {
        let mut app = physics_app();
        let (shape, transform, surface) = one_way_floor(3.0);
        let world = app.world_mut().unwrap();
        let mut platform = world.spawn((RigidBody2d::KinematicPosition, shape, transform));
        if one_way {
            platform.insert(surface);
        }
        let platform = platform.id();
        app.step_fixed(STEP).unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(platform)
            .unwrap()
            .translation
            .x = 0.5;
        app.step_fixed(STEP).unwrap();

        let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
        let start = Vec2::new(0.5, 0.26);
        let idle = move_at(&app, &character, start, Vec2::ZERO);
        assert!(
            idle.grounded && (idle.translation - Vec2::X * 0.5).length() < 0.002,
            "{idle:?}"
        );
        let input = Vec2::new(0.2, -0.05);
        let walking = move_at(&app, &character, start, input);
        assert!(
            walking.grounded && (walking.translation - Vec2::X * 0.7).length() < 0.002,
            "{walking:?}"
        );
        assert_eq!(move_at(&app, &character, start, input), walking);

        let jump = move_at(&app, &character, start, Vec2::Y * 0.2);
        assert!(
            !jump.grounded && (jump.translation - Vec2::new(0.5, 0.2)).length() < 0.002,
            "{jump:?}"
        );
        let filtered = app
            .world()
            .resource::<PhysicsWorld2d>()
            .move_platformer(
                &character,
                PhysicsPose2d::new(start, 0.0),
                Vec2::ZERO,
                STEP,
                PhysicsQueryFilter2d {
                    exclude: Some(platform),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(filtered, PlatformerMovement::default());

        if one_way {
            let rise = Vec2::Y * 0.85;
            let through = move_at(&app, &character, Vec2::new(0.5, -0.5), rise);
            assert_eq!(through.translation, rise);
            assert!(!through.grounded && !through.hit_ceiling, "{through:?}");
        }
    }
}

#[test]
fn platformer_stops_carry_when_it_reaches_another_support() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let (shape, transform, surface) = one_way_floor(0.5);
    let platform = world
        .spawn((
            RigidBody2d::KinematicPosition,
            shape,
            Transform::from_xy(-0.5, transform.translation.y),
            surface,
        ))
        .id();
    let (shape, transform, surface) = one_way_floor(1.0);
    world.spawn((
        shape,
        Transform::from_xy(2.0, transform.translation.y - 0.04),
        surface,
    ));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .translation
        .x = 0.0;
    app.step_fixed(STEP).unwrap();

    for (snap_to_ground, expected_y) in [(None, 0.0), (Some(0.25), -0.04)] {
        let character = PlatformerCharacter::new(
            CIRCLE,
            PlatformerConfig {
                snap_to_ground,

                ..Default::default()
            },
        )
        .unwrap();
        let start = Vec2::new(0.0, 0.26);
        let movement = move_at(&app, &character, start, Vec2::X * 2.0);
        assert!(movement.grounded, "{movement:?}");
        assert!(
            (movement.translation - Vec2::new(2.0, expected_y)).length() < 0.002,
            "{movement:?}"
        );
    }
}

#[test]
fn platformer_follows_a_lift_in_both_directions() {
    for lift in [-0.4, 0.4] {
        let mut app = physics_app();
        let (shape, transform, surface) = one_way_floor(2.0);
        let platform = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody2d::KinematicPosition, shape, transform, surface))
            .id();
        app.step_fixed(STEP).unwrap();
        let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
        let mut rider = Vec2::new(0.0, 0.26 + lift);
        for _ in 0..3 {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(platform)
                .unwrap()
                .translation
                .y += lift;
            app.step_fixed(STEP).unwrap();
            let movement = move_at(&app, &character, rider, Vec2::ZERO);
            assert!(movement.grounded, "{lift}: {movement:?}");
            assert!(
                (movement.translation - Vec2::Y * lift).length() < 0.002,
                "{lift}: {movement:?}"
            );
            rider += movement.translation;
        }
    }
}

#[test]
fn platformer_lands_during_takeoff_carry_from_a_descending_lift() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let (shape, transform, surface) = one_way_floor(2.0);
    let platform = world
        .spawn((
            RigidBody2d::KinematicPosition,
            shape.clone(),
            Transform::from_xy(0.0, transform.translation.y + 0.4),
            surface,
        ))
        .id();
    world.spawn((
        shape,
        Transform::from_xy(0.0, transform.translation.y - 0.14),
        surface,
    ));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(platform)
        .insert(transform);
    app.step_fixed(STEP).unwrap();

    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let takeoff = move_at(&app, &character, Vec2::Y * 0.26, Vec2::Y * 0.1);
    assert!(
        takeoff.grounded && takeoff.collision_count == 1,
        "{takeoff:?}"
    );
    assert!((takeoff.translation.y + 0.14).abs() < 0.002, "{takeoff:?}");
}

#[test]
fn platformer_takeoff_carry_lands_on_a_solid_floor() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let shape = Collider2d::Box {
        half_extents: Vec2::new(2.0, 0.125),
    };
    let lift = world
        .spawn((
            RigidBody2d::KinematicPosition,
            shape.clone(),
            Transform::from_xy(0.0, 0.325),
        ))
        .id();
    let floor_top = -0.32;
    world.spawn((shape, Transform::from_xy(0.0, floor_top - 0.125)));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(lift)
        .insert(Transform::from_xy(0.0, -0.125));
    app.step_fixed(STEP).unwrap();

    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let takeoff = move_at(&app, &character, Vec2::Y * 0.26, Vec2::Y * 0.02);
    assert!(takeoff.grounded, "{takeoff:?}");
    assert!(takeoff.slope_angle.is_some(), "{takeoff:?}");
    assert!(takeoff.collision_count > 0, "{takeoff:?}");
    assert!(
        (takeoff.translation.y - floor_top).abs() < 0.002,
        "{takeoff:?}"
    );
}

#[test]
fn platformer_carry_can_be_blocked_by_a_wall() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let (shape, transform, surface) = one_way_floor(2.0);
    let platform = world
        .spawn((RigidBody2d::KinematicPosition, shape, transform, surface))
        .id();
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(0.125, 1.0),
        },
        Transform::from_xy(1.125, 0.5),
    ));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .translation
        .x = 0.6;
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let movement = move_at(&app, &character, Vec2::new(0.35, 0.26), Vec2::ZERO);
    assert!(
        movement.grounded && movement.wall_normal.is_some(),
        "{movement:?}"
    );
    assert!(
        (movement.translation - Vec2::X * 0.39).length() < 0.002,
        "{movement:?}"
    );
}

#[test]
fn platformer_inherits_angular_velocity_at_the_support_point() {
    let mut app = physics_app();
    let platform = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::new(2.0, 0.125),
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let angle = 0.1_f32;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .rotation = nara_core::Quat::from_rotation_z(angle);
    app.step_fixed(STEP).unwrap();

    let tangent = Vec2::new(angle.cos(), angle.sin());
    let normal = tangent.perp();
    let point = tangent + normal * 0.125;
    let start = point + normal * 0.26;
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let movement = move_at(&app, &character, start, Vec2::ZERO);
    assert!(movement.grounded, "{movement:?}");
    assert!(
        (movement.translation - point.perp() * angle).length() < 0.002,
        "{movement:?}"
    );
}

#[test]
fn platformer_one_way_top_tolerates_roundoff_but_allows_passage_from_below() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn(one_way_floor(1.0));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let fall = Vec2::NEG_Y * 0.05;
    let start = Vec2::new(0.0, 0.25 - 1.0e-6);
    let landing = move_at(&app, &character, start, fall);
    assert!(landing.grounded, "{landing:?}");
    assert!(landing.translation.y >= -1.0e-6, "{landing:?}");
    assert!(landing.slope_angle.is_some_and(|angle| angle < 0.01));

    let below = Vec2::new(0.0, 0.21);
    let passing = move_at(&app, &character, below, fall);
    assert!(!passing.grounded, "{passing:?}");
    assert_eq!(passing.translation, fall);
}

#[test]
fn platformer_passes_the_side_of_a_one_way_corner() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn(one_way_floor(1.0));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();

    let fall = Vec2::NEG_Y * 1.25;
    let movement = move_at(&app, &character, Vec2::new(1.25, 1.0), fall);
    assert_eq!(movement.translation, fall);
    assert_eq!(movement.collision_count, 0, "{movement:?}");
    assert!(!movement.grounded, "{movement:?}");
}

#[test]
fn platformer_one_way_corner_landing_keeps_round_shapes_supported() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn(one_way_floor(1.0));
    app.step_fixed(STEP).unwrap();
    let config = PlatformerConfig::default();
    let capsule = Collider2d::CapsuleY {
        half_height: 0.25,
        radius: 0.25,
    };
    for shape in [CIRCLE, capsule] {
        let character = PlatformerCharacter::new(shape.clone(), config).unwrap();
        let start = Vec2::new(1.1, 1.0);
        let landing = move_at(&app, &character, start, Vec2::NEG_Y);
        assert!(landing.grounded, "{shape:?}: {landing:?}");
        assert_eq!(landing.collision_count, 1, "{shape:?}: {landing:?}");
        let mut position = start + landing.translation;
        let support_angle = landing.slope_angle.unwrap();
        for desired in [Vec2::ZERO, Vec2::NEG_Y * 0.05, Vec2::NEG_Y * 0.05] {
            let standing = move_at(&app, &character, position, desired);
            assert!(standing.grounded, "{shape:?}: {standing:?}");
            assert!(
                standing.translation.y.abs() < 0.001,
                "{shape:?}: {standing:?}"
            );
            assert!(
                standing
                    .slope_angle
                    .is_some_and(|angle| (angle - support_angle).abs() < 0.02),
                "{shape:?}: {standing:?}"
            );
            position += standing.translation;
        }
    }
}

#[test]
fn polyline_and_segment_share_one_way_edge_support_and_snap() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    world.spawn(one_way_floor(1.0));
    world.spawn((
        Collider2d::rect(Vec2::new(2.0, 0.25)),
        Transform::from_xy(-2.0, -0.325),
        OneWayCollider2d::default(),
    ));
    app.step_fixed(STEP).unwrap();
    // The low endpoint hangs past the right edge. Walking left must lift it onto the face.
    let a = Vec2::new(-0.25, 0.125);
    let b = -a;
    let walk = |shape| {
        let character = PlatformerCharacter::new(
            shape,
            PlatformerConfig {
                snap_to_ground: Some(0.3),
                ..Default::default()
            },
        )
        .unwrap();
        let start = Vec2::new(1.0, 1.0);
        let landing = move_at(&app, &character, start, Vec2::NEG_Y * 1.5);
        let edge = start + landing.translation;
        let inward = move_at(&app, &character, edge, Vec2::NEG_X * 0.75);
        let snap = move_at(
            &app,
            &character,
            edge + inward.translation,
            Vec2::NEG_X * 2.0,
        );
        [landing, inward, snap]
    };
    let segment = walk(Collider2d::segment(a, b));
    let polyline = walk(Collider2d::polyline([a, b]));
    assert!(segment[1].translation.y > 0.1, "{segment:?}");
    assert!(
        (segment[2].translation.y + 0.2).abs() < 0.002,
        "{segment:?}"
    );
    for (expected, actual) in segment.into_iter().zip(polyline) {
        assert!(
            expected.grounded && actual.grounded,
            "{expected:?} {actual:?}"
        );
        assert!(
            expected.translation.abs_diff_eq(actual.translation, 1e-4),
            "{expected:?} {actual:?}"
        );
        assert_eq!(expected.collision_count, actual.collision_count);
    }
}

#[test]
fn platformer_moves_inward_over_one_way_corners_without_overlapping() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn(one_way_floor(1.0));
    app.step_fixed(STEP).unwrap();
    let config = PlatformerConfig::default();
    let capsule = Collider2d::CapsuleY {
        half_height: 0.25,
        radius: 0.25,
    };
    for (shape, half_height) in [(CIRCLE, 0.0), (capsule, 0.25)] {
        let character = PlatformerCharacter::new(shape.clone(), config).unwrap();
        let start = Vec2::new(1.28, 1.0 + half_height);
        let landing = move_at(&app, &character, start, Vec2::new(-0.36, -1.5));
        let end = start + landing.translation;
        assert!(landing.grounded && end.x < 1.0, "{shape:?}: {landing:?}");
        assert!(end.y - half_height >= 0.259, "{shape:?}: {end:?}");

        let edge = Vec2::new(1.15, start.y);
        let landing = move_at(&app, &character, edge, Vec2::NEG_Y);
        let edge = edge + landing.translation;
        let inward = move_at(&app, &character, edge, Vec2::NEG_X * 0.5);
        let end = edge + inward.translation;
        assert!(inward.grounded && end.x < 1.0, "{shape:?}: {inward:?}");
        assert!((end.x - 0.65).abs() < 0.002, "{shape:?}: {end:?}");
        assert!(
            (end.y - half_height - 0.26).abs() < 0.002,
            "{shape:?}: {end:?}"
        );
    }
}

#[test]
fn platformer_one_way_landing_does_not_restore_motion_blocked_by_a_wall() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    world.spawn(one_way_floor(4.0));
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(0.125, 0.35),
        },
        Transform::from_xy(1.125, 0.95),
    ));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let start = Vec2::new(0.0, 2.0);
    let landing = move_at(&app, &character, start, Vec2::new(2.0, -3.0));
    let end = start + landing.translation;
    assert!(
        landing.grounded && landing.wall_normal.is_some(),
        "{landing:?}"
    );
    assert!((end - Vec2::new(0.74, 0.26)).length() < 0.002, "{end:?}");
}

#[test]
fn platformer_horizontal_ceiling_deflection_lands_on_one_way() {
    assert_ceiling_slide_respects_one_way_top(0.0);
}

#[test]
fn platformer_lateral_slide_after_landing_respects_one_way_top() {
    assert_ceiling_slide_respects_one_way_top(-0.65);
}

fn assert_ceiling_slide_respects_one_way_top(desired_y: f32) {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    world.spawn(one_way_floor(4.0));
    world.spawn((
        Collider2d::Box {
            half_extents: Vec2::new(4.0, 0.125),
        },
        Transform {
            rotation: nara_core::Quat::from_rotation_z(-FRAC_PI_6),
            ..Transform::from_xy(0.0, 0.95)
        },
    ));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();

    let start = Vec2::new(-1.0, 0.58);
    let landing = move_at(&app, &character, start, Vec2::new(2.0, desired_y));
    assert!(
        landing.hit_ceiling && landing.grounded,
        "{desired_y}: {landing:?}"
    );
    assert!(landing.slope_angle.is_some_and(|angle| angle < 0.01));
    let position = start + landing.translation;
    assert!(
        (position.y - 0.26).abs() < 0.002,
        "{desired_y}: {position:?}"
    );
    assert!(
        (0.25..0.46).contains(&position.x),
        "{desired_y}: {position:?}"
    );

    let held = move_at(&app, &character, position, Vec2::new(0.25, -0.05));
    assert!(
        held.grounded && held.translation.length() < 0.002,
        "{desired_y}: {held:?}"
    );
}

#[test]
fn one_way_compound_uses_each_box_top_for_landing_and_ground_probe() {
    let mut app = physics_app();
    let platforms = CompoundCollider2d::new([0.0, 2.0].map(|y| CompoundBox2d {
        center: Vec2::new(0.0, y),
        half_extents: Vec2::new(2.0, 0.125),
    }))
    .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((platforms, OneWayCollider2d::default()));
    app.step_fixed(STEP).unwrap();
    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    for start in [1.0, 3.0] {
        let position = Vec2::new(0.0, start);
        let landed = move_at(&app, &character, position, Vec2::NEG_Y * 2.0);
        assert!((landed.translation.y + 0.615).abs() < 0.005, "{landed:?}");
        assert!(landed.grounded && landed.collision_count == 1, "{landed:?}");
        let standing = move_at(&app, &character, position + landed.translation, Vec2::X);
        assert_eq!(standing.translation, Vec2::X);
        assert!(standing.grounded, "{standing:?}");
    }
    let jump = move_at(&app, &character, Vec2::NEG_Y, Vec2::Y * 4.0);
    assert_eq!(jump.translation, Vec2::Y * 4.0);
    assert_eq!(jump.collision_count, 0);
}

#[test]
fn ground_snap_reaches_a_lower_one_way_platform() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let shape = Collider2d::Box {
        half_extents: Vec2::new(2.0, 0.5),
    };
    world.spawn((shape.clone(), Transform::from_xy(-2.0, -0.5)));
    world.spawn((
        shape,
        Transform::from_xy(2.0, -0.7),
        OneWayCollider2d::default(),
    ));
    app.step_fixed(STEP).unwrap();
    let config = PlatformerConfig::default();
    let no_snap = PlatformerCharacter::new(CIRCLE, config).unwrap();
    let snap = PlatformerCharacter::new(
        CIRCLE,
        PlatformerConfig {
            snap_to_ground: Some(0.3),
            ..config
        },
    )
    .unwrap();
    let start = Vec2::new(-1.0, 0.26);
    let displacement = Vec2::X * 2.0;
    let floating = move_at(&app, &no_snap, start, displacement);
    assert!(!floating.grounded, "{floating:?}");
    let snapped = move_at(&app, &snap, start, displacement);
    assert!(
        snapped.grounded && (snapped.translation.y + 0.2).abs() < 0.005,
        "{snapped:?}"
    );
    let lifting = move_at(&app, &snap, start, displacement + Vec2::Y * 0.05);
    assert!(
        lifting.translation.y > 0.04 && !lifting.grounded,
        "{lifting:?}"
    );
}

#[test]
fn merged_floor_supports_motion_across_tile_boundaries() {
    let mut app = physics_app();
    let rectangles = merge_solid_grid_rects(8, 2, |x, y| y == 0 || x % 3 == 0);
    assert_eq!(rectangles.len(), 4);
    let boxes: Vec<_> = rectangles
        .into_iter()
        .map(|rect| {
            let half_extents = Vec2::new(rect.width as f32, rect.height as f32) * 0.5;
            CompoundBox2d {
                center: Vec2::new(
                    rect.x as f32 + half_extents.x,
                    -(rect.y as f32) - half_extents.y,
                ),
                half_extents,
            }
        })
        .collect();
    app.world_mut()
        .unwrap()
        .spawn(CompoundCollider2d::new(boxes).unwrap());
    app.step_fixed(STEP).unwrap();

    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let mut pose = Vec2::new(0.5, 0.26);
    for _ in 0..12 {
        let motion = move_at(&app, &character, pose, Vec2::new(0.55, -0.01));
        assert!(
            motion.grounded && motion.wall_normal.is_none(),
            "{motion:?}"
        );
        assert!((motion.translation.x - 0.55).abs() < 0.005, "{motion:?}");
        pose += motion.translation;
    }
    assert!((pose.y - 0.26).abs() < 0.005, "{pose:?}");
}

#[test]
fn jump_timers_expire_consume_all_windows_and_replay_deterministically() {
    let step = Duration::from_millis(10);
    let mut timers = JumpTimers::new(step * 3, step * 2);
    let inputs = [
        (true, false),
        (false, true),
        (false, true),
        (true, false),
        (false, false),
        (false, false),
        (true, false),
        (false, false),
        (false, false),
        (false, true),
        (false, false),
        (true, false),
    ];
    let replay = |timers: &mut JumpTimers| {
        inputs.map(|(grounded, pressed)| timers.tick(step, grounded, pressed))
    };
    let mut second = timers;
    let first_run = replay(&mut timers);
    assert_eq!(replay(&mut second), first_run);
    assert_eq!(
        first_run,
        [
            false, true, false, true, false, false, false, false, false, false, false, false
        ]
    );
    let mut disabled = JumpTimers::default();
    assert!(!disabled.tick(step, false, true));
    assert!(!disabled.tick(step, true, false));
    assert!(disabled.tick(step, true, true));
}

#[test]
fn rotated_23_degree_ramp_stays_climbable_without_double_rotating_normal() {
    let mut app = physics_app();
    let angle = 23.0_f32.to_radians();
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(4.0, 0.25),
        },
        Transform {
            translation: Vec2::new(0.0, -0.25).extend(0.0),
            rotation: nara_core::Quat::from_rotation_z(angle),
            ..Default::default()
        },
    ));
    app.step_fixed(STEP).unwrap();

    let character = PlatformerCharacter::new(CIRCLE, PlatformerConfig::default()).unwrap();
    let normal = Vec2::new(-angle.sin(), angle.cos());
    let start = Vec2::new(0.0, -0.25) + normal * (0.25 + 0.25 + 0.01);
    let motion = move_at(&app, &character, start, Vec2::new(0.4, -0.02));
    assert!(
        motion.grounded && motion.wall_normal.is_none(),
        "{motion:?}"
    );
    assert!(
        motion.translation.x > 0.30 && motion.translation.y > 0.10,
        "{motion:?}"
    );
    let actual_slope = (motion.translation.y / motion.translation.x).atan();
    assert!(
        (actual_slope - angle).abs() < 0.05,
        "actual={actual_slope}, expected={angle}"
    );
}

#[test]
fn autostep_does_not_embed_into_thin_curb_over_a_drop() {
    let mut app = physics_app();
    // Thin 0.15-tall, 0.04-wide curb at x=0.50 with empty drop behind it.
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(0.02, 0.075),
        },
        Transform::from_xy(0.50, 0.075),
    ));
    app.step_fixed(STEP).unwrap();

    let shape = Collider2d::Box {
        half_extents: Vec2::new(0.20, 0.25),
    };
    let character = PlatformerCharacter::new(
        shape,
        PlatformerConfig {
            autostep: Some(PlatformerAutostep {
                max_height: 0.25,
                min_width: 0.50,
                include_dynamic_bodies: false,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    // Character right edge starts at 0.47 (0.01 margin from curb left edge at 0.48).
    let start = Vec2::new(0.27, 0.26);
    let motion = move_at(&app, &character, start, Vec2::new(0.10, 0.0));
    assert!(
        motion.translation.x < 0.01 && motion.wall_normal.is_some(),
        "character must stop at thin curb over a drop instead of penetrating it: {motion:?}"
    );
}

#[test]
fn snap_to_ground_works_when_walking_off_a_flat_floor_with_downward_gravity() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(1.0, 0.25),
        },
        Transform::from_xy(0.0, -0.25),
    ));
    app.world_mut().unwrap().spawn((
        Collider2d::Box {
            half_extents: Vec2::new(2.0, 0.25),
        },
        Transform::from_xy(3.0, -0.45),
    ));
    app.step_fixed(STEP).unwrap();

    let character = PlatformerCharacter::new(
        CIRCLE,
        PlatformerConfig {
            snap_to_ground: Some(0.30),
            ..Default::default()
        },
    )
    .unwrap();
    let motion = move_at(
        &app,
        &character,
        Vec2::new(0.8, 0.26),
        Vec2::new(1.2, -0.01),
    );
    assert!(
        motion.grounded && motion.translation.y < -0.15,
        "{motion:?}"
    );
}

#[test]
fn authored_capsule_climbs_paths_and_convex_ramps_with_matching_inspection_hits() {
    use nara_physics2d::{
        resolve_authored_shape,
        stateless::{StaticCollisionScene, StaticQueryFilter, shape_collider},
    };
    use nara_scene::components::{ColliderGeometrySource, ColliderShapeSource as Shape};
    let capsule = Shape::Capsule {
        half_height: 0.4,
        radius: 0.25,
        horizontal: false,
    };
    let player = PlatformerCharacter::new(
        resolve_authored_shape(&capsule, &Transform::IDENTITY).unwrap(),
        PlatformerConfig::default(),
    )
    .unwrap();
    let tangent = Vec2::from_angle(FRAC_PI_6);
    let normal = Vec2::new(-tangent.y, tangent.x);
    let a = -5.0 * tangent;
    let b = 5.0 * tangent;
    for shape in [
        Shape::Segment { a, b },
        Shape::Polyline {
            vertices: vec![a, b, b + Vec2::X],
        },
        Shape::ConvexPolygon {
            vertices: vec![a, b, Vec2::new(b.x, a.y)],
        },
    ] {
        let mut app = physics_app();
        let expected = resolve_authored_shape(&shape, &Transform::IDENTITY).unwrap();
        let obstacle = app
            .world_mut()
            .unwrap()
            .spawn(ColliderGeometrySource { shape })
            .id();
        app.step_fixed(STEP).unwrap();
        assert_eq!(app.world().get::<Collider2d>(obstacle), Some(&expected));
        let inspected = StaticCollisionScene::new([shape_collider(
            &expected,
            PhysicsPose2d::new(Vec2::ZERO, 0.0),
        )
        .unwrap()])
        .unwrap();
        let hit = inspected
            .cast_ray(
                Vec2::Y * 3.0,
                Vec2::NEG_Y,
                6.0,
                StaticQueryFilter::default(),
            )
            .unwrap()
            .unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        let live = physics
            .cast_ray(
                Vec2::Y * 3.0,
                Vec2::NEG_Y,
                6.0,
                PhysicsQueryFilter2d::default(),
            )
            .unwrap()
            .unwrap();
        assert!((live.distance - hit.distance).abs() < 1e-5);
        let start = normal * 0.26 - tangent + Vec2::Y * 0.4;
        let movement = move_at(&app, &player, start, Vec2::new(1.5, -0.1));
        assert!(
            movement.translation.x > 0.9 && movement.translation.y > 0.45,
            "{movement:?}"
        );
        assert!(movement.grounded);
    }
}

#[test]
fn malformed_authored_shapes_do_not_reach_rapier() {
    use nara_scene::components::ColliderShapeSource as Shape;
    for shape in [
        Shape::Capsule {
            half_height: 1.0,
            radius: f32::NAN,
            horizontal: true,
        },
        Shape::Segment {
            a: Vec2::X,
            b: Vec2::X,
        },
        Shape::Polyline {
            vertices: vec![Vec2::ZERO, Vec2::NAN],
        },
        Shape::ConvexPolygon {
            vertices: vec![Vec2::ZERO, Vec2::X, -Vec2::X],
        },
    ] {
        assert!(shape.validate().is_err());
    }
}

#[test]
fn authored_capsule_passes_through_and_rides_a_one_way_lift() {
    use nara_scene::components::{ColliderGeometrySource, ColliderShapeSource as Shape};
    let mut app = physics_app();
    let lift = app
        .world_mut()
        .unwrap()
        .spawn((
            ColliderGeometrySource {
                shape: Shape::Rect {
                    half_extents: Vec2::new(2.0, 0.125),
                },
            },
            RigidBody2d::KinematicPosition,
            Transform::from_xy(0.0, -0.125),
            OneWayCollider2d::default(),
        ))
        .id();
    let capsule = Shape::Capsule {
        half_height: 0.4,
        radius: 0.25,
        horizontal: false,
    };
    let player = PlatformerCharacter::new(
        nara_physics2d::resolve_authored_shape(&capsule, &Transform::IDENTITY).unwrap(),
        PlatformerConfig::default(),
    )
    .unwrap();
    app.step_fixed(STEP).unwrap();
    let jump = move_at(&app, &player, Vec2::NEG_Y * 2.0, Vec2::Y * 4.0);
    assert_eq!(jump.translation, Vec2::Y * 4.0);
    let landing = move_at(&app, &player, Vec2::Y * 2.0, Vec2::NEG_Y * 3.0);
    assert!(landing.grounded);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(lift)
        .unwrap()
        .translation
        .y += 0.4;
    app.step_fixed(STEP).unwrap();
    let ride = move_at(&app, &player, Vec2::Y * 1.06, Vec2::ZERO);
    assert!(
        ride.grounded && (ride.translation.y - 0.4).abs() < 0.002,
        "{ride:?}"
    );
}

#[test]
fn authored_shape_retries_failed_edit_once_scale_recovers() {
    use nara_scene::components::{ColliderGeometrySource, ColliderShapeSource};
    let source = |radius| ColliderGeometrySource {
        shape: ColliderShapeSource::Circle { radius },
    };
    let mut app = physics_app();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((source(1.), Transform::IDENTITY))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .insert((source(2.), Transform::IDENTITY.with_uniform_scale(0.)));
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Collider2d>(id),
        Some(&Collider2d::circle(1.))
    );
    for scale in [3., 4.] {
        app.world_mut()
            .unwrap()
            .entity_mut(id)
            .insert(Transform::IDENTITY.with_uniform_scale(scale));
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world().get::<Collider2d>(id),
            Some(&Collider2d::circle(6.))
        );
    }
}
