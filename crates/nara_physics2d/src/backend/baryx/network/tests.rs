use super::*;
use crate::{Collider2d, Physics2dPlugin, RigidBody2d};
use nara_app::App;
use nara_scene::spatial::SpatialPlugin;
use std::time::Duration;
const DT: Duration = Duration::from_millis(16);
fn fixture(count: usize) -> (App, Vec<Entity>) {
    fixture_order(count, false)
}
fn fixture_order(count: usize, reverse: bool) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let mut physics = PhysicsWorld2d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    physics.set_gravity(Vec2::ZERO).unwrap();
    let mut ids = Vec::new();
    for index in 0..count {
        let i = if reverse { count - index - 1 } else { index };
        let e = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.5 },
                Transform::from_xyz((i % 4) as f32, (i / 4) as f32, 0.),
                Velocity2d::default(),
            ))
            .id();
        physics.register_networked_entity(e, key(i), 2).unwrap();
        ids.push(e);
    }
    app.insert_resource(physics).unwrap();
    app.step_fixed(DT).unwrap();
    app.world()
        .resource::<PhysicsWorld2d>()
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
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let h = p.networked_host().unwrap();
    let id = h.body_id(key(0)).unwrap();
    assert_eq!(h.world().body_user_data(id), Some(42));
    let digest = p.networked_full_digest().unwrap();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    p.quarantine_entity(e, CompletedTick(0)).unwrap();
    assert!(p.body_pose(e).is_none());
    assert!(
        p.colliders_at_point(Vec2::ZERO, Default::default())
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
    let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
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
        let source = a.world().resource::<PhysicsWorld2d>();
        let bytes = source.export_portable_networked().unwrap();
        assert_eq!(&bytes[..8], b"RBBX2D01");
        let mut receiver = b.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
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
            .resource::<PhysicsWorld2d>()
            .networked_full_digest()
            .unwrap(),
        b.world()
            .resource::<PhysicsWorld2d>()
            .networked_full_digest()
            .unwrap()
    );
}

#[test]
fn unregistered_edit_and_clock_fail_before_commit() {
    let (mut app, _) = fixture(1);
    app.world_mut()
        .unwrap()
        .spawn((RigidBody2d::Dynamic, Transform::IDENTITY));
    assert!(app.step_fixed(DT).is_err());
    let p = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        p.networked_step_result(),
        Err(PhysicsError2d::NetworkIdentity)
    );
    assert_eq!(p.networked_host().unwrap().world().step_index(), 1);
    assert!(PhysicsWorld2d::new_networked_baryx(f32::NAN).is_err());
}

#[test]
fn missing_wrapper_rebuild_fails_without_losing_binding() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    let id = app
        .world()
        .resource::<PhysicsWorld2d>()
        .networked_host()
        .unwrap()
        .body_id(key(0));
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(LockedAxes2d::ROTATION_LOCKED);
    // A lock change no longer recreates a body. Force a real rebuild attempt by
    // losing the local entry while the host still owns the original incarnation.
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .network_backend_mut()
        .unwrap()
        .retire_body_metadata(e)
        .unwrap();
    assert!(app.step_fixed(DT).is_err());
    let p = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        p.networked_step_result(),
        Err(PhysicsError2d::NetworkRebuild)
    );
    assert_eq!(p.networked_host().unwrap().body_id(key(0)), id);
}
#[test]
fn pixel_scale_and_one_way_step() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    app.insert_resource(Physics2dConfig::with_pixels_per_meter(100.).unwrap())
        .unwrap();
    let mut p = PhysicsWorld2d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    p.set_gravity(Vec2::ZERO).unwrap();
    let ecs = app.world_mut().unwrap();
    let e = ecs
        .spawn((
            RigidBody2d::Dynamic,
            Transform::from_xyz(100., -20., 0.),
            Velocity2d {
                linear: Vec2::Y * 200.,
                angular: 0.,
            },
            Collider2d::Circle { radius: 5. },
        ))
        .id();
    let platform = ecs
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(100., 4.),
            },
            Transform::from_xyz(100., 0., 0.),
            OneWayCollider2d::default(),
        ))
        .id();
    p.register_networked_entity(e, key(0), 2).unwrap();
    p.register_networked_entity(platform, key(1), 2).unwrap();
    ecs.insert_resource(p);
    for _ in 0..15 {
        app.step_fixed(DT).unwrap();
    }
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
    let pos = p.body_pose(e).unwrap().translation;
    assert!(pos.y > 10.);
    let mut t = target();
    t.position = [1.05, f64::from(pos.y) / 100., 0.];
    t.authoritative_sleeping = false;
    assert!(matches!(
        p.reconcile_committed_body(ecs, e, key(0), 2, &t).unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    assert!((ecs.get::<Transform>(e).unwrap().translation.x - 105.).abs() < 1e-4);
}

#[test]
fn origin_moves_native_and_companion_once() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let (mut app, ids) = fixture(2);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .quarantine_entity(ids[1], CompletedTick(0))
        .unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(DT / 4).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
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
        .resource::<PhysicsWorld2d>()
        .networked_host()
        .unwrap()
        .body_id(key(0))
        .unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .remove::<Collider2d>()
        .insert(
            crate::CompoundCollider2d::new([0., 3.].map(|x| crate::CompoundBox2d {
                center: Vec2::X * x,
                half_extents: Vec2::splat(0.5),
            }))
            .unwrap(),
        );
    app.step_fixed(DT).unwrap();
    let p = app.world().resource::<PhysicsWorld2d>();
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
            h.world().shape(sh.id).unwrap().user_data,
            key(0).network_id.get()
        );
    }
}
#[test]
fn clock_and_slot_owner_are_checked_before_mutation() {
    let (mut app, _) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    let before = p.networked_full_digest().unwrap();
    let backend = p.network_backend_mut().unwrap();
    assert!(matches!(
        backend.begin_step(2, 0.01),
        Err(PhysicsError2d::NetworkClock)
    ));
    assert!(matches!(
        backend.begin_step(3, DT.as_secs_f32()),
        Err(PhysicsError2d::NetworkClock)
    ));
    let mut other = PhysicsWorld2d::new_networked_baryx(DT.as_secs_f32()).unwrap();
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
        .resource_mut::<PhysicsWorld2d>()
        .quarantine_entity(ids[0], CompletedTick(0))
        .unwrap();
    a.step_fixed(DT).unwrap();
    b.step_fixed(DT).unwrap();
    let source = a.world().resource::<PhysicsWorld2d>();
    assert!(source.body_pose(ids[0]).is_none());
    let mut bytes = FixedBytes::new(&|_| None);
    source.encode_solver_state(&[], &mut bytes);
    let mut expected = FixedBytes::new(&|_| None);
    expected.bytes(&source.networked_full_digest().unwrap());
    assert_eq!(bytes.try_finish().unwrap(), expected.try_finish().unwrap());
    let checkpoint = source.export_portable_networked().unwrap();
    let mut receiver = b.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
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
            .resource::<PhysicsWorld2d>()
            .body_pose(e)
            .is_none()
    );
    app.world_mut().unwrap().entity_mut(e).remove::<Disabled>();
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    assert!(ecs.resource::<PhysicsWorld2d>().body_pose(e).is_some());
    ecs.resource_mut::<PhysicsWorld2d>()
        .quarantine_entity(e, CompletedTick(3))
        .unwrap();
    ecs.entity_mut(e).insert(Collider2d::Circle { radius: 2. });
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    assert!(p.body_pose(e).is_none());
    p.restore_quarantined_entity(e).unwrap();
    app.step_fixed(DT).unwrap();
    let b = app
        .world()
        .resource::<PhysicsWorld2d>()
        .network_backend()
        .unwrap();
    assert!(matches!(
        b.state.bodies[&e].collider.as_ref().unwrap().spec,
        ColliderSpec::Primitive(Collider2d::Circle { radius: 2. })
    ));
}

#[test]
fn cow_replays_a_pending_static_edit_after_change_ticks_advance() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(RigidBody2d::Static);
    app.step_fixed(DT).unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let ecs = app.world_mut().unwrap();
    ecs.entity_mut(e).insert(Collider2d::Circle { radius: 2. });
    let mut slot = None;
    ecs.resource_mut::<PhysicsWorld2d>()
        .capture_networked_into(&mut slot)
        .unwrap();
    app.step_fixed(DT).unwrap();
    let expected = app
        .world()
        .resource::<PhysicsWorld2d>()
        .networked_full_digest()
        .unwrap();
    app.restore_fixed_clock(clock).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    p.recycle_networked_slot(&mut slot).unwrap();
    app.step_fixed(DT).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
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
            .insert((RigidBody2d::Static, Collider2d::Circle { radius }));
        app.step_fixed(DT).unwrap();
    }
    let data = sender
        .world()
        .resource::<PhysicsWorld2d>()
        .export_portable_networked()
        .unwrap();
    let mut p = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>();
    let before = p.networked_full_digest().unwrap();
    assert!(p.import_portable_networked(&data).is_err());
    assert_eq!(before, p.networked_full_digest().unwrap());
}

#[test]
fn metadata_owner_requires_retired_joint_and_released_history() {
    let (mut app, ids) = fixture(2);
    let ecs = app.world_mut().unwrap();
    let e = ecs
        .spawn(crate::Joint2d::new(
            ids[0],
            ids[1],
            crate::JointKind2d::Fixed,
        ))
        .id();
    ecs.resource_mut::<PhysicsWorld2d>()
        .register_networked_entity(e, key(2), 0)
        .unwrap();
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.resource_mut::<PhysicsWorld2d>();
    assert!(p.unbind_networked_metadata(e).is_err());
    let mut slot = None;
    p.capture_networked_into(&mut slot).unwrap();
    ecs.entity_mut(e).remove::<crate::Joint2d>();
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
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
    ecs.entity_mut(ids[0]).insert(RigidBody2d::Static);
    ecs.entity_mut(ids[1])
        .insert((RigidBody2d::KinematicPosition, ChildOf(parent)));
    ecs.entity_mut(ids[2]).insert(Disabled);
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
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
        Err(PhysicsError2d::InvalidPose)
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
        RigidBody2d::Static,
        crate::Sensor2d,
        crate::PhysicsArea2d::default(),
        Collider2d::Circle { radius: 5. },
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
            .resource::<Messages<PhysicsAreaEvent2d>>()
            .get_cursor_current();
        let mut contact_cursor = app
            .world()
            .resource::<Messages<crate::SensorEvent2d>>()
            .get_cursor_current();
        let ecs = app.world_mut().unwrap();
        let mut p = ecs.resource_mut::<PhysicsWorld2d>();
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
        let p = ecs.resource::<PhysicsWorld2d>();
        let areas: Vec<_> = area_cursor
            .read(ecs.resource())
            .filter_map(|e| match *e {
                PhysicsAreaEvent2d::Exited { body, .. } => p.networked_entity_key(body),
                _ => None,
            })
            .collect();
        let contacts: Vec<_> = contact_cursor
            .read(ecs.resource())
            .filter_map(|e| match *e {
                crate::SensorEvent2d::Exited { b, .. } => p.networked_entity_key(b),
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
    let pass = OneWayPassThrough2d {
        remaining_seconds: 1.,
        ignored_platforms: vec![ids[0]],
    };
    ecs.entity_mut(ids[1]).insert(pass.clone());
    let mut p = ecs.resource_mut::<PhysicsWorld2d>();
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
    assert_eq!(ecs.get::<OneWayPassThrough2d>(ids[1]).unwrap(), &pass);
    assert!(
        !ecs.resource::<Messages<PhysicsAreaEvent2d>>()
            .get_cursor()
            .read(ecs.resource())
            .any(|e| matches!(e, PhysicsAreaEvent2d::Exited { .. }))
    );
    assert_eq!(
        ecs.resource::<PhysicsWorld2d>()
            .network_backend()
            .unwrap()
            .network
            .area_exits
            .len(),
        3
    );
}

#[test]
fn sleep_policy_disables_and_resumes_each_body_type() {
    for kind in [
        RigidBody2d::Dynamic,
        RigidBody2d::Static,
        RigidBody2d::KinematicPosition,
        RigidBody2d::KinematicVelocity,
    ] {
        let (mut app, ids) = fixture(1);
        let e = ids[0];
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert((kind, PhysicsDisablePolicy2d::Sleep));
        app.step_fixed(DT).unwrap();
        app.world_mut().unwrap().entity_mut(e).insert(Disabled);
        app.step_fixed(DT).unwrap();
        let ecs = app.world_mut().unwrap();
        let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
        let h = p.networked_host().unwrap();
        let id = h.body_id(key(0)).unwrap();
        assert_eq!(h.world().is_body_enabled(id), Some(false));
        let mut t = target();
        t.position[0] = 100.;
        assert_eq!(
            p.reconcile_committed_body(ecs, e, key(0), 2, &t).unwrap(),
            NonDestructiveOutcome::SkippedDisabledOrStatic
        );
        ecs.insert_resource(p);
        ecs.entity_mut(e).remove::<Disabled>();
        app.step_fixed(DT).unwrap();
        let h = app
            .world()
            .resource::<PhysicsWorld2d>()
            .networked_host()
            .unwrap();
        assert_eq!(h.world().is_body_enabled(id), Some(true));
    }
}
#[test]
fn colliderless_dirty_sync_and_cow_replay_preserve_mass_and_digest() {
    let (mut app, ids) = fixture(1);
    let e = ids[0];
    app.world_mut()
        .unwrap()
        .entity_mut(e)
        .remove::<Collider2d>();
    app.step_fixed(DT).unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let mut slot = None;
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let version = p.network_backend().unwrap().state.bodies[&e].mass_version;
    p.capture_networked_into(&mut slot).unwrap();
    for _ in 0..3 {
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert(Velocity2d::default());
        app.step_fixed(DT).unwrap();
    }
    let p = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        version,
        p.network_backend().unwrap().state.bodies[&e].mass_version
    );
    let expected = p.networked_full_digest().unwrap();
    app.restore_fixed_clock(clock).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    p.restore_networked(slot.as_ref().unwrap()).unwrap();
    p.recycle_networked_slot(&mut slot).unwrap();
    for _ in 0..3 {
        app.step_fixed(DT).unwrap();
    }
    assert_eq!(
        expected,
        app.world()
            .resource::<PhysicsWorld2d>()
            .networked_full_digest()
            .unwrap()
    );
}
#[test]
fn pre_tick_origin_uses_configured_pixels_per_meter() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    app.insert_resource(Physics2dConfig::with_pixels_per_meter(100.).unwrap())
        .unwrap();
    app.insert_resource(PhysicsWorld2d::new_networked_baryx(DT.as_secs_f32()).unwrap())
        .unwrap();
    let ecs = app.world_mut().unwrap();
    let mut settings = ecs.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    ecs.spawn((FloatingOrigin3d, Transform::from_xyz(100., 0., 0.)));
    app.update_with_delta(DT / 4).unwrap();
    let h = app
        .world()
        .resource::<PhysicsWorld2d>()
        .networked_host()
        .unwrap();
    assert_eq!(h.world().step_index(), 0);
    assert_eq!(h.origin().origin_f64()[0], 1.);
}

#[test]
fn cow_rescan_keeps_sleeping_body_and_mass_version() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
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
        .resource::<PhysicsWorld2d>()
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
            .spawn(crate::Joint2d::new(ids[0], ids[second], kind))
            .id();
        ecs.resource_mut::<PhysicsWorld2d>()
            .register_networked_entity(owner, key(3), 0)
            .unwrap();
        app.step_fixed(DT).unwrap();
        app
    };
    let source = setup(1, crate::JointKind2d::Fixed);
    let bytes = source
        .world()
        .resource::<PhysicsWorld2d>()
        .export_portable_networked()
        .unwrap();
    for mut candidate in [
        setup(2, crate::JointKind2d::Fixed),
        setup(1, crate::JointKind2d::Revolute { limits: None }),
    ] {
        let mut p = candidate
            .world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>();
        let before = p.networked_full_digest().unwrap();
        assert!(p.import_portable_networked(&bytes).is_err());
        assert_eq!(p.networked_full_digest().unwrap(), before);
    }
}

#[test]
fn portable_preserves_runtime_fields_and_rejects_negative_cached_mass() {
    let (mut app, ids) = fixture(1);
    let (mut peer, _) = fixture(1);
    let mut source = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut target = peer.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let entry = source
        .network_backend_mut()
        .unwrap()
        .state
        .bodies
        .get_mut(&ids[0])
        .unwrap();
    entry.parent_axes = Some(Affine2::from_translation(Vec2::new(14., -4.)));
    entry.locked_axes.lock_translation_y = true;
    entry.collider.as_mut().unwrap().groups = CollisionGroups2d::new(8, 16);
    let bytes = source.export_portable_networked().unwrap();
    target.import_portable_networked(&bytes).unwrap();
    let digest = target.networked_full_digest().unwrap();
    assert_eq!(digest, source.networked_full_digest().unwrap());
    source
        .network_backend_mut()
        .unwrap()
        .state
        .bodies
        .get_mut(&ids[0])
        .unwrap()
        .cached_mass = -1.;
    let invalid = source.export_portable_networked().unwrap();
    assert!(target.import_portable_networked(&invalid).is_err());
    assert_eq!(digest, target.networked_full_digest().unwrap());
}

#[test]
fn metadata_keys_are_unique_and_passages_hold_both_endpoints() {
    let (mut app, _) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let owner = ecs.spawn_empty().id();
    let platform = ecs.spawn_empty().id();
    let mut p = ecs.resource_mut::<PhysicsWorld2d>();
    assert!(p.register_networked_entity(owner, key(0), 0).is_err());
    p.register_networked_entity(owner, key(1), 0).unwrap();
    p.register_networked_entity(platform, key(2), 0).unwrap();
    p.network_backend_mut()
        .unwrap()
        .state
        .one_way_passages
        .entry(owner)
        .or_default()
        .insert(platform, Default::default());
    assert!(p.unbind_networked_metadata(owner).is_err());
    assert!(p.unbind_networked_metadata(platform).is_err());
    p.network_backend_mut()
        .unwrap()
        .state
        .one_way_passages
        .clear();
    assert_eq!(p.unbind_networked_metadata(owner).unwrap(), key(1));
    assert!(
        p.network_backend()
            .unwrap()
            .network
            .resolve_key(key(1))
            .is_err()
    );
    p.network_backend_mut()
        .unwrap()
        .network
        .epochs
        .remove(&platform);
    assert_eq!(
        p.networked_full_digest(),
        Err(PhysicsError2d::NetworkIdentity)
    );
}

#[test]
fn rebase_never_probes_quarantined_sensors() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let (mut app, ids) = area_fixture(false);
    let (mut peer, _) = area_fixture(true);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .quarantine_entity(ids[0], CompletedTick(2))
        .unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 36.)));
    app.update_with_delta(DT / 4).unwrap();
    let p = app.world().resource::<PhysicsWorld2d>();
    let b = p.network_backend().unwrap();
    assert!(
        b.state
            .active_contacts
            .values()
            .all(|pair| pair.a != ids[0] && pair.b != ids[0])
    );
    assert!(
        b.state
            .active_shape_pairs
            .iter()
            .all(|(&(a, c, _), _)| a != ids[0] && c != ids[0])
    );
    assert_eq!(b.network.parked[&ids[0]].accepted.translation.z, -36.);
    let bytes = p.export_portable_networked().unwrap();
    let mut target = peer.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    target.import_portable_networked(&bytes).unwrap();
    assert_eq!(
        p.networked_full_digest().unwrap(),
        target.networked_full_digest().unwrap()
    );
}

#[test]
fn rotation_lock_is_an_in_place_network_edit_and_round_trips() {
    let (mut app, ids) = fixture(1);
    let (mut peer, _) = fixture(1);
    let p = app.world().resource::<PhysicsWorld2d>();
    let id = p.networked_host().unwrap().body_id(key(0)).unwrap();
    app.world_mut().unwrap().entity_mut(ids[0]).insert((
        LockedAxes2d::ROTATION_LOCKED,
        crate::Ccd2d,
        crate::Sensor2d,
    ));
    app.step_fixed(DT).unwrap();
    let p = app.world().resource::<PhysicsWorld2d>();
    p.networked_step_result().unwrap();
    let host = p.networked_host().unwrap();
    assert_eq!(host.body_id(key(0)), Some(id));
    assert_eq!(
        host.world().body_locked_axes(id),
        Some(baryx_2d::LockedAxes2d::LOCK_ROT)
    );
    let bytes = p.export_portable_networked().unwrap();
    let mut target = peer.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    target.import_portable_networked(&bytes).unwrap();
    assert_eq!(
        p.networked_full_digest().unwrap(),
        target.networked_full_digest().unwrap()
    );
}

#[test]
fn portable_restores_parent_motion_after_a_rebase() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d};
    let (mut app, ids) = fixture(1);
    let (mut peer, remote) = fixture(1);
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(10., 0., 0.)).id();
    world
        .entity_mut(ids[0])
        .insert((RigidBody2d::KinematicPosition, ChildOf(parent)));
    app.step_fixed(DT).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .insert(Transform::from_xyz(22., 3., 0.));
    app.step_fixed(DT).unwrap();
    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 36.)));
    app.update_with_delta(DT / 4).unwrap();
    let source = app.world().resource::<PhysicsWorld2d>();
    let axes = source.network_backend().unwrap().state.bodies[&ids[0]]
        .parent_axes
        .unwrap();
    assert_eq!(axes.translation, Vec2::new(-106., 3.));
    let mut target = peer.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    target
        .import_portable_networked(&source.export_portable_networked().unwrap())
        .unwrap();
    let state = &target.network_backend().unwrap().state;
    assert_eq!(state.bodies[&remote[0]].parent_axes, Some(axes));
    assert!(state.kinematic_bodies.contains(&remote[0]));
    assert!(!state.dynamic_bodies.contains(&remote[0]));
    assert_eq!(
        target.networked_full_digest().unwrap(),
        source.networked_full_digest().unwrap()
    );
}

#[test]
fn portable_deduplicates_movers_and_rejects_negative_inertia_or_damping_atomically() {
    let (mut app, ids) = fixture(1);
    let (mut peer, remote) = fixture(1);
    let mut source = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut target = peer.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    source.network_backend_mut().unwrap().state.moving_bodies = vec![ids[0], ids[0]];
    target
        .import_portable_networked(&source.export_portable_networked().unwrap())
        .unwrap();
    assert_eq!(
        target.network_backend().unwrap().state.moving_bodies,
        remote
    );
    let digest = target.networked_full_digest().unwrap();
    let original = source.network_backend().unwrap().state.bodies[&ids[0]].clone();
    for i in 0..5 {
        let mut body = original.clone();
        let fields = [
            &mut body.cached_inertia,
            &mut body.damping.0,
            &mut body.damping.1,
            &mut body.active_damping.0,
            &mut body.active_damping.1,
        ];
        *fields[i] = -1.;
        source
            .network_backend_mut()
            .unwrap()
            .state
            .bodies
            .insert(ids[0], body);
        let bytes = source.export_portable_networked().unwrap();
        assert!(target.import_portable_networked(&bytes).is_err());
        assert_eq!(digest, target.networked_full_digest().unwrap());
    }
}

#[test]
fn quarantined_exempt_body_defers_rebase_until_reentry() {
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt};
    let (mut app, ids) = fixture(2);
    let (mut peer, peer_ids) = fixture(2);
    let world = app.world_mut().unwrap();
    world.entity_mut(ids[1]).insert(OriginExempt);
    world
        .resource_mut::<PhysicsWorld2d>()
        .quarantine_entity(ids[1], CompletedTick(0))
        .unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)))
        .id();
    for epoch in 1..=2 {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .set_xy(Vec2::X * 128.);
        app.update_with_delta(DT / 4).unwrap();
        let p = app.world().resource::<PhysicsWorld2d>();
        p.networked_step_result().unwrap();
        let h = p.networked_host().unwrap();
        assert_eq!(h.origin().epoch(), epoch);
        assert_eq!(
            h.world()
                .body_transform(h.body_id(key(1)).unwrap())
                .unwrap()
                .p
                .x,
            1. - 128. * epoch as f32
        );
        assert!(p.body_pose(ids[1]).is_none());
        assert!(
            p.colliders_at_point(Vec2::X, Default::default())
                .unwrap()
                .is_empty()
        );
        let state = &p.network_backend().unwrap().state;
        assert_eq!(state.active_contacts.values().count(), 0);
        assert_eq!(state.active_shape_pairs.iter().count(), 0);
        assert!(
            !state
                .pending_rebase_contacts
                .iter()
                .any(|(_, started)| *started)
        );
    }
    let bytes = app
        .world()
        .resource::<PhysicsWorld2d>()
        .export_portable_networked()
        .unwrap();
    peer.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .import_portable_networked(&bytes)
        .unwrap();
    for (mut app, e) in [(app, ids[1]), (peer, peer_ids[1])] {
        let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        p.restore_quarantined_entity(e).unwrap();
        let h = p.networked_host().unwrap();
        assert_eq!(
            h.world()
                .body_transform(h.body_id(key(1)).unwrap())
                .unwrap()
                .p,
            to_bx_vec2(Vec2::X)
        );
        assert_eq!(p.body_pose(e).unwrap().translation, Vec2::X);
        assert_eq!(
            p.colliders_at_point(Vec2::X, Default::default()).unwrap(),
            [e]
        );
    }
}

#[test]
fn reclaim_destroys_joint_owned_by_a_non_endpoint() {
    let (mut app, ids) = fixture(2);
    let ecs = app.world_mut().unwrap();
    let owner = ecs
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(10., 0.),
            crate::Joint2d::new(ids[0], ids[1], crate::JointKind2d::Fixed),
        ))
        .id();
    ecs.resource_mut::<PhysicsWorld2d>()
        .register_networked_entity(owner, key(2), 2)
        .unwrap();
    app.step_fixed(DT).unwrap();
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let joint = p.network_backend().unwrap().state.joints[&owner].joint_id;
    p.quarantine_entity(owner, CompletedTick(1)).unwrap();
    assert_eq!(
        p.reclaim_quarantined_before(CompletedTick(2)).unwrap(),
        [key(2)]
    );
    let b = p.network_backend().unwrap();
    assert!(b.storage.world().joint_desc(joint).is_none());
    assert!(!b.state.joints.contains_key(&owner));
    assert!(!b.state.joint_disables_contacts(ids[0], ids[1]));
    assert!(!b.state.joint_errors.contains_key(&owner));
    assert!(p.body_pose(ids[0]).is_some() && p.body_pose(ids[1]).is_some());
    p.networked_full_digest().unwrap();
    p.export_portable_networked().unwrap();
}

#[test]
fn committed_reconcile_updates_point_queries_immediately() {
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
    let mut t = target();
    t.position[0] = 0.08;
    t.authoritative_sleeping = false;
    let point = Vec2::X * 0.54;
    p.network_backend_mut()
        .unwrap()
        .state
        .bodies
        .get_mut(&ids[0])
        .unwrap()
        .kinematic_vel = (Vec2::X, 1.);
    assert!(
        p.colliders_at_point(point, Default::default())
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t)
            .unwrap(),
        NonDestructiveOutcome::ReconciledPreservingWarmStart { .. }
    ));
    assert_eq!(
        p.colliders_at_point(point, Default::default()).unwrap(),
        ids
    );
    assert_eq!(
        p.network_backend().unwrap().state.bodies[&ids[0]].kinematic_vel,
        (Vec2::ZERO, 0.)
    );
}

#[test]
fn duplicate_native_binding_destroys_only_the_staged_body() {
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let mut physics = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
    let b = physics.network_backend_mut().unwrap();
    let original = b.retire_body_metadata(ids[0]).unwrap().body_id;
    // Call local synchronization directly so outer step rollback cannot hide a leak.
    let mut bodies = ecs.query_filtered::<BodyInput, BodyFilter>();
    let input = bodies.get(ecs, ids[0]).unwrap();
    assert!(matches!(
        b.synchronize_body(input, PhysicsInterpolation::default()),
        Err(BodySyncError::RolledBack(PhysicsError2d::NetworkIdentity))
    ));
    let mut live = Vec::new();
    b.storage.world().visit_bodies(|id, _| live.push(id));
    assert_eq!(live, [original]);
    assert_eq!(b.storage.host().unwrap().body_id(key(0)), Some(original));
}

#[test]
fn reconcile_rejects_overflow_before_mutating_the_host() {
    let (mut app, ids) = fixture(1);
    let ecs = app.world_mut().unwrap();
    let mut p = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
    let before = p.networked_full_digest().unwrap();
    for i in 0..4 {
        let mut t = target();
        match i {
            0 => t.rotation = [f32::MAX; 4],
            1 => t.position[0] = f64::MAX,
            2 => t.linear_velocity[0] = f32::MAX,
            _ => t.rotation = [0.00009, 0., 0., 0.001],
        }
        assert_eq!(
            p.reconcile_committed_body(ecs, ids[0], key(0), 2, &t),
            Err(PhysicsError2d::InvalidPose),
            "case {i}"
        );
        assert_eq!(p.networked_full_digest().unwrap(), before);
    }
}

#[test]
fn portable_rejects_missing_committed_mover_atomically() {
    let (mut app, ids) = fixture(1);
    let (mut receiver, _) = fixture(1);
    let mut source = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let mut dest = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>();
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

#[test]
fn only_successful_import_clears_local_diagnostics() {
    let (mut app, ids) = fixture(1);
    let mut p = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let bytes = p.export_portable_networked().unwrap();
    let state = &mut p.network_backend_mut().unwrap().state;
    state.errors.insert(ids[0], PhysicsError2d::InvalidPose);
    state
        .joint_errors
        .insert(ids[0], PhysicsError2d::InvalidJoint);
    state
        .areas
        .errors
        .insert(ids[0], PhysicsError2d::InvalidPhysicsArea);
    assert!(
        p.import_portable_networked(&bytes[..bytes.len() - 1])
            .is_err()
    );
    assert_eq!(p.network_backend().unwrap().state.errors.len(), 1);
    p.import_portable_networked(&bytes).unwrap();
    let state = &p.network_backend().unwrap().state;
    assert!(
        state.errors.is_empty() && state.joint_errors.is_empty() && state.areas.errors.is_empty()
    );
}

#[test]
fn portable_v1_golden_bytes() {
    let (app, _) = fixture(2);
    let bytes = app
        .world()
        .resource::<PhysicsWorld2d>()
        .export_portable_networked()
        .unwrap();
    let fingerprint = bytes.iter().fold(0xcbf29ce484222325_u64, |acc, &byte| {
        (acc ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    assert_eq!((bytes.len(), fingerprint), (2289, 1409933837497700152));
}

#[test]
fn mover_round_trips_after_reentry_and_soft_correction() {
    let (mut app, ids) = fixture(1);
    let (mut receiver, _) = fixture(1);
    let e = ids[0];
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(e)
        .unwrap()
        .linear
        .x = 1.;
    app.step_fixed(DT).unwrap();
    let ecs = app.world_mut().unwrap();
    let mut source = ecs.remove_resource::<PhysicsWorld2d>().unwrap();
    let mut dest = receiver
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>();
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
fn posture_sweep_reads_committed_geometry_and_failed_host_step_restores_it() {
    use crate::{CharacterMotor2d, CharacterPosture, Physics2dSet};
    use nara_ecs::{IntoScheduleConfigs, Res};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            CharacterMotor2d::default(),
            CharacterPosture::new(2., 1.),
            Collider2d::rect(Vec2::new(1., 2.)),
            Transform::IDENTITY,
        ))
        .id();
    let mut physics = PhysicsWorld2d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    physics.register_networked_entity(actor, key(0), 2).unwrap();
    app.insert_resource(physics).unwrap();
    let inspect = move |physics: &PhysicsWorld2d| {
        let host = physics.networked_host().unwrap();
        let id = host.body_id(key(0)).unwrap();
        assert_eq!(host.world().body_transform(id).unwrap().p, BxVec2::ZERO);
        let hit = physics
            .cast_shape(
                Collider2d::circle(0.05),
                PhysicsPose2d::new(Vec2::new(-2., 0.8), 0.),
                Vec2::X * 4.,
                Default::default(),
            )
            .unwrap();
        assert_eq!(hit.map(|h| h.entity), Some(actor));
    };
    app.add_systems(
        nara_app::CoreStage::FixedUpdate,
        (move |physics: Res<PhysicsWorld2d>, poses: Query<&Transform>, time: Res<FixedTime>| {
            if time.tick() == 1 {
                return;
            }
            assert_eq!(poses.get(actor).unwrap().xy(), Vec2::NEG_Y * 0.5);
            inspect(&physics);
        })
        .after(Physics2dSet::DriveCharacters)
        .before(Physics2dSet::SimulateBodies),
    )
    .unwrap();
    app.step_fixed(DT).unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<CharacterPosture>(actor).unwrap().crouching = true;
    world
        .resource_mut::<PhysicsWorld2d>()
        .network_backend_mut()
        .unwrap()
        .storage
        .host_mut()
        .unwrap()
        .driver_mut()
        .fail_step = true;
    assert!(app.step_fixed(DT).is_err());
    inspect(app.world().resource::<PhysicsWorld2d>());
}
