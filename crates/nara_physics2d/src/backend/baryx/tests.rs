use super::checkpoint::{canonical_contact_feature, encode_contact_points};
use super::*;
use crate::{
    CollisionEvent2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Sensor2d, SensorEvent2d,
};
use nara_app::App;
use nara_ecs::Disabled;
use nara_scene::spatial::{
    FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin,
};

const STEP: Duration = Duration::from_nanos(16_666_667);

fn baryx_app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app
}

fn baryx_ref(world: &PhysicsWorld2d) -> &BaryxWorld2d {
    match &world.inner {
        crate::backend::WorldInner2d::Baryx(b) => b,
        #[cfg(feature = "rapier")]
        _ => panic!("expected Baryx 2D backend"),
    }
}

fn baryx_mut(world: &mut PhysicsWorld2d) -> &mut BaryxWorld2d {
    match &mut world.inner {
        crate::backend::WorldInner2d::Baryx(b) => b,
        #[cfg(feature = "rapier")]
        _ => panic!("expected Baryx 2D backend"),
    }
}

fn canonical(
    b: &BaryxWorld2d,
    entities: &[Entity],
    raw: &[u8],
) -> Result<Vec<u8>, nara_app::FixedDigestError> {
    let order = |e| entities.iter().position(|&x| x == e).map(|i| i as u64);
    let mut out = FixedBytes::new(&order);
    b.encode_native_state(entities, &mut out, raw);
    out.try_finish()
}

// Reframe a native snapshot after changing only the cache field under test.
fn edit_constraints(bytes: &[u8], edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    use baryx_2d::foundation::binary::{
        BinaryLimits, BinaryReader, WorldKind, append_section, decode_frame, encode_frame,
    };
    let frame = decode_frame(bytes, WorldKind::World2d, BinaryLimits::default()).unwrap();
    let mut r = BinaryReader::new(frame.payload);
    let mut payload = Vec::new();
    let mut edit = Some(edit);
    while r.remaining() > 0 {
        let tag = r.u32().unwrap();
        let version = r.u16().unwrap();
        assert_eq!(r.u16().unwrap(), 0);
        let len = r.u64().unwrap() as usize;
        let mut data = r.bytes(len).unwrap().to_vec();
        if tag == u32::from_le_bytes(*b"CNST") {
            edit.take().unwrap()(&mut data);
        }
        append_section(&mut payload, tag, version, &data).unwrap();
    }
    let mut result = Vec::new();
    encode_frame(
        &mut result,
        WorldKind::World2d,
        frame.required_capabilities,
        &payload,
    )
    .unwrap();
    result
}

#[test]
fn canonical_digest_includes_second_joint_and_spring_trailer() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let anchor = ecs.spawn((RigidBody2d::Static, Transform::IDENTITY)).id();
    let mut entities = vec![anchor];
    for x in [-2., 2.] {
        let bob = ecs
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.25 },
                Transform::from_xyz(x, 0., 0.),
            ))
            .id();
        let joint = ecs
            .spawn(
                Joint2d::new(anchor, bob, JointKind2d::Revolute { limits: None })
                    .with_anchors(Vec2::ZERO, Vec2::X * (-x)),
            )
            .id();
        entities.extend([bob, joint]);
    }
    app.step_fixed(STEP).unwrap();
    let b = baryx_mut(
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .into_inner(),
    );
    let digest =
        |b: &BaryxWorld2d| canonical(b, &entities, &b.encode_binary_state().unwrap()).unwrap();
    let before = digest(b);
    let jid = b.state.joints[&entities[4]].joint_id;
    b.storage
        .world_mut()
        .set_joint_spring(jid, Some(baryx_2d::JointSpring2d::new(3., 0.7, 0.25)))
        .unwrap();
    let spring = digest(b);
    assert_ne!(before, spring);
    b.storage
        .world_mut()
        .set_joint_spring_limits(jid, Some(12.))
        .unwrap();
    let capped = digest(b);
    assert_ne!(spring, capped);
    let raw = b.encode_binary_state().unwrap();
    let changed = edit_constraints(&raw, |data| {
        let offset = 8 + (64 + 38) + (55 + 38);
        data[offset..offset + 4].copy_from_slice(&0.003f32.to_le_bytes());
    });
    assert_ne!(capped, canonical(b, &entities, &changed).unwrap());
    // A capped revolute joint has an extra 17 bytes before its spring impulse.
    let changed = edit_constraints(&raw, |data| {
        let offset = 8 + 2 * (64 + 38) + 17 - 4;
        data[offset..offset + 4].copy_from_slice(&0.125f32.to_le_bytes());
    });
    assert_ne!(capped, canonical(b, &entities, &changed).unwrap());
}

#[test]
fn canonical_digest_includes_active_sleeping_durations_and_one_way_latches() {
    let mut app = baryx_app();
    let ecs = app.world_mut().unwrap();
    let floor = ecs
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(5., 0.5),
            },
            Transform::IDENTITY,
        ))
        .id();
    let ball = ecs
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xyz(0., 1., 0.),
        ))
        .id();
    for step in 0..180 {
        app.step_fixed(STEP).unwrap();
        if step != 1 && step != 179 {
            continue;
        }
        let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        let raw = b.encode_binary_state().unwrap();
        let encode = |bytes: &[u8]| canonical(b, &[floor, ball], bytes).unwrap();
        let before = encode(&raw);
        let changed = edit_constraints(&raw, |data| {
            let at = 8 + 8 * usize::from(step == 179);
            assert_eq!(&data[at..at + 8], &1u64.to_le_bytes());
            let duration = at + 8 + 160;
            data[duration..duration + 4].copy_from_slice(&0.003f32.to_le_bytes());
        });
        assert_ne!(before, encode(&changed));
        let mut ids: Vec<_> = b.state.shape_entities.keys().map(|s| s.raw()).collect();
        ids.sort_unstable();
        let latched = edit_constraints(&raw, |data| {
            // Zero joints, one active or sleeping contact, then the latch count.
            let at = 8 + 8 + 164 + 8;
            assert_eq!(&data[at..at + 8], &[0; 8]);
            data[at] = 1;
            let mut latch = Vec::from(ids[0].to_le_bytes());
            latch.extend(ids[1].to_le_bytes());
            latch.extend(1u32.to_le_bytes());
            data.splice(at + 8..at + 8, latch);
        });
        assert_ne!(before, encode(&latched));
        let wide = edit_constraints(&latched, |data| {
            data.extend(b"EXT2");
            data.extend(0u64.to_le_bytes()); // no pending sleep transitions
            data.extend(1u32.to_le_bytes()); // upper half of the latch
        });
        assert_ne!(encode(&latched), encode(&wide));
    }
}

#[test]
fn malformed_native_state_fails_the_canonical_digest() {
    let b = BaryxWorld2d::new();
    let raw = b.encode_binary_state().unwrap();
    for bad in [
        edit_constraints(&raw, |d| d.push(0)),
        edit_constraints(&raw, |d| d[..8].fill(255)),
        edit_constraints(&raw, |d| d.extend_from_slice(b"EXT2\0\0\0\0\0\0\0\0")),
    ] {
        assert!(matches!(
            canonical(&b, &[], &bad),
            Err(nara_app::FixedDigestError::Encoding(_))
        ));
    }
}

#[test]
fn rollback_keeps_teleport_and_velocity_until_primitive_retry() {
    let mut app = baryx_app();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 1. },
            Transform::IDENTITY,
            Velocity2d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let target = Transform::from_xyz(32., 4., 0.);
    let velocity = Velocity2d {
        linear: Vec2::X * 12.,
        ..Default::default()
    };
    let updated = Collider2d::Circle { radius: 2. };
    baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at = Some(1);
    ecs.entity_mut(id)
        .insert((updated.clone(), target, Teleport2d, velocity));
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    assert!(ecs.resource::<PhysicsWorld2d>().body_error(id).is_some());
    assert_eq!(ecs.get::<Transform>(id), Some(&target));
    assert_eq!(ecs.get::<Velocity2d>(id), Some(&velocity));
    assert!(ecs.get::<Teleport2d>(id).is_some());
    baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at = None;
    app.step_fixed(STEP).unwrap();
    let ecs = app.world();
    let physics = ecs.resource::<PhysicsWorld2d>();
    assert!(physics.body_error(id).is_none());
    assert!(
        matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Primitive(spec),_)) if *spec == updated)
    );
    assert!(ecs.get::<Teleport2d>(id).is_none());
    assert!(ecs.get::<Transform>(id).unwrap().translation.x > 32.);
    assert!((ecs.get::<Velocity2d>(id).unwrap().linear.x - 12.).abs() < 0.001);
}

#[test]
fn canonical_contact_feature_preserves_identity_across_orientation() {
    let encode = |features: [u16; 2], swap| {
        let mut points = features.map(|id| {
            (
                [0.; 2],
                [0.; 2],
                [0.; 3],
                canonical_contact_feature(id, swap),
            )
        });
        let mut out = FixedBytes::new(&|_| None);
        encode_contact_points(&mut points, &mut out);
        out.try_finish().unwrap()
    };
    assert_eq!(encode([1, 2], false), encode([0x8002, 0x8001], true));
    assert_ne!(encode([1, 2], false), encode([1, 3], false));
    for id in [0, 1, 0x7234, 0xffff] {
        assert_eq!(canonical_contact_feature(id, false), id);
        assert_eq!(canonical_contact_feature(id ^ 0x8000, true), id);
        assert_ne!(canonical_contact_feature(id ^ 1, false), id);
    }
}

#[test]
fn second_attach_failure_preserves_native_and_wrapper_contact_state() {
    fn fixture(reject: bool) -> App {
        let mut app = baryx_app();
        let ecs = app.world_mut().unwrap();
        let floor = ecs
            .spawn((
                RigidBody2d::Static,
                Collider2d::Circle { radius: 1. },
                Transform::IDENTITY,
            ))
            .id();
        ecs.spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 1. },
            Transform::from_xyz(0., 1.9, 0.),
        ));
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert!(!baryx_ref(physics).state.active_shape_pairs.is_empty());
        if reject {
            let ecs = app.world_mut().unwrap();
            baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at = Some(2);
            ecs.entity_mut(floor).remove::<Collider2d>().insert(
                crate::CompoundCollider2d::new([0., 3.].map(|x| crate::CompoundBox2d {
                    center: Vec2::X * x,
                    half_extents: Vec2::splat(0.5),
                }))
                .unwrap(),
            );
        }
        app.step_fixed(STEP).unwrap();
        if reject {
            assert!(
                app.world()
                    .resource::<PhysicsWorld2d>()
                    .body_error(floor)
                    .is_some()
            );
        }
        app
    }
    let control = fixture(false);
    let failed = fixture(true);
    let a = baryx_ref(control.world().resource::<PhysicsWorld2d>());
    let b = baryx_ref(failed.world().resource::<PhysicsWorld2d>());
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
fn baryx_2d_rebase_refreshes_contacts_preserves_sleep_and_resyncs_kinematic_target() {
    let mut app = baryx_app();
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(Physics2dConfig::with_pixels_per_meter(32.0).unwrap());
        world.insert_resource(FloatingOriginSettings3d {
            enabled: true,
            rebase_threshold: 500.0,
            ..FloatingOriginSettings3d::default()
        });
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
    }

    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 0.0)))
        .id();

    // 1. Exempt sensor overlapping a shifted body at origin (will SEPARATE on rebase),
    //    and a second shifted body at x=+1000 (will NEWLY OVERLAP exempt sensor on rebase).
    let exempt_sensor = world
        .spawn((
            OriginExempt,
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::splat(20.0),
            },
            Sensor2d,
            Transform::from_xyz(0.0, 0.0, 0.0),
        ))
        .id();
    let separating_visitor = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::splat(16.0),
            },
            Transform::from_xyz(0.0, 0.0, 0.0),
        ))
        .id();
    let entering_visitor = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::splat(16.0),
            },
            Transform::from_xyz(1000.0, 0.0, 0.0),
        ))
        .id();

    // 2. Sleeping dynamic body far from origin (ppm = 32.0 introduces non-trivial scaling).
    let sleeper = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 8.0 },
            Transform::from_xyz(333.3, 444.7, 0.0),
        ))
        .id();

    // 3. Exempt KinematicPosition body with an active target.
    let exempt_kin = world
        .spawn((
            OriginExempt,
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::splat(8.0),
            },
            Transform::from_xyz(200.0, 200.0, 0.0),
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    {
        let world = app.world_mut().unwrap();
        let mut physics = world.resource_mut::<PhysicsWorld2d>();
        let b = baryx_mut(&mut physics);
        let sleeper_id = b.state.bodies[&sleeper].body_id;
        b.storage
            .world_mut()
            .set_body_sleeping(sleeper_id, true)
            .unwrap();
        assert!(!b.storage.world().is_body_awake(sleeper_id).unwrap());
        let committed = physics.committed_contacts();
        assert!(
            committed.iter().any(|p| p.is_sensor
                && ((p.a == exempt_sensor && p.b == separating_visitor)
                    || (p.b == exempt_sensor && p.a == separating_visitor))),
            "expected initial overlap with separating_visitor: {committed:?}"
        );
        assert!(
            !committed
                .iter()
                .any(|p| (p.a == exempt_sensor && p.b == entering_visitor)
                    || (p.b == exempt_sensor && p.a == entering_visitor))
        );
        world.resource_mut::<Messages<SensorEvent2d>>().clear();
        world.resource_mut::<Messages<CollisionEvent2d>>().clear();
    }

    // Move exempt_kin so it has an active kinematic target, and move anchor to trigger +1000 X rebase.
    {
        let world = app.world_mut().unwrap();
        world
            .get_mut::<Transform>(exempt_kin)
            .unwrap()
            .translation
            .x = 210.0;
        world.get_mut::<Transform>(anchor).unwrap().translation.x = 1000.0;
    }
    app.step_fixed(STEP).unwrap();

    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    let b = baryx_ref(physics);
    // Sleeping dynamic body must remain asleep across rebase even with ppm != 1.0.
    let sleeper_id = b.state.bodies[&sleeper].body_id;
    assert!(
        !b.storage.world().is_body_awake(sleeper_id).unwrap(),
        "sleeping dynamic body must not wake on WorldOriginRebase"
    );
    // Committed contacts must reflect the separated pair exiting and the newly overlapping pair entering!
    let committed = physics.committed_contacts();
    assert!(
        !committed
            .iter()
            .any(|p| (p.a == exempt_sensor && p.b == separating_visitor)
                || (p.b == exempt_sensor && p.a == separating_visitor)),
        "separated exempt/shifted sensor contact should have exited: {committed:?}"
    );
    assert!(
        committed.iter().any(|p| p.is_sensor
            && ((p.a == exempt_sensor && p.b == entering_visitor)
                || (p.b == exempt_sensor && p.a == entering_visitor))),
        "newly overlapping exempt/shifted sensor contact should have entered: {committed:?}"
    );
    // Exempt kinematic body must reach its target (210, 200) cleanly without jumping.
    let kin_pose = physics.body_pose(exempt_kin).unwrap();
    assert!(
        (kin_pose.translation - Vec2::new(210.0, 200.0)).length() < 1e-2,
        "exempt kinematic body should keep moving to target: {:?}",
        kin_pose.translation
    );
    // Next step publishes the queued rebase transitions cleanly.
    app.step_fixed(STEP).unwrap();
    let events: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent2d>>()
        .drain()
        .collect();
    assert!(events.iter().any(|e| matches!(
        e,
        SensorEvent2d::Exited { a, b }
            if (*a == exempt_sensor && *b == separating_visitor)
                || (*b == exempt_sensor && *a == separating_visitor)
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        SensorEvent2d::Entered { a, b }
            if (*a == exempt_sensor && *b == entering_visitor)
                || (*b == exempt_sensor && *a == entering_visitor)
    )));
}

#[test]
fn baryx_2d_corrupted_checkpoint_fails_cleanly_leaving_world_intact() {
    let mut app = baryx_app();
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xyz(1.0, 2.0, 0.0),
            Velocity2d {
                linear: Vec2::new(2.0, -1.0),
                angular: 0.5,
            },
        ))
        .id();
    for _ in 0..4 {
        app.step_fixed(STEP).unwrap();
    }
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let before_pose = physics.body_pose(ball).unwrap();
    let before_digest = baryx_ref(&physics).state_digest().unwrap();
    let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
    BaryxWorld2d::corrupt_checkpoint_for_test(&mut cp);
    assert_eq!(
        baryx_mut(&mut physics).try_restore_checkpoint(&cp),
        Err(PhysicsError2d::CheckpointFailed)
    );
    assert_eq!(baryx_ref(&physics).state_digest(), Ok(before_digest));
    assert_eq!(physics.body_pose(ball), Some(before_pose));
}

#[test]
#[should_panic(expected = "restore_checkpoint")]
fn baryx_2d_restore_checkpoint_panics_on_corrupted_checkpoint() {
    let mut app = baryx_app();
    app.world_mut().unwrap().spawn((
        RigidBody2d::Dynamic,
        Collider2d::Circle { radius: 0.5 },
        Transform::IDENTITY,
    ));
    app.step_fixed(STEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
    BaryxWorld2d::corrupt_checkpoint_for_test(&mut cp);
    // Verify PhysicsWorld2d::restore_checkpoint panics instead of swallowing CheckpointFailed.
    let wrapped = crate::PhysicsCheckpoint2d::from_baryx_for_test(cp);
    physics.restore_checkpoint(&wrapped);
}

#[test]
fn baryx_2d_encode_solver_state_is_deterministic_for_same_target_pushes_and_rebase_contacts() {
    let mut world = nara_ecs::World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let untracked = world.spawn_empty().id();
    let tracked = [e1, e2];

    let push_a = PendingCharacterPush {
        target_entity: e1,
        local_point: Vec2::new(1.0, 2.0),
        direction: Vec2::X,
        velocity: Vec2::new(3.0, 0.0),
        push: CharacterPush::default(),
    };
    let push_b = PendingCharacterPush {
        target_entity: e1,
        local_point: Vec2::new(-1.0, 0.5),
        direction: Vec2::Y,
        velocity: Vec2::new(0.0, 4.0),
        push: CharacterPush::default(),
    };
    let push_untracked = PendingCharacterPush {
        target_entity: untracked,
        local_point: Vec2::ZERO,
        direction: Vec2::X,
        velocity: Vec2::ONE,
        push: CharacterPush::default(),
    };
    let pair_1 = ContactPair {
        a: e1,
        b: e2,
        point: Vec2::ZERO,
        normal: Vec2::Y,
        penetration: 0.1,
        is_sensor: false,
    };
    let pair_2 = ContactPair {
        a: e1,
        b: e2,
        point: Vec2::ONE,
        normal: Vec2::X,
        penetration: 0.2,
        is_sensor: true,
    };
    let pair_untracked = ContactPair {
        a: e1,
        b: untracked,
        point: Vec2::ZERO,
        normal: Vec2::Y,
        penetration: 0.3,
        is_sensor: false,
    };

    let encode = |pushes: Vec<PendingCharacterPush<Vec2>>,
                  contacts: Vec<(ContactPair<Vec2>, bool)>| {
        let mut b = BaryxWorld2d::new();
        b.state.pending_pushes = pushes;
        b.state.pending_rebase_contacts = contacts;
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

#[test]
fn baryx_2d_park_and_retire_clean_one_way_passages_and_match_rapier_sleep_velocity() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let world = app.world_mut().unwrap();
    let mover = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xyz(0.0, 0.0, 0.0),
            PhysicsDisablePolicy2d::Sleep,
        ))
        .id();
    let platform = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(5.0, 0.5),
            },
            OneWayCollider2d::default(),
            Transform::from_xyz(0.0, -2.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    // Seed velocity and one-way passage caches before parking.
    {
        let world = app.world_mut().unwrap();
        let mut physics = world.resource_mut::<PhysicsWorld2d>();
        let b = baryx_mut(&mut physics);
        let body_id = b.state.bodies[&mover].body_id;
        b.storage
            .world_mut()
            .set_body_velocity(body_id, BxVec2::new(4.0, 0.0), 0.25)
            .unwrap();
        b.state.solver_passages.insert((mover, platform));
        b.state.one_way_passages.entry(mover).or_default().insert(
            platform,
            BaryxCharPassage {
                explicit: true,
                natural: BTreeSet::new(),
            },
        );
    }
    // Disable (park) mover -> clears passage caches and sleeps at zero velocity (matching Rapier).
    app.world_mut().unwrap().entity_mut(mover).insert(Disabled);
    app.step_fixed(STEP).unwrap();
    {
        let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        assert!(!b.state.one_way_passages.contains_key(&mover));
        assert!(!b.state.solver_passages.contains(&(mover, platform)));
        let (lin, ang) = b
            .storage
            .world()
            .body_velocity(b.state.bodies[&mover].body_id)
            .unwrap();
        assert_eq!(lin, BxVec2::ZERO);
        assert_eq!(ang, 0.0);
    }
    // Re-enable mover, then retire passage owner -> removes (mover, platform) from solver_passages too.
    app.world_mut()
        .unwrap()
        .entity_mut(mover)
        .remove::<Disabled>();
    app.step_fixed(STEP).unwrap();
    {
        let world = app.world_mut().unwrap();
        let mut physics = world.resource_mut::<PhysicsWorld2d>();
        let b = baryx_mut(&mut physics);
        b.state.solver_passages.insert((mover, platform));
    }
    app.world_mut().unwrap().despawn(mover);
    app.step_fixed(STEP).unwrap();
    assert!(
        !baryx_ref(app.world().resource::<PhysicsWorld2d>())
            .state
            .solver_passages
            .contains(&(mover, platform))
    );
}

#[test]
fn baryx_2d_motorized_joint_updates_in_place_without_recreation_including_contact_toggle() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Circle { radius: 0.2 },
            Transform::IDENTITY,
        ))
        .id();
    let arm = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Box {
                half_extents: Vec2::new(1.0, 0.1),
            },
            Transform::from_xyz(1.0, 0.0, 0.0),
        ))
        .id();
    let joint = world
        .spawn((
            Joint2d {
                first: anchor,
                second: arm,
                first_frame: PhysicsPose2d::IDENTITY,
                second_frame: PhysicsPose2d::new(Vec2::new(-1.0, 0.0), 0.0),
                kind: JointKind2d::Revolute { limits: None },
                contacts_enabled: false,
            },
            JointMotor2d {
                target_pos: 1.0,
                target_vel: 0.0,
                stiffness: 20.0,
                damping: 2.0,
                max_force: 100.0,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let initial_jid = baryx_ref(app.world().resource::<PhysicsWorld2d>())
        .state
        .joints[&joint]
        .joint_id;
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        baryx_ref(app.world().resource::<PhysicsWorld2d>())
            .state
            .joints[&joint]
            .joint_id,
        initial_jid,
        "motorized joint must update drive in place instead of recreating every tick"
    );
    // Toggling contacts_enabled on a motorized joint must ALSO update in place and keep drive synced.
    app.world_mut()
        .unwrap()
        .get_mut::<Joint2d>(joint)
        .unwrap()
        .contacts_enabled = true;
    app.step_fixed(STEP).unwrap();
    let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
    assert_eq!(b.state.joints[&joint].joint_id, initial_jid);
    assert!(
        b.storage
            .world()
            .joint_desc(initial_jid)
            .unwrap()
            .collide_connected
    );
}

fn zero_gravity_app() -> App {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    app
}

#[test]
fn character_sweep_ties_follow_body_order_even_when_the_later_slot_wins() {
    let mut app = zero_gravity_app();
    let ecs = app.world_mut().unwrap();
    let mut targets = [-0.6, 0.6].map(|y| {
        ecs.spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.4),
            Transform::from_xy(2., y),
        ))
        .id()
    });
    app.step_fixed(STEP).unwrap();
    let world = baryx_mut(
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .into_inner(),
    );
    targets.sort_by_key(|e| world.state.bodies[e].body_id.index);
    let mut keys = targets.map(|e| world.body_order_key(e));
    keys.sort();
    let character = TopDownCharacter::new(Collider2d::circle(0.6), 0.01).unwrap();
    for [first, second] in [targets, [targets[1], targets[0]]] {
        world.state.bodies.get_mut(&first).unwrap().order = keys[0];
        world.state.bodies.get_mut(&second).unwrap().order = keys[1];
        let filter = crate::query::QueryPolicy {
            query: Default::default(),
            owner: None,
            push: Some(CharacterPush::default()),
        };
        let (_, pushes, (_, path)) = world
            .move_top_down_character(
                &character,
                PhysicsPose2d::IDENTITY,
                Vec2::X * 4.,
                STEP,
                filter,
                None,
            )
            .unwrap();
        assert_eq!(pushes[0].target_entity, first);
        assert_eq!(path.capacity(), 0);
    }
}

#[test]
fn static_motion_stops_on_the_second_polyline_segment() {
    let obstacle = crate::stateless::shape_collider(
        &Collider2d::circle(0.5),
        PhysicsPose2d::new(Vec2::X * 3., 0.),
    )
    .unwrap();
    let scene = BaryxStaticScene2d::build([(7, &obstacle)]).unwrap();
    let mover = BaryxShape2d::from_collider(&Collider2d::polyline([
        Vec2::new(-1., 2.),
        Vec2::new(0., 2.),
        Vec2::new(0., -2.),
    ]))
    .unwrap();
    assert_eq!(mover.parts.len(), 2);
    let movement = scene
        .move_top_down(&mover, 0.01, PhysicsPose2d::IDENTITY, Vec2::X * 5.)
        .unwrap();
    assert!(movement.collision_count > 0);
    assert!((movement.translation.x - 2.49).abs() < 0.02, "{movement:?}");
}

#[test]
fn two_rotating_supports_reconcile_in_the_same_order_after_rehash() {
    fn run(capacity: usize) -> (Velocity2d, PhysicsPose2d) {
        let mut app = zero_gravity_app();
        let ecs = app.world_mut().unwrap();
        let platforms = [-1., 1.].map(|x| {
            ecs.spawn((
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::new(1., 0.2),
                },
                Transform::from_xy(x, 0.),
            ))
            .id()
        });
        let rider = ecs
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.3),
                Transform::from_xy(0., 0.5),
                Velocity2d::default(),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner())
            .state
            .bodies
            .reserve(capacity);
        for (e, angle) in platforms.into_iter().zip([0.005, -0.005]) {
            ecs.get_mut::<Transform>(e).unwrap().rotation = nara_core::Quat::from_rotation_z(angle);
        }
        app.step_fixed(STEP).unwrap();
        let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        assert!(
            world
                .scratch
                .ordered
                .is_sorted_by_key(|&e| world.body_order_key(e))
        );
        for e in platforms {
            assert!(world.state.bodies[&e].kinematic_vel.1.abs() > 0.1);
            assert!(!world.contact_manifolds(e, rider).is_empty());
        }
        let v = *app.world().get::<Velocity2d>(rider).unwrap();
        assert!(v.linear.y > 0.);
        (v, world.body_pose(rider).unwrap())
    }
    assert_eq!(run(0), run(2048));
}

#[test]
fn invalid_point_loads_cannot_commit_a_teleport_collider_or_velocity() {
    for error in [PhysicsError2d::InvalidForce, PhysicsError2d::InvalidImpulse] {
        let mut app = zero_gravity_app();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
                Velocity2d::default(),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        let id = world.state.bodies[&entity].body_id;
        let mut body = app.world_mut().unwrap().entity_mut(entity);
        body.insert((
            Teleport2d,
            Transform::from_xy(8., 0.),
            Collider2d::circle(1.),
            Velocity2d::linear(Vec2::X),
        ));
        // All authored fields are finite. The moment arm overflows only when combined with the load.
        let point = Vec2::X * f32::MAX;
        if error == PhysicsError2d::InvalidForce {
            body.insert(crate::ExternalForceAtPoint2d {
                force: Vec2::Y * 2.,
                point,
            });
        } else {
            body.insert(ExternalImpulseAtPoint2d {
                impulse: Vec2::Y * 2.,
                point,
            });
        }
        app.step_fixed(STEP).unwrap();
        let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        assert_eq!(world.body_error(entity), Some(error));
        assert!(!world.contains_body(entity));
        assert!(world.storage.world().body_transform(id).is_none());
        assert!(app.world().get::<Teleport2d>(entity).is_some());
    }
    // Colliderless dynamic bodies ignore impulses until a mass-bearing collider attaches.
    let mut app = zero_gravity_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Transform::IDENTITY,
            Velocity2d::default(),
            ExternalImpulseAtPoint2d {
                impulse: Vec2::Y * 2.,
                point: Vec2::X * f32::MAX,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
    assert_eq!(world.body_error(entity), None);
    assert!(world.contains_body(entity));
}

#[test]
fn live_and_static_rays_match_direct_shape_casts_and_projection_skips_excluded_first() {
    let mut app = zero_gravity_app();
    let poses = [2., 5.].map(|x| PhysicsPose2d::new(Vec2::new(x, 0.), 0.35));
    let shape = Collider2d::Box {
        half_extents: Vec2::new(0.5, 0.8),
    };
    let colliders = poses.map(|pose| crate::stateless::shape_collider(&shape, pose).unwrap());
    let scene = BaryxStaticScene2d::build([(1, &colliders[0]), (2, &colliders[1])]).unwrap();
    let ecs = app.world_mut().unwrap();
    let entities = poses.map(|pose| {
        ecs.spawn((
            RigidBody2d::Static,
            shape.clone(),
            Transform {
                rotation: nara_core::Quat::from_rotation_z(pose.rotation),
                ..Transform::from_xy(pose.translation.x, 0.)
            },
        ))
        .id()
    });
    app.step_fixed(STEP).unwrap();
    let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
    let filter = PhysicsQueryFilter2d::default();
    let ray = BaryxWorld2d::validate_ray_2d(Vec2::ZERO, Vec2::X, 10.).unwrap();
    let hits = world
        .cast_ray_all(Vec2::ZERO, Vec2::X, 10., filter)
        .unwrap();
    let statics = scene
        .cast_ray_all(Vec2::ZERO, Vec2::X, 10., Default::default())
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(statics.len(), 2);
    for (i, entity) in entities.into_iter().enumerate() {
        let entry = &world.state.bodies[&entity];
        let sid = entry.collider.as_ref().unwrap().shapes[0].id;
        let desc = world.storage.world().shape(sid).unwrap();
        let tf = world.storage.world().body_transform(entry.body_id).unwrap();
        let direct =
            raycast_shape_2d(&desc.shape, compose_tf2(tf, desc.local_transform), ray).unwrap();
        assert_eq!(
            hits[i],
            RayHit2d {
                entity,
                distance: direct.t,
                point: from_bx_vec2(direct.point),
                normal: from_bx_vec2(direct.normal)
            }
        );
        assert!((statics[i].distance - direct.t).abs() < 1e-5);
        assert!(statics[i].point.abs_diff_eq(hits[i].point, 1e-5));
        assert!(statics[i].normal.abs_diff_eq(hits[i].normal, 1e-5));
    }
    assert_eq!(
        world
            .cast_ray_with_predicate(Vec2::ZERO, Vec2::X, 10., filter, |_| true)
            .unwrap(),
        Some(hits[0])
    );
    assert_eq!(
        scene
            .cast_ray(Vec2::ZERO, Vec2::X, 10., Default::default(), false, |_| {
                true
            })
            .unwrap(),
        Some(statics[0])
    );
    // Simulate a native filter that could not fit all wrapper exclusions.
    let filter = filter.with_excluded_entities([Some(entities[0]), None, None, None]);
    let projected = world
        .project_filtered_point(Vec2::ZERO, true, filter, QueryFilter2d::ALL)
        .unwrap()
        .unwrap();
    assert_eq!(projected.entity, entities[1]);
}

#[test]
fn zero_gain_motors_apply_no_effort_on_creation_or_refresh() {
    for kind in [
        JointKind2d::Revolute { limits: None },
        JointKind2d::Prismatic { limits: None },
    ] {
        let mut app = zero_gravity_app();
        let ecs = app.world_mut().unwrap();
        let anchor = ecs
            .spawn((
                RigidBody2d::Static,
                Collider2d::circle(0.2),
                Transform::IDENTITY,
            ))
            .id();
        let body = ecs
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.3),
                Transform::IDENTITY,
                Velocity2d::default(),
            ))
            .id();
        let owner = ecs
            .spawn((
                Joint2d::new(anchor, body, kind),
                JointMotor2d {
                    target_pos: 1.,
                    target_vel: 3.,
                    stiffness: 0.,
                    damping: 0.,
                    max_force: 100.,
                },
            ))
            .id();
        for _ in 0..2 {
            app.step_fixed(STEP).unwrap();
            let world = baryx_ref(app.world().resource::<PhysicsWorld2d>());
            assert!(world.contains_joint(owner));
            assert_eq!(
                app.world().get::<Velocity2d>(body),
                Some(&Velocity2d::default())
            );
        }
    }
}

#[test]
fn tied_warm_start_anchors_use_every_impulse_as_a_tiebreaker() {
    let encode = |values: [[f32; 3]; 2]| {
        let mut points = values.map(|scalars| ([1.; 2], [2.; 2], scalars, 7));
        let mut bytes = FixedBytes::new(&|_| None);
        encode_contact_points(&mut points, &mut bytes);
        bytes.try_finish().unwrap()
    };
    for i in 0..3 {
        let mut other = [0.; 3];
        other[i] = 1.;
        assert_eq!(encode([[0.; 3], other]), encode([other, [0.; 3]]));
    }
}
#[test]
fn overflowing_native_gravity_leaves_configuration_unchanged() {
    let mut w = BaryxWorld2d::new();
    w.state.pixels_per_meter = 0.5;
    let before = w.gravity();
    assert_eq!(
        w.set_gravity(Vec2::splat(f32::MAX)),
        Err(PhysicsError2d::InvalidGravity)
    );
    assert_eq!(w.gravity(), before);
    assert!(!w.state.custom_gravity);
}
impl BaryxWorld2d {
    pub(crate) fn test_apply_push(&mut self, e: Entity, spin: Option<f32>) {
        assert_eq!(self.state.pending_pushes.len(), 1);
        if let Some(spin) = spin {
            let id = self.state.bodies[&e].body_id;
            let w = self.storage.world_mut();
            let mut tf = w.body_transform(id).unwrap();
            tf.p.y += 2.;
            w.set_body_transform(id, tf).unwrap();
            w.set_body_velocity(id, BxVec2::ZERO, spin).unwrap();
        }
        self.apply_character_pushes();
    }
    pub(crate) fn test_motion(&self, e: Entity) -> (Vec2, f32, f32) {
        let b = &self.state.bodies[&e];
        let (lin, ang) = self.storage.world().body_velocity(b.body_id).unwrap();
        (from_bx_vec2(lin), ang, b.cached_mass)
    }
}

impl BaryxWorld2d {
    pub(crate) fn test_body(&mut self, e: Entity) -> (bool, crate::simulation::BodyPoseMut<'_>) {
        let entry = self.state.bodies.get_mut(&e).unwrap();
        (
            entry.parked,
            crate::simulation::InterpolatedBody::interpolation(entry),
        )
    }
    pub(crate) fn test_moving(&mut self, e: Entity) {
        self.state.moving_bodies.push(e);
    }
    pub(crate) fn test_rehash(&mut self) {
        let old = std::mem::take(&mut self.state.bodies);
        self.state.bodies.reserve(128);
        self.state.bodies.extend(old);
    }
    pub(crate) fn test_sleeping(&self, e: Entity) -> bool {
        self.storage
            .world()
            .is_body_awake(self.state.bodies[&e].body_id)
            == Some(false)
    }
}

#[test]
fn rebase_observes_a_new_drop_request_without_consuming_it() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    let ecs = app.world_mut().unwrap();
    let floor = ecs
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(5., 0.25),
            },
            OneWayCollider2d::default(),
        ))
        .id();
    let body = ecs
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(0.5),
            Transform::from_xy(0., 0.74),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    assert_eq!(
        ecs.resource::<PhysicsWorld2d>().contacts_with(floor).len(),
        1
    );
    ecs.entity_mut(body).insert(OneWayPassThrough2d {
        remaining_seconds: 1.,
        ignored_platforms: vec![floor],
    });
    let mut settings = ecs.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    ecs.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(STEP / 4).unwrap();
    let ecs = app.world();
    let pass = ecs.get::<OneWayPassThrough2d>(body).unwrap();
    assert_eq!(pass.remaining_seconds, 1.);
    assert_eq!(pass.ignored_platforms, [floor]);
    assert!(
        ecs.resource::<PhysicsWorld2d>()
            .contacts_with(floor)
            .is_empty()
    );
}

#[test]
fn rebase_transition_digest_uses_snapshot_order_across_swapped_allocations() {
    let encode = |reverse| {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
        if reverse {
            ids.reverse();
        }
        let [sensor, visitor] = ids;
        world.entity_mut(sensor).insert((
            OriginExempt,
            Sensor2d,
            Collider2d::circle(1.),
            Transform::IDENTITY,
        ));
        world.entity_mut(visitor).insert((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(1.),
            Transform::from_xy(128.5, 0.25),
        ));
        app.step_fixed(STEP).unwrap();
        let world = app.world_mut().unwrap();
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 64.;
        settings.grid_snap = 1.;
        world.spawn((FloatingOrigin3d, Transform::from_xy(128., 0.)));
        app.update_with_delta(STEP / 4).unwrap();
        let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        assert_eq!(b.state.pending_rebase_contacts.len(), 1);
        let order = |e| ids.iter().position(|&id| id == e).map(|i| i as u64);
        let mut out = FixedBytes::new(&order);
        b.encode_solver_state(&ids, &mut out);
        out.try_finish().unwrap()
    };
    assert_eq!(encode(false), encode(true));
}

#[test]
fn identity_reordering_preserves_active_solids_and_sensors_across_rebase() {
    use crate::{CollisionEvent2d, Sensor2d, SensorEvent2d};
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
        let shape = Collider2d::Box {
            half_extents: Vec2::ONE,
        };
        let a = ecs
            .spawn((
                id(n),
                RigidBody2d::KinematicPosition,
                shape.clone(),
                Transform::from_xyz(x, 0., 0.),
            ))
            .id();
        let b = ecs
            .spawn((
                id(n + 1),
                RigidBody2d::Static,
                shape,
                Transform::from_xyz(x + 1., 0., 0.),
            ))
            .id();
        if n == 4 {
            ecs.entity_mut(b).insert(Sensor2d);
        }
        pairs.push((a, b, n));
    }
    app.step_fixed(STEP).unwrap();
    let ecs = app.world_mut().unwrap();
    let drain = |ecs: &mut nara_ecs::World| {
        (
            ecs.resource_mut::<Messages<CollisionEvent2d>>()
                .drain()
                .collect::<Vec<_>>(),
            ecs.resource_mut::<Messages<SensorEvent2d>>()
                .drain()
                .collect::<Vec<_>>(),
        )
    };
    let (solids, sensors) = drain(ecs);
    assert_eq!(
        solids,
        [CollisionEvent2d::Started {
            a: pairs[0].0,
            b: pairs[0].1
        }]
    );
    assert_eq!(
        sensors,
        [SensorEvent2d::Entered {
            a: pairs[1].0,
            b: pairs[1].1
        }]
    );
    let before = ecs.resource::<PhysicsWorld2d>().committed_contacts();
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
        let contacts = ecs.resource::<PhysicsWorld2d>().committed_contacts();
        assert_eq!(contacts.len(), 2);
        for (old, new) in before.iter().zip(contacts) {
            assert_eq!((old.a, old.b), (new.b, new.a));
            assert_eq!(old.normal, -new.normal);
            assert_eq!(old.penetration, new.penetration);
            let shift = if tick == 0 { 0. } else { 1024. };
            assert_eq!(new.point, old.point - Vec2::X * shift);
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
        [CollisionEvent2d::Stopped {
            a: pairs[0].1,
            b: pairs[0].0
        }]
    );
    assert_eq!(
        sensors,
        [SensorEvent2d::Exited {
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

impl BaryxWorld2d {
    pub(crate) fn enqueue_test_push(&mut self, push: PendingCharacterPush<Vec2>) {
        self.state.pending_pushes.push(push);
    }
}

#[test]
fn ray_seam_uses_authored_part_even_when_native_mount_order_reverses() {
    for groups in [CollisionGroups2d::default(), CollisionGroups2d::new(0, 0)] {
        let mut app = baryx_app();
        let compound = crate::CompoundCollider2d::from_parts([3., -3.].map(|y| CompoundPart2d {
            pose: PhysicsPose2d::new(Vec2::new(10., y), 0.),
            shape: Collider2d::circle(5.),
        }))
        .unwrap();
        let e = app
            .world_mut()
            .unwrap()
            .spawn((compound, groups, Transform::IDENTITY))
            .id();
        app.step_fixed(STEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let b = baryx_mut(&mut physics);
        for reversed in [false, true] {
            if reversed {
                let entry = b.state.bodies.get_mut(&e).unwrap();
                let shapes = &mut entry.collider.as_mut().unwrap().shapes;
                shapes.reverse();
                let world = b.storage.world_mut();
                let descs: Vec<_> = shapes.iter().map(|s| world.shape(s.id).unwrap()).collect();
                for part in shapes.iter().rev() {
                    b.state.shape_entities.remove(&part.id);
                    world.detach_shape(part.id).unwrap();
                }
                for (part, desc) in shapes.iter_mut().zip(descs) {
                    part.id = world.attach_shape(entry.body_id, desc).unwrap();
                    b.state.shape_entities.insert(part.id, e);
                }
                world.sync_queries().unwrap();
            }
            let filter = PhysicsQueryFilter2d::default();
            let first = b
                .cast_ray_with_predicate(Vec2::ZERO, Vec2::X, 20., filter, |_| true)
                .unwrap()
                .unwrap();
            assert_eq!(first.entity, e);
            assert_eq!(first.point, Vec2::new(6., 0.));
            assert!(first.normal.y < -0.59, "{groups:?} {reversed} {first:?}");
            assert_eq!(
                b.cast_ray_all(Vec2::ZERO, Vec2::X, 20., filter).unwrap(),
                [first]
            );
        }
    }
}
