use std::{f32::consts::FRAC_PI_2, time::Duration};

use bevy_ecs::{
    entity_disabling::Disabled,
    prelude::{IntoScheduleConfigs, MessageReader, ResMut, Resource},
};
use nara_app::{App, CoreStage, FixedTime, SpatialDiscontinuity};
use nara_asset::model::{MeshAsset, MeshAttributes};
use nara_core::{Quat, Vec3};
use nara_physics3d::{
    Ccd3d, Collider3d, CollisionEvent3d, CollisionGroups3d, ExternalForce3d, ExternalImpulse3d,
    GravityScale3d, Joint3d, JointKind3d, LockedAxes3d, Physics3dPlugin, Physics3dSet,
    PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Sensor3d,
    SensorEvent3d, Teleport3d, Velocity3d,
};
use nara_scene::components::{Collider3dSource, MeshCollider3d, MeshColliderMode};
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Transform3d};

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app
}

fn physics(app: &App) -> &PhysicsWorld3d {
    app.world().resource()
}

fn tick(app: &mut App, steps: usize) {
    for _ in 0..steps {
        app.step_fixed(STEP).unwrap();
    }
}

#[test]
fn mesh_colliders_follow_offset_bounds_reflection_and_changed_parent_scale() {
    use std::sync::Arc;

    let mesh = Arc::new(
        MeshAsset::new(
            vec![Vec3::X, Vec3::X * 2.0, Vec3::X + Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    );
    for mode in [MeshColliderMode::Bounds, MeshColliderMode::TriMesh] {
        let mut app = physics_app();
        let world = app.world_mut().unwrap();
        let parent = world
            .spawn(Transform3d {
                translation: Vec3::X * 10.0,
                scale: Vec3::new(-2.0, 3.0, 1.0),
                ..Transform3d::IDENTITY
            })
            .id();
        let entity = world
            .spawn((
                MeshCollider3d {
                    mesh: Arc::clone(&mesh),
                    mode,
                },
                ChildOf(parent),
            ))
            .id();
        let hit_at = |app: &App, x| {
            physics(app)
                .cast_ray(
                    Vec3::new(x, 0.5, 2.0),
                    -Vec3::Z,
                    3.0,
                    PhysicsQueryFilter3d::default(),
                )
                .unwrap()
        };
        tick(&mut app, 2);
        let hit = hit_at(&app, 7.5).unwrap_or_else(|| {
            panic!(
                "{mode:?} missed: {:?}, {:?}",
                physics(&app).body_error(entity),
                physics(&app).colliders().collect::<Vec<_>>()
            )
        });
        assert_eq!(hit.entity, entity);
        let expected_z = if mode == MeshColliderMode::Bounds {
            0.0005
        } else {
            0.0
        };
        assert!((hit.point.z - expected_z).abs() < 0.001);
        assert!(hit_at(&app, 9.0).is_none());

        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(parent)
            .unwrap()
            .scale
            .x = -4.0;
        tick(&mut app, 1);
        assert_eq!(hit_at(&app, 5.0).unwrap().entity, entity);
        assert!(hit_at(&app, 7.5).is_none());
    }
}

#[test]
fn authored_collision_and_motion_are_applied_before_the_first_step_and_removed_on_detach() {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3dSource {
                shape: "sphere".into(),
                radius: 0.75,
                ..Default::default()
            },
            Sensor3d,
        ))
        .id();
    tick(&mut app, 1);
    let geometry = physics(&app).colliders().next().unwrap();
    assert_eq!(geometry.entity, entity);
    assert_eq!(geometry.shape, &Collider3d::Sphere { radius: 0.75 });
    assert!(geometry.sensor);
    assert_eq!(
        app.world().get::<RigidBody3d>(entity),
        Some(&RigidBody3d::KinematicPosition)
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<(RigidBody3d, Collider3dSource)>();
    tick(&mut app, 1);
    assert!(physics(&app).body_pose(entity).is_none());
    assert!(physics(&app).colliders().next().is_none());
}

#[test]
fn authored_body_mode_edits_while_disabled_apply_on_reenable() {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody3d::default(), BALL))
        .id();
    tick(&mut app, 1);
    assert_eq!(
        physics(&app).colliders().next().unwrap().body,
        RigidBody3d::Static
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert((Disabled, RigidBody3d::KinematicPosition));
    tick(&mut app, 2);
    assert!(physics(&app).colliders().next().is_none());

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    tick(&mut app, 1);
    let collider = physics(&app).colliders().next().unwrap();
    assert_eq!(collider.entity, entity);
    assert_eq!(collider.body, RigidBody3d::KinematicPosition);
}

#[test]
fn authored_inline_collider_edits_while_disabled_apply_on_reenable() {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Collider3dSource::default())
        .id();
    tick(&mut app, 1);
    assert!(matches!(
        physics(&app).colliders().next().unwrap().shape,
        Collider3d::Cuboid { .. }
    ));

    app.world_mut().unwrap().entity_mut(entity).insert((
        Disabled,
        Collider3dSource {
            shape: "sphere".into(),
            radius: 0.75,
            ..Default::default()
        },
    ));
    tick(&mut app, 2);
    assert!(physics(&app).colliders().next().is_none());

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    tick(&mut app, 1);
    let collider = physics(&app).colliders().next().unwrap();
    assert_eq!(collider.entity, entity);
    assert_eq!(collider.shape, &Collider3d::Sphere { radius: 0.75 });
}

#[test]
fn removed_body_mode_and_invalid_collider_edits_clear_stale_physics_state() {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody3d::KinematicPosition, Collider3dSource::default()))
        .id();
    tick(&mut app, 1);
    assert_eq!(
        physics(&app).colliders().next().unwrap().body,
        RigidBody3d::KinematicPosition
    );

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<RigidBody3d>();
    tick(&mut app, 1);
    assert!(app.world().get::<RigidBody3d>(entity).is_none());
    assert_eq!(
        physics(&app).colliders().next().unwrap().body,
        RigidBody3d::Static
    );

    let world = app.world_mut().unwrap();
    let mut source = world.get_mut::<Collider3dSource>(entity).unwrap();
    source.shape = "trimesh".into();
    source.indices.0.extend([0, 1]);
    tick(&mut app, 1);
    assert!(app.world().get::<Collider3d>(entity).is_none());
    assert!(physics(&app).colliders().next().is_none());
}

#[test]
fn dynamic_pose_uses_the_fixed_delta_and_solver_authority() {
    let mut app = physics_app();
    let scale = Vec3::new(2.0, 3.0, 4.0);
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::new(8.0, 0.5, 8.0),
        },
        Transform3d::from_translation(Vec3::new(0.0, -0.5, 0.0)),
    ));
    let ball = world
        .spawn((
            BALL,
            RigidBody3d::Dynamic,
            Transform3d {
                scale,
                ..Transform3d::from_translation(Vec3::Y * 3.0)
            },
            Velocity3d {
                linear: Vec3::X,
                angular: Vec3::Y,
            },
            LockedAxes3d {
                lock_translation_x: true,
                lock_rotation_y: true,
                ..Default::default()
            },
        ))
        .id();

    app.step_fixed(Duration::from_millis(100)).unwrap();
    let velocity = app.world().get::<Velocity3d>(ball).unwrap();
    assert!((velocity.linear.y + 0.981).abs() < 0.01, "{velocity:?}");
    assert_eq!(velocity.linear.x, 0.0);
    assert_eq!(velocity.angular, Vec3::ZERO);
    let y = physics(&app).body_pose(ball).unwrap().translation.y;
    assert!((2.92..2.97).contains(&y), "{y}");

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(ball)
        .unwrap()
        .translation = Vec3::splat(100.0);
    tick(&mut app, 120);
    let transform = app.world().get::<Transform3d>(ball).unwrap();
    assert!(
        (transform.translation - Vec3::Y * 0.5).length() < 0.02,
        "{transform:?}"
    );
    assert_eq!(transform.scale, scale);
    assert_eq!(
        app.world()
            .get::<GlobalTransform3d>(ball)
            .unwrap()
            .translation(),
        transform.translation,
    );

    app.world_mut()
        .unwrap()
        .entity_mut(ball)
        .insert((Transform3d::from_translation(Vec3::Y * 3.0), Teleport3d));
    tick(&mut app, 1);
    assert!(physics(&app).body_pose(ball).unwrap().translation.y > 2.9);
    assert!(app.world().get::<Teleport3d>(ball).is_none());
}

#[test]
fn teleports_advance_spatial_discontinuity_only_when_accepted() {
    for kind in [
        None,
        Some(RigidBody3d::Static),
        Some(RigidBody3d::KinematicPosition),
        Some(RigidBody3d::KinematicVelocity),
        Some(RigidBody3d::Dynamic),
    ] {
        let mut app = physics_app();
        let mut body = app
            .world_mut()
            .unwrap()
            .spawn((Collider3d::Sphere { radius: 0.0 }, Teleport3d));
        if let Some(kind) = kind {
            body.insert(kind);
        }
        let entity = body.id();
        tick(&mut app, 1);
        assert_eq!(
            physics(&app).body_error(entity),
            Some(PhysicsError3d::InvalidCollider)
        );
        assert!(app.world().get::<Teleport3d>(entity).is_some());
        assert!(app.world().get::<SpatialDiscontinuity>(entity).is_none());

        app.world_mut().unwrap().entity_mut(entity).insert(BALL);
        tick(&mut app, 1);
        let generation = |app: &App| {
            app.world()
                .get::<SpatialDiscontinuity>(entity)
                .unwrap()
                .generation()
        };
        assert_eq!(physics(&app).body_error(entity), None);
        assert_eq!(generation(&app), 1);
        assert!(app.world().get::<Teleport3d>(entity).is_none());
        tick(&mut app, 2);
        assert_eq!(generation(&app), 1);

        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert((Transform3d::from_translation(Vec3::Y * 6.0), Teleport3d));
        tick(&mut app, 2);
        assert_eq!(generation(&app), 2);
        assert!(app.world().get::<Teleport3d>(entity).is_none());
    }
}

#[derive(Default, Resource)]
struct CollisionLog(Vec<CollisionEvent3d>, Vec<SensorEvent3d>);

fn collect_collisions(
    mut messages: MessageReader<CollisionEvent3d>,
    mut sensors: MessageReader<SensorEvent3d>,
    mut log: ResMut<CollisionLog>,
) {
    log.0.extend(messages.read().copied());
    log.1.extend(sensors.read().copied());
}

#[test]
fn parented_kinematic_pose_and_sensor_events_follow_native_lifetimes() {
    let mut app = physics_app();
    app.init_resource::<CollisionLog>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        collect_collisions.after(Physics3dSet::Step),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform3d {
            scale: Vec3::new(2.0, 3.0, 4.0),
            ..Transform3d::from_translation(Vec3::new(5.0, 0.0, 4.0))
        })
        .id();
    let local_rotation = Quat::from_rotation_x(0.3);
    let actor = world
        .spawn((
            BALL,
            RigidBody3d::KinematicPosition,
            Transform3d {
                rotation: local_rotation,
                scale: Vec3::ZERO,
                ..Transform3d::from_translation(Vec3::X)
            },
            ChildOf(parent),
            CollisionGroups3d::new(0b01, 0b10),
        ))
        .id();
    let target = Vec3::new(5.0, 0.0, 2.0);
    let sensor_groups = CollisionGroups3d::new(0b10, 0b01);
    let sensor = world
        .spawn((
            BALL,
            Sensor3d,
            Transform3d::from_translation(target),
            sensor_groups,
        ))
        .id();

    tick(&mut app, 1);
    assert!(app.world().resource::<CollisionLog>().0.is_empty());
    let parent_rotation = Quat::from_rotation_y(FRAC_PI_2);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(parent)
        .unwrap()
        .rotation = parent_rotation;
    tick(&mut app, 1);
    let pose = physics(&app).body_pose(actor).unwrap();
    assert!((pose.translation - target).length() < 0.001, "{pose:?}");
    assert!(pose.rotation.dot(parent_rotation * local_rotation).abs() > 0.9999);
    assert_eq!(
        app.world().get::<Transform3d>(actor).unwrap().translation,
        Vec3::X
    );
    tick(&mut app, 1);

    let (first, second) = (actor.min(sensor), actor.max(sensor));
    assert_eq!(
        app.world().resource::<CollisionLog>().1,
        [SensorEvent3d::Entered {
            a: first,
            b: second
        }]
    );

    let world = app.world_mut().unwrap();
    assert!(world.despawn(sensor));
    let replacement = world
        .spawn((BALL, Transform3d::from_translation(target), sensor_groups))
        .id();
    tick(&mut app, 1);
    assert!(physics(&app).body_pose(sensor).is_none());
    let log = app.world().resource::<CollisionLog>();
    assert_eq!(
        log.1,
        [
            SensorEvent3d::Entered {
                a: first,
                b: second
            },
            SensorEvent3d::Exited {
                a: first,
                b: second
            }
        ]
    );
    let (first, second) = (actor.min(replacement), actor.max(replacement));
    assert_eq!(
        log.0,
        [CollisionEvent3d::Started {
            a: first,
            b: second
        }]
    );

    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<(RigidBody3d, Collider3d)>();
    tick(&mut app, 1);
    assert!(physics(&app).body_pose(actor).is_none());
    assert_eq!(
        app.world().resource::<CollisionLog>().0.last(),
        Some(&CollisionEvent3d::Stopped {
            a: first,
            b: second
        })
    );
}

#[test]
fn invalid_body_keeps_its_impulse_queued_until_repaired() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn_empty().id();
    let impulse = ExternalImpulse3d {
        impulse: Vec3::X,
        ..Default::default()
    };
    let body = world
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            ChildOf(parent),
            impulse,
            ExternalForce3d {
                force: Vec3::Z,
                torque: Vec3::Y,
            },
            Velocity3d::default(),
        ))
        .id();

    tick(&mut app, 1);
    assert_eq!(
        physics(&app).body_error(body),
        Some(PhysicsError3d::ParentedDynamic)
    );
    assert!(physics(&app).body_pose(body).is_none());
    assert_eq!(app.world().get::<ExternalImpulse3d>(body), Some(&impulse));

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<ChildOf>();
    tick(&mut app, 1);
    assert_eq!(physics(&app).body_error(body), None);
    assert_eq!(
        app.world().get::<ExternalImpulse3d>(body),
        Some(&ExternalImpulse3d::default())
    );
    let applied = *app.world().get::<Velocity3d>(body).unwrap();
    assert!(
        applied.linear.x > 1.0 && applied.linear.z > 0.0 && applied.angular.y > 0.0,
        "{applied:?}"
    );

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<ExternalForce3d>();
    tick(&mut app, 1);
    let velocity = app.world().get::<Velocity3d>(body).unwrap();
    assert!((velocity.linear.x - applied.linear.x).abs() < 0.001);
    assert!((velocity.linear.z - applied.linear.z).abs() < 0.001);
}

#[test]
fn ccd_checks_motion_through_a_thin_wall() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    // Fast dynamic bodies sweep static colliders automatically in Rapier 0.36; use a kinematic
    // thin obstacle so Ccd3d distinguishes continuous vs discrete stepping.
    world.spawn((
        RigidBody3d::KinematicPosition,
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.025, 1.0, 5.0),
        },
    ));
    let shot = |z| {
        (
            Collider3d::Sphere { radius: 0.1 },
            RigidBody3d::Dynamic,
            Transform3d::from_translation(Vec3::new(-4.0, 0.0, z)),
            GravityScale3d(0.0),
            Velocity3d {
                linear: Vec3::X * 100.0,
                ..Default::default()
            },
        )
    };
    let continuous = world.spawn((shot(-2.0), Ccd3d)).id();
    let discrete = world.spawn(shot(2.0)).id();

    app.step_fixed(Duration::from_millis(100)).unwrap();
    let continuous = physics(&app).body_pose(continuous).unwrap().translation.x;
    let discrete = physics(&app).body_pose(discrete).unwrap().translation.x;
    assert!((-1.0..0.25).contains(&continuous), "{continuous}");
    assert!(discrete > 4.0, "{discrete}");
}

#[test]
fn fixed_joint_holds_under_gravity_and_reconnects_after_body_recreation() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((
            RigidBody3d::Static,
            Transform3d::from_translation(Vec3::Y * 3.0),
        ))
        .id();
    let start = Transform3d::from_translation(Vec3::Y * 2.0);
    let ball = world
        .spawn((RigidBody3d::Dynamic, BALL, start, Velocity3d::default()))
        .id();
    let joint = world
        .spawn(Joint3d {
            first_frame: PhysicsPose3d::new(Vec3::NEG_Y, Quat::IDENTITY),
            ..Joint3d::new(anchor, ball, JointKind3d::Fixed)
        })
        .id();

    tick(&mut app, 30);
    let held = physics(&app).body_pose(ball).unwrap().translation.y;
    assert!((held - 2.0).abs() < 0.025, "{held}");
    assert!(physics(&app).contains_joint(joint));

    app.world_mut()
        .unwrap()
        .entity_mut(anchor)
        .remove::<RigidBody3d>();
    tick(&mut app, 20);
    assert!(!physics(&app).contains_joint(joint));
    assert_eq!(
        physics(&app).joint_error(joint),
        Some(PhysicsError3d::JointBodyUnavailable(anchor))
    );
    assert!(physics(&app).body_pose(ball).unwrap().translation.y < 1.8);

    let world = app.world_mut().unwrap();
    world.entity_mut(anchor).insert(RigidBody3d::Static);
    world
        .entity_mut(ball)
        .insert((start, Teleport3d, Velocity3d::default()));
    tick(&mut app, 30);
    assert!(physics(&app).contains_joint(joint));
    assert_eq!(physics(&app).joint_error(joint), None);
    let held = physics(&app).body_pose(ball).unwrap().translation.y;
    assert!((held - 2.0).abs() < 0.025, "{held}");

    assert!(app.world_mut().unwrap().despawn(joint));
    tick(&mut app, 20);
    assert!(!physics(&app).contains_joint(joint));
    assert!(physics(&app).body_pose(ball).unwrap().translation.y < 1.8);
}

#[test]
fn prismatic_joint_leaves_only_limited_motion_on_the_frame_axis() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody3d::Static).id();
    let slider = world
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            GravityScale3d(0.0),
            ExternalForce3d {
                force: Vec3::new(4.0, 8.0, 2.0),
                ..Default::default()
            },
        ))
        .id();
    let joint = world
        .spawn(Joint3d::new(
            anchor,
            slider,
            JointKind3d::Prismatic {
                limits: Some([0.0, 0.5]),
            },
        ))
        .id();

    tick(&mut app, 90);
    assert!(physics(&app).contains_joint(joint));
    let translation = physics(&app).body_pose(slider).unwrap().translation;
    assert!((0.45..0.55).contains(&translation.x), "{translation:?}");
    assert!(
        translation.y.abs() < 0.03 && translation.z.abs() < 0.03,
        "{translation:?}"
    );
}
