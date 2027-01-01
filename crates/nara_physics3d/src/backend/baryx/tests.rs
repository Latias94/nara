use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_ecs::EntityWorldMut;
use nara_scene::spatial::{SpatialPlugin, Transform};

use super::*;
use crate::{
    Collider3d, CompoundCollider3d, Joint3d, JointKind3d, MassProperties3d, Physics3dPlugin,
    PhysicsError3d, PhysicsPose3d, PhysicsWorld3d, RigidBody3d, Velocity3d,
};
use crate::{ExternalImpulseAtPoint3d, Teleport3d};

pub(super) const STEP: Duration = Duration::from_nanos(16_666_667);

pub(super) fn baryx_app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    app
}

fn baryx_ref(physics: &PhysicsWorld3d) -> &BaryxWorld3d {
    match &physics.inner {
        crate::backend::WorldInner3d::Baryx(baryx) => baryx,
        #[cfg(feature = "rapier")]
        crate::backend::WorldInner3d::Rapier(_) => panic!("expected baryx backend"),
    }
}

pub(super) fn baryx_mut(physics: &mut PhysicsWorld3d) -> &mut BaryxWorld3d {
    match &mut physics.inner {
        crate::backend::WorldInner3d::Baryx(baryx) => baryx,
        #[cfg(feature = "rapier")]
        crate::backend::WorldInner3d::Rapier(_) => panic!("expected baryx backend"),
    }
}

#[cfg(feature = "baryx-afterpose")]
#[test]
fn afterpose_queries_the_live_backend() {
    use nara_animation::SpatialQuery;
    let mut app = baryx_app();
    app.world_mut().unwrap().spawn((
        RigidBody3d::Static,
        Collider3d::Sphere { radius: 1. },
        Transform::IDENTITY,
    ));
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let query = physics.afterpose_query().unwrap().unwrap();
    let hit = query.cast_ray(Vec3::Y * 2., Vec3::NEG_Y, 3.).unwrap();
    assert!((hit.distance - 1.).abs() < 1e-5);
    assert!(hit.normal.abs_diff_eq(Vec3::Y, 1e-5));
    #[cfg(feature = "rapier")]
    assert!(
        PhysicsWorld3d::with_backend(nara_physics::PhysicsBackend::Rapier)
            .afterpose_query()
            .unwrap()
            .is_none()
    );
}

#[cfg(feature = "baryx-afterpose")]
#[test]
fn afterpose_filters_self_other_bodies_sensors_and_layers() {
    use nara_animation::SpatialQuery;
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let mut plate = |y, layer| {
        world
            .spawn((
                Transform::from_xyz(0., y, 0.),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(1., 0.1, 1.),
                },
                CollisionGroups3d::new(layer, u32::MAX),
            ))
            .id()
    };
    let body = plate(4., 1);
    let gear = plate(3., 1);
    let trigger = plate(2., 1);
    plate(1., 2);
    plate(0., 1);
    world.entity_mut(trigger).insert(crate::Sensor3d);
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let query = |filter| {
        physics
            .afterpose_query_with_filter(filter)
            .unwrap()
            .unwrap()
    };
    let mut filter = PhysicsQueryFilter3d::default();
    let unfiltered = query(filter);
    filter.exclude = Some(body);
    filter.exclude_entities[3] = Some(gear);
    let solid = query(filter);
    filter.groups = Some(CollisionGroups3d::new(1, 1));
    let ground = query(filter);
    filter.include_sensors = true;
    let sensors = query(filter);
    filter.exclude_entities[0] = Some(trigger);
    let without_trigger = query(filter);
    for (probe, y) in [
        (unfiltered, 4.1),
        (solid, 1.1),
        (ground, 0.1),
        (sensors, 2.1),
        (without_trigger, 0.1),
    ] {
        let hit = probe.cast_ray(Vec3::Y * 5., Vec3::NEG_Y, 6.).unwrap();
        assert!((hit.point.y - y).abs() < 1e-5, "{hit:?}");
    }
}

#[test]
fn stat_v1_consumes_tapered_cylinder_empty_and_path_motor() {
    use baryx_3d::{
        EmptyShape3d, PathConstraint3d, PathConstraintPathHermite3d, PathHermitePoint3d,
        PathMotor3d, TaperedCylinder3d,
    };
    let mut backend = BaryxWorld3d::default();
    let w = backend.storage.world_mut();
    let rail = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
    let slider = w.create_body(BodyDesc3d::dynamic_at(BxVec3::X)).unwrap();
    w.attach_shape(
        rail,
        ShapeDesc3d::new(Shape3d::Empty(EmptyShape3d::default())),
    )
    .unwrap();
    let cylinder = TaperedCylinder3d::try_new(0.4, 0.2, 0.35, 0.02).unwrap();
    w.attach_shape(slider, ShapeDesc3d::new(Shape3d::TaperedCylinder(cylinder)))
        .unwrap();
    let tangent = BxVec3::X * 4.;
    let path = PathConstraintPathHermite3d::try_new(
        vec![
            PathHermitePoint3d::new(BxVec3::ZERO, tangent, BxVec3::Y),
            PathHermitePoint3d::new(tangent, tangent, BxVec3::Y),
        ],
        false,
    )
    .unwrap();
    let path = w.register_path(Arc::new(path)).unwrap();
    let pc = PathConstraint3d::new(path)
        .with_limits(0.2, 0.8)
        .with_motor(PathMotor3d::Position {
            target_fraction: 0.6,
            frequency: 6.,
            damping_ratio: 1.,
            max_force: 100.,
        });
    let joint = w
        .create_joint(JointDesc3d::path(rail, slider, JointFrame3d::default(), pc))
        .unwrap();
    let caches = backend.extract_native_solver_caches().unwrap();
    assert!(caches.joint_caches.contains_key(&joint));
    assert_eq!(caches.body_sleep.len(), 2);
}

#[test]
fn stat_v1_rejects_trailing_bytes_with_valid_frame_checksum() {
    use baryx_3d::foundation::binary::encode_frame;
    let bytes = BaryxWorld3d::default().encode_binary_state().unwrap();
    let frame = decode_frame(&bytes, WorldKind::World3d, BinaryLimits::default()).unwrap();
    let mut payload = frame.payload.to_vec();
    let stat = payload.windows(4).position(|p| p == b"STAT").unwrap();
    let len = u64::from_le_bytes(payload[stat + 8..stat + 16].try_into().unwrap());
    payload[stat + 8..stat + 16].copy_from_slice(&(len + 1).to_le_bytes());
    payload.insert(stat + 16 + len as usize, 0);
    let mut bad = Vec::new();
    encode_frame(
        &mut bad,
        WorldKind::World3d,
        frame.required_capabilities,
        &payload,
    )
    .unwrap();
    assert!(matches!(
        solver_caches(&bad),
        Err(nara_app::FixedDigestError::Encoding(_))
    ));
}

#[test]
fn checkpoint_restores_multiple_large_native_colliders_and_retired_slots() {
    let mut backend = BaryxWorld3d::default();
    let w = backend.storage.world_mut();
    for i in 0..3 {
        let body = w
            .create_body(BodyDesc3d::static_at(BxVec3::X * (i as f32 * 300.)))
            .unwrap();
        let field = Collider3d::Heightfield {
            holes: None,
            rows: 257,
            columns: 257,
            heights: vec![i as f32; 257 * 257].into(),
            scale: Vec3::new(256., 1., 256.),
        };
        let shape = BaryxShape3d::from_collider_for_static(&field).unwrap();
        w.attach_shape(body, ShapeDesc3d::new(shape.shape)).unwrap();
    }
    let body = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
    let thin = BaryxShape3d::from_collider_for_static(&Collider3d::Cuboid {
        half_extents: Vec3::new(1., 0.001, 1.),
    })
    .unwrap();
    assert!(matches!(thin.shape, Shape3d::TriMesh(_)));
    w.attach_shape(body, ShapeDesc3d::new(thin.shape)).unwrap();
    let hull = BaryxShape3d::from_collider_for_static(&Collider3d::ConvexHull {
        points: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z].into(),
    })
    .unwrap();
    w.attach_shape(body, ShapeDesc3d::new(hull.shape)).unwrap();
    let retired = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
    w.destroy_body(retired).unwrap();
    w.sync_queries().unwrap();
    let mut cp = backend.try_capture_checkpoint().unwrap();
    // Lower the floors to exercise cumulative sizing without allocating a 4097² fixture.
    cp.limits = backend
        .mounted_limits(
            &cp.binary_state,
            BinaryLimits {
                max_vertices: 1,
                max_triangles: 1,
                max_bodies: 1,
                max_shapes: 1,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(cp.limits.max_vertices, 3 * 257 * 257 + 8 + 4);
    assert_eq!(cp.limits.max_triangles, 3 * 256 * 256 * 2 + 12 + 4);
    assert_eq!(cp.limits.max_bodies, 5);
    assert_eq!(cp.limits.max_shapes, 5);
    let mut restored = BaryxWorld3d::default();
    restored.try_restore_checkpoint(&cp).unwrap();
    assert_eq!(
        restored.state_digest().unwrap(),
        backend.state_digest().unwrap()
    );
}

#[test]
fn rollback_keeps_teleport_and_velocity_until_primitive_retry() {
    let mut app = baryx_app();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 1. },
            Transform::IDENTITY,
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let target = Transform::from_xyz(32., 4., 0.);
    let velocity = Velocity3d {
        linear: Vec3::X * 12.,
        ..Default::default()
    };
    let updated = Collider3d::Sphere { radius: 2. };
    baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(1);
    ecs.entity_mut(id)
        .insert((updated.clone(), target, Teleport3d, velocity));
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    assert!(ecs.resource::<PhysicsWorld3d>().body_error(id).is_some());
    assert_eq!(ecs.get::<Transform>(id), Some(&target));
    assert_eq!(ecs.get::<Velocity3d>(id), Some(&velocity));
    assert!(ecs.get::<Teleport3d>(id).is_some());
    baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = None;
    app.step_fixed(STEP).unwrap();
    let ecs = app.world();
    let physics = ecs.resource::<PhysicsWorld3d>();
    assert!(physics.body_error(id).is_none());
    assert!(
        matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Primitive(spec),_)) if *spec == updated)
    );
    assert!(ecs.get::<Teleport3d>(id).is_none());
    assert!(ecs.get::<Transform>(id).unwrap().translation.x > 32.);
    assert!((ecs.get::<Velocity3d>(id).unwrap().linear.x - 12.).abs() < 0.001);
}

#[test]
fn compound_retry_without_another_ecs_change() {
    let mut app = baryx_app();
    let compound = |radius| {
        CompoundCollider3d::new(
            [0., 3.]
                .map(|x| {
                    (
                        PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                        Collider3d::Sphere { radius },
                    )
                })
                .to_vec(),
        )
        .unwrap()
    };
    let id = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody3d::Static, compound(0.5), Transform::IDENTITY))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(2);
    ecs.entity_mut(id).insert(compound(1.));
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_error(id)
            .is_some()
    );
    baryx_mut(
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .into_inner(),
    )
    .fail_attach_at = None;
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert!(physics.body_error(id).is_none());
    assert!(
        matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Compound(spec),_)) if *spec == compound(1.))
    );
}

#[test]
fn rolled_back_edit_does_not_repeat_step_force() {
    let mut app = baryx_app();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 1. },
            Transform::IDENTITY,
            StepForce3d {
                force: Vec3::X * 120.,
                torque: Vec3::Z * 120.,
            },
        ))
        .id();
    let speeds = |app: &App| {
        let b = baryx_ref(app.world().resource::<PhysicsWorld3d>());
        let (v, w) = b
            .storage
            .world()
            .body_velocity(b.state.bodies[&id].body_id)
            .unwrap();
        (v.x, w.z)
    };
    app.step_fixed(STEP).unwrap();
    let first = speeds(&app);
    assert!(first.0 > 0. && first.1 > 0.);
    let ecs = app.world_mut().unwrap();
    assert_eq!(ecs.get::<StepForce3d>(id), Some(&StepForce3d::default()));
    baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(1);
    ecs.entity_mut(id).insert(Collider3d::Sphere { radius: 2. });
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_error(id)
            .is_some()
    );
    let next = speeds(&app);
    assert!((first.0 - next.0).abs() < 1e-5 && (first.1 - next.1).abs() < 1e-5);
}

#[test]
fn second_attach_failure_preserves_native_and_wrapper_contact_state() {
    fn fixture(reject: bool) -> App {
        let mut app = baryx_app();
        let ecs = app.world_mut().unwrap();
        let floor = ecs
            .spawn((
                RigidBody3d::Static,
                Collider3d::Sphere { radius: 1. },
                Transform::IDENTITY,
            ))
            .id();
        ecs.spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 1. },
            Transform::from_xyz(0., 1.9, 0.),
        ));
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        assert!(!baryx_ref(physics).state.active_shape_pairs.is_empty());
        if reject {
            let ecs = app.world_mut().unwrap();
            baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(2);
            ecs.entity_mut(floor).remove::<Collider3d>().insert(
                CompoundCollider3d::new(
                    [0., 3.]
                        .map(|x| {
                            (
                                PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                                Collider3d::Sphere { radius: 0.5 },
                            )
                        })
                        .to_vec(),
                )
                .unwrap(),
            );
        }
        app.step_fixed(STEP).unwrap();
        if reject {
            assert!(
                app.world()
                    .resource::<PhysicsWorld3d>()
                    .body_error(floor)
                    .is_some()
            );
        }
        app
    }
    let control = fixture(false);
    let failed = fixture(true);
    let a = baryx_ref(control.world().resource::<PhysicsWorld3d>());
    let b = baryx_ref(failed.world().resource::<PhysicsWorld3d>());
    assert_eq!(a.state_digest().unwrap(), b.state_digest().unwrap());
    assert_eq!(a.state.body_entities, b.state.body_entities);
    assert_eq!(a.state.shape_entities, b.state.shape_entities);
    assert_eq!(a.state.active_shape_pairs, b.state.active_shape_pairs);
    assert_eq!(a.committed_contacts(), b.committed_contacts());
    assert_eq!(
        a.state.pending_rebase_contacts,
        b.state.pending_rebase_contacts
    );
    for entity in a.state.bodies.keys() {
        let (ColliderSpec::Primitive(before), mass) = a.committed_collider_spec(*entity).unwrap()
        else {
            panic!("expected primitive")
        };
        let (ColliderSpec::Primitive(after), restored_mass) =
            b.committed_collider_spec(*entity).unwrap()
        else {
            panic!("replacement escaped rollback")
        };
        assert_eq!(before, after);
        assert_eq!(mass, restored_mass);
    }
}

#[test]
fn baryx_native_solver_cache_parser_extracts_sleep_contact_and_joint_caches() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(10.0, 0.5, 10.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    let resting = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Transform::from_xyz(0.0, 0.5, 0.0),
            Velocity3d::default(),
        ))
        .id();
    let anchor = world
        .spawn((RigidBody3d::Static, Transform::from_xyz(4.0, 3.0, 0.0)))
        .id();
    let bob = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.3 },
            Transform::from_xyz(4.0, 1.5, 0.0),
            Velocity3d::default(),
        ))
        .id();
    let joint = world
        .spawn(
            Joint3d::new(anchor, bob, JointKind3d::Spherical).with_frames(
                PhysicsPose3d::IDENTITY,
                PhysicsPose3d::new(Vec3::Y * 1.5, Quat::IDENTITY),
            ),
        )
        .id();
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    let baryx = baryx_ref(physics);
    let caches = baryx
        .extract_native_solver_caches()
        .expect("STAT v1 parser must decode native solver caches");
    let resting_id = baryx.state.bodies[&resting].body_id;
    assert!(
        caches.body_sleep.contains_key(&resting_id),
        "expected sleep timer entry for resting body"
    );
    assert!(
        !caches.contact_warms.is_empty(),
        "expected contact warm-start cache entry for resting box"
    );
    let joint_id = baryx.state.joints[&joint].joint_id;
    assert!(
        caches.joint_caches.contains_key(&joint_id),
        "expected joint warm-start cache entry"
    );
}

#[test]
fn baryx_corrupted_checkpoint_restore_fails_cleanly_leaving_world_intact() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(1.0, 2.0, 3.0),
            Velocity3d {
                linear: Vec3::new(2.0, 0.0, -1.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    for _ in 0..5 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let before_digest = physics.baryx_state_digest().expect("digest");
    let before_pose = physics.body_pose(ball).expect("pose");
    let baryx = baryx_mut(physics.into_inner());
    let mut cp = baryx.try_capture_checkpoint().expect("capture");
    BaryxWorld3d::corrupt_checkpoint_for_test(&mut cp);
    assert_eq!(
        baryx.try_restore_checkpoint(&cp),
        Err(PhysicsError3d::CheckpointFailed)
    );
    // Live world must remain 100% intact after failed restore.
    assert_eq!(baryx.state_digest(), Ok(before_digest));
    assert_eq!(baryx.body_pose(ball), Some(before_pose));
}

#[test]
fn baryx_partial_compound_mount_failure_leaks_zero_shape_ids() {
    let mut app = baryx_app();
    // Unit-density compound validates cleanly, while high runtime density overflows inertia on part 2.
    let compound = CompoundCollider3d::new(vec![
        (PhysicsPose3d::IDENTITY, Collider3d::Sphere { radius: 1.0 }),
        (
            PhysicsPose3d::new(Vec3::X * 2.0, Quat::IDENTITY),
            Collider3d::Sphere { radius: 100.0 },
        ),
    ])
    .expect("unit compound validates");
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            compound,
            MassProperties3d::density(1.0e30),
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert!(
        physics.body_error(entity).is_some(),
        "overflowing compound density must report an error"
    );
    let baryx = baryx_ref(physics);
    assert!(
        baryx.state.shape_entities.is_empty(),
        "failed compound mount must not leak ShapeIds: {:?}",
        baryx.state.shape_entities
    );
}

#[test]
fn baryx_checkpoint_limits_accommodate_max_legal_heightfield_and_captured_meshes() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Heightfield {
            holes: None,
            rows: 4,
            columns: 4,
            heights: Arc::from([0.0_f32; 16]),
            scale: Vec3::new(4.0, 1.0, 4.0),
        },
        Transform::IDENTITY,
    ));
    app.step_fixed(STEP).unwrap();
    let baryx = baryx_ref(app.world().resource::<PhysicsWorld3d>());
    let cp = baryx.try_capture_checkpoint().expect("capture heightfield");
    let limits = cp.limits;
    assert!(
        limits.max_vertices >= 4097 * 4097,
        "checkpoint max_vertices {} must accommodate 4097x4097 legal heightfields",
        limits.max_vertices
    );
    assert!(
        limits.max_triangles >= 4096 * 4096 * 2,
        "checkpoint max_triangles {} must accommodate 4096x4096 heightfield triangles",
        limits.max_triangles
    );
    let mut restored = BaryxWorld3d::default();
    restored
        .try_restore_checkpoint(&cp)
        .expect("restore heightfield checkpoint");
    assert_eq!(restored.state_digest(), baryx.state_digest());
}

#[test]
#[should_panic(expected = "restore_checkpoint")]
fn baryx_3d_restore_checkpoint_panics_on_corrupted_checkpoint_instead_of_swallowing() {
    let mut app = baryx_app();
    app.world_mut().unwrap().spawn((
        RigidBody3d::Dynamic,
        Collider3d::Sphere { radius: 0.5 },
        Transform::IDENTITY,
    ));
    app.step_fixed(STEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
    BaryxWorld3d::corrupt_checkpoint_for_test(&mut cp);
    let wrapped = crate::PhysicsCheckpoint3d::from_baryx_for_test(cp);
    physics.restore_checkpoint(&wrapped);
}

#[test]
fn baryx_3d_encode_solver_state_is_deterministic_for_same_target_pushes_and_untracked_entries() {
    let mut world = nara_ecs::World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let untracked = world.spawn_empty().id();
    let tracked = [e1, e2];

    let push_a = PendingCharacterPush {
        target_entity: e1,
        local_point: Vec3::new(1.0, 2.0, 3.0),
        direction: Vec3::X,
        velocity: Vec3::new(3.0, 0.0, 0.0),
        push: CharacterPush::default(),
    };
    let push_b = PendingCharacterPush {
        target_entity: e1,
        local_point: Vec3::new(-1.0, 0.5, 0.0),
        direction: Vec3::Y,
        velocity: Vec3::new(0.0, 4.0, 0.0),
        push: CharacterPush::default(),
    };
    let push_untracked = PendingCharacterPush {
        target_entity: untracked,
        local_point: Vec3::ZERO,
        direction: Vec3::X,
        velocity: Vec3::ONE,
        push: CharacterPush::default(),
    };
    let pair_1 = ContactPair {
        a: e1,
        b: e2,
        point: Vec3::ZERO,
        normal: Vec3::Y,
        penetration: 0.1,
        is_sensor: false,
    };
    let pair_2 = ContactPair {
        a: e1,
        b: e2,
        point: Vec3::ONE,
        normal: Vec3::X,
        penetration: 0.2,
        is_sensor: true,
    };
    let pair_untracked = ContactPair {
        a: e1,
        b: untracked,
        point: Vec3::ZERO,
        normal: Vec3::Y,
        penetration: 0.3,
        is_sensor: false,
    };

    let encode = |pushes: Vec<PendingCharacterPush<Vec3>>,
                  contacts: Vec<(ContactPair<Vec3>, bool)>| {
        let b = BaryxWorld3d {
            state: BaryxWorldState3d {
                pending_pushes: pushes,
                pending_rebase_contacts: contacts,
                ..Default::default()
            },
            ..BaryxWorld3d::default()
        };
        let order = |e: Entity| tracked.iter().position(|&t| t == e).map(|i| i as u64);
        let mut out = FixedBytes::new(&order);
        b.encode_solver_state(&tracked, &mut out);
        out.try_finish().unwrap()
    };

    let bytes_ab = encode(
        vec![push_a, push_b, push_untracked],
        vec![(pair_1, true), (pair_2, false), (pair_untracked, true)],
    );
    let bytes_ba = encode(vec![push_b, push_a], vec![(pair_2, false), (pair_1, true)]);
    assert_eq!(bytes_ab, bytes_ba);
}

fn solver_bytes(b: &BaryxWorld3d, entities: &[Entity]) -> Vec<u8> {
    let order = |e| entities.iter().position(|&id| id == e).map(|i| i as u64);
    let mut bytes = FixedBytes::new(&order);
    b.encode_solver_state(entities, &mut bytes);
    bytes.try_finish().unwrap()
}

#[test]
fn solver_digest_tracks_contacts_and_ignores_untracked_shapes_areas_and_warms() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let a = ecs
        .spawn((
            RigidBody3d::Static,
            Collider3d::Sphere { radius: 1. },
            Transform::IDENTITY,
        ))
        .id();
    let b = ecs
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 1. },
            Transform::from_xyz(0., 1.9, 0.),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    assert!(
        !world
            .extract_native_solver_caches()
            .unwrap()
            .contact_warms
            .is_empty()
    );
    assert!(!world.state.active_shape_pairs.is_empty());
    let full = solver_bytes(world, &[a, b]);
    let partial = solver_bytes(world, &[a]);
    let contacts = std::mem::take(&mut world.state.active_contacts);
    assert_ne!(full, solver_bytes(world, &[a, b]));
    assert_eq!(partial, solver_bytes(world, &[a]));
    world.state.active_contacts = contacts;
    world
        .state
        .areas
        .overlaps
        .update(BTreeSet::from([(a, b)]), |a, b| (a, b), |_, _, _| {});
    let with_area = solver_bytes(world, &[a, b]);
    assert_ne!(full, with_area);
    assert_eq!(partial, solver_bytes(world, &[a]));
    world.state.active_shape_pairs.clear();
    let without_pairs = solver_bytes(world, &[a, b]);
    assert_ne!(with_area, without_pairs);
    assert_eq!(partial, solver_bytes(world, &[a]));
    // Detach only the reverse lookup used by warm-start encoding, keeping native state intact.
    world.state.shape_entities.retain(|_, e| *e != b);
    assert_ne!(without_pairs, solver_bytes(world, &[a, b]));
    assert_eq!(partial, solver_bytes(world, &[a]));
}

#[test]
fn solver_digest_covers_joint_definition_and_collision_toggle_preserves_handle() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let a = ecs.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = ecs
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::IDENTITY,
        ))
        .id();
    let spec = Joint3d::new(
        a,
        b,
        JointKind3d::Revolute {
            limits: Some([-1., 1.]),
        },
    );
    let joint = ecs.spawn(spec).id();
    app.step_fixed(STEP).unwrap();
    let original = {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let world = baryx_mut(&mut physics);
        let original = world.state.joints[&joint].clone();
        let baseline = solver_bytes(world, &[a, b, joint]);
        let variants: [fn(&mut BaryxJointEntry); 8] = [
            |j| j.spec.first_frame.translation.x = 0.2,
            |j| j.spec.second_frame.rotation = Quat::from_rotation_y(0.1),
            |j| {
                j.spec.kind = JointKind3d::Revolute {
                    limits: Some([-1., 2.]),
                }
            },
            |j| {
                j.spec.kind = JointKind3d::Prismatic {
                    limits: Some([-1., 1.]),
                }
            },
            |j| j.spec.local_axis = Vec3::Z,
            |j| j.spec.cone_limit = Some(0.5),
            |j| j.spec.contacts_enabled = true,
            |j| {
                j.motor = Some(JointMotor3d {
                    target_pos: 0.,
                    target_vel: 1.,
                    stiffness: 2.,
                    damping: 3.,
                    max_force: 4.,
                })
            },
        ];
        for change in variants {
            let mut modified = original.clone();
            change(&mut modified);
            world.state.joints.insert(joint, modified);
            assert_ne!(baseline, solver_bytes(world, &[a, b, joint]));
        }
        world.state.joints.insert(joint, original.clone());
        original.joint_id
    };
    app.world_mut().unwrap().entity_mut(joint).insert(Joint3d {
        contacts_enabled: true,
        ..spec
    });
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource::<PhysicsWorld3d>());
    assert_eq!(world.state.joints[&joint].joint_id, original);
    assert!(
        world
            .storage
            .world()
            .joint_desc(original)
            .unwrap()
            .collide_connected
    );
}

// Invoke the synchronization boundary directly, before the standalone error policy
// retires invalid entities. A partial edit would change at least one digest.
fn assert_rejected_edit(edit: impl FnOnce(EntityWorldMut<'_>), expected: PhysicsError3d) {
    use nara_ecs::{ResMut, bevy_ecs::system::SystemState};
    let mut app = baryx_app();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Transform::IDENTITY,
            Collider3d::Sphere { radius: 1. },
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    edit(ecs.entity_mut(id));
    let mut params = SystemState::<(
        Query<BodyInput, BodyFilter>,
        SpatialAncestors,
        ResMut<PhysicsWorld3d>,
    )>::new(ecs);
    let (bodies, ancestors, mut physics) = params.get_mut(ecs).unwrap();
    let world = baryx_mut(&mut physics);
    let before = world.state_digest().unwrap();
    let wrapper = solver_bytes(world, &[id]);
    let result = world.synchronize_body(
        bodies.get(id).unwrap(),
        &ancestors,
        &mut EntityHashSet::default(),
        PhysicsInterpolation::None,
    );
    assert!(matches!(result,Err(BodySyncError::Invalid(e)) if e==expected));
    assert_eq!(world.state_digest().unwrap(), before);
    assert_eq!(solver_bytes(world, &[id]), wrapper);
}
#[test]
fn teleport_revalidates_unchanged_collider_bounds() {
    for x in [1.0e20_f32, 1.0e27_f32, f32::MAX] {
        assert_rejected_edit(
            |mut body| {
                body.insert((Teleport3d, Transform::from_xyz(x, 0., 0.)));
            },
            PhysicsError3d::InvalidCollider,
        );
    }
    // Valid body beyond sqrt(f32::MAX) whose radius survives f64 AABB rounding must still pass.
    let mut app = baryx_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            Transform::from_xyz(1.0e20, 0., 0.),
            Collider3d::Sphere { radius: 1.0e5 },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource::<PhysicsWorld3d>());
    assert_eq!(world.body_error(entity), None);
    assert!(world.state.bodies.contains_key(&entity));
}

#[test]
fn colliderless_and_zero_point_impulses_are_accepted() {
    let mut app = baryx_app();
    let colliderless = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Transform::IDENTITY,
            Velocity3d::default(),
            ExternalImpulseAtPoint3d {
                impulse: Vec3::Y * 1.0e25,
                point: Vec3::X * 1.0e25,
            },
        ))
        .id();
    let zero_impulse = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Transform::IDENTITY,
            Collider3d::Sphere { radius: 1.0 },
            Velocity3d::default(),
            ExternalImpulseAtPoint3d {
                impulse: Vec3::ZERO,
                point: Vec3::X * f32::MAX,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource::<PhysicsWorld3d>());
    assert_eq!(world.body_error(colliderless), None);
    assert!(world.state.bodies.contains_key(&colliderless));
    assert_eq!(world.body_error(zero_impulse), None);
    assert!(world.state.bodies.contains_key(&zero_impulse));
}
#[test]
fn overflowing_loads_reject_pose_shape_and_velocity_edits_before_commit() {
    for error in [PhysicsError3d::InvalidForce, PhysicsError3d::InvalidImpulse] {
        assert_rejected_edit(
            |mut body| {
                body.insert((
                    Teleport3d,
                    Transform::from_xyz(3., 0., 0.),
                    Collider3d::Sphere { radius: 2. },
                    Velocity3d {
                        linear: Vec3::X,
                        ..Default::default()
                    },
                ));
                if error == PhysicsError3d::InvalidForce {
                    body.insert((
                        crate::ExternalForce3d {
                            force: Vec3::X * f32::MAX,
                            ..Default::default()
                        },
                        StepForce3d {
                            force: Vec3::X * f32::MAX,
                            ..Default::default()
                        },
                    ));
                } else {
                    body.insert(ExternalImpulseAtPoint3d {
                        impulse: Vec3::Y * 1.0e25,
                        point: Vec3::X * 1.0e25,
                    });
                }
            },
            error,
        );
    }
}

#[test]
fn aabbs_follow_mounted_mesh_and_compound_part_transforms() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let mesh = Collider3d::TriMesh {
        vertices: vec![Vec3::ZERO, Vec3::Z, Vec3::X].into(),
        indices: vec![[0, 1, 2]].into(),
    };
    let compound = CompoundCollider3d::new(
        [0., 4.]
            .map(|x| {
                (
                    PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                    Collider3d::Sphere { radius: 1. },
                )
            })
            .to_vec(),
    )
    .unwrap();
    let a = ecs
        .spawn((RigidBody3d::Static, Transform::from_xyz(2., 0., 0.), mesh))
        .id();
    let b = ecs
        .spawn((
            RigidBody3d::Static,
            Transform::from_xyz(-4., 0., 0.),
            compound,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    for e in [a, b] {
        let entry = &world.state.bodies[&e];
        let ids = &entry.collider.as_ref().unwrap().shapes;
        let pose = world.storage.world().body_transform(entry.body_id).unwrap();
        // Alter only the mounted local frame. Rebuilding from the authored spec would miss this.
        world
            .storage
            .world_mut()
            .set_shape_local_transform(
                ids[0],
                Transform3 {
                    p: BxVec3::Y * 7.,
                    q: BxQuat::IDENTITY,
                },
            )
            .unwrap();
        let bounds = world.entity_world_aabb(e).unwrap();
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = -min;
        for &id in ids {
            let d = world.storage.world().shape(id).unwrap();
            let part = d.shape.world_aabb(compose_tf3(
                Transform3 {
                    p: pose.p,
                    q: pose.q,
                },
                d.local_transform,
            ));
            min = min.min(from_bx_vec3(part.min));
            max = max.max(from_bx_vec3(part.max));
        }
        assert_eq!(from_bx_vec3(bounds.min), min);
        assert_eq!(from_bx_vec3(bounds.max), max);
    }
}

#[test]
fn standalone_retirement_removes_wheel_supports_and_transient_activity() {
    let mut ecs = nara_ecs::World::new();
    let [chassis, ground, wheel] = std::array::from_fn(|_| ecs.spawn_empty().id());
    for e in [chassis, ground, wheel] {
        let mut world = BaryxWorld3d::default();
        world.state.vehicle_supports.insert(
            wheel,
            Support {
                chassis,
                ground: Some(ground),
                ground_velocity: Vec3::ZERO,
                normal: Vec3::Y,
                length: 1.,
                normal_load: 1.,
                input: Default::default(),
            },
        );
        world.state.kinematics.insert(e);
        world.state.velocity_kinematics.insert(e);
        world.scratch.step_area_forces.insert(e, Vec3::X);
        world.scratch.vehicle_woken_this_step.insert(e);
        world.scratch.vehicle_wrenched_this_step.insert(e);
        world.retire_body(e);
        assert!(world.state.vehicle_supports.is_empty());
        assert!(world.state.kinematics.is_empty());
        assert!(world.state.velocity_kinematics.is_empty());
        assert!(world.scratch.step_area_forces.is_empty());
        assert!(world.scratch.vehicle_woken_this_step.is_empty());
        assert!(world.scratch.vehicle_wrenched_this_step.is_empty());
    }
}

#[test]
fn rising_posture_leaves_floor_overlap_but_still_hits_ceiling() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let floor = ecs
        .spawn((
            Collider3d::cuboid_half(Vec3::splat(5.)),
            Transform::from_xyz(0., -5., 0.),
        ))
        .id();
    let ceiling = ecs
        .spawn((
            Collider3d::cuboid_half(Vec3::splat(0.25)),
            Transform::from_xyz(0., 1.6, 0.),
        ))
        .id();
    let actor = ecs
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.25 },
            Transform::from_xyz(0., 0.52, 0.),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let b = baryx_ref(app.world().resource::<PhysicsWorld3d>());
    let resized = Collider3d::CapsuleY {
        half_height: 0.5,
        radius: 0.25,
    };
    let start = PhysicsPose3d::new(Vec3::Y * 0.52, Quat::IDENTITY);
    let travel = Vec3::Y * 0.25;
    let blocked = |include_ceiling| {
        b.posture_blocked(actor, &resized, start, travel, Default::default(), |e| {
            e == floor || (include_ceiling && e == ceiling)
        })
        .unwrap()
    };
    assert!(!blocked(false));
    assert!(blocked(true));
    let hit = b
        .cast_prepared_with_predicate(
            &PreparedShape3d::new(&resized).unwrap(),
            start,
            travel,
            Default::default(),
            |e| e == floor,
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.fraction, 0.);
}

#[test]
fn pending_push_rechecks_sensor_and_ccd_follows_motion_changes() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    ecs.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let e = ecs
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            crate::Ccd3d,
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let b = baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner());
    assert!(b.state.bodies[&e].ccd);
    b.state.pending_pushes.push(PendingCharacterPush {
        target_entity: e,
        local_point: Vec3::ZERO,
        direction: Vec3::X,
        velocity: Vec3::X,
        push: CharacterPush::default(),
    });
    ecs.entity_mut(e).insert(crate::Sensor3d);
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        *app.world().get::<Velocity3d>(e).unwrap(),
        Velocity3d::default()
    );
    for (mode, ccd) in [
        (RigidBody3d::KinematicPosition, false),
        (RigidBody3d::Dynamic, true),
    ] {
        app.world_mut().unwrap().entity_mut(e).insert(mode);
        app.step_fixed(STEP).unwrap();
        let b = baryx_ref(app.world().resource());
        assert!(b.state.errors.is_empty());
        assert_eq!(b.state.bodies[&e].ccd, ccd);
    }
}

#[test]
fn revolute_motor_converges_beyond_a_full_turn() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    ecs.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let a = ecs.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = ecs
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Velocity3d::default(),
        ))
        .id();
    let target = TAU + 0.5;
    let owner = ecs
        .spawn((
            Joint3d::new(a, b, JointKind3d::Revolute { limits: None }),
            JointMotor3d {
                target_pos: target,
                target_vel: 0.,
                stiffness: 5.,
                damping: 1.,
                max_force: 200.,
            },
        ))
        .id();
    for _ in 0..180 {
        app.step_fixed(STEP).unwrap();
    }
    let angle = baryx_ref(app.world().resource()).state.joints[&owner].revolute_angle;
    assert!((target - angle).abs() < 0.02, "angle {angle}");
}

#[test]
fn pending_contact_order_preserves_same_pair_chronology() {
    let mut ecs = nara_ecs::World::new();
    let a = ecs.spawn_empty().id();
    let b = ecs.spawn_empty().id();
    let mut backend = BaryxWorld3d::default();
    let pair = ContactPair {
        a,
        b,
        is_sensor: false,
        point: Vec3::ZERO,
        normal: Vec3::Y,
        penetration: 0.,
    };
    backend.state.pending_rebase_contacts = vec![(pair, true), (pair, false), (pair, true)];
    backend.sort_pending_rebase_contacts();
    assert_eq!(
        backend.state.pending_rebase_contacts,
        [(pair, true), (pair, false), (pair, true)]
    );
    let before = solver_bytes(&backend, &[a, b]);
    backend.state.pending_wakes.push(b);
    assert_ne!(before, solver_bytes(&backend, &[a, b]));
}

#[test]
fn retire_and_wake_in_one_tick_refreshes_same_size_awake_set() {
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let [a, b] = [0., 4.].map(|x| {
        w.spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(x, 0., 0.),
            Velocity3d::default(),
        ))
        .id()
    });
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    let mut physics = w.resource_mut::<PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    let id = world.state.bodies[&b].body_id;
    world
        .storage
        .world_mut()
        .set_body_sleeping(id, true)
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    w.despawn(a);
    let mut physics = w.resource_mut::<PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    assert_eq!(world.state.awake_dynamic, [a]);
    world
        .storage
        .world_mut()
        .set_body_sleeping(id, false)
        .unwrap();
    let entry = world.state.bodies.get_mut(&b).unwrap();
    entry.applied_damping = (1., 1.);
    entry.applied_gravity_scale = 0.;
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource());
    assert_eq!(world.state.awake_dynamic, [b]);
    assert!(world.scratch.pre_step_awake.contains(&id));
    let entry = &world.state.bodies[&b];
    assert_eq!(entry.applied_damping, (0., 0.));
    assert_eq!(entry.applied_gravity_scale, entry.gravity_scale);
    assert!(app.world().get::<Velocity3d>(b).unwrap().linear.y < 0.);
}

#[cfg(feature = "rapier")]
#[test]
fn clones_share_lazily_built_geometry() {
    let shape = PreparedShape3d::new(&Collider3d::sphere(1.)).unwrap();
    let copy = shape.clone();
    assert!(std::ptr::eq(
        shape.inner.baryx_shape().unwrap(),
        copy.inner.baryx_shape().unwrap()
    ));
}

#[test]
fn finite_motor_parameters_cannot_overflow_native_drive() {
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let a = w.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::IDENTITY,
        ))
        .id();
    let joint = w
        .spawn((
            Joint3d::new(a, b, JointKind3d::Prismatic { limits: None }),
            JointMotor3d {
                target_pos: f32::MAX,
                target_vel: 0.,
                stiffness: 2.,
                damping: 1.,
                max_force: 1.,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().joint_error(joint),
        Some(PhysicsError3d::InvalidJoint)
    );
}

#[test]
fn identity_reordering_preserves_active_solids_and_sensors_across_rebase() {
    use crate::{CollisionEvent3d, Sensor3d, SensorEvent3d};
    use nara_ecs::Messages;
    use nara_scene::EntityIdentity;
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    ecs.insert_resource(FloatingOriginSettings3d {
        enabled: true,
        rebase_threshold: 500.,
        ..Default::default()
    });
    let anchor = ecs.spawn((FloatingOrigin3d, Transform::default())).id();
    let id = |n| EntityIdentity(nara_core::EntityUuid::try_from_bytes([n; 16]).unwrap());
    let mut pairs = Vec::new();
    for (n, x) in [(1, 0.), (4, 10.)] {
        let shape = Collider3d::Cuboid {
            half_extents: Vec3::ONE,
        };
        let a = ecs
            .spawn((
                id(n),
                RigidBody3d::KinematicPosition,
                shape.clone(),
                Transform::from_xyz(x, 0., 0.),
            ))
            .id();
        let b = ecs
            .spawn((
                id(n + 1),
                RigidBody3d::Static,
                shape,
                Transform::from_xyz(x + 1., 0., 0.),
            ))
            .id();
        if n == 4 {
            ecs.entity_mut(b).insert(Sensor3d);
        }
        pairs.push((a, b, n));
    }
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let drain = |ecs: &mut nara_ecs::World| {
        (
            ecs.resource_mut::<Messages<CollisionEvent3d>>()
                .drain()
                .collect::<Vec<_>>(),
            ecs.resource_mut::<Messages<SensorEvent3d>>()
                .drain()
                .collect::<Vec<_>>(),
        )
    };
    let (solids, sensors) = drain(ecs);
    assert_eq!(
        solids,
        [CollisionEvent3d::Started {
            a: pairs[0].0,
            b: pairs[0].1
        }]
    );
    assert_eq!(
        sensors,
        [SensorEvent3d::Entered {
            a: pairs[1].0,
            b: pairs[1].1
        }]
    );
    let before = ecs.resource::<PhysicsWorld3d>().committed_contacts();
    assert_eq!(before.len(), 2);
    for &(a, _, n) in &pairs {
        ecs.entity_mut(a).insert(id(n + 2));
    }
    for tick in 0..3 {
        if tick == 1 {
            app.world_mut()
                .unwrap()
                .entity_mut(anchor)
                .insert(Transform::from_xyz(1024., 0., 0.));
        }
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        assert_eq!(drain(ecs), (vec![], vec![]));
        let contacts = ecs.resource::<PhysicsWorld3d>().committed_contacts();
        assert_eq!(contacts.len(), 2);
        for (old, new) in before.iter().zip(contacts) {
            assert_eq!((old.a, old.b), (new.b, new.a));
            assert_eq!(old.normal, -new.normal);
            assert_eq!(old.penetration, new.penetration);
            let shift = if tick == 0 { 0. } else { 1024. };
            assert_eq!(new.point, old.point - Vec3::X * shift);
        }
    }
    let ecs = app.world_mut().unwrap();
    for &(a, b, _) in &pairs {
        ecs.despawn(a);
        ecs.despawn(b);
    }
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let (solids, sensors) = drain(ecs);
    assert_eq!(
        solids,
        [CollisionEvent3d::Stopped {
            a: pairs[0].1,
            b: pairs[0].0
        }]
    );
    assert_eq!(
        sensors,
        [SensorEvent3d::Exited {
            a: pairs[1].1,
            b: pairs[1].0
        }]
    );
    assert!(
        baryx_ref(ecs.resource())
            .state
            .active_shape_pairs
            .is_empty()
    );
}

impl BaryxWorld3d {
    pub(crate) fn enqueue_test_push(&mut self, push: PendingCharacterPush<Vec3>) {
        self.state.pending_pushes.push(push);
    }
}
