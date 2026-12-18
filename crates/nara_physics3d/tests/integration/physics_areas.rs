use std::time::Duration;

use nara_app::App;
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_physics3d::{
    Collider3d, Physics3dPlugin, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d,
    PhysicsWorld3d, RigidBody3d, Teleport3d, Velocity3d,
};
use nara_reflect::Schema;
use nara_scene::{EntityIdentity, spatial::Transform3d};

const STEP: Duration = Duration::from_millis(10);

fn app(gravity: Vec3) -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(gravity)
        .unwrap();
    app
}

fn step(app: &mut App, count: usize) {
    for _ in 0..count {
        app.step_fixed(STEP).unwrap();
    }
}

fn position(app: &App, entity: Entity) -> Vec3 {
    app.world().get::<Transform3d>(entity).unwrap().translation
}

fn velocity(app: &App, entity: Entity) -> Velocity3d {
    *app.world().get::<Velocity3d>(entity).unwrap()
}

fn near(actual: f32, expected: f32, tolerance: f32) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "expected {expected} ± {tolerance}, got {actual}"
    );
}

fn ball(app: &mut App, start: Vec3, linear: Vec3) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_translation(start),
            Collider3d::Sphere { radius: 0.25 },
            RigidBody3d::Dynamic,
            Velocity3d {
                linear,
                angular: Vec3::ZERO,
            },
        ))
        .id()
}

fn reset_ball(app: &mut App, entity: Entity, start: Vec3, linear: Vec3) {
    app.world_mut().unwrap().entity_mut(entity).insert((
        Transform3d::from_translation(start),
        Teleport3d,
        Velocity3d {
            linear,
            angular: Vec3::ZERO,
        },
    ));
}

use nara_ecs::{MessageCursor, Messages};
use nara_physics3d::{
    Buoyancy3d, CollisionGroups3d, CollisionLayerMask, Damping3d, ExternalForce3d, GravityScale3d,
    MassProperties3d, PhysicsArea3d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode as Mode,
    PointGravity3d, Sensor3d,
};

fn area(app: &mut App, settings: PhysicsArea3d, center: Vec3, half_extents: Vec3) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            settings,
            Sensor3d,
            Collider3d::Cuboid { half_extents },
            Transform3d::from_translation(center),
        ))
        .id()
}

fn area_events(
    app: &App,
    reader: &mut MessageCursor<PhysicsAreaEvent3d>,
) -> Vec<PhysicsAreaEvent3d> {
    reader
        .read(app.world().resource::<Messages<PhysicsAreaEvent3d>>())
        .copied()
        .collect()
}

#[test]
fn priority_resolves_each_property_and_breaks_ties_by_entity_order() {
    let mut app = app(Vec3::NEG_Y * 10.0);
    let high = PhysicsArea3d {
        priority: 20,
        gravity: Some(Vec3::Y * 2.0),
        angular_damping: Some(2.0),
        ..Default::default()
    };
    area(&mut app, high, Vec3::ZERO, Vec3::splat(3.0));
    let middle = PhysicsArea3d {
        priority: 10,
        gravity: Some(Vec3::Y * 5.0),
        angular_damping_mode: Mode::ReplaceAndStop,
        angular_damping: Some(3.0),
        ..Default::default()
    };
    let mut tied = [
        area(&mut app, middle, Vec3::ZERO, Vec3::splat(3.0)),
        area(&mut app, middle, Vec3::ZERO, Vec3::splat(3.0)),
    ];
    tied.sort_unstable();
    let [replace, tie] = tied;
    assert_eq!(replace.generation(), tie.generation());
    app.world_mut()
        .unwrap()
        .entity_mut(tie)
        .insert(PhysicsArea3d {
            gravity_mode: Mode::Replace,
            gravity: Some(Vec3::Y * 100.0),
            ..middle
        });
    area(
        &mut app,
        PhysicsArea3d {
            gravity: Some(Vec3::Y * 7.0),
            angular_damping: Some(40.0),
            ..Default::default()
        },
        Vec3::ZERO,
        Vec3::splat(3.0),
    );
    let body = ball(&mut app, Vec3::ZERO, Vec3::ZERO);
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(GravityScale3d(2.0));
    for (mode, expected) in [
        (Mode::ReplaceAndStop, 7.0),
        (Mode::Replace, 14.0),
        (Mode::Combine, -6.0),
    ] {
        let world = app.world_mut().unwrap();
        world
            .get_mut::<PhysicsArea3d>(replace)
            .unwrap()
            .gravity_mode = mode;
        if mode == Mode::Combine {
            world.get_mut::<PhysicsArea3d>(tie).unwrap().gravity = None;
        }
        *world.get_mut::<Velocity3d>(body).unwrap() = Velocity3d {
            linear: Vec3::ZERO,
            angular: Vec3::Z,
        };
        step(&mut app, 1);
        near(
            velocity(&app, body).linear.y,
            expected * STEP.as_secs_f32(),
            0.0002,
        );
        near(
            velocity(&app, body).angular.z,
            1.0 / (1.0 + 5.0 * STEP.as_secs_f32()),
            0.0002,
        );
    }
}

#[test]
fn equal_priority_prefers_entity_order_when_an_earlier_index_is_reused() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let mut slots = [world.spawn_empty().id(), world.spawn_empty().id()];
    slots.sort_unstable_by_key(|entity| entity.index_u32());
    let [reusable, earlier] = slots;
    let reused = world.despawn_no_free(reusable).unwrap();
    world.spawn_empty_at(reused).unwrap();
    for (entity, gravity) in [(earlier, 2.0), (reused, 5.0)] {
        world.entity_mut(entity).insert((
            PhysicsArea3d {
                gravity_mode: Mode::ReplaceAndStop,
                gravity: Some(Vec3::Y * gravity),
                ..Default::default()
            },
            Sensor3d,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(3.0),
            },
        ));
    }
    assert_eq!(reused.index_u32(), reusable.index_u32());
    assert!(reused.index_u32() < earlier.index_u32());
    assert_ne!(reused.generation(), earlier.generation());
    assert!(earlier < reused);
    let body = ball(&mut app, Vec3::ZERO, Vec3::ZERO);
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
        let mut app = app(Vec3::ZERO);
        let center = Vec3::X * 5.0;
        let mut spawn = [(low_id, 2.0), (high_id, 5.0)];
        if reverse {
            spawn.reverse();
        }
        let mut fields = spawn.map(|(id, gravity)| {
            let field = area(
                &mut app,
                PhysicsArea3d {
                    gravity_mode: Mode::ReplaceAndStop,
                    gravity: Some(Vec3::Y * gravity),
                    ..Default::default()
                },
                center,
                Vec3::ONE,
            );
            app.world_mut().unwrap().entity_mut(field).insert(id);
            if extra {
                area(
                    &mut app,
                    PhysicsArea3d::default(),
                    Vec3::Y * 100.0,
                    Vec3::ONE,
                );
            }
            (id.0, field)
        });
        fields.sort_unstable_by_key(|&(id, _)| id);
        let [(_, low), (_, high)] = fields;
        let body = ball(&mut app, center, Vec3::ZERO);
        let filter = PhysicsQueryFilter3d {
            include_sensors: true,
            exclude: Some(body),
            ..Default::default()
        };
        let check = |app: &mut App, winner, other, gravity| {
            *app.world_mut()
                .unwrap()
                .get_mut::<Velocity3d>(body)
                .unwrap() = Velocity3d::default();
            step(app, 1);
            near(
                velocity(app, body).linear.y,
                gravity * STEP.as_secs_f32(),
                0.0002,
            );
            let physics = app.world().resource::<PhysicsWorld3d>();
            let hits = physics
                .cast_ray_all(Vec3::ZERO, Vec3::X, 4.0, filter)
                .unwrap();
            assert_eq!(
                hits.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
                [winner, other]
            );
            assert_eq!(
                physics.cast_ray(Vec3::ZERO, Vec3::X, 4.0, filter).unwrap(),
                Some(hits[0])
            );
            assert_eq!(
                physics
                    .project_point(Vec3::ZERO, true, filter)
                    .unwrap()
                    .unwrap()
                    .entity,
                winner
            );
            assert_eq!(
                physics
                    .cast_shape(
                        &Collider3d::Sphere { radius: 0.25 },
                        PhysicsPose3d::IDENTITY,
                        Vec3::X * 10.0,
                        filter
                    )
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
    let mut app = app(Vec3::ZERO);
    let field = area(
        &mut app,
        PhysicsArea3d {
            gravity_mode: Mode::Replace,
            point_gravity: Some(PointGravity3d {
                center_offset: (Vec3::X + Vec3::Y) * f32::MAX,
                strength: 5.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        Vec3::ZERO,
        Vec3::splat(3.0),
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(field)
        .unwrap()
        .rotation = nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
    let body = ball(&mut app, Vec3::ZERO, Vec3::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, 0.0, 0.00001);
    near(velocity(&app, body).linear.y, 0.05, 0.00001);
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().body_error(body),
        None
    );
}

#[test]
fn local_gravity_flips_and_point_gravity_attracts_or_repels_with_a_distance_floor() {
    let mut app = app(Vec3::NEG_Y * 10.0);
    let field = area(
        &mut app,
        PhysicsArea3d {
            gravity_mode: Mode::Replace,
            gravity: Some(Vec3::Y * 3.0),
            point_gravity: Some(PointGravity3d {
                center_offset: Vec3::X * 0.25,
                strength: 2.0,
                unit_distance: 1.0,
                min_distance: 0.5,
            }),
            ..Default::default()
        },
        Vec3::ZERO,
        Vec3::splat(3.0),
    );
    let body = ball(&mut app, Vec3::X * 0.5, Vec3::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, -0.08, 0.0002);
    near(velocity(&app, body).linear.y, 0.03, 0.0002);
    app.world_mut()
        .unwrap()
        .get_mut::<PhysicsArea3d>(field)
        .unwrap()
        .point_gravity
        .as_mut()
        .unwrap()
        .strength = -2.0;
    reset_ball(&mut app, body, Vec3::X * 0.5, Vec3::ZERO);
    step(&mut app, 1);
    near(velocity(&app, body).linear.x, 0.08, 0.0002);
    reset_ball(&mut app, body, Vec3::X * 0.25, Vec3::ZERO);
    step(&mut app, 1);
    assert_eq!(velocity(&app, body).linear.x, 0.0);
}

#[test]
fn authored_damping_gravity_and_external_force_are_restored_bit_exactly_on_the_exit_step() {
    for exit in [Exit::Teleport, Exit::Disable, Exit::Remove, Exit::Despawn] {
        let mut app = app(Vec3::NEG_Y * 10.0);
        let field = area(
            &mut app,
            PhysicsArea3d {
                gravity_mode: Mode::Replace,
                gravity: Some(Vec3::Y * 10.0),
                linear_damping_mode: Mode::Replace,
                linear_damping: Some(40.0),
                angular_damping_mode: Mode::Replace,
                angular_damping: Some(30.0),
                ..Default::default()
            },
            Vec3::ZERO,
            Vec3::splat(4.0),
        );
        let body = ball(&mut app, Vec3::ZERO, Vec3::X);
        let control = ball(&mut app, Vec3::X * 30.0, Vec3::X);
        app.world_mut()
            .unwrap()
            .get_mut::<Velocity3d>(body)
            .unwrap()
            .angular = Vec3::Z;
        let mut reader = MessageCursor::default();
        step(&mut app, 1);
        assert_eq!(
            area_events(&app, &mut reader),
            [PhysicsAreaEvent3d::Entered { area: field, body }]
        );
        assert!(velocity(&app, body).linear.y > 0.0);
        assert!(velocity(&app, body).linear.x < 0.8);
        let damping = Damping3d {
            linear: 3.25,
            angular: 2.125,
        };
        let gravity = GravityScale3d(1.75);
        let force = ExternalForce3d {
            force: Vec3::X * 0.5,
            torque: Vec3::ZERO,
        };
        for entity in [body, control] {
            app.world_mut()
                .unwrap()
                .entity_mut(entity)
                .insert((damping, gravity, force));
        }
        step(&mut app, 1);
        assert!(velocity(&app, body).linear.y > 0.0);
        let exit_velocity = velocity(&app, body);
        let world = app.world_mut().unwrap();
        // For area edits the affected body stays clean, so dirty sync cannot mask stale overrides.
        *world.get_mut::<Velocity3d>(control).unwrap() = exit_velocity;
        match exit {
            Exit::Teleport => {
                world.entity_mut(body).insert(Teleport3d);
                world.get_mut::<Transform3d>(body).unwrap().translation = Vec3::X * 12.0;
            }
            Exit::Disable => world.get_mut::<PhysicsArea3d>(field).unwrap().enabled = false,
            Exit::Remove => {
                world.entity_mut(field).remove::<PhysicsArea3d>();
            }
            Exit::Despawn => {
                assert!(world.despawn(field));
            }
        }
        step(&mut app, 1);
        assert_eq!(
            area_events(&app, &mut reader),
            [PhysicsAreaEvent3d::Exited { area: field, body }]
        );
        assert_eq!(
            velocity_bits(velocity(&app, body)),
            velocity_bits(velocity(&app, control))
        );
        assert_eq!(app.world().get::<Damping3d>(body), Some(&damping));
        assert_eq!(app.world().get::<GravityScale3d>(body), Some(&gravity));
        assert_eq!(app.world().get::<ExternalForce3d>(body), Some(&force));
        step(&mut app, 4);
        assert!(area_events(&app, &mut reader).is_empty());
        let body_velocity = velocity(&app, body);
        let control_velocity = velocity(&app, control);
        assert_eq!(
            body_velocity.linear.to_array().map(f32::to_bits),
            control_velocity.linear.to_array().map(f32::to_bits)
        );
        // The two bodies accumulated different orientations before the exit.
        near(body_velocity.angular.z, control_velocity.angular.z, 0.00001);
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
    let mut app = app(Vec3::ZERO);
    let field = area(
        &mut app,
        PhysicsArea3d {
            wind_acceleration: Vec3::X,
            ..Default::default()
        },
        Vec3::ZERO,
        Vec3::splat(0.5),
    );
    let body = ball(&mut app, Vec3::X * 0.6, Vec3::X * 30.0);
    let mut reader = MessageCursor::default();
    step(&mut app, 1);
    assert!(position(&app, body).x > 0.75);
    assert_eq!(
        area_events(&app, &mut reader),
        [
            PhysicsAreaEvent3d::Entered { area: field, body },
            PhysicsAreaEvent3d::Exited { area: field, body },
        ]
    );
    let crossing_velocity = velocity_bits(velocity(&app, body));
    step(&mut app, 1);
    assert_eq!(velocity_bits(velocity(&app, body)), crossing_velocity);
    assert!(area_events(&app, &mut reader).is_empty());
}

#[test]
fn wind_and_messages_follow_exact_sensor_overlap_and_membership() {
    let mut app = app(Vec3::ZERO);
    let field = app
        .world_mut()
        .unwrap()
        .spawn((
            Sensor3d,
            Collider3d::Sphere { radius: 1.0 },
            PhysicsArea3d {
                affected_layers: CollisionLayerMask(1),
                wind_acceleration: Vec3::X * 8.0,
                ..Default::default()
            },
        ))
        .id();
    let included = ball(&mut app, Vec3::X * -0.75, Vec3::ZERO);
    let excluded = ball(&mut app, Vec3::X * 0.5, Vec3::ZERO);
    let aabb_only = ball(&mut app, Vec3::X + Vec3::Y, Vec3::ZERO);
    let world = app.world_mut().unwrap();
    for entity in [included, aabb_only] {
        world
            .entity_mut(entity)
            .insert(CollisionGroups3d::new(1, u32::MAX));
    }
    world
        .entity_mut(excluded)
        .insert(CollisionGroups3d::new(2, u32::MAX));
    world
        .entity_mut(included)
        .insert(MassProperties3d::mass(3.0));
    step(&mut app, 1);
    near(velocity(&app, included).linear.x, 0.08, 0.0002);
    assert_eq!(velocity(&app, excluded).linear, Vec3::ZERO);
    assert_eq!(velocity(&app, aabb_only).linear, Vec3::ZERO);
    let mut reader = MessageCursor::default();
    assert_eq!(
        area_events(&app, &mut reader),
        [PhysicsAreaEvent3d::Entered {
            area: field,
            body: included
        }]
    );
    app.world_mut()
        .unwrap()
        .entity_mut(included)
        .insert(CollisionGroups3d::new(2, u32::MAX));
    step(&mut app, 1);
    assert_eq!(
        area_events(&app, &mut reader),
        [PhysicsAreaEvent3d::Exited {
            area: field,
            body: included
        }]
    );
    near(velocity(&app, included).linear.x, 0.08, 0.0002);
}

#[test]
fn buoyancy_floats_light_bodies_and_slows_spin_while_dense_bodies_sink() {
    let mut app = app(Vec3::Y * -10.0);
    area(
        &mut app,
        PhysicsArea3d {
            buoyancy: Some(Buoyancy3d {
                linear_drag: 14.0,
                angular_drag: 4.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        Vec3::Y * -2.0,
        Vec3::splat(2.0),
    );
    let light = ball(&mut app, Vec3::X * -1.0 + Vec3::Y * -0.75, Vec3::ZERO);
    let dense = ball(&mut app, Vec3::X + Vec3::Y * -0.75, Vec3::ZERO);
    let world = app.world_mut().unwrap();
    world
        .entity_mut(light)
        .insert(MassProperties3d::density(0.5));
    world
        .entity_mut(dense)
        .insert(MassProperties3d::density(2.0));
    world.get_mut::<Velocity3d>(light).unwrap().angular = Vec3::Z;
    step(&mut app, 450);
    near(position(&app, light).y, 0.0, 0.015);
    near(velocity(&app, light).linear.y, 0.0, 0.02);
    near(velocity(&app, light).angular.z, 0.0, 0.002);
    assert!(position(&app, dense).y < -2.0);
}

#[test]
fn invalid_areas_report_diagnostics_and_repair_without_poisoning_the_world() {
    let mut app = app(Vec3::ZERO);
    let settings = PhysicsArea3d {
        linear_damping: Some(f32::NAN),
        ..Default::default()
    };
    let field = area(&mut app, settings, Vec3::ZERO, Vec3::splat(3.0));
    let auto_sensor = app
        .world_mut()
        .unwrap()
        .spawn((PhysicsArea3d::default(), Collider3d::sphere(2.0)))
        .id();
    assert!(app.world().get::<Sensor3d>(auto_sensor).is_some());
    let missing_sensor = app
        .world_mut()
        .unwrap()
        .spawn((
            PhysicsArea3d::default(),
            Collider3d::sphere(2.0),
            Transform3d::from_translation(Vec3::X * 10.0),
        ))
        .remove::<Sensor3d>()
        .id();
    let body = ball(&mut app, Vec3::ZERO, Vec3::X);
    step(&mut app, 1);
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        physics.body_error(field),
        Some(PhysicsError3d::InvalidPhysicsArea)
    );
    assert_eq!(
        physics.body_error(missing_sensor),
        Some(PhysicsError3d::AreaRequiresSensor)
    );
    assert_eq!(physics.body_error(auto_sensor), None);
    assert!(
        physics
            .colliders()
            .any(|collider| collider.entity == auto_sensor && collider.sensor)
    );
    assert_eq!(velocity(&app, body).linear, Vec3::X);
    let repaired = PhysicsArea3d {
        linear_damping: Some(10.0),
        buoyancy: Some(Buoyancy3d {
            surface_y: Some(0.1),
            ..Default::default()
        }),
        point_gravity: Some(PointGravity3d::default()),
        ..Default::default()
    };
    let bytes = repaired.encode_postcard().unwrap();
    assert_eq!(PhysicsArea3d::decode_postcard(&bytes).unwrap(), repaired);
    app.world_mut().unwrap().entity_mut(field).insert(repaired);
    step(&mut app, 1);
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().body_error(field),
        None
    );
    assert!(velocity(&app, body).linear.x < 0.95);
}

#[test]
fn overlapping_area_runs_repeat_bit_for_bit() {
    fn run() -> Vec<([u32; 3], [u32; 6], Vec<PhysicsAreaEvent3d>)> {
        let mut app = app(Vec3::NEG_Y * 10.0);
        let mut reader = MessageCursor::default();
        for (priority, mode, acceleration) in [
            (5, Mode::Combine, 1.25),
            (3, Mode::Replace, 7.0),
            (3, Mode::Replace, -6.0),
            (1, Mode::Combine, 0.75),
        ] {
            area(
                &mut app,
                PhysicsArea3d {
                    priority,
                    gravity_mode: mode,
                    gravity: Some(Vec3::Y * acceleration),
                    point_gravity: Some(PointGravity3d {
                        center_offset: Vec3::Y,
                        strength: acceleration,
                        unit_distance: 1.0,
                        ..Default::default()
                    }),
                    buoyancy: Some(Buoyancy3d {
                        surface_y: Some(0.25),
                        linear_drag: 1.0,
                        ..Default::default()
                    }),
                    wind_acceleration: Vec3::X * -2.0,
                    ..Default::default()
                },
                Vec3::ZERO,
                Vec3::splat(2.0),
            );
        }
        let body = ball(&mut app, Vec3::X * -3.0, Vec3::X * 5.0);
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
            .any(|event| matches!(event, PhysicsAreaEvent3d::Entered { .. }))
    }));
    assert!(trajectory.iter().any(|(_, _, events)| {
        events
            .iter()
            .any(|event| matches!(event, PhysicsAreaEvent3d::Exited { .. }))
    }));
    assert_eq!(trajectory, run());
}

fn velocity_bits(velocity: Velocity3d) -> [u32; 6] {
    let [x, y, z] = velocity.linear.to_array();
    let [rx, ry, rz] = velocity.angular.to_array();
    [x, y, z, rx, ry, rz].map(f32::to_bits)
}
