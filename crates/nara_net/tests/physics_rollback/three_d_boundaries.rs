use nara_net::rollback::RollbackTracked;
use nara_physics3d::AuthoredCollider;
use nara_scene_data::{
    SpatialDiscontinuity,
    components::{Collider3dSource, ModelScene3dSource},
    spatial::{ChildOf, GlobalTransform3d},
};

use super::*;

fn install_convex_model(app: &mut App) -> ModelScene3dSource {
    use nara_asset::{
        AssetAppExt, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        convex_hull::{
            ConvexHull3d, ConvexHullSetAsset, convex_collision_kind, convex_collision_product,
        },
        load_asset_product_sync,
        model::{MeshAsset, MeshAttributes, ModelAsset, ModelNode, ModelPrimitive},
        source::{MemoryAssetSource, asset_product_path},
    };
    use nara_core::{Affine3A, AssetId};

    let source: AssetId = "56b73c8c-c4d9-4cc6-a908-ea86c1306626".parse().unwrap();
    let model_ref = AssetProductRef::primary(source);
    let mesh_ref = AssetProductRef::named(source, "tetrahedron").unwrap();
    let hull_ref = convex_collision_product(mesh_ref);
    let vertices = vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
    let indices = vec![0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3];
    let mesh =
        MeshAsset::new(vertices.clone(), indices.clone(), MeshAttributes::default()).unwrap();
    let hulls =
        ConvexHullSetAsset::new(vec![ConvexHull3d::new(vertices, indices).unwrap()]).unwrap();
    let model = ModelAsset::new(vec![ModelNode {
        id: identity(1).0,
        name: "Tetrahedron".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: mesh_ref,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap();
    let mut files = MemoryAssetSource::new();
    let products = [
        (
            model_ref,
            NpakEntryKind::Model,
            model.encode_cooked().unwrap(),
        ),
        (mesh_ref, NpakEntryKind::Mesh, mesh.encode_cooked().unwrap()),
        (hull_ref, convex_collision_kind(), hulls.encode_cooked()),
    ]
    .map(|(reference, kind, bytes)| {
        files.insert(&asset_product_path(reference), bytes).unwrap();
        (reference, kind)
    });
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        products,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    load_asset_product_sync::<ConvexHullSetAsset>(world, hull_ref).unwrap();
    ModelScene3dSource {
        model: model_ref,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "convex_hull_set".into(),
    }
}

#[test]
fn late_input_rehydrates_model_convex_hulls_from_tick_zero() {
    let run = |late: bool| {
        let mut app = App::new();
        app.add_plugins((nara_asset::AssetPlugin, InputPlugin, Physics3dPlugin))
            .unwrap();
        let source = install_convex_model(&mut app);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((source.clone(), Transform3d::from_xyz(3.0, 0.0, 0.0)))
            .id();
        app.add_systems(
            CoreStage::FixedUpdate,
            (move |world: &mut World| {
                world.get_mut::<Transform3d>(entity).unwrap().translation.x += 1.0;
            })
            .in_set(FixedSimSet::GameplayIntent),
        )
        .unwrap();
        let mut session = short_session(app);
        assert_eq!(session.current_tick(), NetTick(0));
        assert!(
            session
                .app()
                .world()
                .get::<AuthoredCollider>(entity)
                .is_none()
        );
        assert!(
            session
                .app()
                .world()
                .get::<CompoundCollider3d>(entity)
                .is_none()
        );
        session
            .submit_local_input(LOCAL, RecordedActions::default())
            .unwrap();
        if !late {
            session
                .submit_input(REMOTE, NetTick(1), correction("model"))
                .unwrap();
        }
        session.advance().unwrap();
        assert!(
            session
                .app()
                .world()
                .get::<AuthoredCollider>(entity)
                .is_some()
        );
        assert!(
            session
                .app()
                .world()
                .get::<CompoundCollider3d>(entity)
                .is_some()
        );
        if late {
            session
                .app_mut()
                .world_mut()
                .unwrap()
                .entity_mut(entity)
                .remove::<ModelScene3dSource>();
            assert_eq!(
                session
                    .submit_input(REMOTE, NetTick(1), correction("model"))
                    .unwrap(),
                Some(NetTick(1))
            );
        }
        let world = session.app().world();
        assert_eq!(world.get::<ModelScene3dSource>(entity), Some(&source));
        assert_eq!(
            world.get::<Transform3d>(entity),
            Some(&Transform3d::from_xyz(4.0, 0.0, 0.0))
        );
        assert!(world.get::<AuthoredCollider>(entity).is_some());
        assert!(world.get::<CompoundCollider3d>(entity).is_some());
        assert_eq!(
            world.resource::<PhysicsWorld3d>().committed_bodies().len(),
            1
        );
        session
            .digest_record(NetTick(1))
            .unwrap()
            .confirmed
            .unwrap()
    };
    assert_eq!(run(false), run(true));
}

#[test]
fn cancelling_a_collider_swap_preserves_existing_3d_spatial_components() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let new_pose = Transform3d::from_xyz(6.0, 3.0, 1.0);
    let spatial = world
        .spawn((
            identity(1),
            RollbackTracked,
            new_pose,
            GlobalTransform3d::from_transform(new_pose),
        ))
        .id();
    let solid = world
        .spawn((
            identity(2),
            Transform3d::from_xyz(-6.0, 3.0, 1.0),
            Collider3d::Sphere { radius: 0.5 },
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
                world
                    .entity_mut(spatial)
                    .insert(Collider3d::Sphere { radius: 0.25 });
                world.entity_mut(solid).remove::<Collider3d>();
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut session = short_session(app);
    session.advance().unwrap();
    assert!(session.app().world().get::<Collider3d>(spatial).is_some());
    assert!(session.app().world().get::<Collider3d>(solid).is_none());
    assert_eq!(
        session
            .submit_input(REMOTE, NetTick(1), correction("keep"))
            .unwrap(),
        Some(NetTick(1))
    );
    let world = session.app().world();
    assert!(world.get::<Collider3d>(spatial).is_none());
    assert_eq!(
        world.get::<Collider3d>(solid),
        Some(&Collider3d::Sphere { radius: 0.5 })
    );
    assert_eq!(world.get::<Transform3d>(spatial), Some(&new_pose));
    assert_eq!(
        world.get::<GlobalTransform3d>(spatial),
        Some(&GlobalTransform3d::from_transform(new_pose))
    );
    assert!(world.get::<GlobalTransform3d>(solid).is_some());
}

#[test]
fn authored_3d_hydration_replays_from_tick_zero_and_respects_gameplay_removal() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            identity(1),
            Collider3dSource::default(),
            Transform3d::IDENTITY,
        ))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let initial = runner.capture_checkpoint().unwrap();
    let assert_hydrated = |world: &World| {
        assert_eq!(world.get::<Collider3d>(body), Some(&cuboid(0.5, 0.5, 0.5)));
        assert!(world.get::<AuthoredCollider>(body).is_some());
        assert_eq!(
            world.resource::<PhysicsWorld3d>().committed_bodies().len(),
            1
        );
    };
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_hydrated(runner.app().world());
    let hydrated = runner.capture_checkpoint().unwrap();
    let initial_hydration = runner.canonical_digest().unwrap();
    runner.restore_checkpoint(&initial).unwrap();
    assert!(runner.app().world().get::<Collider3d>(body).is_none());
    assert!(runner.app().world().get::<AuthoredCollider>(body).is_none());
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_hydrated(runner.app().world());
    assert_eq!(runner.canonical_digest().unwrap(), initial_hydration);

    // Explicit gameplay removal of a hydrated collider (e.g. collecting a pickup) stays removed
    // until source changes or rollback restores a pre-removal checkpoint.
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<Collider3d>();
    assert!(runner.app().world().get::<AuthoredCollider>(body).is_some());
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert!(runner.app().world().get::<Collider3d>(body).is_none());
    runner.restore_checkpoint(&hydrated).unwrap();
    assert_hydrated(runner.app().world());
}

#[test]
fn replay_restores_3d_teleport_generation_and_removes_cancelled_discontinuities() {
    for baseline in [None, Some(SpatialDiscontinuity::default())] {
        let mut app = App::new();
        app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let body = world
            .spawn((
                identity(1),
                Collider3d::Sphere { radius: 0.5 },
                RigidBody3d::Dynamic,
            ))
            .id();
        if let Some(mut baseline) = baseline {
            baseline.bump();
            world.entity_mut(body).insert(baseline);
        }
        app.add_systems(
            CoreStage::FixedUpdate,
            (move |world: &mut World| {
                if world
                    .resource::<FixedActionState>()
                    .for_seat(REMOTE)
                    .pressed("teleport")
                {
                    world
                        .entity_mut(body)
                        .insert((Transform3d::from_xyz(2.0, 7.0, 1.0), Teleport3d));
                }
            })
            .in_set(FixedSimSet::GameplayIntent),
        )
        .unwrap();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner.step(STEP, RecordedActions::default()).unwrap();
        let generation = |runner: &RollbackWorldRunner| {
            runner
                .app()
                .world()
                .get::<SpatialDiscontinuity>(body)
                .map(SpatialDiscontinuity::generation)
        };
        let baseline = generation(&runner);
        let checkpoint = runner.capture_checkpoint().unwrap();
        let mut teleported = None;
        for _ in 0..2 {
            runner.step(STEP, correction("teleport")).unwrap();
            assert_eq!(generation(&runner), Some(baseline.unwrap_or(0) + 1));
            assert!(runner.app().world().get::<Teleport3d>(body).is_none());
            let digest = runner.canonical_digest().unwrap();
            if let Some(expected) = teleported.replace(digest) {
                assert_eq!(digest, expected);
            }
            runner.restore_checkpoint(&checkpoint).unwrap();
            assert_eq!(generation(&runner), baseline);
        }
        runner.step(STEP, RecordedActions::default()).unwrap();
        assert_eq!(generation(&runner), baseline);
        assert_ne!(Some(runner.canonical_digest().unwrap()), teleported);
    }
}

#[test]
fn simultaneous_3d_retirement_orders_area_exits_and_stopped_contacts_by_uuid() {
    for order in [[1, 4], [4, 1]] {
        let mut app = App::new();
        app.add_plugins(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let floor = world
            .spawn((
                identity(3),
                Transform3d::from_xyz(0.0, -0.25, 0.0),
                cuboid(6.0, 0.25, 6.0),
            ))
            .id();
        let area = world
            .spawn((
                identity(9),
                cuboid(8.0, 8.0, 8.0),
                Sensor3d,
                PhysicsArea3d::default(),
            ))
            .id();
        let mut actors = [Entity::PLACEHOLDER; 2];
        for id in order {
            let slot = usize::from(id == 4);
            actors[slot] = world
                .spawn((
                    identity(id),
                    RigidBody3d::Dynamic,
                    cuboid(0.5, 0.5, 0.5),
                    Transform3d::from_xyz(if slot == 0 { -2.0 } else { 2.0 }, 0.45, 0.0),
                ))
                .id();
        }
        app.step_fixed_simulation(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<FixedEventLog<PhysicsAreaEvent3d>>()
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
            world.resource::<FixedEventLog<PhysicsAreaEvent3d>>().at(2),
            [
                PhysicsAreaEvent3d::Exited { area, body: first },
                PhysicsAreaEvent3d::Exited { area, body: last },
            ]
        );
        assert_eq!(
            world.resource::<FixedEventLog<CollisionEvent3d>>().at(2),
            [
                CollisionEvent3d::Stopped { a: first, b: floor },
                CollisionEvent3d::Stopped { a: floor, b: last },
            ]
        );
    }
}

fn vehicle(reverse: bool) -> (RollbackWorldRunner, [Entity; 4]) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        identity(1),
        Transform3d::from_xyz(0.0, -0.5, 0.0),
        cuboid(100.0, 0.5, 100.0),
    ));
    let chassis = world
        .spawn((
            identity(2),
            RaycastVehicle3d {
                anti_roll_stiffness: 9_000.0,
                ..Default::default()
            },
            cuboid(0.9, 0.2, 1.5),
            Transform3d::from_xyz(0.0, 0.73, 0.0),
            MassProperties3d::mass(1_200.0),
            Velocity3d::default(),
            VehicleInput3d::default(),
            ExternalImpulse3d::default(),
        ))
        .id();
    let mut wheels = [Entity::PLACEHOLDER; 4];
    let mut order = [0, 1, 2, 3];
    if reverse {
        order.reverse();
    }
    for index in order {
        let (x, z) = [(-0.71, -1.29), (0.75, -1.25), (-0.74, 1.23), (0.77, 1.27)][index];
        wheels[index] = world
            .spawn((
                identity(index as u8 + 3),
                ChildOf(chassis),
                VehicleWheel3d {
                    mount: Vec3::new(x, 0.0, z),
                    axle: u16::from(z > 0.0),
                    steerable: z < 0.0,
                    drive_force: if z > 0.0 { 2_600.0 } else { 0.0 },
                    ..Default::default()
                },
            ))
            .id();
    }
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |input: Res<FixedActionState>,
               mut chassis_rows: Query<(&mut VehicleInput3d, &mut ExternalImpulse3d)>| {
            let (mut controls, mut impulse) = chassis_rows.get_mut(chassis).unwrap();
            controls.throttle = u8::from(input.for_seat(REMOTE).pressed("drive")) as f32;
            controls.steering = if input.for_seat(LOCAL).pressed("drive") {
                0.33
            } else {
                0.0
            };
            if input.for_seat(REMOTE).just_pressed("shove") {
                impulse.impulse = Vec3::new(15.0, -10.0, 4.0);
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    (RollbackWorldRunner::new(app).unwrap(), wheels)
}

#[test]
fn vehicle_suspension_and_forces_match_during_rollback_with_reversed_wheel_ids() {
    let (lockstep, expected_wheels) = vehicle(false);
    let (delayed, delayed_wheels) = vehicle(true);
    let wheel = |world: &World, entity| *world.get::<VehicleWheelState3d>(entity).unwrap();
    let (lockstep, delayed) = compare_timeline(lockstep, delayed, |tick, world| {
        if tick == 1 {
            assert!(
                expected_wheels
                    .into_iter()
                    .all(|entity| wheel(world, entity).normal_load > 0.0)
            );
        }
    });
    let bits = |state: VehicleWheelState3d| {
        [
            state.suspension_length,
            state.normal_load,
            state.steering_angle,
            state.spin_angle,
            state.angular_speed,
        ]
        .map(f32::to_bits)
    };
    assert_eq!(
        expected_wheels.map(|entity| bits(wheel(lockstep.app().world(), entity))),
        delayed_wheels.map(|entity| bits(wheel(delayed.app().world(), entity)))
    );
}
