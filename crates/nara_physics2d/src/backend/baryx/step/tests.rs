use super::*;
use crate::{Physics2dPlugin, PhysicsWorld2d, RigidBody2d};
use nara_app::App;

fn backend(app: &App) -> &BaryxWorld2d {
    app.world()
        .resource::<PhysicsWorld2d>()
        .inner
        .as_baryx()
        .expect("expected Baryx")
}

#[test]
fn rejected_native_step_keeps_teleport_and_committed_tick() {
    for hooks in [false, true] {
        let impulse = ExternalImpulse2d {
            impulse: Vec2::X,
            ..Default::default()
        };
        let pass = OneWayPassThrough2d {
            remaining_seconds: 1.,
            ..Default::default()
        };
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let id = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
                Velocity2d::default(),
                Teleport2d,
                impulse,
                pass.clone(),
            ))
            .id();
        if hooks {
            app.world_mut().unwrap().spawn((
                Collider2d::circle(0.5),
                OneWayCollider2d::default(),
                Transform::from_xy(0., -1.),
            ));
        }
        let before = backend(&app).state.committed_tick;
        use nara_ecs::bevy_ecs::system::RunSystemOnce;
        let mut clock = App::new();
        clock.step_fixed(Duration::from_nanos(1)).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(*clock.world().resource::<FixedTime>());
        let result: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
        let error = result.unwrap_err();
        assert!(
            matches!(&error, nara_ecs::bevy_ecs::system::RunSystemError::Failed(err) if matches!(err.downcast_ref::<PhysicsError2d>(), Some(PhysicsError2d::SimulationFailed(_)))),
            "{error:?}"
        );
        world
            .run_system_once(crate::simulation::write_back_dynamic_state)
            .unwrap();
        assert!(app.world().get::<Teleport2d>(id).is_some());
        assert_eq!(backend(&app).state.committed_tick, before);
        assert!(!backend(&app).scratch.writeback_ready);
        assert_eq!(app.world().get::<OneWayPassThrough2d>(id), Some(&pass));
        assert_eq!(app.world().get::<ExternalImpulse2d>(id), Some(&impulse));
        assert!(
            app.world()
                .resource::<Messages<PhysicsAreaEvent2d>>()
                .is_empty()
        );
        assert!(
            app.world()
                .resource::<Messages<ContactEvent2d>>()
                .is_empty()
        );
        assert!(app.world().resource::<Messages<ImpactEvent2d>>().is_empty());
        // A subsequent valid step must apply the unconsumed impulse exactly once (never 2x).
        let mut valid_clock = App::new();
        valid_clock.step_fixed(Duration::from_millis(16)).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(*valid_clock.world().resource::<FixedTime>());
        let step_ok: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
        step_ok.unwrap();
        world
            .run_system_once(crate::simulation::write_back_dynamic_state)
            .unwrap();
        let vx_after_retry = app.world().get::<Velocity2d>(id).unwrap().linear.x;
        assert_eq!(
            app.world().get::<ExternalImpulse2d>(id),
            Some(&ExternalImpulse2d::default())
        );

        let mut baseline = App::new();
        baseline.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let base_id = baseline
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
                Velocity2d::default(),
                Teleport2d,
                impulse,
                pass.clone(),
            ))
            .id();
        if hooks {
            baseline.world_mut().unwrap().spawn((
                Collider2d::circle(0.5),
                OneWayCollider2d::default(),
                Transform::from_xy(0., -1.),
            ));
        }
        let base_world = baseline.world_mut().unwrap();
        base_world.insert_resource(*valid_clock.world().resource::<FixedTime>());
        let base_ok: Result<(), _> = base_world.run_system_once(crate::simulation::step_physics);
        base_ok.unwrap();
        base_world
            .run_system_once(crate::simulation::write_back_dynamic_state)
            .unwrap();
        let vx_baseline = baseline
            .world()
            .get::<Velocity2d>(base_id)
            .unwrap()
            .linear
            .x;
        assert!(
            (vx_after_retry - vx_baseline).abs() < 1e-5,
            "{vx_after_retry} vs {vx_baseline}"
        );
    }
}

#[test]
fn live_body_edits_keep_native_identity_and_only_index_active_bodies() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let dt = Duration::from_millis(16);
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::IDENTITY,
            crate::Ccd2d,
            PhysicsDisablePolicy2d::Sleep,
            OneWayCollider2d::default(),
        ))
        .id();
    app.step_fixed(dt).unwrap();
    let initial = &backend(&app).state.bodies[&body];
    assert!(initial.ccd);
    let id = initial.body_id;
    let version = initial.mass_version;
    let locks = LockedAxes2d {
        lock_translation_x: true,
        ..LockedAxes2d::ROTATION_LOCKED
    };
    app.world_mut().unwrap().entity_mut(body).insert((
        locks,
        Teleport2d,
        Transform::from_xy(4., 7.),
    ));
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.state.bodies[&body].body_id, id);
    assert_eq!(physics.state.bodies[&body].mass_version, version);
    assert_eq!(
        physics.storage.world().body_locked_axes(id),
        Some(baryx_2d::LockedAxes2d::LOCK_LIN_X | baryx_2d::LockedAxes2d::LOCK_ROT)
    );
    assert!(physics.state.dynamic_bodies.contains(&body));
    assert!(physics.state.one_way_platforms.contains(&body));
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(RigidBody2d::KinematicPosition);
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.state.bodies[&body].body_id, id);
    assert!(!physics.state.bodies[&body].ccd);
    assert_eq!(
        physics.storage.world().body_locked_axes(id),
        Some(baryx_2d::LockedAxes2d::NONE)
    );
    assert!(!physics.state.dynamic_bodies.contains(&body));
    assert!(physics.state.kinematic_bodies.contains(&body));
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(nara_ecs::Disabled);
    app.step_fixed(dt).unwrap();
    let state = &backend(&app).state;
    assert!(state.bodies[&body].parked);
    assert!(!state.kinematic_bodies.contains(&body));
    assert!(!state.one_way_platforms.contains(&body));
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<nara_ecs::Disabled>();
    app.step_fixed(dt).unwrap();
    let state = &backend(&app).state;
    assert_eq!(state.bodies[&body].body_id, id);
    assert!(state.kinematic_bodies.contains(&body));
    assert!(state.one_way_platforms.contains(&body));
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<OneWayCollider2d>()
        .insert(RigidBody2d::Dynamic);
    app.step_fixed(dt).unwrap();
    let state = &backend(&app).state;
    assert!(state.bodies[&body].ccd);
    assert!(state.dynamic_bodies.contains(&body));
    assert!(!state.kinematic_bodies.contains(&body));
    assert!(!state.one_way_platforms.contains(&body));
}

#[test]
fn motor_edits_keep_joint_identity_and_count_each_contact_veto() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let dt = Duration::from_millis(16);
    let world = app.world_mut().unwrap();
    let a = world.spawn((RigidBody2d::Static, Transform::IDENTITY)).id();
    let b = world
        .spawn((
            RigidBody2d::Dynamic,
            Transform::IDENTITY,
            Collider2d::circle(0.5),
        ))
        .id();
    let first = world.spawn(Joint2d::revolute(a, b)).id();
    let second = world.spawn(Joint2d::revolute(b, a)).id();
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    let id = physics.state.joints[&first].joint_id;
    let key = (a.min(b), a.max(b));
    assert_eq!(physics.state.disabled_contact_joint_count[&key], 2);
    for speed in [1., -2.] {
        let motor = JointMotor2d {
            target_vel: speed,
            damping: 2.,
            max_force: 10.,
            ..Default::default()
        };
        app.world_mut().unwrap().entity_mut(first).insert(motor);
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.state.joints[&first].joint_id, id);
        assert_eq!(physics.state.joints[&first].motor, Some(motor));
        assert!(
            matches!(physics.storage.world().joint_desc(id).unwrap().kind,
            BxJointKind2d::Revolute { enable_motor:true,motor_speed,.. } if motor_speed == speed)
        );
    }
    let world = app.world_mut().unwrap();
    world.entity_mut(first).remove::<JointMotor2d>();
    world.get_mut::<Joint2d>(first).unwrap().contacts_enabled = true;
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.state.joints[&first].joint_id, id);
    assert!(matches!(
        physics.storage.world().joint_desc(id).unwrap().kind,
        BxJointKind2d::Revolute {
            enable_motor: false,
            ..
        }
    ));
    assert_eq!(physics.state.disabled_contact_joint_count[&key], 1);
    assert!(physics.state.joint_disables_contacts(b, a));
    app.world_mut()
        .unwrap()
        .entity_mut(second)
        .remove::<Joint2d>();
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert!(!physics.state.joint_disables_contacts(a, b));
    assert!(physics.state.disabled_contact_joint_count.is_empty());
}

#[test]
fn writeback_includes_sleep_transition_once_and_resumes_on_wake() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let body = world
        .spawn((
            RigidBody2d::Dynamic,
            Transform::default(),
            Collider2d::Circle { radius: 0.5 },
            Velocity2d::default(),
        ))
        .id();
    let dt = Duration::from_millis(50);
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.synced_last_tick, 1);
    assert_eq!(physics.writeback_candidates_last_tick, 1);
    assert_eq!(physics.written_back_last_tick, 1);
    let id = physics.state.bodies[&body].body_id;
    for _ in 0..30 {
        app.step_fixed(dt).unwrap();
        if backend(&app).storage.world().is_body_awake(id) == Some(false) {
            break;
        }
    }
    let physics = backend(&app);
    assert_eq!(physics.storage.world().is_body_awake(id), Some(false));
    assert_eq!(physics.writeback_candidates_last_tick, 1);
    assert_eq!(physics.written_back_last_tick, 1);
    let last = physics.state.bodies[&body].pose.tick;
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.synced_last_tick, 0);
    assert_eq!(physics.writeback_candidates_last_tick, 0);
    assert_eq!(physics.written_back_last_tick, 0);
    assert_eq!(physics.state.bodies[&body].pose.tick, last);
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(Velocity2d::linear(Vec2::X));
    app.step_fixed(dt).unwrap();
    let physics = backend(&app);
    assert_eq!(physics.storage.world().is_body_awake(id), Some(true));
    assert_eq!(physics.synced_last_tick, 1);
    assert_eq!(physics.writeback_candidates_last_tick, 1);
    assert_eq!(physics.written_back_last_tick, 1);
    assert!(physics.state.bodies[&body].pose.tick > last);
}

#[test]
fn overflowing_kinematic_difference_does_not_feed_platform_carry() {
    let before = Transform2::default();
    let after = Transform2 {
        p: BxVec2::X * 10.,
        ..before
    };
    assert_eq!(
        kinematic_velocity(before, after, 0.5, 1.0),
        (Vec2::X * 20., 0.)
    );
    assert_eq!(
        kinematic_velocity(before, after, f32::MIN_POSITIVE, 1.0),
        (Vec2::ZERO, 0.)
    );
    assert_eq!(
        kinematic_velocity(
            before,
            Transform2 {
                p: BxVec2::X * 1.0e35,
                ..before
            },
            1.0e-3,
            100.0
        ),
        (Vec2::ZERO, 0.)
    );
}

#[test]
fn clock_change_defers_damping_until_the_body_wakes() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let body = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::IDENTITY,
            crate::Damping2d {
                linear: 3.,
                angular: 2.,
            },
        ))
        .id();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let entry = &backend(&app).state.bodies[&body];
    let (id, old) = (entry.body_id, entry.active_damping);
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    let b = match &mut physics.inner {
        crate::backend::WorldInner2d::Baryx(b) => b,
        #[cfg(feature = "rapier")]
        _ => unreachable!(),
    };
    b.storage.world_mut().set_body_sleeping(id, true).unwrap();
    let dt = Duration::from_millis(50);
    for _ in 0..2 {
        app.step_fixed(dt).unwrap();
        assert_eq!(backend(&app).storage.world().is_body_awake(id), Some(false));
        assert_eq!(backend(&app).state.bodies[&body].active_damping, old);
    }
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(Velocity2d::linear(Vec2::X));
    app.step_fixed(dt).unwrap();
    assert_ne!(backend(&app).state.bodies[&body].active_damping, old);
}

fn assert_rollback_snapshot_reclaimed(app: &App, body_id: BodyId) {
    let physics = backend(app);
    assert!(
        physics
            .scratch
            .rollback_snapshot
            .body_transform(body_id)
            .is_none(),
        "rollback_snapshot must not retain pinned CoW body state across ticks"
    );
    assert_eq!(physics.scratch.rollback_snapshot.tick(), 0);
    let mut probe = physics.scratch.rollback_snapshot.clone();
    assert!(
        physics
            .storage
            .world()
            .capture_snapshot_read_only(&mut probe)
            .is_ok(),
        "rollback_snapshot must be reclaimed (invalid) so Tick 2..N captures succeed"
    );
}

#[test]
fn tick_2_native_step_failure_rolls_back_to_end_of_tick_1_and_reclaims_snapshot() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    for hooks in [false, true] {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let dyn_body = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(0., 4.),
                Velocity2d::default(),
            ))
            .id();
        let kin_body = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody2d::KinematicPosition, Transform::IDENTITY))
            .id();
        if hooks {
            app.world_mut().unwrap().spawn((
                Collider2d::circle(0.5),
                OneWayCollider2d::default(),
                Transform::from_xy(0., -10.),
            ));
        }

        // Tick 1: normal step succeeds and must reclaim rollback_snapshot immediately.
        let dt_ok = Duration::from_millis(16);
        app.step_fixed(dt_ok).unwrap();
        let tick1_digest = backend(&app).state_digest().unwrap();
        let tick1_body_id = backend(&app).state.bodies[&dyn_body].body_id;
        let tick1_vel = *app.world().get::<Velocity2d>(dyn_body).unwrap();
        let tick1_pose = *app.world().get::<Transform>(dyn_body).unwrap();
        assert_eq!(backend(&app).state.committed_tick, 1);
        assert!(tick1_vel.linear.y < 0.0);
        assert_rollback_snapshot_reclaimed(&app, tick1_body_id);

        // Tick 2: mutate dynamic body (impulse + teleport + pass-through) and move kinematic
        // target so baryx-2d `drive_targets(1e-7)` overflows to NonFinite after sync_dirty_bodies.
        let impulse = ExternalImpulse2d {
            impulse: Vec2::X * 5.0,
            ..Default::default()
        };
        let pass = OneWayPassThrough2d {
            remaining_seconds: 1.0,
            ..Default::default()
        };
        {
            let world = app.world_mut().unwrap();
            world
                .entity_mut(dyn_body)
                .insert((Teleport2d, impulse, pass.clone()));
            world
                .entity_mut(kin_body)
                .insert(Transform::from_xy(1.0e32, 0.0));
        }
        let mut tiny_clock = App::new();
        tiny_clock.step_fixed(Duration::from_nanos(100)).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(*tiny_clock.world().resource::<FixedTime>());
        let result: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
        let err = result.unwrap_err();
        assert!(
            matches!(
                &err,
                nara_ecs::bevy_ecs::system::RunSystemError::Failed(e)
                    if matches!(
                        e.downcast_ref::<PhysicsError2d>(),
                        Some(PhysicsError2d::SimulationFailed(baryx_2d::PhysicsError::NonFinite))
                    )
            ),
            "hooks={hooks}: unexpected error {err:?}"
        );
        world
            .run_system_once(crate::simulation::write_back_dynamic_state)
            .unwrap();

        // Native world & wrapper state must be restored bit-for-bit to end-of-Tick-1,
        // and rollback_snapshot must be reclaimed after restore.
        assert_eq!(backend(&app).state_digest().unwrap(), tick1_digest);
        assert_eq!(backend(&app).state.committed_tick, 1);
        assert!(!backend(&app).scratch.writeback_ready);
        assert_eq!(app.world().get::<Velocity2d>(dyn_body), Some(&tick1_vel));
        assert_eq!(app.world().get::<Transform>(dyn_body), Some(&tick1_pose));
        assert!(app.world().get::<Teleport2d>(dyn_body).is_some());
        assert_eq!(
            app.world().get::<ExternalImpulse2d>(dyn_body),
            Some(&impulse)
        );
        assert_eq!(
            app.world().get::<OneWayPassThrough2d>(dyn_body),
            Some(&pass)
        );
        assert_rollback_snapshot_reclaimed(&app, tick1_body_id);

        // Tick 3: clear the overflowing kinematic move and retry with a valid step.
        // The unconsumed Tick-2 impulse must apply exactly once, matching a clean baseline.
        app.world_mut()
            .unwrap()
            .entity_mut(kin_body)
            .insert(Transform::IDENTITY);
        app.step_fixed(dt_ok).unwrap();
        assert_eq!(backend(&app).state.committed_tick, 2);
        assert_rollback_snapshot_reclaimed(&app, tick1_body_id);
        let vx_retry = app.world().get::<Velocity2d>(dyn_body).unwrap().linear.x;

        let mut baseline = App::new();
        baseline.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let base_dyn = baseline
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(0., 4.),
                Velocity2d::default(),
            ))
            .id();
        baseline
            .world_mut()
            .unwrap()
            .spawn((RigidBody2d::KinematicPosition, Transform::IDENTITY));
        if hooks {
            baseline.world_mut().unwrap().spawn((
                Collider2d::circle(0.5),
                OneWayCollider2d::default(),
                Transform::from_xy(0., -10.),
            ));
        }
        baseline.step_fixed(dt_ok).unwrap();
        baseline
            .world_mut()
            .unwrap()
            .entity_mut(base_dyn)
            .insert((Teleport2d, impulse, pass));
        baseline.step_fixed(dt_ok).unwrap();
        let vx_base = baseline
            .world()
            .get::<Velocity2d>(base_dyn)
            .unwrap()
            .linear
            .x;
        assert!(
            (vx_retry - vx_base).abs() < 1e-5,
            "hooks={hooks}: {vx_retry} vs {vx_base}"
        );
    }
}

#[test]
fn steady_state_ticks_skip_standalone_backup_clone_and_leave_no_pinned_snapshot() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0., 4.),
            Velocity2d::default(),
        ))
        .id();
    app.world_mut()
        .unwrap()
        .spawn((RigidBody2d::Static, Collider2d::rect(Vec2::new(10., 1.))));
    let dt = Duration::from_millis(16);
    for _ in 0..5 {
        app.step_fixed(dt).unwrap();
        let body_id = backend(&app).state.bodies[&body].body_id;
        assert_eq!(backend(&app).standalone_backups_captured, 0);
        assert_rollback_snapshot_reclaimed(&app, body_id);
    }
}

#[test]
fn orphaned_standalone_snapshot_is_reclaimed_on_zero_dt_and_no_backup_step() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0., 4.),
            Velocity2d::default(),
        ))
        .id();
    let dt = Duration::from_millis(16);
    app.step_fixed(dt).unwrap();
    let body_id = backend(&app).state.bodies[&body].body_id;

    // 1. Simulate a pinned backup left behind before a zero-dt early-out tick.
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let crate::backend::WorldInner2d::Baryx(bx) = &mut physics.inner else {
            panic!("expected Baryx");
        };
        bx.scratch.static_sync_backup = bx.capture_standalone_backup();
        assert!(bx.scratch.static_sync_backup.is_some());
        assert!(
            bx.scratch
                .rollback_snapshot
                .body_transform(body_id)
                .is_some()
        );
    }
    let world = app.world_mut().unwrap();
    let zero_clock = FixedTime::default();
    world.insert_resource(zero_clock);
    let res: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
    res.unwrap();
    assert!(backend(&app).scratch.static_sync_backup.is_none());
    assert_rollback_snapshot_reclaimed(&app, body_id);

    // 2. Simulate an orphaned rollback_snapshot (e.g. after a panic when static_sync_backup
    //    was already taken) before a normal steady-state tick where standalone_backup is None.
    {
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let crate::backend::WorldInner2d::Baryx(bx) = &mut physics.inner else {
            panic!("expected Baryx");
        };
        let _ = bx.capture_standalone_backup();
        assert!(bx.scratch.static_sync_backup.is_none());
        assert!(
            bx.scratch
                .rollback_snapshot
                .body_transform(body_id)
                .is_some()
        );
    }
    app.step_fixed(dt).unwrap();
    assert_rollback_snapshot_reclaimed(&app, body_id);
}
