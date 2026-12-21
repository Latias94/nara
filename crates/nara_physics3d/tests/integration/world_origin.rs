use std::time::Duration;

use nara_app::App;
use nara_core::{Quat, Vec3};
use nara_ecs::{Component, Disabled, Entity, Message, MessageCursor, Messages};
use nara_physics3d::{
    Buoyancy3d, Collider3d, CollisionEvent3d, ContactEvent3d, ExternalForceAtPoint3d,
    ExternalImpulseAtPoint3d, MassProperties3d, Physics3dPlugin, PhysicsArea3d, PhysicsWorld3d,
    RayHit3d, RigidBody3d, Sensor3d, SensorEvent3d, VehicleWheelState3d, Velocity3d,
};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{
        ChildOf, DAffine3, GlobalTransform, SpatialAffineOverride, SpatialPlugin, Transform,
    },
};

const STEP: Duration = Duration::from_millis(20);
const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };
const FAR: f32 = 50_000.0;

fn app(gravity: Vec3) -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin)).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(gravity)
        .unwrap();
    app
}

fn step(app: &mut App) {
    app.step_fixed(STEP).unwrap();
}

fn rebase(app: &mut App, delta: Vec3) {
    let world = app.world_mut().unwrap();
    let generation = world.resource::<WorldOriginOffset3d>().generation;
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_translation(delta)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().generation,
        generation + 1
    );
    assert!(world.despawn(anchor));
}

fn messages<M: Message>(app: &App) -> &Messages<M> {
    app.world().resource()
}

fn read<M: Message + Copy>(app: &App, cursor: &mut MessageCursor<M>) -> Vec<M> {
    cursor.read(messages(app)).copied().collect()
}

fn physics(app: &App) -> &PhysicsWorld3d {
    app.world().resource()
}

#[test]
fn compound_aabb_keeps_asymmetric_and_wide_span_endpoints_after_rebase() {
    use nara_physics3d::{CompoundCollider3d, PhysicsPose3d};
    let delta = Vec3::Y * FAR;
    for max in [1.9, 8192.0, 131072.0, 2_097_152.0] {
        let mut app = app(Vec3::ZERO);
        let compound = CompoundCollider3d::new([
            (PhysicsPose3d::IDENTITY, Collider3d::sphere(0.1)),
            (
                PhysicsPose3d::new(Vec3::X * (max - 0.5), Quat::IDENTITY),
                Collider3d::sphere(0.5),
            ),
        ])
        .unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((compound, Transform::from_translation(delta)))
            .id();
        step(&mut app);
        let check = |app: &App, center: Vec3| {
            for x in [-0.1, max] {
                let point = center + Vec3::X * x;
                assert_eq!(
                    physics(app)
                        .overlap_aabb(point, point, Default::default())
                        .unwrap(),
                    [entity],
                    "{max}"
                );
            }
            let outside = center + Vec3::X * (-0.1_f32).next_down();
            assert!(
                physics(app)
                    .overlap_aabb(outside, outside, Default::default())
                    .unwrap()
                    .is_empty()
            );
        };
        check(&app, delta);
        rebase(&mut app, delta);
        check(&app, Vec3::ZERO);
        // This exact rotation maps X to Y, preserving the endpoint at -0.1.
        let rotation = Quat::from_xyzw(0.5, 0.5, 0.5, 0.5);
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(Transform::from_rotation(rotation));
        step(&mut app);
        let point = Vec3::NEG_Y * 0.1;
        assert_eq!(
            physics(&app)
                .overlap_aabb(point, point, Default::default())
                .unwrap(),
            [entity],
            "rotated {max}"
        );
    }
}

#[test]
fn aabb_follows_the_rebased_scene_between_fixed_ticks() {
    let mut app = app(Vec3::ZERO);
    let delta = Vec3::new(FAR, -FAR, FAR);
    let center = delta + Vec3::new(1.0, 2.0, 3.0);
    let (target, actor) = spawn_pair(&mut app, false, center, Vec3::Z * 2.0);
    step(&mut app);
    let query = |app: &App, p: Vec3| {
        physics(app)
            .overlap_aabb(p - Vec3::ONE, p + Vec3::ONE, Default::default())
            .unwrap()
    };
    assert_eq!(query(&app, center), [target]);
    rebase(&mut app, delta);
    assert!(query(&app, center).is_empty());
    assert_eq!(query(&app, center - delta), [target]);
    assert_eq!(query(&app, center - delta + Vec3::Z * 2.0), [actor]);
}

fn pair(first: Entity, second: Entity) -> (Entity, Entity) {
    (first.min(second), first.max(second))
}

fn spawn_pair(app: &mut App, sensor: bool, center: Vec3, separation: Vec3) -> (Entity, Entity) {
    let world = app.world_mut().unwrap();
    let mut target = world.spawn((BALL, Transform::from_translation(center)));
    if sensor {
        target.insert(Sensor3d);
    }
    let target = target.id();
    let actor = world
        .spawn((
            BALL,
            RigidBody3d::KinematicVelocity,
            Transform::from_translation(center + separation),
            Velocity3d::default(),
        ))
        .id();
    (target, actor)
}

fn check_last_substep_edges(is_sensor: bool) {
    let mut app = app(Vec3::ZERO);
    let (target, actor) = spawn_pair(&mut app, is_sensor, Vec3::X * FAR, Vec3::Z * 2.0);
    let (first, second) = pair(target, actor);
    let mut contacts = MessageCursor::<ContactEvent3d>::default();
    let mut collisions = MessageCursor::<CollisionEvent3d>::default();
    let mut sensors = MessageCursor::<SensorEvent3d>::default();
    let velocity = |app: &mut App, linear| {
        *app.world_mut()
            .unwrap()
            .get_mut::<Velocity3d>(actor)
            .unwrap() = Velocity3d {
            linear,
            ..Default::default()
        };
    };

    step(&mut app);
    assert!(physics(&app).contacts_with(actor).is_empty());
    velocity(&mut app, Vec3::NEG_Z * 75.0);
    step(&mut app);
    assert!(
        physics(&app)
            .body_pose(actor)
            .unwrap()
            .translation
            .abs_diff_eq(Vec3::new(FAR, 0.0, 0.5), 1.0e-5)
    );
    assert!(read(&app, &mut contacts).is_empty());
    assert!(physics(&app).contacts_with(actor).is_empty());

    rebase(&mut app, Vec3::X * FAR);
    assert_eq!(physics(&app).contacts_with(actor).len(), 1);
    assert!(read(&app, &mut contacts).is_empty());
    assert!(read(&app, &mut collisions).is_empty());
    assert!(read(&app, &mut sensors).is_empty());

    rebase(&mut app, Vec3::X * -8192.0);
    velocity(&mut app, Vec3::ZERO);
    step(&mut app);
    let starts = read(&app, &mut contacts);
    assert_eq!(starts.len(), usize::from(!is_sensor));
    for start in &starts {
        assert!(start.started);
        assert_eq!((start.a, start.b), (first, second));
        assert_eq!(start.point - Vec3::X * 8192.0, Vec3::Z * 0.25);
    }
    let overlaps = physics(&app).contacts_with(actor);
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0].is_sensor, is_sensor);
    assert_eq!(overlaps[0].point - Vec3::X * 8192.0, Vec3::Z * 0.25);
    assert_eq!(
        read(&app, &mut collisions),
        &[CollisionEvent3d::Started {
            a: first,
            b: second
        }][..usize::from(!is_sensor)]
    );
    let entries = [SensorEvent3d::Entered {
        a: first,
        b: second,
    }];
    assert_eq!(read(&app, &mut sensors), &entries[..usize::from(is_sensor)]);

    assert_eq!(physics(&app).contacts_with(actor).len(), 1);
    assert!(read(&app, &mut contacts).is_empty());
    assert!(read(&app, &mut collisions).is_empty());
    assert!(read(&app, &mut sensors).is_empty());

    velocity(&mut app, Vec3::Z * 75.0);
    step(&mut app);
    assert!(physics(&app).body_pose(actor).unwrap().translation.z > 1.5);
    assert!(read(&app, &mut contacts).is_empty());
    rebase(&mut app, Vec3::X * 8192.0);
    assert!(physics(&app).contacts_with(actor).is_empty());
    assert!(read(&app, &mut contacts).is_empty());
    assert!(read(&app, &mut collisions).is_empty());
    assert!(read(&app, &mut sensors).is_empty());

    velocity(&mut app, Vec3::ZERO);
    step(&mut app);
    assert_eq!(
        read(&app, &mut contacts),
        starts
            .into_iter()
            .map(|start| ContactEvent3d {
                point: start.point - Vec3::X * 8192.0,
                started: false,
                ..start
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(
        read(&app, &mut collisions),
        &[CollisionEvent3d::Stopped {
            a: first,
            b: second
        }][..usize::from(!is_sensor)]
    );
    let exits = [SensorEvent3d::Exited {
        a: first,
        b: second,
    }];
    assert_eq!(read(&app, &mut sensors), &exits[..usize::from(is_sensor)]);

    step(&mut app);
    assert!(read(&app, &mut contacts).is_empty());
    assert!(read(&app, &mut collisions).is_empty());
    assert!(read(&app, &mut sensors).is_empty());
}

#[test]
fn rebase_defers_last_substep_sensor_edges_to_the_next_tick() {
    check_last_substep_edges(true);
}

#[test]
fn rebase_defers_last_substep_solid_edges_to_the_next_tick() {
    check_last_substep_edges(false);
}

#[test]
fn rebase_translates_the_latest_tick_contacts_without_republishing() {
    let mut app = app(Vec3::ZERO);
    let center = Vec3::new(FAR, 2048.0, 4096.0);
    spawn_pair(&mut app, false, center + Vec3::Y * 3.0, Vec3::Z * 0.5);
    step(&mut app);
    let (target, actor) = spawn_pair(&mut app, false, center, Vec3::Z * 0.25);
    step(&mut app);

    let collect = |app: &App| {
        MessageCursor::default()
            .read_with_id(messages::<ContactEvent3d>(app))
            .map(|(event, id)| (*event, id))
            .collect::<Vec<_>>()
    };
    let before = collect(&app);
    assert_eq!(before.len(), 1);
    assert_eq!(
        messages::<ContactEvent3d>(&app)
            .iter_current_update_messages()
            .count(),
        0
    );
    let mut caught_up = messages::<ContactEvent3d>(&app).get_cursor_current();
    let mut shifted = before.clone();
    for delta in [center, Vec3::new(-8192.0, 2048.0, 4096.0)] {
        rebase(&mut app, delta);
        for (event, _) in &mut shifted {
            event.point -= delta;
        }
        assert_eq!(collect(&app), shifted);
        assert!(read(&app, &mut caught_up).is_empty());
    }

    let entered = shifted
        .into_iter()
        .map(|(event, _)| event)
        .find(|event| (event.a, event.b) == pair(target, actor))
        .unwrap();
    assert!(app.world_mut().unwrap().despawn(target));
    step(&mut app);
    assert_eq!((entered.a, entered.b), pair(target, actor));
    assert_eq!(
        read(&app, &mut caught_up),
        [ContactEvent3d {
            started: false,
            ..entered
        }]
    );
}

#[test]
fn disabled_force_impulse_and_wheel_points_stay_in_the_current_basis() {
    #[derive(Component)]
    #[component(storage = "SparseSet")]
    struct CustomDisabled;

    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<CustomDisabled>();
    let offset = Vec3::new(FAR, 2048.0, 0.0);
    let point = offset + Vec3::Z * 2.0;
    let body = world
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Transform::from_translation(point),
            Velocity3d::default(),
            ExternalForceAtPoint3d {
                force: Vec3::X,
                point,
            },
            ExternalImpulseAtPoint3d {
                impulse: Vec3::X,
                point,
            },
            CustomDisabled,
        ))
        .id();
    let hit = RayHit3d {
        entity: body,
        distance: 0.5,
        point: point + Vec3::NEG_Y,
        normal: Vec3::Y,
    };
    let wheel = world
        .spawn((
            Disabled,
            CustomDisabled,
            VehicleWheelState3d {
                active: true,
                contact: Some(hit),
                ..Default::default()
            },
        ))
        .id();
    step(&mut app);
    assert!(physics(&app).body_pose(body).is_none());
    rebase(&mut app, offset);

    let world = app.world_mut().unwrap();
    assert_eq!(
        world.get::<ExternalForceAtPoint3d>(body),
        Some(&ExternalForceAtPoint3d {
            force: Vec3::X,
            point: point - offset,
        })
    );
    assert_eq!(
        world.get::<ExternalImpulseAtPoint3d>(body),
        Some(&ExternalImpulseAtPoint3d {
            impulse: Vec3::X,
            point: point - offset,
        })
    );
    assert_eq!(
        world.get::<VehicleWheelState3d>(wheel).unwrap().contact,
        Some(RayHit3d {
            point: hit.point - offset,
            ..hit
        })
    );
    world.entity_mut(body).remove::<CustomDisabled>();
    step(&mut app);
    let velocity = *app.world().get::<Velocity3d>(body).unwrap();
    assert!(velocity.linear.x > 0.0);
    assert_eq!(velocity.angular, Vec3::ZERO);
    assert_eq!(
        app.world().get::<ExternalImpulseAtPoint3d>(body),
        Some(&ExternalImpulseAtPoint3d::default())
    );
}

#[test]
fn explicit_buoyancy_surface_remains_absolute_across_vertical_rebase() {
    fn run(altitude: f32) -> (Velocity3d, Velocity3d) {
        let mut app = app(Vec3::NEG_Y * 10.0);
        let world = app.world_mut().unwrap();
        let fluid = PhysicsArea3d {
            buoyancy: Some(Buoyancy3d {
                surface_y: Some(altitude),
                linear_drag: 12.0,
                angular_drag: 8.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let water = world
            .spawn((
                fluid,
                Sensor3d,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(4.0),
                },
                Transform::from_xyz(0.0, altitude, 0.0),
            ))
            .id();
        let body = world
            .spawn((
                BALL,
                RigidBody3d::Dynamic,
                MassProperties3d::density(0.5),
                Transform::from_xyz(0.0, altitude, 0.0),
                Velocity3d {
                    linear: Vec3::X,
                    angular: Vec3::Z,
                },
            ))
            .id();
        step(&mut app);
        if altitude != 0.0 {
            rebase(&mut app, Vec3::Y * altitude);
        }
        step(&mut app);
        let existing = *app.world().get::<Velocity3d>(body).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.get::<PhysicsArea3d>(water), Some(&fluid));
        let mut water = world.entity_mut(water);
        water.remove::<PhysicsArea3d>();
        water.insert(fluid);
        step(&mut app);
        (existing, *app.world().get::<Velocity3d>(body).unwrap())
    }

    let (control, control_replaced) = run(0.0);
    let (rebased, rebased_replaced) = run(FAR);
    assert!(control.linear.y.abs() < 1.0e-5);
    assert!(control.linear.x < 0.9);
    assert!(control.angular.z < 0.9);
    for (expected, actual) in [(control, rebased), (control_replaced, rebased_replaced)] {
        assert!(actual.linear.abs_diff_eq(expected.linear, 1.0e-5));
        assert!(actual.angular.abs_diff_eq(expected.angular, 1.0e-5));
    }
}

#[test]
fn rebase_recomposes_committed_static_and_kinematic_child_positions() {
    #[derive(Component)]
    struct CustomDisabled;

    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<CustomDisabled>();
    let root = world
        .spawn((Transform::from_xyz(FAR, 0.0, 0.0), CustomDisabled))
        .id();
    let branch = world.spawn(ChildOf(root)).id();
    let bodies = [RigidBody3d::Static, RigidBody3d::KinematicPosition].map(|kind| {
        world
            .spawn((kind, ChildOf(branch), Transform::from_xyz(0.0018, 2.0, 0.0)))
            .id()
    });
    step(&mut app);
    for body in bodies {
        assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, FAR);
    }
    rebase(&mut app, Vec3::X * FAR);
    for body in bodies {
        let position = physics(&app).body_pose(body).unwrap().translation;
        assert_eq!(position, Vec3::new(0.0018, 2.0, 0.0));
        assert_eq!(
            app.world()
                .get::<GlobalTransform>(body)
                .unwrap()
                .translation(),
            position
        );
        assert_eq!(
            app.world().get::<Transform>(body).unwrap().translation,
            position
        );
    }
    step(&mut app);
    for body in bodies {
        assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, 0.0018);
    }
}

#[test]
fn parented_collider_uses_the_published_sheared_basis() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let socket = world
        .spawn(SpatialAffineOverride(DAffine3::from_cols(
            Vec3::X.as_dvec3(),
            (Vec3::X + Vec3::Y).as_dvec3(),
            Vec3::Z.as_dvec3(),
            Vec3::ZERO.as_dvec3(),
        )))
        .id();
    let body = world
        .spawn((BALL, ChildOf(socket), Transform::from_translation(Vec3::Y)))
        .id();
    step(&mut app);
    let center = Vec3::X + Vec3::Y;
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(body)
            .unwrap()
            .translation(),
        center
    );
    assert_eq!(physics(&app).body_pose(body).unwrap().translation, center);
    assert_eq!(
        physics(&app)
            .overlap_aabb(center, center, Default::default())
            .unwrap(),
        [body]
    );
}

#[cfg(feature = "ragdoll")]
#[test]
fn cross_domain_socket_collider_is_queryable_immediately_after_rebase() {
    use nara_animation::{BoneSocket, BoneSocketTarget, PosePostProcessPlugin};
    use nara_scene::spatial::OriginExempt;

    let mut app = app(Vec3::ZERO);
    app.add_plugin(PosePostProcessPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let bone_position = Vec3::new(3.0, 4.0, 5.0);
    let bone = world
        .spawn((OriginExempt, Transform::from_translation(bone_position)))
        .id();
    let parent = world.spawn(Transform::from_xyz(64.0, 0.0, 0.0)).id();
    let socket = world
        .spawn((
            BoneSocket::new(BoneSocketTarget::Entity(bone.into())),
            ChildOf(parent),
        ))
        .id();
    let collider = world
        .spawn((BALL, ChildOf(socket), Transform::from_translation(Vec3::Y)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    step(&mut app);
    let center = bone_position + Vec3::Y;
    assert_eq!(
        physics(&app).body_pose(collider).unwrap().translation,
        center
    );

    let delta = Vec3::X * FAR;
    rebase(&mut app, delta);
    assert_eq!(
        app.world().get::<Transform>(parent).unwrap().translation,
        Vec3::X * 64.0 - delta
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(collider)
            .unwrap()
            .translation(),
        center
    );
    assert_eq!(
        physics(&app).body_pose(collider).unwrap().translation,
        center
    );
    assert_eq!(
        physics(&app)
            .overlap_aabb(center, center, Default::default())
            .unwrap(),
        [collider]
    );
    let shifted = center - delta;
    assert!(
        physics(&app)
            .overlap_aabb(shifted, shifted, Default::default())
            .unwrap()
            .is_empty()
    );
    step(&mut app);
    assert_eq!(
        physics(&app).body_pose(collider).unwrap().translation,
        center
    );
}

#[test]
fn rounding_a_stationary_parent_does_not_move_its_kinematic_child_on_the_next_step() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::from_xyz(0.0018, 0.0, 0.0)).id();
    let body = world
        .spawn((
            RigidBody3d::KinematicPosition,
            ChildOf(root),
            Transform::from_xyz(0.0018, 0.0, 0.0),
        ))
        .id();
    step(&mut app);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, 0.0036);

    rebase(&mut app, Vec3::X * FAR);
    let rebased = Vec3::X * -FAR;
    assert_eq!(physics(&app).body_pose(body).unwrap().translation, rebased);
    step(&mut app);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation, rebased);

    rebase(&mut app, Vec3::X * -FAR);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, 0.0018);
}

#[test]
fn rebase_preserves_pending_parent_motion_for_the_next_physics_step() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::from_xyz(FAR, 0.0, 0.0)).id();
    let body = world
        .spawn((
            RigidBody3d::KinematicPosition,
            ChildOf(root),
            Transform::from_xyz(0.0018, 0.0, 0.0),
        ))
        .id();
    step(&mut app);
    let rotation = Quat::from_rotation_x(0.25);
    let world = app.world_mut().unwrap();
    let mut parent = world.get_mut::<Transform>(root).unwrap();
    parent.translation.x += 2.0;
    parent.rotation = rotation;
    rebase(&mut app, Vec3::X * FAR);

    let committed = physics(&app).body_pose(body).unwrap();
    assert!(committed.translation.abs_diff_eq(Vec3::X * 0.0018, 1.0e-6));
    assert_eq!(committed.rotation, Quat::IDENTITY);
    let authored = app
        .world()
        .get::<GlobalTransform>(body)
        .unwrap()
        .translation();
    assert!(authored.abs_diff_eq(Vec3::X * 2.0018, 1.0e-6));

    step(&mut app);
    let committed = physics(&app).body_pose(body).unwrap();
    assert!(committed.translation.abs_diff_eq(authored, 1.0e-6));
    assert!(committed.rotation.abs_diff_eq(rotation, 1.0e-6));
}

#[test]
fn rebase_keeps_pending_kinematic_motion_below_the_old_world_precision() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::from_xyz(FAR, 0.0, 0.0)).id();
    let body = world
        .spawn((
            RigidBody3d::KinematicPosition,
            ChildOf(root),
            Transform::from_xyz(0.0018, 0.0, 0.0),
        ))
        .id();
    step(&mut app);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, FAR);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(body)
        .unwrap()
        .translation
        .x = 0.0004;
    rebase(&mut app, Vec3::X * FAR);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, 0.0018);

    step(&mut app);
    assert_eq!(physics(&app).body_pose(body).unwrap().translation.x, 0.0004);
}

#[test]
fn rebase_impact_messages_preserves_checkpoint_and_ids() {
    use nara_app::{FixedEventLog, FixedTime};
    use nara_physics3d::ImpactEvent3d;
    let mut app = app(Vec3::ZERO);
    step(&mut app);
    let center = Vec3::X * FAR;
    let (target, actor) = spawn_pair(&mut app, false, center, Vec3::Y);
    app.world_mut().unwrap().entity_mut(actor).insert((
        RigidBody3d::Dynamic,
        Velocity3d {
            linear: Vec3::NEG_Y * 3.0,
            ..Default::default()
        },
    ));
    step(&mut app);
    let tick = app.world().resource::<FixedTime>().tick();
    let log = app
        .world()
        .resource::<FixedEventLog<ImpactEvent3d>>()
        .clone();
    let original = log.at(tick)[0];
    assert_eq!((original.a, original.b), pair(target, actor));
    let contact = app
        .world()
        .resource::<FixedEventLog<ContactEvent3d>>()
        .at(tick)[0];
    let snapshot = app.capture_fixed_timeline().unwrap();
    let mut cursor = MessageCursor::default();
    let (_, id) = cursor
        .read_with_id(messages::<ImpactEvent3d>(&app))
        .next()
        .unwrap();
    let mut expected = original;
    let mut expected_contact = contact;
    for delta in [center, Vec3::Z * 8192.0] {
        rebase(&mut app, delta);
        expected.point -= delta;
        expected_contact.point -= delta;
        assert_eq!(
            read(&app, &mut MessageCursor::<ContactEvent3d>::default()),
            [expected_contact]
        );
        assert_eq!(log.at(tick), &[original]);
        assert_eq!(
            MessageCursor::default()
                .read_with_id(messages::<ImpactEvent3d>(&app))
                .next()
                .unwrap(),
            (&expected, id)
        );
        assert!(read(&app, &mut cursor).is_empty());
    }
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(
        app.world()
            .resource::<FixedEventLog<ImpactEvent3d>>()
            .at(tick),
        &[original]
    );
    assert_eq!(
        app.world()
            .resource::<FixedEventLog<ContactEvent3d>>()
            .at(tick),
        &[contact]
    );
}

#[test]
fn rebase_mid_crouch_retains_sub_pixel_foot_anchor_on_replay() {
    use nara_physics3d::{CharacterMotor3d, CharacterPosture, CharacterState3d};
    let mut app = app(Vec3::ZERO);
    let mut posture = CharacterPosture::new(1.9, 1.1);
    posture.crouching = true;
    posture.speed = Some(0.5);
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            CharacterMotor3d::default(),
            posture,
            Collider3d::capsule_y(1.9 * 0.5 - 0.4, 0.4),
            Transform::from_translation(Vec3::Y * 0.37),
        ))
        .id();
    step(&mut app);
    rebase(&mut app, Vec3::NEG_Y * 131072.0);
    let world = app.world();
    let saved = physics(&app).capture_checkpoint();
    let components = (
        *world.get::<Transform>(actor).unwrap(),
        world.get::<Collider3d>(actor).unwrap().clone(),
        *world.get::<CharacterPosture>(actor).unwrap(),
        *world.get::<CharacterState3d>(actor).unwrap(),
    );
    let finish = |app: &mut App| {
        for _ in 0..82 {
            step(app);
        }
        physics(app).body_pose(actor).unwrap()
    };
    let expected = finish(&mut app);
    let world = app.world_mut().unwrap();
    world.entity_mut(actor).insert(components);
    world
        .resource_mut::<PhysicsWorld3d>()
        .restore_checkpoint(&saved);
    assert_eq!(finish(&mut app), expected);
    rebase(&mut app, Vec3::Y * 131072.0);
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterPosture>(actor)
        .unwrap()
        .crouching = false;
    for _ in 0..82 {
        step(&mut app);
    }
    let height = physics(&app).body_pose(actor).unwrap().translation.y;
    assert!((height - 0.37).abs() < 1.0e-6, "{height}");
}
