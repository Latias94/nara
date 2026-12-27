use nara_app::FixedTime;
use nara_core::Vec3;
use nara_net::rollback::RollbackTracked;
use nara_physics2d::{TileCollision2d, TilemapColliderGrid2d, TilemapColliders2d};
use nara_scene_data::spatial::{
    ChildOf, FloatingOrigin3d, GlobalTransform, OriginExempt, RenderOrder2d, SpatialFixedSet,
    SpatialPlugin, WorldOriginOffset3d,
};

use super::*;

#[test]
fn late_input_rewinds_solver_and_ecs_across_origin_generations() {
    let run = |late: bool| {
        let mut app = App::new();
        app.add_plugins((InputPlugin, SpatialPlugin, Physics2dPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let shift = Vec2::new(4096.0, -2048.0);
        let anchor = world.spawn((identity(1), FloatingOrigin3d)).id();
        let actor = world
            .spawn((
                identity(2),
                RigidBody2d::KinematicVelocity,
                Collider2d::circle(0.5),
                Transform::from_translation((shift + Vec2::X * 8.0).extend(7.0)),
                RenderOrder2d {
                    sub_order: 3.0,
                    ..Default::default()
                },
            ))
            .id();
        let exempt = world
            .spawn((
                identity(3),
                OriginExempt,
                Collider2d::circle(0.5),
                Transform::from_xy(-4.0, 0.0),
            ))
            .id();
        app.add_systems(
            CoreStage::FixedUpdate,
            (move |time: Res<FixedTime>,
                   input: Res<FixedActionState>,
                   origin: Res<WorldOriginOffset3d>,
                   mut poses: Query<&mut Transform>| {
                let held = time.tick() == 1 && input.for_seat(REMOTE).pressed("hold origin");
                if origin.generation == 0 && !held {
                    poses.get_mut(anchor).unwrap().set_xy(shift);
                }
            })
            .in_set(SpatialFixedSet::TransformWriters),
        )
        .unwrap();
        let mut session = short_session(app);
        let correction = correction("hold origin");
        if !late {
            session.confirm(REMOTE, 1, correction.clone()).unwrap();
        }
        session.step().unwrap();
        let generation = |session: &crate::scenario::Scenario| {
            session
                .app()
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation
        };
        assert_eq!(generation(&session), u64::from(late));
        if late {
            assert_eq!(session.confirm(REMOTE, 1, correction).unwrap(), Some(1));
        }
        assert_eq!(generation(&session), 0);
        assert_eq!(
            session.app().world().get::<Transform>(actor).unwrap().xy(),
            shift + Vec2::X * 8.0
        );
        session.step().unwrap();
        let world = session.app().world();
        assert_eq!(generation(&session), 1);
        assert_eq!(
            world.get::<Transform>(actor).unwrap().translation,
            Vec3::new(8.0, 0.0, 7.0)
        );
        assert_eq!(world.get::<RenderOrder2d>(actor).unwrap().sub_order, 3.0);
        let physics = world.resource::<PhysicsWorld2d>();
        let query = |center| {
            physics
                .overlap_circle(center, 0.05, Default::default())
                .unwrap()
        };
        assert_eq!(query(Vec2::X * 8.0), [actor]);
        assert_eq!(query(Vec2::NEG_X * 4.0), [exempt]);
        assert!(query(shift + Vec2::X * 8.0).is_empty());
        session.sim.runner().canonical_digest().unwrap()
    };
    assert_eq!(run(false), run(true));
}

#[test]
fn cancelling_a_collider_swap_preserves_existing_2d_spatial_components() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let new_pose = Transform::from_xy(6.0, 3.0);
    let spatial = world
        .spawn((
            identity(1),
            RollbackTracked,
            new_pose,
            GlobalTransform::from_transform(new_pose),
        ))
        .id();
    let solid = world
        .spawn((
            identity(2),
            Transform::from_xy(-6.0, 3.0),
            Collider2d::circle(0.5),
        ))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if !world
                .resource::<FixedActionState>()
                .for_seat(REMOTE)
                .pressed("keep")
            {
                world.entity_mut(spatial).insert(Collider2d::circle(0.25));
                world.entity_mut(solid).remove::<Collider2d>();
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut session = short_session(app);
    session.step().unwrap();
    assert!(session.app().world().get::<Collider2d>(spatial).is_some());
    assert!(session.app().world().get::<Collider2d>(solid).is_none());
    assert_eq!(
        session.confirm(REMOTE, 1, correction("keep")).unwrap(),
        Some(1)
    );
    let world = session.app().world();
    assert!(world.get::<Collider2d>(spatial).is_none());
    assert_eq!(
        world.get::<Collider2d>(solid),
        Some(&Collider2d::circle(0.5))
    );
    assert_eq!(world.get::<Transform>(spatial), Some(&new_pose));
    assert_eq!(
        world.get::<GlobalTransform>(spatial),
        Some(&GlobalTransform::from_transform(new_pose))
    );
    assert!(world.get::<GlobalTransform>(solid).is_some());
}

fn grid(column: i32) -> TilemapColliderGrid2d {
    TilemapColliderGrid2d::new(Vec2::ONE, [(column, 0, TileCollision2d::SOLID)])
}

#[test]
fn tilemap_child_compound_digest_tracks_pending_and_committed_parts() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let map = app.world_mut().unwrap().spawn((identity(1), grid(0))).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let child = runner
        .app()
        .world()
        .get::<TilemapColliders2d>(map)
        .unwrap()
        .entities()[0];
    let edit = |runner: &mut RollbackWorldRunner, pose, shape| {
        let compound = CompoundCollider2d::from_parts([CompoundPart2d { pose, shape }]).unwrap();
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(child)
            .insert(compound);
    };
    let pose = PhysicsPose2d::new(Vec2::X, 0.25);
    let capsule = Collider2d::capsule_x(0.5, 0.25);
    edit(&mut runner, pose, capsule.clone());
    let pending = runner.canonical_digest().unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let committed = runner.canonical_digest().unwrap();
    for (other_pose, other_shape) in [
        (PhysicsPose2d::new(Vec2::Y, 0.25), capsule.clone()),
        (PhysicsPose2d::new(Vec2::X, 0.5), capsule.clone()),
        (pose, Collider2d::capsule_y(0.5, 0.25)),
        (pose, Collider2d::capsule_x(0.5, 0.5)),
    ] {
        runner.restore_checkpoint(&checkpoint).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), pending);
        edit(&mut runner, other_pose, other_shape);
        assert_ne!(runner.canonical_digest().unwrap(), pending);
        runner.step(STEP, RecordedActions::default()).unwrap();
        // Equalize pending inputs so only committed geometry can distinguish these runs.
        edit(&mut runner, pose, capsule.clone());
        assert_ne!(runner.canonical_digest().unwrap(), committed);
    }
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), pending);
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), committed);
}

#[test]
fn local_tilemap_grid_and_generated_cache_are_rejected() {
    use nara_net::{NetError, rollback::RollbackLocal};

    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let map = app
        .world_mut()
        .unwrap()
        .spawn((RollbackLocal, grid(0)))
        .id();
    let mut runner = RollbackWorldRunner::new_with(app, |runner| {
        assert!(matches!(runner.capture_checkpoint(), Err(NetError::InvalidConfig(message)) if message.contains("tilemap")));
        runner.app_mut().world_mut()?.entity_mut(map).remove::<RollbackLocal>();
        Ok(())
    }).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let world = runner.app_mut().world_mut().unwrap();
    assert!(world.get::<TilemapColliders2d>(map).is_some());
    world
        .entity_mut(map)
        .remove::<TilemapColliderGrid2d>()
        .insert(RollbackLocal);
    assert!(
        matches!(runner.capture_checkpoint(), Err(NetError::InvalidConfig(message)) if message.contains("tilemap"))
    );
}

fn map_child(session: &crate::scenario::Scenario, map: Entity, column: i32) -> Entity {
    let world = session.app().world();
    let children = world.get::<TilemapColliders2d>(map).unwrap().entities();
    assert_eq!(children.len(), 1);
    let child = children[0];
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), map);
    assert!(world.get::<CompoundCollider2d>(child).is_some());
    let physics = world.resource::<PhysicsWorld2d>();
    assert_eq!(physics.compound_colliders().count(), 1);
    let hit = physics
        .cast_ray(
            Vec2::new(column as f32 + 0.5, 2.0),
            Vec2::NEG_Y,
            2.0,
            Default::default(),
        )
        .unwrap();
    assert_eq!(hit.unwrap().entity, child);
    child
}

#[test]
fn replay_rehydrates_tick_zero_tiles_and_recovers_retained_children_after_edits() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let map = app.world_mut().unwrap().spawn((identity(1), grid(0))).id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 2
                && !world
                    .resource::<FixedActionState>()
                    .for_seat(REMOTE)
                    .pressed("keep")
            {
                world.entity_mut(map).insert(grid(33));
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut session = short_session(app);
    assert!(
        session
            .app()
            .world()
            .get::<TilemapColliders2d>(map)
            .is_none()
    );
    session.send_local(RecordedActions::default()).unwrap();
    let before_correction = session.step().unwrap();
    map_child(&session, map, 0);
    assert_eq!(
        session.confirm(REMOTE, 1, correction("rewind")).unwrap(),
        Some(1)
    );
    let original = map_child(&session, map, 0);
    assert_ne!(before_correction, session.settled(1).unwrap());

    session.step().unwrap();
    let edited = map_child(&session, map, 33);
    assert_ne!(edited, original);
    assert!(session.app().world().get_entity(original).is_ok());
    assert!(
        session
            .app()
            .world()
            .get::<CompoundCollider2d>(original)
            .is_none()
    );
    assert_eq!(
        session.confirm(REMOTE, 2, correction("keep")).unwrap(),
        Some(2)
    );
    assert_eq!(map_child(&session, map, 0), original);
    session.step().unwrap();
    assert!(session.app().world().get_entity(edited).is_err());
    assert_eq!(map_child(&session, map, 0), original);
}

#[test]
fn generated_tilemap_colliders_keep_the_map_pose_in_scope_until_retired() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let pose = Transform::from_xy(2.0, 3.0);
    let map = app.world_mut().unwrap().spawn((pose, grid(0))).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let world = runner.app_mut().world_mut().unwrap();
    world.entity_mut(map).remove::<TilemapColliderGrid2d>();
    let child = world.get::<TilemapColliders2d>(map).unwrap().entities()[0];
    let checkpoint = runner.capture_checkpoint().unwrap();
    let digest = runner.canonical_digest().unwrap();

    let world = runner.app_mut().world_mut().unwrap();
    world.get_mut::<Transform>(map).unwrap().translation.x = 30.0;
    assert_ne!(runner.canonical_digest().unwrap(), digest);
    runner.step(STEP, RecordedActions::default()).unwrap();
    let world = runner.app().world();
    assert!(world.get::<TilemapColliders2d>(map).is_none());

    runner.restore_checkpoint(&checkpoint).unwrap();
    let world = runner.app().world();
    assert_eq!(world.get::<Transform>(map), Some(&pose));
    assert_eq!(
        world.get::<TilemapColliders2d>(map).unwrap().entities(),
        &[child]
    );
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), map);
    assert_eq!(runner.canonical_digest().unwrap(), digest);
}

#[test]
fn simultaneous_2d_retirement_orders_area_exits_and_stopped_contacts_by_uuid() {
    for order in [[1, 4], [4, 1]] {
        let mut app = App::new();
        app.add_plugins(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let floor = world
            .spawn((
                identity(3),
                Transform::from_xy(0.0, -0.25),
                Collider2d::rect(Vec2::new(12.0, 0.5)),
            ))
            .id();
        let area = world
            .spawn((
                identity(9),
                Collider2d::rect(Vec2::splat(16.0)),
                Sensor2d,
                PhysicsArea2d::default(),
            ))
            .id();
        let mut actors = [Entity::PLACEHOLDER; 2];
        for id in order {
            let slot = usize::from(id == 4);
            actors[slot] = world
                .spawn((
                    identity(id),
                    RigidBody2d::Dynamic,
                    Collider2d::circle(0.5),
                    Transform::from_xy(if slot == 0 { -2.0 } else { 2.0 }, 0.45),
                ))
                .id();
        }
        app.step_fixed_simulation(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<FixedEventLog<PhysicsAreaEvent2d>>()
                .at(1)
                .len(),
            2
        );
        let [first, last] = actors;
        for body in actors {
            assert!(app.world_mut().unwrap().despawn(body));
        }
        app.step_fixed_simulation(STEP).unwrap();
        let world = app.world();
        assert_eq!(
            world.resource::<FixedEventLog<PhysicsAreaEvent2d>>().at(2),
            [
                PhysicsAreaEvent2d::Exited { area, body: first },
                PhysicsAreaEvent2d::Exited { area, body: last },
            ]
        );
        assert_eq!(
            world.resource::<FixedEventLog<CollisionEvent2d>>().at(2),
            [
                CollisionEvent2d::Stopped { a: first, b: floor },
                CollisionEvent2d::Stopped { a: floor, b: last },
            ]
        );
    }
}

#[test]
fn an_uninstalled_physics_dimension_contributes_no_digest_bytes() {
    use nara_net::rollback::{CanonicalDigest, RollbackRng};

    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let runner = RollbackWorldRunner::new(app).unwrap();
    let physics = runner.app().world().resource::<PhysicsWorld2d>();
    let mut expected = CanonicalDigest::new("nara.net.rollback.v1");
    expected.push_u64(0);
    for duration in [Duration::ZERO, Duration::ZERO, FixedTime::DEFAULT_TIMESTEP] {
        expected.push_u64(duration.as_secs());
        expected.push_u32(duration.subsec_nanos());
    }
    for word in RollbackRng::default().0.state() {
        expected.push_u64(word);
    }
    expected.push_u64(0); // spawn counter
    expected.push_u64(0); // network bindings
    expected.push_bytes(&postcard::to_stdvec(&RecordedActions::default()).unwrap());
    let mut participant = CanonicalDigest::new("physics-2d");
    participant.push_vec2(physics.gravity()).unwrap();
    expected.push_str("physics-2d");
    expected.push_bytes(&participant.finish());
    expected.push_u64(0);
    let world = runner.app().world();
    expected.push_str("physics-interpolation");
    expected.push_u8(
        world
            .resource::<nara_physics::PhysicsInterpolationSettings>()
            .default_mode as u8,
    );
    expected.push_str("physics-2d");
    expected.push_bool(true);
    expected
        .push_f32(world.resource::<Physics2dConfig>().pixels_per_meter())
        .unwrap();

    expected.push_f32(physics.pixels_per_meter()).unwrap();
    let mut solver = nara_app::FixedBytes::new(&|_| None);
    physics.encode_solver_state(&[], &mut solver);
    expected.push_bytes(&solver.finish());
    expected.push_u64(0);
    expected.push_u64(0);
    let mut fixed = nara_app::FixedBytes::new(&|_| None);
    runner.app().encode_fixed_checkpoints(&[], &mut fixed);
    let fixed = fixed.finish();
    if !fixed.is_empty() {
        expected.push_str("fixed-plugins");
        expected.push_bytes(&fixed);
    }
    let mut events = runner
        .app()
        .rollback_message_types()
        .map(|(_, name)| name)
        .collect::<Vec<_>>();
    events.sort_unstable();
    assert_eq!(events.len(), 6);
    expected.push_u64(events.len() as u64);
    for name in events {
        let mut d = CanonicalDigest::new("nara.net.rollback.registration.v1");
        let mut empty = nara_app::FixedBytes::new(&|_| None);
        empty.len_prefix(0);
        d.push_u64(0);
        d.push_bytes(&empty.finish());
        expected.push_str("physics-event");
        expected.push_str(name);
        expected.push_bytes(&d.finish());
    }
    assert_eq!(runner.canonical_digest().unwrap(), expected.finish());
}
