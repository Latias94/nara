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
fn rotation_rebuild_fails_without_losing_binding() {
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
    let shapes = &p.network_backend().unwrap().bodies[&e]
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
