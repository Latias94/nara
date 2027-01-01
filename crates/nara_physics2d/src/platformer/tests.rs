use super::*;
use crate::{
    CharacterPush, CollisionGroups2d, LockedAxes2d, OneWayCollider2d, Physics2dPlugin,
    PhysicsBackend, RigidBody2d, Sensor2d, TopDownCharacter, Velocity2d, simulation::TEST_BACKENDS,
};
use nara_app::App;
use nara_scene::spatial::Transform;

const STEP: Duration = Duration::from_millis(10);
const BALL: Collider2d = Collider2d::Circle { radius: 0.25 };
const FLOOR: Collider2d = Collider2d::Box {
    half_extents: Vec2::new(2.0, 0.125),
};

fn scene(backend: PhysicsBackend) -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::with_backend(backend))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    app
}

#[test]
#[cfg(feature = "baryx")]
fn steep_wall_does_not_hide_floor_during_support_selection() {
    for zero_mask in [false, true] {
        let mut app = scene(PhysicsBackend::Baryx);
        let world = app.world_mut().unwrap();
        let mut wall = world.spawn((
            Collider2d::Box {
                half_extents: Vec2::new(0.1, 2.),
            },
            Transform::from_xy(-0.355, 0.).with_rotation(nara_core::Quat::from_rotation_z(0.0005)),
        ));
        if zero_mask {
            wall.insert(CollisionGroups2d::new(0, 0));
        }
        world.spawn((FLOOR, Transform::from_xy(0., -0.41)));
        app.step_fixed(STEP).unwrap();
        let player = PlatformerCharacter::new(
            BALL,
            PlatformerConfig {
                margin: 0.01,
                ..Default::default()
            },
        )
        .unwrap();
        let result = app
            .world()
            .resource::<PhysicsWorld2d>()
            .move_platformer(
                &player,
                PhysicsPose2d::new(Vec2::ZERO, 0.),
                Vec2::ZERO,
                STEP,
                Default::default(),
            )
            .unwrap();
        assert!(result.grounded, "zero mask {zero_mask}");
    }
}

#[test]
fn overflowed_platformer_probes_are_errors() {
    for &backend in TEST_BACKENDS {
        let app = scene(backend);
        let physics = app.world().resource::<PhysicsWorld2d>();
        for config in [
            PlatformerConfig {
                snap_to_ground: Some(f32::MAX),
                ..Default::default()
            },
            PlatformerConfig {
                autostep: Some(PlatformerAutostep {
                    max_height: f32::MAX,
                    min_width: 1.,
                    include_dynamic_bodies: false,
                }),
                ..Default::default()
            },
            PlatformerConfig {
                autostep: Some(PlatformerAutostep {
                    max_height: 1.,
                    min_width: f32::MAX,
                    include_dynamic_bodies: false,
                }),
                ..Default::default()
            },
        ] {
            let player = PlatformerCharacter::new(BALL, config).unwrap();
            assert!(
                physics
                    .move_platformer(
                        &player,
                        PhysicsPose2d::new(Vec2::ZERO, 0.),
                        Vec2::ZERO,
                        STEP,
                        Default::default()
                    )
                    .is_err(),
                "{backend:?}"
            );
        }
    }
}

#[test]
fn sweeps_obey_sensor_and_group_filters_even_for_zero_masks() {
    let platformer = PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap();
    let top_down = TopDownCharacter::new(BALL, 0.01).unwrap();
    let start = PhysicsPose2d::new(Vec2::Y, 0.);
    let desired = Vec2::NEG_Y * 2.;
    for &backend in TEST_BACKENDS {
        for one_way in [false, true] {
            for zero_mask in [false, true] {
                let mut app = scene(backend);
                let world = app.world_mut().unwrap();
                let mut floor = world.spawn((FLOOR, Sensor2d));
                if one_way {
                    floor.insert(OneWayCollider2d::default());
                }
                if zero_mask {
                    floor.insert(CollisionGroups2d::new(1, 0));
                }
                app.step_fixed(STEP).unwrap();
                let physics = app.world().resource::<PhysicsWorld2d>();
                for (include_sensors, groups, blocked) in [
                    (false, None, false),
                    (true, None, true),
                    (true, Some(CollisionGroups2d::ALL), !zero_mask),
                ] {
                    let filter = PhysicsQueryFilter2d {
                        include_sensors,
                        groups,
                        ..Default::default()
                    };
                    let movement = physics
                        .move_platformer(&platformer, start, desired, STEP, filter)
                        .unwrap();
                    let top = physics
                        .move_top_down_character_with_filter(
                            &top_down, start, desired, STEP, filter,
                        )
                        .unwrap();
                    for translation in [movement.translation, top.translation] {
                        assert_eq!(
                            translation.y > -1.,
                            blocked,
                            "{backend:?} {one_way} {zero_mask} {filter:?} {translation:?}"
                        );
                        if !blocked {
                            assert_eq!(translation, desired);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn zero_travel_checks_posture_but_does_not_move_an_overlapping_platformer() {
    for &backend in TEST_BACKENDS {
        let mut app = scene(backend);
        let floor = app.world_mut().unwrap().spawn(FLOOR).id();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        let pose = PhysicsPose2d::new(Vec2::Y * 0.3, 0.);
        let config = PlatformerConfig::default();
        let check = |travel, exclude| {
            physics.posture_blocked_collider(
                &BALL,
                pose,
                travel,
                config,
                PhysicsQueryFilter2d {
                    exclude,
                    ..Default::default()
                }
                .into(),
                None,
            )
        };
        assert_eq!(check(Vec2::ZERO, None), Ok(true));
        assert_eq!(check(Vec2::ZERO, Some(floor)), Ok(false));
        assert_eq!(
            check(Vec2::NAN, None),
            Err(PhysicsError2d::InvalidDisplacement)
        );
        let platformer = PlatformerCharacter::new(BALL, config).unwrap();
        let movement = physics
            .move_platformer(&platformer, pose, Vec2::ZERO, STEP, Default::default())
            .unwrap();
        assert_eq!(movement.translation, Vec2::ZERO);
        assert_eq!(movement.collision_count, 0);
    }
}

#[test]
fn fixed_digest_only_tracks_character_interactions_with_registered_endpoints() {
    for &backend in TEST_BACKENDS {
        let mut app = scene(backend);
        let world = app.world_mut().unwrap();
        let platform = world.spawn((FLOOR, OneWayCollider2d::default())).id();
        let owner = world.spawn_empty().id();
        let target = world
            .spawn((RigidBody2d::Dynamic, BALL, Transform::from_xy(1., 2.)))
            .id();
        app.step_fixed(STEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let encode = |physics: &PhysicsWorld2d, tracked: &[nara_ecs::Entity]| {
            let order = |e| tracked.iter().position(|&id| id == e).map(|i| i as u64);
            let mut bytes = nara_app::FixedBytes::new(&order);
            physics.encode_solver_state(tracked, &mut bytes);
            bytes.try_finish().unwrap()
        };
        let tracked = [platform, owner, target];
        let baseline = encode(&physics, &[platform]);
        let before = encode(&physics, &tracked);
        let character = PlatformerCharacter::new(BALL, Default::default()).unwrap();
        physics
            .move_platformer_with_pass(
                &character,
                PhysicsPose2d::IDENTITY,
                Vec2::ZERO,
                STEP,
                PhysicsQueryFilter2d {
                    exclude: Some(owner),
                    ..Default::default()
                },
                Some(&OneWayPassThrough2d {
                    ignored_platforms: vec![platform],
                    ..Default::default()
                }),
            )
            .unwrap();
        let passage = encode(&physics, &tracked);
        assert_ne!(before, passage, "{backend:?}");
        assert_eq!(baseline, encode(&physics, &[platform]), "{backend:?}");
        physics
            .move_platformer_and_push(
                &character,
                PhysicsPose2d::new(Vec2::Y * 2., 0.),
                Vec2::X,
                STEP,
                Default::default(),
                CharacterPush::default(),
            )
            .unwrap();
        assert_ne!(passage, encode(&physics, &tracked), "{backend:?}");
        assert_eq!(baseline, encode(&physics, &[platform]), "{backend:?}");
    }
}

#[test]
fn pending_push_rechecks_sensor_and_locked_translation_before_application() {
    for &backend in TEST_BACKENDS {
        for (sensor, locked) in [(false, false), (true, false), (false, true)] {
            let mut app = scene(backend);
            let target = app
                .world_mut()
                .unwrap()
                .spawn((
                    RigidBody2d::Dynamic,
                    BALL,
                    Transform::from_xy(1., 0.),
                    Velocity2d::default(),
                ))
                .id();
            app.step_fixed(STEP).unwrap();
            let controller = PlatformerCharacter::new(BALL, Default::default()).unwrap();
            let world = app.world_mut().unwrap();
            let movement = world
                .resource_mut::<PhysicsWorld2d>()
                .move_platformer_and_push(
                    &controller,
                    PhysicsPose2d::IDENTITY,
                    Vec2::X,
                    Duration::from_millis(100),
                    Default::default(),
                    CharacterPush::default(),
                )
                .unwrap();
            assert!(movement.collision_count > 0);
            if sensor {
                world.entity_mut(target).insert(Sensor2d);
            }
            if locked {
                world.entity_mut(target).insert(LockedAxes2d {
                    lock_translation_x: true,
                    ..Default::default()
                });
            }
            app.step_fixed(STEP).unwrap();
            let velocity = app.world().get::<Velocity2d>(target).unwrap().linear;
            if sensor || locked {
                assert_eq!(velocity, Vec2::ZERO);
            } else {
                assert!(velocity.x > 0.);
            }
        }
    }
}
