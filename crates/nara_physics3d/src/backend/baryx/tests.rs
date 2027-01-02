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

pub(super) fn baryx_ref(physics: &PhysicsWorld3d) -> &BaryxWorld3d {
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
        None,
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

#[test]
fn character_sweep_distant_overrides_take_zero_clone_fast_path() {
    use crate::{CharacterController3d, Sensor3d};
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    // 200 static bodies around the playfield plus distant zero-mask and sensor bodies.
    w.spawn_batch((0..200).map(|i| {
        (
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::splat(0.5)),
            Transform::from_xyz((i % 20) as f32 * 3.0, -1.0, (i / 20) as f32 * 3.0),
        )
    }));
    let distant_zero_mask = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::splat(1.0)),
            CollisionGroups3d::new(0, 0),
            Transform::from_xyz(500.0, 0.0, 0.0),
        ))
        .id();
    let distant_sensor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::splat(1.0)),
            Sensor3d,
            Transform::from_xyz(-500.0, 0.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld3d>();
    let bx = baryx_ref(physics);
    assert!(bx.state.zero_mask_entities.contains(&distant_zero_mask));
    assert!(bx.state.sensor_entities.contains(&distant_sensor));
    assert_eq!(bx.state.sensor_entities.len(), 1);

    let controller = CharacterController3d::new(
        &Collider3d::capsule_y(0.5, 0.3),
        CharacterConfig3d::default(),
    )
    .unwrap();
    let pose = PhysicsPose3d::new(Vec3::new(0.0, 0.4, 0.0), Quat::IDENTITY);

    bx.reset_character_micro_worlds_built();
    for include_sensors in [false, true] {
        let filter = PhysicsQueryFilter3d {
            include_sensors,
            ..Default::default()
        };
        let mv = physics
            .move_character(&controller, pose, Vec3::new(0.5, -0.2, 0.0), STEP, filter)
            .unwrap();
        assert!(mv.grounded);
    }
    assert_eq!(
        bx.character_micro_worlds_built(),
        0,
        "distant zero-mask and sensor bodies must not construct a micro-world"
    );
}

#[test]
fn character_sweep_micro_world_trimesh_overrides_carry_and_reverse_order_parity() {
    use crate::{CharacterController3d, Sensor3d};
    use nara_scene::EntityIdentity;

    let run = |reverse: bool| {
        let mut app = baryx_app();
        let w = app.world_mut().unwrap();
        w.resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        fn id(n: u8) -> EntityIdentity {
            EntityIdentity(nara_core::EntityUuid::try_from_bytes([n; 16]).unwrap())
        }

        type SpawnSpec = (u8, Box<dyn FnOnce(&mut nara_ecs::World) -> Entity>);
        let mut specs: Vec<SpawnSpec> = vec![
            (
                1,
                Box::new(|w| {
                    // Moving kinematic floor carrying the character along +Z.
                    w.spawn((
                        id(1),
                        RigidBody3d::KinematicPosition,
                        Collider3d::cuboid_half(Vec3::new(4.0, 0.5, 4.0)),
                        Transform::from_xyz(0.0, -0.5, 0.0),
                    ))
                    .id()
                }),
            ),
            (
                2,
                Box::new(|w| {
                    // Native Arc<TriMesh3d> thin wall blocking +X at x = 1.2.
                    w.spawn((
                        id(2),
                        RigidBody3d::Static,
                        Collider3d::TriMesh {
                            vertices: std::sync::Arc::from([
                                Vec3::new(0.0, -2.0, -2.0),
                                Vec3::new(0.0, 2.0, -2.0),
                                Vec3::new(0.0, 2.0, 2.0),
                                Vec3::new(0.0, -2.0, 2.0),
                            ]),
                            indices: std::sync::Arc::from([[0, 2, 1], [0, 3, 2]]),
                        },
                        Transform::from_xyz(1.2, 1.0, 0.0),
                    ))
                    .id()
                }),
            ),
            (
                3,
                Box::new(|w| {
                    // Nearby zero-mask obstacle blocking +Z carry path (front face at z = 0.9).
                    w.spawn((
                        id(3),
                        RigidBody3d::Static,
                        Collider3d::cuboid_half(Vec3::new(2.0, 2.0, 0.2)),
                        CollisionGroups3d::new(0, 0),
                        Transform::from_xyz(0.0, 1.0, 1.1),
                    ))
                    .id()
                }),
            ),
            (
                4,
                Box::new(|w| {
                    // Nearby sensor obstacle blocking -X (face at x = -0.7).
                    w.spawn((
                        id(4),
                        RigidBody3d::Static,
                        Collider3d::cuboid_half(Vec3::new(0.2, 2.0, 2.0)),
                        Sensor3d,
                        Transform::from_xyz(-0.9, 1.0, 0.0),
                    ))
                    .id()
                }),
            ),
            (
                5,
                Box::new(|w| {
                    // Excluded blocker right in front of the character along +X.
                    w.spawn((
                        id(5),
                        RigidBody3d::Static,
                        Collider3d::cuboid_half(Vec3::new(0.1, 2.0, 2.0)),
                        Transform::from_xyz(0.6, 1.0, 0.0),
                    ))
                    .id()
                }),
            ),
        ];
        if reverse {
            specs.reverse();
        }
        let mut spawned = HashMap::new();
        for (tag, spawn_fn) in specs {
            spawned.insert(tag, spawn_fn(w));
        }
        let platform = spawned[&1];
        let thin_wall = spawned[&2];
        let zero_mask = spawned[&3];
        let sensor = spawned[&4];
        let excluded = spawned[&5];

        app.step_fixed(STEP).unwrap();
        // Move platform along +Z so its kinematic velocity carries the character toward zero_mask.
        app.world_mut()
            .unwrap()
            .entity_mut(platform)
            .insert(Transform::from_xyz(0.0, -0.5, 0.4));
        app.step_fixed(STEP).unwrap();

        let controller = CharacterController3d::new(
            &Collider3d::capsule_y(0.5, 0.3),
            CharacterConfig3d::default(),
        )
        .unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        let bx = baryx_ref(physics);
        bx.reset_character_micro_worlds_built();

        let filter = PhysicsQueryFilter3d {
            include_sensors: true,
            exclude_entities: [Some(excluded), None, None, None],
            ..Default::default()
        };
        let pose = PhysicsPose3d::new(Vec3::new(0.0, 0.82, 0.4), Quat::IDENTITY);

        // 1. Move +X past the excluded blocker into the TriMesh thin wall while carried +Z
        //    into the zero-mask blocker.
        let mv_pos_x = physics
            .move_character(&controller, pose, Vec3::new(2.0, 0.0, 0.0), STEP, filter)
            .unwrap();
        assert!(bx.character_micro_worlds_built() >= 1);
        assert!(mv_pos_x.grounded);
        assert_eq!(mv_pos_x.ground_entity, Some(platform));
        assert!(
            mv_pos_x.translation.x > 0.7 && mv_pos_x.translation.x < 1.0,
            "must pass excluded wall at x=0.6 and stop at TriMesh thin wall at x=1.2: {mv_pos_x:?}"
        );
        assert_eq!(mv_pos_x.wall_entity, Some(thin_wall));
        assert!(
            mv_pos_x.ground_carry.z > 0.0 && mv_pos_x.ground_carry.z < 0.4,
            "moving platform carry must advance and stop against zero-mask blocker: {mv_pos_x:?}"
        );

        // 2. Move -X into the sensor body with include_sensors: true.
        let mv_neg_x = physics
            .move_character(&controller, pose, Vec3::new(-2.0, 0.0, 0.0), STEP, filter)
            .unwrap();
        assert_eq!(mv_neg_x.wall_entity, Some(sensor));
        assert!(mv_neg_x.translation.x < 0.0 && mv_neg_x.translation.x > -0.7);

        // Verify zero-mask entity directly stops +Z sweep too.
        let mv_z = physics
            .move_character(
                &controller,
                pose,
                Vec3::new(0.0, 0.0, 1.0),
                Duration::ZERO,
                PhysicsQueryFilter3d {
                    include_sensors: false,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(mv_z.wall_entity, Some(zero_mask));

        (
            mv_pos_x.translation.to_array().map(f32::to_bits),
            mv_pos_x.ground_carry.to_array().map(f32::to_bits),
            mv_pos_x.collision_count,
            mv_neg_x.translation.to_array().map(f32::to_bits),
            mv_z.translation.to_array().map(f32::to_bits),
        )
    };

    assert_eq!(run(false), run(true));
}

#[test]
fn clock_change_defers_damping_on_sleepers_and_applies_explicit_edits_and_area_exits() {
    use crate::{Damping3d, PhysicsArea3d, Sensor3d};
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();

    // 1. Pure clock switch defers damping on sleeping body without waking it, and preserves
    //    exact checkpoint digest across restore.
    let sleeper = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(0.0, 0.0, 0.0),
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
        ))
        .id();
    // 2. Body whose Damping3d will be explicitly edited on the same tick as a clock switch.
    let edited = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(5.0, 0.0, 0.0),
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
        ))
        .id();
    // 3. Body inside a damping area that exits on the same tick as a clock switch.
    let area = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid(Vec3::splat(2.0)),
            Sensor3d,
            Transform::from_xyz(12.0, 0.0, 0.0),
            PhysicsArea3d {
                linear_damping: Some(12.0),
                angular_damping: Some(8.0),
                ..Default::default()
            },
        ))
        .id();
    let area_body = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(12.0, 0.0, 0.0),
            Damping3d {
                linear: 1.5,
                angular: 0.75,
            },
        ))
        .id();

    let dt_20 = Duration::from_millis(20);
    let dt_50 = Duration::from_millis(50);
    app.step_fixed(dt_20).unwrap();

    let (sleeper_id, old_sleeper_damping, substeps) = {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        let substeps = bx.storage.world().config().substeps.max(1);
        for e in [sleeper, edited, area_body] {
            let id = bx.state.bodies[&e].body_id;
            bx.storage.world_mut().set_body_sleeping(id, true).unwrap();
        }
        let entry = &bx.state.bodies[&sleeper];
        (entry.body_id, entry.applied_damping, substeps)
    };
    // Step twice more at dt=20ms so all three bodies are deep sleepers (absent from
    // `awake_dynamic` and `writeback`) before the clock switch + edits.
    app.step_fixed(dt_20).unwrap();
    app.step_fixed(dt_20).unwrap();
    {
        let bx = baryx_ref(app.world().resource());
        assert!(bx.state.awake_dynamic.is_empty());
        assert!(bx.state.writeback.is_empty());
    }

    // Same tick: switch dt 20ms -> 50ms, explicitly edit `edited` Damping3d, and disable `area`.
    {
        let w = app.world_mut().unwrap();
        w.entity_mut(edited).insert(Damping3d {
            linear: 7.0,
            angular: 4.0,
        });
        w.get_mut::<PhysicsArea3d>(area).unwrap().enabled = false;
    }
    app.step_fixed(dt_50).unwrap();

    {
        let bx = baryx_ref(app.world().resource());
        // Sleeper was NOT woken and kept its dt=20ms damping.
        assert_eq!(bx.storage.world().is_body_awake(sleeper_id), Some(false));
        assert_eq!(
            bx.state.bodies[&sleeper].applied_damping,
            old_sleeper_damping
        );
        assert_eq!(bx.state.bodies[&sleeper].damping_dt, dt_20.as_secs_f32());

        // Explicitly edited body immediately applied its new damping under dt=50ms.
        let expected_edited = (
            baryx_equivalent_damping(7.0, dt_50.as_secs_f32(), substeps),
            baryx_equivalent_damping(4.0, dt_50.as_secs_f32(), substeps),
        );
        assert_eq!(bx.state.bodies[&edited].applied_damping, expected_edited);
        assert_eq!(bx.state.bodies[&edited].damping_dt, dt_50.as_secs_f32());

        // Body leaving the damping area immediately restored authored damping under dt=50ms.
        let expected_area = (
            baryx_equivalent_damping(1.5, dt_50.as_secs_f32(), substeps),
            baryx_equivalent_damping(0.75, dt_50.as_secs_f32(), substeps),
        );
        assert_eq!(bx.state.bodies[&area_body].applied_damping, expected_area);
        assert_eq!(bx.state.bodies[&area_body].damping_dt, dt_50.as_secs_f32());
    }

    // Second tick at dt=50ms: sleeper STILL stays asleep and deferred.
    app.step_fixed(dt_50).unwrap();
    {
        let bx = baryx_ref(app.world().resource());
        assert_eq!(bx.storage.world().is_body_awake(sleeper_id), Some(false));
        assert_eq!(
            bx.state.bodies[&sleeper].applied_damping,
            old_sleeper_damping
        );
        assert_eq!(bx.state.bodies[&sleeper].damping_dt, dt_20.as_secs_f32());
    }

    // Checkpoint capture & restore must preserve per-body damping_dt and exact solver digest.
    let tracked = [sleeper, edited, area, area_body];
    let (cp, digest_before) = {
        let physics = app.world().resource::<PhysicsWorld3d>();
        let bx = baryx_ref(physics);
        (
            physics.try_capture_checkpoint().unwrap(),
            solver_bytes(bx, &tracked),
        )
    };
    app.world_mut()
        .unwrap()
        .entity_mut(sleeper)
        .insert(Velocity3d {
            linear: Vec3::X,
            angular: Vec3::ZERO,
        });
    app.step_fixed(dt_50).unwrap();
    let expected_woken = (
        baryx_equivalent_damping(3.0, dt_50.as_secs_f32(), substeps),
        baryx_equivalent_damping(2.0, dt_50.as_secs_f32(), substeps),
    );
    assert_eq!(
        baryx_ref(app.world().resource()).state.bodies[&sleeper].applied_damping,
        expected_woken
    );
    assert_eq!(
        baryx_ref(app.world().resource()).state.bodies[&sleeper].damping_dt,
        dt_50.as_secs_f32()
    );

    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .try_restore_checkpoint(&cp)
        .unwrap();
    let bx = baryx_ref(app.world().resource());
    assert_eq!(solver_bytes(bx, &tracked), digest_before);
    assert_eq!(bx.state.bodies[&sleeper].damping_dt, dt_20.as_secs_f32());
    assert_eq!(
        bx.state.bodies[&sleeper].applied_damping,
        old_sleeper_damping
    );
}

#[test]
fn character_sweep_pending_kinematic_target_jump_does_not_tunnel_and_hits_overrides() {
    use crate::{CharacterController3d, Sensor3d};
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();

    // Wide kinematic platform starting stationary at x = 0.
    let platform = w
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::cuboid_half(Vec3::new(20.0, 0.5, 4.0)),
            Transform::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    // Solid wall far outside the tiny 0.1m displacement envelope, blocking the +12m target jump.
    let wall = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 2.0, 2.0)),
            Transform::from_xyz(6.0, 1.0, 0.0),
        ))
        .id();
    // Nearby non-blocking sensor so `include_sensors: true` constructs a LocalSweepWorld.
    let _nearby_sensor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 1.0, 0.2)),
            Sensor3d,
            Transform::from_xyz(0.0, 1.0, 1.5),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    // Stage a large pending_kinematic_target jump (+12m along +X) while kinematic_vel is still 0.
    let target = PhysicsPose3d::new(Vec3::new(12.0, -0.5, 0.0), Quat::IDENTITY);
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        assert_eq!(
            bx.state.bodies[&platform].kinematic_vel,
            (Vec3::ZERO, Vec3::ZERO)
        );
        let plat_id = bx.state.bodies[&platform].body_id;
        bx.storage
            .world_mut()
            .set_kinematic_target(
                plat_id,
                to_bx_vec3(target.translation),
                to_bx_quat(target.rotation),
            )
            .unwrap();
        bx.state
            .bodies
            .get_mut(&platform)
            .unwrap()
            .pending_kinematic_target = Some(target);
    }

    let controller = CharacterController3d::new(
        &Collider3d::capsule_y(0.5, 0.3),
        CharacterConfig3d::default(),
    )
    .unwrap();
    let pose = PhysicsPose3d::new(Vec3::new(0.0, 0.805, 0.0), Quat::IDENTITY);
    let disp = Vec3::new(0.1, 0.0, 0.0);

    let physics = app.world().resource::<PhysicsWorld3d>();
    let bx = baryx_ref(physics);
    bx.reset_character_micro_worlds_built();
    let mv_live = physics
        .move_character(
            &controller,
            pose,
            disp,
            STEP,
            PhysicsQueryFilter3d {
                include_sensors: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bx.character_micro_worlds_built(), 0);

    let mv_micro = physics
        .move_character(
            &controller,
            pose,
            disp,
            STEP,
            PhysicsQueryFilter3d {
                include_sensors: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bx.character_micro_worlds_built(), 1);
    assert_eq!(mv_micro.wall_entity, Some(wall));
    assert!(
        mv_micro.translation.x > 4.0 && mv_micro.translation.x < 6.0,
        "character must stop against solid wall along target path without tunneling: {mv_micro:?}"
    );
    assert_eq!(
        mv_micro.translation.to_array().map(f32::to_bits),
        mv_live.translation.to_array().map(f32::to_bits)
    );

    // Add a zero-mask override along the jump path (at x = 4.0, before the solid wall at x = 6.0)
    // and keep the platform stationary at x = 0 before staging the pending target again.
    let path_override = {
        let ecs = app.world_mut().unwrap();
        ecs.entity_mut(platform)
            .insert((Transform::from_xyz(0.0, -0.5, 0.0), Teleport3d));
        ecs.spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 2.0, 2.0)),
            CollisionGroups3d::new(0, 0),
            Transform::from_xyz(4.0, 1.0, 0.0),
        ))
        .id()
    };
    app.step_fixed(STEP).unwrap();
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        assert_eq!(
            bx.state.bodies[&platform].kinematic_vel,
            (Vec3::ZERO, Vec3::ZERO)
        );
        let plat_id = bx.state.bodies[&platform].body_id;
        bx.storage
            .world_mut()
            .set_kinematic_target(
                plat_id,
                to_bx_vec3(target.translation),
                to_bx_quat(target.rotation),
            )
            .unwrap();
        bx.state
            .bodies
            .get_mut(&platform)
            .unwrap()
            .pending_kinematic_target = Some(target);
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    let mv_override = physics
        .move_character(
            &controller,
            pose,
            disp,
            STEP,
            PhysicsQueryFilter3d {
                include_sensors: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(mv_override.wall_entity, Some(path_override));
    assert!(
        mv_override.translation.x > 2.5 && mv_override.translation.x < 4.0,
        "character must hit zero-mask override along pending_kinematic_target path: {mv_override:?}"
    );
}

#[test]
fn character_sweep_zero_duration_on_moving_support_matches_live_world_without_tunneling() {
    use crate::{CharacterController3d, Sensor3d};
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();

    // Moving KinematicVelocity platform: during Duration::ZERO, CharacterVirtual steps dt=1.0
    // and carries by 10m along +X.
    let _platform = w
        .spawn((
            RigidBody3d::KinematicVelocity,
            Collider3d::cuboid_half(Vec3::new(20.0, 0.5, 4.0)),
            Transform::from_xyz(0.0, -0.5, 0.0),
            Velocity3d {
                linear: Vec3::new(10.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    // Solid wall at x = 6.0 (well past the 0.1m displacement unless dt=1.0 carry is estimated).
    let wall = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 2.0, 2.0)),
            Transform::from_xyz(6.0, 1.0, 0.0),
        ))
        .id();
    let _nearby_sensor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 1.0, 0.2)),
            Sensor3d,
            Transform::from_xyz(0.0, 1.0, 1.5),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let controller = CharacterController3d::new(
        &Collider3d::capsule_y(0.5, 0.3),
        CharacterConfig3d::default(),
    )
    .unwrap();
    let pose = PhysicsPose3d::new(Vec3::new(0.0, 0.805, 0.0), Quat::IDENTITY);
    let disp = Vec3::new(0.1, 0.0, 0.0);

    let physics = app.world().resource::<PhysicsWorld3d>();
    let bx = baryx_ref(physics);
    bx.reset_character_micro_worlds_built();
    let mv_live = physics
        .move_character(
            &controller,
            pose,
            disp,
            Duration::ZERO,
            PhysicsQueryFilter3d {
                include_sensors: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bx.character_micro_worlds_built(), 0);

    let mv_micro = physics
        .move_character(
            &controller,
            pose,
            disp,
            Duration::ZERO,
            PhysicsQueryFilter3d {
                include_sensors: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bx.character_micro_worlds_built(), 1);
    assert_eq!(mv_micro.wall_entity, Some(wall));
    assert!(
        mv_micro.translation.x > 4.0 && mv_micro.translation.x < 6.0,
        "Duration::ZERO sweep on moving support must not tunnel through wall: {mv_micro:?}"
    );
    assert_eq!(
        mv_micro.translation.to_array().map(f32::to_bits),
        mv_live.translation.to_array().map(f32::to_bits)
    );
}

#[test]
fn character_micro_world_preserves_gravity_config_locked_axes_gravity_scale_and_skips_disabled_overrides()
 {
    use crate::{CharacterController3d, GravityScale3d, Sensor3d};
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();

    let locks = LockedAxes3d {
        lock_translation_y: true,
        lock_rotation_x: true,
        lock_rotation_z: true,
        ..Default::default()
    };
    let dyn_body = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::cuboid_half(Vec3::new(3.0, 0.5, 3.0)),
            Transform::from_xyz(0.0, -0.5, 0.0),
            GravityScale3d(0.0),
            locks,
            crate::Ccd3d,
            Velocity3d {
                linear: Vec3::new(1.5, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    let nearby_sensor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(0.2, 1.0, 0.2)),
            Sensor3d,
            Transform::from_xyz(0.0, 1.0, 1.5),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let controller = CharacterController3d::new(
        &Collider3d::capsule_y(0.5, 0.3),
        CharacterConfig3d::default(),
    )
    .unwrap();
    let pose = PhysicsPose3d::new(Vec3::new(0.0, 0.82, 0.0), Quat::IDENTITY);
    let disp = Vec3::new(0.5, 0.0, 0.0);

    {
        let physics = app.world().resource::<PhysicsWorld3d>();
        let bx = baryx_ref(physics);
        bx.reset_character_micro_worlds_built();

        // Inspect LocalSweepWorld directly to prove zero phantom -9.81 gravity drift
        // and faithful per-body locked_axes/gravity_scale/config propagation.
        let filter = PhysicsQueryFilter3d {
            include_sensors: true,
            ..Default::default()
        };
        let validated = bx
            .validate_character_sweep(&controller, pose, disp, STEP, None)
            .unwrap();
        let mut excluded = [BodyId::default(); 4];
        let live_qf = bx.query_filter(filter, &mut excluded);
        let mut probe_hits = Vec::new();
        let local = bx
            .character_query_world(
                &validated,
                pose,
                disp,
                filter,
                live_qf,
                &|_| true,
                &mut probe_hits,
            )
            .unwrap()
            .expect("nearby sensor must build a LocalSweepWorld");
        let live_world = bx.storage.world();
        assert_eq!(local.world.gravity(), live_world.gravity());
        assert_eq!(local.world.config(), live_world.config());
        let live_dyn_id = bx.state.bodies[&dyn_body].body_id;
        let local_dyn_id = local.entity_to_body[&dyn_body];
        assert_eq!(
            local.world.body_gravity_scale(local_dyn_id),
            live_world.body_gravity_scale(live_dyn_id)
        );
        assert_eq!(
            local.world.body_locked_axes(local_dyn_id),
            live_world.body_locked_axes(live_dyn_id)
        );
        assert_eq!(
            local
                .world
                .predicted_step_pose(local_dyn_id, STEP.as_secs_f32())
                .unwrap(),
            live_world
                .predicted_step_pose(live_dyn_id, STEP.as_secs_f32())
                .unwrap()
        );

        // End-to-end move_character parity between micro-world and live world.
        bx.reset_character_micro_worlds_built();
        let mv_live = physics
            .move_character(
                &controller,
                pose,
                disp,
                STEP,
                PhysicsQueryFilter3d {
                    include_sensors: false,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(bx.character_micro_worlds_built(), 0);
        let mv_micro = physics
            .move_character(&controller, pose, disp, STEP, filter)
            .unwrap();
        assert_eq!(bx.character_micro_worlds_built(), 1);
        assert_eq!(
            mv_micro.translation.to_array().map(f32::to_bits),
            mv_live.translation.to_array().map(f32::to_bits)
        );
        assert_eq!(
            mv_micro.ground_carry.to_array().map(f32::to_bits),
            mv_live.ground_carry.to_array().map(f32::to_bits)
        );
    }

    // Disabling the nearby sensor in the native world must bypass LocalSweepWorld construction.
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        let sensor_id = bx.state.bodies[&nearby_sensor].body_id;
        bx.storage
            .world_mut()
            .set_body_enabled(sensor_id, false)
            .unwrap();
        bx.storage.world_mut().sync_queries().unwrap();
        bx.reset_character_micro_worlds_built();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    let _ = physics
        .move_character(
            &controller,
            pose,
            disp,
            STEP,
            PhysicsQueryFilter3d {
                include_sensors: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        baryx_ref(physics).character_micro_worlds_built(),
        0,
        "disabled override body must not trigger LocalSweepWorld construction"
    );
}

#[test]
fn spawning_sleeping_dynamic_body_with_damping_stays_asleep_across_ticks_and_simultaneous_edits() {
    use crate::Damping3d;
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let sleeper = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(0.0, 5.0, 0.0),
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
            Sleeping3d {
                sleeping: true,
                can_sleep: true,
            },
        ))
        .id();

    let dt_20 = Duration::from_millis(20);
    let dt_50 = Duration::from_millis(50);

    // Tick 1: must initialize effective damping BEFORE sleeping so it does not wake on Tick 1.
    app.step_fixed(dt_20).unwrap();
    {
        let bx = baryx_ref(app.world().resource());
        let substeps = bx.storage.world().config().substeps.max(1);
        let entry = &bx.state.bodies[&sleeper];
        assert_eq!(
            bx.storage.world().is_body_awake(entry.body_id),
            Some(false),
            "sleeping body spawned with non-zero Damping3d must stay asleep on Tick 1"
        );
        assert!(app.world().get::<Sleeping3d>(sleeper).unwrap().sleeping);
        assert_eq!(
            entry.applied_damping,
            (
                baryx_equivalent_damping(3.0, dt_20.as_secs_f32(), substeps),
                baryx_equivalent_damping(2.0, dt_20.as_secs_f32(), substeps),
            )
        );
        assert_eq!(entry.damping_dt, dt_20.as_secs_f32());
        assert_eq!(
            app.world().get::<Transform>(sleeper).unwrap().translation,
            Vec3::new(0.0, 5.0, 0.0)
        );
    }

    // Tick 2 & clock switch Tick 3: must remain asleep.
    app.step_fixed(dt_20).unwrap();
    app.step_fixed(dt_50).unwrap();
    {
        let bx = baryx_ref(app.world().resource());
        let entry = &bx.state.bodies[&sleeper];
        assert_eq!(bx.storage.world().is_body_awake(entry.body_id), Some(false));
        assert!(app.world().get::<Sleeping3d>(sleeper).unwrap().sleeping);
    }

    // Wake it, then simultaneously edit Damping3d and put it back to sleep on the same tick.
    app.world_mut()
        .unwrap()
        .get_mut::<Sleeping3d>(sleeper)
        .unwrap()
        .sleeping = false;
    app.step_fixed(dt_50).unwrap();
    assert!(!app.world().get::<Sleeping3d>(sleeper).unwrap().sleeping);

    app.world_mut().unwrap().entity_mut(sleeper).insert((
        Damping3d {
            linear: 6.0,
            angular: 4.0,
        },
        Sleeping3d {
            sleeping: true,
            can_sleep: true,
        },
    ));
    app.step_fixed(dt_50).unwrap();
    {
        let bx = baryx_ref(app.world().resource());
        let substeps = bx.storage.world().config().substeps.max(1);
        let entry = &bx.state.bodies[&sleeper];
        assert_eq!(
            bx.storage.world().is_body_awake(entry.body_id),
            Some(false),
            "simultaneous Damping3d + Sleeping3d{{sleeping:true}} edit must leave body asleep"
        );
        assert!(app.world().get::<Sleeping3d>(sleeper).unwrap().sleeping);
        assert_eq!(
            entry.applied_damping,
            (
                baryx_equivalent_damping(6.0, dt_50.as_secs_f32(), substeps),
                baryx_equivalent_damping(4.0, dt_50.as_secs_f32(), substeps),
            )
        );
        assert_eq!(entry.damping_dt, dt_50.as_secs_f32());
    }
}

#[test]
fn dynamic_to_static_type_change_matches_fresh_static_solver_digest_and_pending_wake_refreshes_damping()
 {
    use crate::Damping3d;
    let mut migrated = baryx_app();
    migrated
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let e_mig = migrated
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(1.0, 2.0, 3.0),
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
        ))
        .id();
    migrated.step_fixed(STEP).unwrap();
    migrated
        .world_mut()
        .unwrap()
        .entity_mut(e_mig)
        .insert(RigidBody3d::Static);
    migrated.step_fixed(STEP).unwrap();

    let mut fresh = baryx_app();
    fresh
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let e_fresh = fresh
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            Collider3d::sphere(0.5),
            Transform::from_xyz(1.0, 2.0, 3.0),
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
        ))
        .id();
    fresh.step_fixed(STEP).unwrap();
    fresh.step_fixed(STEP).unwrap();

    let bx_mig = baryx_ref(migrated.world().resource());
    let bx_fresh = baryx_ref(fresh.world().resource());
    assert_eq!(bx_mig.state.bodies[&e_mig].damping_dt, 0.0);
    assert_eq!(
        solver_bytes(bx_mig, &[e_mig]),
        solver_bytes(bx_fresh, &[e_fresh])
    );

    // Pending support wakes must drain BEFORE effective damping sync so a woken sleeper
    // gets fresh dt2 damping on its very first awake tick.
    let mut wake_app = baryx_app();
    wake_app
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let sleeper = wake_app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::IDENTITY,
            Damping3d {
                linear: 3.0,
                angular: 2.0,
            },
            Sleeping3d {
                sleeping: true,
                can_sleep: true,
            },
        ))
        .id();
    let dt1 = Duration::from_millis(20);
    let dt2 = Duration::from_millis(50);
    wake_app.step_fixed(dt1).unwrap();
    {
        let mut physics = wake_app
            .world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        assert_eq!(
            bx.storage
                .world()
                .is_body_awake(bx.state.bodies[&sleeper].body_id),
            Some(false)
        );
        bx.state.pending_wakes.push(sleeper);
    }
    wake_app.step_fixed(dt2).unwrap();
    let bx = baryx_ref(wake_app.world().resource());
    let substeps = bx.storage.world().config().substeps.max(1);
    let entry = &bx.state.bodies[&sleeper];
    assert_eq!(bx.storage.world().is_body_awake(entry.body_id), Some(true));
    assert_eq!(
        entry.applied_damping,
        (
            baryx_equivalent_damping(3.0, dt2.as_secs_f32(), substeps),
            baryx_equivalent_damping(2.0, dt2.as_secs_f32(), substeps),
        )
    );
    assert_eq!(entry.damping_dt, dt2.as_secs_f32());
}

#[test]
fn revolute_out_of_range_limits_reject_before_mutating_contacts_enabled() {
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let a = w.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(0.0, 2.0, 0.0),
            Sleeping3d {
                sleeping: true,
                can_sleep: true,
            },
        ))
        .id();
    let joint = Joint3d::new(
        a,
        b,
        JointKind3d::Revolute {
            limits: Some([-1.0, 1.0]),
        },
    );
    let owner = w.spawn(joint).id();
    app.step_fixed(STEP).unwrap();

    // Directly invoke update_joint with simultaneous contacts_enabled flip + out-of-range
    // [-4.0, 4.0] limits: must reject BEFORE mutating collide_connected or waking body b.
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let bx = baryx_mut(&mut physics);
        let joint_id = bx.state.joints[&owner].joint_id;
        let body_b_id = bx.state.bodies[&b].body_id;
        let order = bx.state.joints[&owner].order;
        bx.storage
            .world_mut()
            .set_body_sleeping(body_b_id, true)
            .unwrap();
        assert_eq!(bx.storage.world().is_body_awake(body_b_id), Some(false));
        assert!(
            !bx.storage
                .world()
                .joint_desc(joint_id)
                .unwrap()
                .collide_connected
        );

        let mut bad_joint = joint;
        bad_joint.contacts_enabled = true;
        bad_joint.kind = JointKind3d::Revolute {
            limits: Some([-4.0, 4.0]),
        };
        assert_eq!(
            bx.update_joint(owner, bad_joint, None, order),
            Err(PhysicsError3d::InvalidJoint)
        );
        assert!(
            !bx.storage
                .world()
                .joint_desc(joint_id)
                .unwrap()
                .collide_connected,
            "native collide_connected must not be mutated before limits validation fails"
        );
        assert_eq!(
            bx.storage.world().is_body_awake(body_b_id),
            Some(false),
            "sleeping endpoint must not be woken by a rejected joint edit"
        );
    }

    // End-to-end ECS step also reports InvalidJoint.
    {
        let mut j = app.world_mut().unwrap().get_mut::<Joint3d>(owner).unwrap();
        j.contacts_enabled = true;
        j.kind = JointKind3d::Revolute {
            limits: Some([-4.0, 4.0]),
        };
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().joint_error(owner),
        Some(PhysicsError3d::InvalidJoint)
    );
}
