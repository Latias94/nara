use super::*;
use crate::Teleport3d;
use crate::{Collider3d, Physics3dPlugin, RigidBody3d};
use nara_app::App;
use nara_ecs::Messages;
use nara_scene::spatial::SpatialPlugin;
use std::time::Duration;
const DT: Duration = Duration::from_millis(16);
fn fixture(count: usize) -> (App, Vec<Entity>) {
    fixture_order(count, false)
}
fn fixture_order(count: usize, reverse: bool) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let mut physics = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    physics.set_gravity(Vec3::ZERO).unwrap();
    let mut ids = Vec::new();
    for index in 0..count {
        let i = if reverse { count - index - 1 } else { index };
        let e = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                Transform::from_xyz((i % 4) as f32, (i / 4) as f32, 0.),
                Velocity3d::default(),
            ))
            .id();
        physics.register_networked_entity(e, key(i), 2).unwrap();
        ids.push(e);
    }
    app.insert_resource(physics).unwrap();
    app.step_fixed(DT).unwrap();
    app.world()
        .resource::<PhysicsWorld3d>()
        .networked_step_result()
        .unwrap();
    (app, ids)
}
fn key(i: usize) -> EntityKey {
    EntityKey::try_from_raw(i as u64 + 42, 3).unwrap()
}
fn target() -> ReconcileKinematics {
    ReconcileKinematics {
        position: [0.; 3],
        rotation: [0., 0., 0., 1.],
        linear_velocity: [0.; 3],
        angular_velocity: [0.; 3],
        authoritative_sleeping: true,
    }
}
#[test]
fn cow_recycle_and_quarantine() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let h = p.networked_host().unwrap();
    let id = h.body_id(key(0)).unwrap();
    assert_eq!(h.world().body_user_data(id), Some(42));
    let digest = p.networked_full_digest().unwrap();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    p.quarantine_entity(e, CompletedTick(0)).unwrap();
    assert!(p.body_pose(e).is_none());
    assert!(
        p.colliders_at_point(Vec3::ZERO, Default::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        p.reclaim_quarantined_before(CompletedTick(0))
            .unwrap()
            .is_empty()
    );
    p.restore_quarantined_entity(e).unwrap();
    assert_eq!(p.networked_host().unwrap().body_id(key(0)), Some(id));
    p.quarantine_entity(e, CompletedTick(0)).unwrap();
    assert_eq!(
        p.reclaim_quarantined_before(CompletedTick(1)).unwrap(),
        vec![key(0)]
    );
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    assert_eq!(digest, p.networked_full_digest().unwrap());
    p.recycle_networked_slot(&mut slot).unwrap();
    assert!(slot.is_none());
    assert!(p.networked_host().unwrap().recycled_pool_len() > 0);
}
#[test]
fn sleeping_stack_preserves_all_twenty_bodies() {
    let (mut app, ids) = fixture(20);
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld3d>().unwrap();
    for i in 0..20 {
        let id = p.networked_host().unwrap().body_id(key(i)).unwrap();
        p.network_backend_mut()
            .unwrap()
            .storage
            .world_mut()
            .set_body_sleeping(id, true)
            .unwrap();
    }
    let before = p.networked_full_digest().unwrap();
    for (i, &e) in ids.iter().enumerate() {
        let mut t = target();
        t.position = [(i % 4) as f64, (i / 4) as f64, 0.];
        assert_eq!(
            p.reconcile_committed_body(ecs, e, key(i), 2, &t).unwrap(),
            NonDestructiveOutcome::SkippedNoOp
        );
    }
    assert_eq!(before, p.networked_full_digest().unwrap());
    let mut t = target();
    t.position[0] = 0.15;
    assert_eq!(
        p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t)
            .unwrap(),
        NonDestructiveOutcome::RequiresHardRollback
    );
    t.position[0] = 0.;
    t.authoritative_sleeping = false;
    assert!(matches!(
        p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t)
            .unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { woke_body: true }
    ));
    t.angular_velocity[2] = 0.2;
    assert!(matches!(
        p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t)
            .unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    assert_eq!(
        p.reconcile_committed_body(ecs, ids[0], key(0), 3, &t)
            .unwrap(),
        NonDestructiveOutcome::RequiresHardRollback
    );
}

#[test]
fn portable_cross_app_continues() {
    let (mut a, _) = fixture(2);
    let (mut b, _) = fixture_order(2, true);
    b.step_fixed(DT).unwrap();
    a.step_fixed(DT).unwrap();
    {
        let source = a.world().resource::<PhysicsWorld3d>();
        let bytes = source.export_portable_networked().unwrap();
        assert_eq!(&bytes[..8], b"RBBX3D01");
        let mut receiver = b.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        assert_eq!(
            receiver.import_portable_networked(&bytes).unwrap(),
            BeforeFrame(2)
        );
        let digest = source.networked_full_digest().unwrap();
        assert_eq!(receiver.networked_full_digest().unwrap(), digest);
        assert!(
            receiver
                .import_portable_networked(&bytes[..bytes.len() - 1])
                .is_err()
        );
        let mut corrupt = bytes.clone();
        let native = u32::from_le_bytes(*bytes.last_chunk().unwrap()) as usize;
        corrupt[native] ^= 1;
        assert!(receiver.import_portable_networked(&corrupt).is_err());
        assert_eq!(receiver.networked_full_digest().unwrap(), digest);
        corrupt.copy_from_slice(&bytes);
        *corrupt.last_chunk_mut().unwrap() = u32::MAX.to_le_bytes();
        assert!(receiver.import_portable_networked(&corrupt).is_err());
        assert_eq!(receiver.networked_full_digest().unwrap(), digest);
    }
    a.step_fixed(DT).unwrap();
    b.step_fixed(DT).unwrap();
    assert_eq!(
        a.world()
            .resource::<PhysicsWorld3d>()
            .networked_full_digest()
            .unwrap(),
        b.world()
            .resource::<PhysicsWorld3d>()
            .networked_full_digest()
            .unwrap()
    );
}

#[test]
fn unregistered_edit_and_clock_fail_before_commit() {
    let (mut app, ids) = fixture(1);
    app.world_mut()
        .unwrap()
        .spawn((RigidBody3d::Dynamic, Transform::IDENTITY));
    assert!(app.step_fixed(DT).is_err());
    let p = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        p.networked_step_result(),
        Err(PhysicsError3d::NetworkIdentity)
    );
    assert_eq!(p.networked_host().unwrap().world().step_index(), 1);
    assert_eq!(
        PhysicsWorld3d::sync_static_queries(app.world_mut().unwrap(), &ids),
        Err(PhysicsError3d::NetworkIdentity)
    );
    assert!(PhysicsWorld3d::new_networked_baryx(f32::NAN).is_err());
}

#[test]
fn handshake_uses_reserved_capacities() {
    let mut p = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    let desc = CapacityParityDescriptor {
        bodies: 256,
        shapes: 512,
        pairs: 1024,
        pages: 64,
    };
    p.reserve_capacity_parity(desc).unwrap();
    p.verify_capacity_parity(desc).unwrap();
    assert!(
        p.verify_capacity_parity(CapacityParityDescriptor { pages: 63, ..desc })
            .is_err()
    );
}

#[test]
fn origin_moves_native_and_companion_once() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let (mut app, ids) = fixture(2);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .quarantine_entity(ids[1], CompletedTick(0))
        .unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(DT / 4).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let h = physics.networked_host().unwrap();
    assert_eq!(h.origin().epoch(), 1);
    assert_eq!(h.origin().origin_f64()[0], 128.);
    assert_eq!(physics.body_pose(ids[0]).unwrap().translation.x, -128.);
    assert_eq!(
        h.world()
            .body_transform(h.body_id(key(0)).unwrap())
            .unwrap()
            .p
            .x,
        -128.
    );
    assert!(physics.body_pose(ids[1]).is_none());
    physics.restore_quarantined_entity(ids[1]).unwrap();
    assert_eq!(physics.body_pose(ids[1]).unwrap().translation.x, -127.);
}

#[test]
fn compound_rebuild_preserves_replicated_identity() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    let id = app
        .world()
        .resource::<PhysicsWorld3d>()
        .networked_host()
        .unwrap()
        .body_id(key(0))
        .unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .remove::<Collider3d>()
        .insert(
            crate::CompoundCollider3d::new(vec![
                (PhysicsPose3d::IDENTITY, Collider3d::Sphere { radius: 0.5 }),
                (
                    PhysicsPose3d::new(Vec3::X * 2., nara_core::Quat::IDENTITY),
                    Collider3d::Sphere { radius: 0.5 },
                ),
            ])
            .unwrap(),
        );
    app.step_fixed(DT).unwrap();
    let p = app.world().resource::<PhysicsWorld3d>();
    let h = p.networked_host().unwrap();
    assert_eq!(h.body_id(key(0)), Some(id));
    let shapes = &p.network_backend().unwrap().state.bodies[&e]
        .collider
        .as_ref()
        .unwrap()
        .shapes;
    assert_eq!(shapes.len(), 2);
    for sh in shapes {
        assert_eq!(
            h.world().shape(*sh).unwrap().user_data,
            key(0).network_id.get()
        );
    }
}
#[test]
fn clock_and_slot_owner_are_checked_before_mutation() {
    let (mut app, _) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    let before = p.networked_full_digest().unwrap();
    let backend = p.network_backend_mut().unwrap();
    assert!(matches!(
        backend.begin_step(2, 0.01),
        Err(PhysicsError3d::NetworkClock)
    ));
    assert!(matches!(
        backend.begin_step(3, DT.as_secs_f32()),
        Err(PhysicsError3d::NetworkClock)
    ));
    let mut other = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    assert!(
        other
            .preflight_networked_restore(slot.as_ref().unwrap())
            .is_err()
    );
    assert!(other.recycle_networked_slot(&mut slot).is_err());
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    assert_eq!(p.networked_full_digest().unwrap(), before);
}

#[test]
fn quarantine_survives_sync_and_portable_restore() {
    let (mut a, ids) = fixture(2);
    let (mut b, other) = fixture_order(2, true);
    a.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .quarantine_entity(ids[0], CompletedTick(0))
        .unwrap();
    a.step_fixed(DT).unwrap();
    b.step_fixed(DT).unwrap();
    let source = a.world().resource::<PhysicsWorld3d>();
    assert!(source.body_pose(ids[0]).is_none());
    let mut bytes = FixedBytes::new(&|_| None);
    source.encode_solver_state(&[], &mut bytes);
    let mut expected = FixedBytes::new(&|_| None);
    expected.bytes(&source.networked_full_digest().unwrap());
    assert_eq!(bytes.try_finish().unwrap(), expected.try_finish().unwrap());
    let checkpoint = source.export_portable_networked().unwrap();
    let mut receiver = b.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    receiver.import_portable_networked(&checkpoint).unwrap();
    assert!(receiver.body_pose(other[1]).is_none());
    assert_eq!(
        receiver.networked_full_digest().unwrap(),
        source.networked_full_digest().unwrap()
    );
    receiver.restore_quarantined_entity(other[1]).unwrap();
    assert!(receiver.body_pose(other[1]).is_some());
}

use nara_ecs::Disabled;
use nara_scene::spatial::ChildOf;

#[test]
fn ecs_retirement_auto_resumes_but_explicit_quarantine_waits_for_authorization() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    app.world_mut().unwrap().entity_mut(e).insert(Disabled);
    app.step_fixed(DT).unwrap();
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(e)
            .is_none()
    );
    app.world_mut().unwrap().entity_mut(e).remove::<Disabled>();
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    assert!(ecs.resource::<PhysicsWorld3d>().body_pose(e).is_some());
    ecs.resource_mut::<PhysicsWorld3d>()
        .quarantine_entity(e, CompletedTick(3))
        .unwrap();
    ecs.entity_mut(e).insert(Collider3d::Sphere { radius: 2. });
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    assert!(p.body_pose(e).is_none());
    p.restore_quarantined_entity(e).unwrap();
    app.step_fixed(DT).unwrap();
    let b = app
        .world()
        .resource::<PhysicsWorld3d>()
        .network_backend()
        .unwrap();
    assert!(matches!(
        b.state.bodies[&e].collider.as_ref().unwrap().spec,
        ColliderSpec::Primitive(Collider3d::Sphere { radius: 2. })
    ));
}

#[test]
fn cow_replays_a_pending_static_edit_after_change_ticks_advance() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(RigidBody3d::Static);
    app.step_fixed(DT).unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(e).insert(Collider3d::Sphere { radius: 2. });
    let mut slot = None;
    ecs.resource_mut::<PhysicsWorld3d>()
        .capture_networked_into(&mut slot)
        .unwrap();
    app.step_fixed(DT).unwrap();
    let expected = app
        .world()
        .resource::<PhysicsWorld3d>()
        .networked_full_digest()
        .unwrap();
    app.restore_fixed_clock(clock).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    p.recycle_networked_slot(&mut slot).unwrap();
    app.step_fixed(DT).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .networked_full_digest()
            .unwrap(),
        expected
    );
}

#[test]
fn portable_rejects_different_committed_radius_without_publishing() {
    let (mut sender, ids) = fixture(1);
    let (mut receiver, other) = fixture(1);
    for (app, e, radius) in [(&mut sender, ids[0], 1.), (&mut receiver, other[0], 2.)] {
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert((RigidBody3d::Static, Collider3d::Sphere { radius }));
        app.step_fixed(DT).unwrap();
    }
    let data = sender
        .world()
        .resource::<PhysicsWorld3d>()
        .export_portable_networked()
        .unwrap();
    let mut p = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>();
    let before = p.networked_full_digest().unwrap();
    assert!(p.import_portable_networked(&data).is_err());
    assert_eq!(before, p.networked_full_digest().unwrap());
}

#[test]
fn metadata_owner_requires_retired_joint_and_released_history() {
    let (mut app, ids) = fixture(2);
    let ecs = app.world_mut().unwrap();
    let e = ecs
        .spawn(crate::Joint3d::new(
            ids[0],
            ids[1],
            crate::JointKind3d::Fixed,
        ))
        .id();
    ecs.resource_mut::<PhysicsWorld3d>()
        .register_networked_entity(e, key(2), 0)
        .unwrap();
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.resource_mut::<PhysicsWorld3d>();
    assert!(p.unbind_networked_metadata(e).is_err());
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    ecs.entity_mut(e).remove::<crate::Joint3d>();
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    assert!(p.unbind_networked_metadata(e).is_err());
    p.recycle_networked_slot(&mut slot).unwrap();
    assert_eq!(p.unbind_networked_metadata(e).unwrap(), key(2));
    assert_eq!(p.networked_entity_key(e), None);
    p.register_networked_entity(e, key(2), 1).unwrap();
}

#[test]
fn static_and_parked_skip_large_errors_and_parented_soft_correction_is_atomic() {
    let (mut app, ids) = fixture(3);
    let ecs = app.world_mut().unwrap();
    let parent = ecs.spawn(Transform::from_xyz(10., 0., 0.)).id();
    ecs.entity_mut(ids[0]).insert(RigidBody3d::Static);
    ecs.entity_mut(ids[1])
        .insert((RigidBody3d::KinematicPosition, ChildOf(parent)));
    ecs.entity_mut(ids[2]).insert(Disabled);
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld3d>().unwrap();
    let mut t = target();
    t.position[0] = 100.;
    for i in [0, 2] {
        assert_eq!(
            p.reconcile_committed_body(ecs, ids[i], key(i), 2, &t)
                .unwrap(),
            NonDestructiveOutcome::SkippedDisabledOrStatic
        );
    }
    let before = p.networked_full_digest().unwrap();
    let local = *ecs.get::<Transform>(ids[1]).unwrap();
    t.position[0] = f64::from(p.body_pose(ids[1]).unwrap().translation.x) + 0.05;
    t.authoritative_sleeping = false;
    assert_eq!(
        p.reconcile_committed_body(ecs, ids[1], key(1), 2, &t),
        Err(PhysicsError3d::InvalidPose)
    );
    assert_eq!(*ecs.get::<Transform>(ids[1]).unwrap(), local);
    assert_eq!(before, p.networked_full_digest().unwrap());
}

fn area_fixture(reverse: bool) -> (App, Vec<Entity>) {
    let (mut app, mut ids) = fixture_order(4, reverse);
    if reverse {
        ids.reverse();
    }
    app.world_mut().unwrap().entity_mut(ids[0]).insert((
        RigidBody3d::Static,
        crate::Sensor3d,
        crate::PhysicsArea3d::default(),
        Collider3d::Sphere { radius: 5. },
    ));
    app.step_fixed(DT).unwrap();
    (app, ids)
}

#[test]
fn reverse_spawn_matches_portable_bytes_and_simultaneous_quarantine_exits() {
    let run = |reverse| {
        let (mut app, ids) = area_fixture(reverse);
        let mut area_cursor = app
            .world()
            .resource::<Messages<PhysicsAreaEvent3d>>()
            .get_cursor_current();
        let mut contact_cursor = app
            .world()
            .resource::<Messages<crate::SensorEvent3d>>()
            .get_cursor_current();
        let ecs = app.world_mut().unwrap();
        let mut p = ecs.resource_mut::<PhysicsWorld3d>();
        assert_eq!(
            p.network_backend()
                .unwrap()
                .state
                .areas
                .overlaps
                .pairs()
                .count(),
            3
        );
        let data = p.export_portable_networked().unwrap();
        for i in [3, 1, 2] {
            p.quarantine_entity(ids[i], CompletedTick(2)).unwrap();
        }
        assert!(
            p.reclaim_quarantined_before(CompletedTick(3))
                .unwrap()
                .is_empty()
        );
        app.step_fixed(DT).unwrap();
        let ecs = app.world();
        let p = ecs.resource::<PhysicsWorld3d>();
        let areas: Vec<_> = area_cursor
            .read(ecs.resource())
            .filter_map(|e| match *e {
                PhysicsAreaEvent3d::Exited { body, .. } => p.networked_entity_key(body),
                _ => None,
            })
            .collect();
        let contacts: Vec<_> = contact_cursor
            .read(ecs.resource())
            .filter_map(|e| match *e {
                crate::SensorEvent3d::Exited { b, .. } => p.networked_entity_key(b),
                _ => None,
            })
            .collect();
        assert_eq!(areas, vec![key(1), key(2), key(3)]);
        assert_eq!(contacts, areas);
        let digest = p.networked_full_digest().unwrap();
        app.step_fixed(DT).unwrap();
        assert_eq!(area_cursor.read(app.world().resource()).count(), 0);
        (data, digest)
    };
    let (a, da) = run(false);
    let (b, db) = run(true);
    assert_eq!(da, db);
    assert_eq!(a.len(), b.len());
    assert_eq!(a.iter().zip(b).position(|(&a, b)| a != b), None);
}

#[test]
fn failed_app_step_does_not_publish_ecs_or_area_exits() {
    let (mut app, ids) = area_fixture(false);
    let ecs = app.world_mut().unwrap();
    let wheel = add_wheel(ecs, ids[1]);
    let previous = *ecs.get::<crate::VehicleWheelState3d>(wheel).unwrap();
    let mut p = ecs.resource_mut::<PhysicsWorld3d>();
    p.quarantine_entity(ids[0], CompletedTick(2)).unwrap();
    p.network_backend_mut()
        .unwrap()
        .storage
        .host_mut()
        .unwrap()
        .driver_mut()
        .fail_step = true;
    assert!(app.step_fixed(DT).is_err());
    let ecs = app.world();
    assert_eq!(
        *ecs.get::<crate::VehicleWheelState3d>(wheel).unwrap(),
        previous
    );
    assert!(
        !ecs.resource::<Messages<PhysicsAreaEvent3d>>()
            .get_cursor()
            .read(ecs.resource())
            .any(|e| matches!(e, PhysicsAreaEvent3d::Exited { .. }))
    );
    assert_eq!(
        ecs.resource::<PhysicsWorld3d>()
            .network_backend()
            .unwrap()
            .network
            .area_exits
            .len(),
        3
    );
}

fn add_wheel(ecs: &mut nara_ecs::World, chassis: Entity) -> Entity {
    ecs.entity_mut(chassis)
        .insert(crate::RaycastVehicle3d::default());
    let uuid = nara_core::EntityUuid::try_from_bytes([7; 16]).unwrap();
    ecs.spawn((
        ChildOf(chassis),
        nara_scene::EntityIdentity(uuid),
        crate::VehicleWheel3d::default(),
        crate::VehicleWheelState3d::default(),
    ))
    .id()
}

#[test]
fn authored_wheel_support_round_trips_and_ground_quarantine_wakes_chassis() {
    let setup = |reverse| {
        let (mut app, mut ids) = fixture_order(2, reverse);
        if reverse {
            ids.reverse();
        }
        let ecs = app.world_mut().unwrap();
        if reverse {
            ecs.spawn_empty();
        }
        let wheel = add_wheel(ecs, ids[0]);
        ecs.entity_mut(ids[1]).insert((
            RigidBody3d::Static,
            Collider3d::cuboid(Vec3::new(10., 0.2, 10.)),
            Transform::from_xyz(0., -0.9, 0.),
        ));
        app.step_fixed(DT).unwrap();
        (app, ids, wheel)
    };
    let (a, _, _) = setup(false);
    let (mut b, ids, wheel) = setup(true);
    let source = a.world().resource::<PhysicsWorld3d>();
    let data = source.export_portable_networked().unwrap();
    let mut p = b.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    p.network_backend_mut()
        .unwrap()
        .state
        .vehicle_supports
        .clear();
    assert_ne!(
        source.networked_full_digest().unwrap(),
        p.networked_full_digest().unwrap()
    );
    p.import_portable_networked(&data).unwrap();
    let backend = p.network_backend_mut().unwrap();
    assert_eq!(backend.state.vehicle_supports[&wheel].ground, Some(ids[1]));
    let chassis = backend.state.bodies[&ids[0]].body_id;
    backend
        .storage
        .world_mut()
        .set_body_sleeping(chassis, true)
        .unwrap();
    p.quarantine_entity(ids[1], CompletedTick(2)).unwrap();
    assert_eq!(
        p.network_backend().unwrap().state.pending_wakes,
        vec![ids[0]]
    );
    b.step_fixed(DT).unwrap();
    let backend = b
        .world()
        .resource::<PhysicsWorld3d>()
        .network_backend()
        .unwrap();
    assert_eq!(backend.storage.world().is_body_awake(chassis), Some(true));
    assert!(backend.state.pending_wakes.is_empty());
    assert!(backend.scratch.pre_step_awake.contains(&chassis));
}

#[test]
fn nonphysical_hierarchy_edits_do_not_retire_missing_bodies() {
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let parent = ecs.spawn(Transform::from_xyz(8., 0., 0.)).id();
    let node = ecs.spawn(Transform::IDENTITY).id();
    ecs.entity_mut(ids[0])
        .insert((RigidBody3d::KinematicPosition, ChildOf(node)));
    app.step_fixed(DT).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(node)
        .insert(ChildOf(parent));
    app.step_fixed(DT).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(ids[0])
            .unwrap()
            .translation
            .x,
        8.
    );
    app.world_mut()
        .unwrap()
        .entity_mut(node)
        .remove::<ChildOf>();
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(parent).insert(Disabled);
    app.step_fixed(DT).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .remove::<(Disabled, Transform)>();
    app.step_fixed(DT).unwrap();
}

#[test]
fn quarantined_origin_exempt_dynamic_rebases_while_disabled() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt};
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(ids[0]).insert(OriginExempt);
    ecs.resource_mut::<PhysicsWorld3d>()
        .quarantine_entity(ids[0], CompletedTick(1))
        .unwrap();
    let mut settings = ecs.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    ecs.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(DT / 4).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    assert_eq!(p.networked_host().unwrap().origin().origin_f64()[0], 128.);
    p.networked_step_result().unwrap();
    let h = p.networked_host().unwrap();
    assert_eq!(
        h.world()
            .body_transform(h.body_id(key(0)).unwrap())
            .unwrap()
            .p
            .x,
        -128.
    );
    let wire = p.export_portable_networked().unwrap();
    p.import_portable_networked(&wire).unwrap();
    p.restore_quarantined_entity(ids[0]).unwrap();
    assert_eq!(p.body_pose(ids[0]).unwrap(), PhysicsPose3d::IDENTITY);
}

#[test]
fn cow_rescan_keeps_sleeping_body_and_mass_version() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let b = p.network_backend_mut().unwrap();
    let e = ids[0];
    let id = b.state.bodies[&e].body_id;
    let version = b.state.bodies[&e].mass_version;
    b.storage.world_mut().set_body_sleeping(id, true).unwrap();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    p.recycle_networked_slot(&mut slot).unwrap();
    app.step_fixed(DT).unwrap();
    let b = app
        .world()
        .resource::<PhysicsWorld3d>()
        .network_backend()
        .unwrap();
    assert_eq!(b.state.bodies[&e].mass_version, version);
    assert_eq!(b.storage.world().is_body_awake(id), Some(false));
}

#[test]
fn portable_joint_cannot_change_endpoints_or_definition() {
    let setup = |second, kind| {
        let (mut app, ids) = fixture(3);
        let ecs = app.world_mut().unwrap();
        let owner = ecs
            .spawn(crate::Joint3d::new(ids[0], ids[second], kind))
            .id();
        ecs.resource_mut::<PhysicsWorld3d>()
            .register_networked_entity(owner, key(3), 0)
            .unwrap();
        app.step_fixed(DT).unwrap();
        app
    };
    let source = setup(1, crate::JointKind3d::Fixed);
    let bytes = source
        .world()
        .resource::<PhysicsWorld3d>()
        .export_portable_networked()
        .unwrap();
    for mut candidate in [
        setup(2, crate::JointKind3d::Fixed),
        setup(1, crate::JointKind3d::Revolute { limits: None }),
    ] {
        let mut p = candidate
            .world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>();
        let before = p.networked_full_digest().unwrap();
        assert!(p.import_portable_networked(&bytes).is_err());
        assert_eq!(p.networked_full_digest().unwrap(), before);
    }
}

#[test]
fn reclaim_releases_both_binding_directions_and_owner_only_joint() {
    let (mut app, ids) = fixture(3);
    let owner = ids[2];
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(owner).insert(crate::Joint3d::new(
        ids[0],
        ids[1],
        crate::JointKind3d::Fixed,
    ));
    ecs.entity_mut(owner)
        .insert((Teleport3d, Transform::from_xyz(8., 0., 0.)));
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let replacement = ecs.spawn_empty().id();
    let mut p = ecs.resource_mut::<PhysicsWorld3d>();
    p.networked_step_result().unwrap();
    assert!(
        p.network_backend()
            .unwrap()
            .state
            .joints
            .contains_key(&owner)
    );
    assert_eq!(
        p.register_networked_entity(owner, key(4), 2),
        Err(PhysicsError3d::NetworkIdentity)
    );
    assert_eq!(
        p.register_networked_entity(replacement, key(2), 2),
        Err(PhysicsError3d::NetworkIdentity)
    );
    p.quarantine_entity(owner, CompletedTick(1)).unwrap();
    assert_eq!(
        p.reclaim_quarantined_before(CompletedTick(2)).unwrap(),
        [key(2)]
    );
    let b = p.network_backend().unwrap();
    assert!(!b.state.joints.contains_key(&owner));
    assert!(!b.state.retired_order.contains_key(&owner));
    assert!(b.state.disabled_contact_joint_count.is_empty());
    assert_eq!(
        b.network.require_key(owner),
        Err(PhysicsError3d::NetworkIdentity)
    );
    assert_eq!(
        b.network.resolve_key(key(2)),
        Err(PhysicsError3d::NetworkIdentity)
    );
    p.register_networked_entity(replacement, key(2), 3).unwrap();
    assert_eq!(
        p.network_backend()
            .unwrap()
            .network
            .resolve_key(key(2))
            .unwrap(),
        replacement
    );
}

#[test]
fn soft_correction_refreshes_queries_and_discards_old_kinematic_motion() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld3d>().unwrap();
    let entry = p
        .network_backend_mut()
        .unwrap()
        .state
        .bodies
        .get_mut(&e)
        .unwrap();
    entry.kinematic_vel = (Vec3::X, Vec3::Z);
    entry.pending_kinematic_target = Some(entry.pose.current);
    let mut t = target();
    t.authoritative_sleeping = false;
    t.position[0] = 0.04;
    t.linear_velocity[0] = 1.;
    assert!(matches!(
        p.reconcile_committed_body(ecs, e, key(0), 2, &t).unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    let body = &p.network_backend().unwrap().state.bodies[&e];
    assert_eq!(body.kinematic_vel, (Vec3::ZERO, Vec3::ZERO));
    assert!(body.pending_kinematic_target.is_none());
    let x = body.pose.current.translation.x;
    assert!(x > 0.);
    assert_eq!(
        p.colliders_at_point(Vec3::X * (0.5 + x * 0.5), Default::default())
            .unwrap(),
        [e]
    );
}

#[test]
fn portable_v1_rejects_bad_counts_and_resets_local_errors() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let wire = p.export_portable_networked().unwrap();
    let version = u32::from_le_bytes(*wire.last_chunk().unwrap()) as usize + 32;
    assert_eq!(wire[version..version + 4], 1u32.to_le_bytes());
    for (offset, value) in [(version, 2u32), (version + 8, u32::MAX)] {
        let mut bad = wire.clone();
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(
            p.import_portable_networked(&bad),
            Err(PhysicsError3d::CheckpointFailed)
        );
        assert_eq!(p.export_portable_networked().unwrap(), wire);
    }
    let state = &mut p.network_backend_mut().unwrap().state;
    state.errors.insert(ids[0], PhysicsError3d::InvalidCollider);
    state
        .joint_errors
        .insert(ids[0], PhysicsError3d::InvalidJoint);
    state
        .areas
        .errors
        .insert(ids[0], PhysicsError3d::InvalidPhysicsArea);
    p.import_portable_networked(&wire).unwrap();
    let state = &p.network_backend().unwrap().state;
    assert!(
        state.errors.is_empty() && state.joint_errors.is_empty() && state.areas.errors.is_empty()
    );
}

#[test]
fn failed_contact_refresh_rolls_back_origin_pose_and_queued_ecs_points() {
    use nara_scene::spatial::FloatingOrigin3d;
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let point = Vec3::new(1., 2., 3.);
    ecs.entity_mut(ids[0])
        .insert(crate::ExternalForceAtPoint3d {
            point,
            ..Default::default()
        });
    ecs.spawn((FloatingOrigin3d, Transform::from_xyz(50000., 0., 0.)));
    ecs.resource_mut::<PhysicsWorld3d>()
        .network_backend_mut()
        .unwrap()
        .fail_refresh = true;
    assert!(app.update_with_delta(Duration::ZERO).is_err());
    let p = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        p.networked_step_result(),
        Err(PhysicsError3d::CheckpointFailed)
    );
    assert_eq!(p.networked_host().unwrap().origin().epoch(), 0);
    assert_eq!(p.body_pose(ids[0]).unwrap().translation, Vec3::ZERO);
    assert_eq!(
        app.world()
            .get::<crate::ExternalForceAtPoint3d>(ids[0])
            .unwrap()
            .point,
        point
    );
}

#[test]
fn quarantined_sensor_cannot_enter_contacts_during_rebase() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let (mut app, ids) = fixture(2);
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(ids[1])
        .insert((crate::Sensor3d, RigidBody3d::Static, Transform::IDENTITY));
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.resource_mut::<PhysicsWorld3d>();
    assert!(!p.contacts_with(ids[0]).is_empty());
    p.quarantine_entity(ids[1], CompletedTick(2)).unwrap();
    assert!(p.unbind_networked_metadata(ids[1]).is_err());
    let mut settings = ecs.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    ecs.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(DT / 4).unwrap();
    let p = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(p.networked_host().unwrap().origin().epoch(), 1);
    assert!(p.contacts_with(ids[0]).is_empty());
    let state = &p.network_backend().unwrap().state;
    assert!(state.active_shape_pairs.is_empty());
    assert!(
        state
            .pending_rebase_contacts
            .iter()
            .all(|(_, started)| !started)
    );
    p.export_portable_networked().unwrap();
}

#[test]
fn metadata_unbind_checks_companion_references_without_a_native_body() {
    let (mut app, ids) = fixture(1);
    let w = app.world_mut().unwrap();
    let e = w.spawn_empty().id();
    let mut p = w.resource_mut::<PhysicsWorld3d>();
    p.register_networked_entity(e, key(1), 1).unwrap();
    let original = p.network_backend().unwrap().state.clone();
    for case in 0..7 {
        let state = &mut p.network_backend_mut().unwrap().state;
        match case {
            0 => state.writeback.push(e),
            1 => state.moving_bodies.push(e),
            2 => state.pending_wakes.push(e),
            3 => state.areas.overlaps.update(
                BTreeSet::from([(ids[0], e)]),
                |a, b| (a, b),
                |_, _, _| {},
            ),
            4 => {
                state.areas.effects.applied.insert(
                    e,
                    BodyForces {
                        gravity_scale: 1.,
                        linear_damping: 0.,
                        angular_damping: 0.,
                        force: Vec3::ZERO,
                    },
                );
            }
            5 => {
                state.active_contacts.transition(
                    ContactPair {
                        a: e,
                        b: ids[0],
                        point: Vec3::ZERO,
                        normal: Vec3::X,
                        penetration: 0.,
                        is_sensor: true,
                    },
                    true,
                );
            }
            _ => {
                state.posture_residuals.insert(e, [0.; 3]);
            }
        }
        assert_eq!(
            p.unbind_networked_metadata(e),
            Err(PhysicsError3d::NetworkIdentity),
            "case {case}"
        );
        p.network_backend_mut().unwrap().state = original.clone();
    }
    assert_eq!(p.unbind_networked_metadata(e).unwrap(), key(1));
}

#[test]
fn portable_rejects_malformed_fields_even_with_matching_source_digest() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let original = p.network_backend().unwrap().state.clone();
    let valid = p.export_portable_networked().unwrap();
    let e = ids[0];
    for case in 0..12 {
        let state = &mut p.network_backend_mut().unwrap().state;
        let body = state.bodies.get_mut(&e).unwrap();
        match case {
            0 => body.damping_dt = -1.,
            1 => body.damping.0 = -1.,
            2 => body.applied_damping.1 = -1.,
            3 => body.cached_mass = -1.,
            4 => body.cached_local_inertia.xx = -1.,
            5 => body.vehicle_quiet_time = -1.,
            6 => state.moving_bodies = vec![e, e],
            7 => state.writeback = vec![e, e],
            8 => state.pending_wakes = vec![e, e],
            9 => {
                state.velocity_kinematics.insert(e);
            }
            _ => {
                state.areas.effects.applied.insert(
                    e,
                    BodyForces {
                        gravity_scale: 1.,
                        linear_damping: if case == 10 { -1. } else { 0. },
                        angular_damping: if case == 11 { -1. } else { 0. },
                        force: Vec3::ZERO,
                    },
                );
            }
        }
        let invalid = p.export_portable_networked().unwrap();
        p.network_backend_mut().unwrap().state = original.clone();
        assert_eq!(
            p.import_portable_networked(&invalid),
            Err(PhysicsError3d::CheckpointFailed),
            "case {case}"
        );
        assert_eq!(p.export_portable_networked().unwrap(), valid);
    }
    let mut bad = valid.clone();
    let gravity = u32::from_le_bytes(*bad.last_chunk().unwrap()) as usize + 32 + 12;
    bad[gravity..gravity + 4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(p.import_portable_networked(&bad).is_err());
    p.network_backend_mut()
        .unwrap()
        .state
        .bodies
        .get_mut(&e)
        .unwrap()
        .damping_dt = f32::NAN;
    assert!(p.export_portable_networked().is_err());
    p.import_portable_networked(&valid).unwrap();
    assert_eq!(p.network_backend().unwrap().state.awake_dynamic, [e]);
}

#[test]
fn begin_step_rejects_divergent_host_and_companion_counts() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let b = p.network_backend_mut().unwrap();
    b.state.bodies.remove(&ids[0]);
    assert!(matches!(
        b.begin_step(2, DT.as_secs_f32()),
        Err(PhysicsError3d::NetworkRebuild)
    ));
}

#[test]
fn portable_velocity_index_contains_only_live_velocity_kinematics() {
    let (mut app, ids) = fixture(3);
    let w = app.world_mut().unwrap();
    for &e in &ids[..2] {
        w.entity_mut(e).insert(RigidBody3d::KinematicVelocity);
    }
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    p.quarantine_entity(ids[1], CompletedTick(2)).unwrap();
    let wire = p.export_portable_networked().unwrap();
    p.import_portable_networked(&wire).unwrap();
    let state = &p.network_backend().unwrap().state;
    assert_eq!(state.velocity_kinematics.len(), 1);
    assert!(state.velocity_kinematics.contains(&ids[0]));
    for e in [ids[0], ids[1], ids[2]] {
        let index = &mut p.network_backend_mut().unwrap().state.velocity_kinematics;
        if !index.remove(&e) {
            index.insert(e);
        }
        let invalid = p.export_portable_networked().unwrap();
        assert!(p.import_portable_networked(&invalid).is_err());
        p.import_portable_networked(&wire).unwrap();
    }
}

#[test]
fn reconcile_rejects_overflow_before_mutating_the_host() {
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld3d>().unwrap();
    let before = p.networked_full_digest().unwrap();
    for i in 0..4 {
        let mut t = target();
        match i {
            0 => t.rotation = [f32::MAX; 4],
            1 => t.position[0] = f64::MAX,
            2 => t.linear_velocity[0] = f32::MAX,
            _ => t.rotation = [1e-5, 0., 0., 1e-5],
        }
        assert_eq!(
            p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t),
            Err(PhysicsError3d::InvalidPose),
            "case {i}"
        );
        assert_eq!(p.networked_full_digest().unwrap(), before);
    }
}

#[test]
fn portable_rejects_missing_committed_mover_atomically() {
    let (mut app, ids) = fixture(1);
    let (mut receiver, _) = fixture(1);
    let mut source = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    let mut dest = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>();
    let state = &mut source.network_backend_mut().unwrap().state;
    state
        .bodies
        .get_mut(&ids[0])
        .unwrap()
        .pose
        .previous
        .translation
        .x += 1.;
    state.moving_bodies.clear();
    let before = dest.networked_full_digest().unwrap();
    let bytes = source.export_portable_networked().unwrap();
    assert!(dest.import_portable_networked(&bytes).is_err());
    assert_eq!(dest.networked_full_digest().unwrap(), before);
}

#[cfg(feature = "rapier")]
#[test]
fn cross_backend_restore_preserves_network_host() {
    let mut world = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    let cp = PhysicsWorld3d::new_rapier().capture_checkpoint();
    assert!(matches!(
        world.try_restore_checkpoint(&cp),
        Err(PhysicsError3d::CheckpointBackendMismatch { .. })
    ));
    let before = world.networked_full_digest().unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || world.restore_checkpoint(&cp)
        ))
        .is_err()
    );
    assert_eq!(world.networked_full_digest().unwrap(), before);
}

#[test]
fn portable_v1_golden_bytes() {
    let (app, _) = fixture(2);
    let bytes = app
        .world()
        .resource::<PhysicsWorld3d>()
        .export_portable_networked()
        .unwrap();
    let fingerprint = bytes.iter().fold(0xcbf29ce484222325_u64, |acc, &byte| {
        (acc ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    assert_eq!((bytes.len(), fingerprint), (2545, 13581169947934147483));
}

#[test]
fn mover_round_trips_after_reentry_and_soft_correction() {
    let (mut app, ids) = fixture(1);
    let (mut receiver, _) = fixture(1);
    let e = ids[0];
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity3d>(e)
        .unwrap()
        .linear
        .x = 1.;
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut source = ecs.remove_resource::<PhysicsWorld3d>().unwrap();
    let mut dest = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>();
    assert_eq!(source.network_backend().unwrap().state.moving_bodies, [e]);
    source.quarantine_entity(e, CompletedTick(2)).unwrap();
    source.restore_quarantined_entity(e).unwrap();
    let bytes = source.export_portable_networked().unwrap();
    dest.import_portable_networked(&bytes).unwrap();
    let mut t = target();
    t.position[0] = 0.05;
    t.authoritative_sleeping = false;
    t.linear_velocity[0] = 1.;
    assert!(matches!(
        source
            .reconcile_committed_body(ecs, e, key(0), 2, &t)
            .unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    let state = &source.network_backend().unwrap().state;
    assert_eq!(state.moving_bodies, [e]);
    let pose = &state.bodies[&e].pose;
    assert_eq!(pose.previous, pose.current);
    dest.import_portable_networked(&source.export_portable_networked().unwrap())
        .unwrap();
    assert_eq!(
        source.networked_full_digest().unwrap(),
        dest.networked_full_digest().unwrap()
    );
}

#[test]
fn static_queries_leave_quarantine_and_ecs_reentry_to_the_replayable_step() {
    let (mut app, ids) = fixture_order(2, true);
    for &id in &ids {
        app.world_mut()
            .unwrap()
            .entity_mut(id)
            .insert(RigidBody3d::Static);
    }
    app.step_fixed(DT).unwrap();
    app.world_mut().unwrap().entity_mut(ids[0]).insert(Disabled);
    app.step_fixed(DT).unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(ids[0]).remove::<Disabled>();
    let mut p = world.resource_mut::<PhysicsWorld3d>();
    p.quarantine_entity(ids[1], CompletedTick(3)).unwrap();
    let before = p.networked_full_digest().unwrap();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    PhysicsWorld3d::sync_static_queries(world, &ids).unwrap();
    let p = world.resource::<PhysicsWorld3d>();
    assert_eq!(p.networked_full_digest().unwrap(), before);
    assert!(ids.iter().all(|&e| p.body_pose(e).is_none()));
    assert!(
        p.network_backend()
            .unwrap()
            .network
            .ecs_parked
            .contains(&ids[0])
    );
    app.step_fixed(DT).unwrap();
    let p = app.world().resource::<PhysicsWorld3d>();
    assert!(p.body_pose(ids[0]).is_some());
    assert!(p.body_pose(ids[1]).is_none());
    let expected = p.networked_full_digest().unwrap();
    app.restore_fixed_clock(clock).unwrap();
    let world = app.world_mut().unwrap();
    let mut p = world.resource_mut::<PhysicsWorld3d>();
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    p.recycle_networked_slot(&mut slot).unwrap();
    PhysicsWorld3d::sync_static_queries(world, &[ids[1], ids[0]]).unwrap();
    app.step_fixed(DT).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .networked_full_digest()
            .unwrap(),
        expected
    );
}
