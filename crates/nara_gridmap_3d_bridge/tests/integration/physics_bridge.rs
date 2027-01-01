use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_core::{Quat, Vec3};
use nara_ecs::{ChildOf, Disabled, Entity, IntoScheduleConfigs, World};
use nara_gridmap_3d::{GridBlockShape::*, GridCellCoord as P, GridChunkCoord as C, *};
use nara_gridmap_3d_bridge::{GridMap3dPlugins, physics::*};
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, CharacterMotor3d, CharacterState3d, Collider3d,
    CompoundCollider3d, Physics3dPlugin, Physics3dSet, PhysicsPose3d, PhysicsQueryFilter3d,
    PhysicsWorld3d, RigidBody3d, Velocity3d,
};
use nara_scene::spatial::Transform;

const STEP: std::time::Duration = FixedTime::DEFAULT_TIMESTEP;
fn value(id: u16) -> GridCellValue {
    GridCellValue::new(PaletteId::new(id).unwrap())
}
fn grid(size: Vec3, shapes: &[GridBlockShape]) -> GridMap3d {
    let mut map = GridMap3d::new(size, GridTopology::Cube, GridCellPalette::new()).unwrap();
    for (i, &shape) in shapes.iter().enumerate() {
        map.insert_palette_entry(GridPaletteEntry::new(
            value(i as u16 + 1).palette_id,
            "block",
            shape,
        ))
        .unwrap();
    }
    map
}
fn setup(map: GridMap3d) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    let owner = app.world_mut().unwrap().spawn(map).id();
    (app, owner)
}
fn step(app: &mut App) {
    app.step_fixed(STEP).unwrap();
    let err = &app.world().resource::<GridColliderDiagnostics3d>().rejected;
    assert!(err.is_none(), "{err:?}");
}
fn key(x: i32) -> GridColliderPartitionKey {
    GridColliderPartitionKey {
        chunk: C::new(x, 0, 0),
        class: GridColliderClass::ConvexCompound,
        ordinal: 0,
    }
}
fn slot(app: &App, owner: Entity, x: i32) -> Entity {
    app.world()
        .get::<GridMapColliders3d>(owner)
        .unwrap()
        .entity(key(x))
        .unwrap()
}
fn physics(app: &App) -> &PhysicsWorld3d {
    app.world().resource::<PhysicsWorld3d>()
}

#[test]
fn edits_after_the_sweep_reach_the_body_step_and_next_motor_tick() {
    let (mut app, owner) = setup(grid(Vec3::ONE, &[Solid]));
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            CharacterMotor3d::default(),
            Collider3d::sphere(0.5),
            Transform::from_xyz(0.5, 1.51, 0.5),
        ))
        .id();
    let support = |app: &App| {
        app.world()
            .get::<CharacterState3d>(actor)
            .unwrap()
            .movement
            .unwrap()
            .unwrap()
            .ground_entity
    };
    let query = |app: &App| {
        physics(app)
            .cast_ray(
                Vec3::new(0.5, 1., 0.5) - Vec3::Y * 0.01,
                Vec3::NEG_Y,
                1.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap()
            .map(|hit| hit.entity)
    };
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 2 {
                let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
                GridMap3dPatch::new()
                    .set_cell(&map, P::default(), value(1))
                    .unwrap()
                    .apply(&mut map)
                    .unwrap();
            }
        })
        .after(Physics3dSet::DriveCharacters)
        .in_set(FixedSimSet::CharacterMotor),
    )
    .unwrap();
    step(&mut app);
    assert_eq!(query(&app), None);
    step(&mut app);
    let child = slot(&app, owner, 0);
    assert_eq!(support(&app), None);
    assert_eq!(query(&app), Some(child));
    step(&mut app);
    assert_eq!(support(&app), Some(child));
}

fn floor(split: bool, raised: bool) -> App {
    let mut map = grid(Vec3::ONE, &[Solid, Slab { height: 0.25 }]);
    if split {
        let mut patch = GridMap3dPatch::new();
        patch
            .fill_box(&map, P::default(), P::new(31, 0, 15), value(1))
            .unwrap();
        patch
            .fill_box(&map, P::new(0, 1, 0), P::new(31, 2, 0), value(1))
            .unwrap();
        if raised {
            patch
                .fill_box(&map, P::new(16, 1, 6), P::new(16, 1, 9), value(2))
                .unwrap();
        }
        patch.apply(&mut map).unwrap();
    }
    let (mut app, owner) = setup(map);
    if !split {
        app.world_mut().unwrap().spawn((
            Collider3d::cuboid(Vec3::new(32., 1., 16.)),
            Transform::from_xyz(16., 0.5, 8.),
        ));
    }
    step(&mut app);
    if split {
        for x in 0..2 {
            let id = slot(&app, owner, x);
            assert_eq!(app.world().get::<ChildOf>(id).unwrap().parent(), owner);
            assert!(
                app.world()
                    .get::<CompoundCollider3d>(id)
                    .unwrap()
                    .parts()
                    .len()
                    >= 2
            );
            assert!(physics(&app).body_pose(id).is_some());
        }
    }
    app
}

#[test]
fn multipart_capsule_sweep_without_autostep_matches_seamless_floor() {
    let controller = CharacterController3d::new(
        &Collider3d::capsule_y(0.5, 0.5),
        CharacterConfig3d {
            autostep: None,
            ..Default::default()
        },
    )
    .unwrap();
    let sweep = |split, height, vertical| {
        let app = floor(split, false);
        let mut p = Vec3::new(14., height, 8.);
        (0..40)
            .map(|_| {
                let m = physics(&app)
                    .move_character(
                        &controller,
                        PhysicsPose3d::new(p, Quat::IDENTITY),
                        Vec3::new(0.1, vertical, 0.),
                        STEP,
                        PhysicsQueryFilter3d::default(),
                    )
                    .unwrap();
                assert!(m.grounded && m.wall_normal.is_none(), "{p:?} {m:?}");
                assert!(m.ground_normal.unwrap().distance(Vec3::Y) < 0.001);
                p += m.translation;
                (p, m.translation / STEP.as_secs_f32())
            })
            .collect::<Vec<_>>()
    };
    let reference = sweep(false, 2.011, 0.);
    assert!(reference.last().unwrap().0.x > 17.9);
    compare(sweep(true, 2.011, 0.), reference);
    // Also exercise the descending sweep from the original slab experiment.
    for ((p, _), (q, _)) in sweep(true, 2.02, -0.04)
        .into_iter()
        .zip(sweep(false, 2.02, -0.04))
    {
        assert!(p.distance(q) < 0.001, "{p:?} vs {q:?}");
    }
}
fn compare(actual: Vec<(Vec3, Vec3)>, reference: Vec<(Vec3, Vec3)>) {
    assert_eq!(actual.len(), reference.len());
    for ((p, v), (q, w)) in actual.into_iter().zip(reference) {
        assert!(p.distance(q) < 0.001, "{p:?} vs {q:?}");
        assert!(v.distance(w) < 0.001, "{p:?} {v:?} vs {w:?}");
    }
}
fn roll(split: bool, raised: bool) -> Vec<(Vec3, Vec3)> {
    let mut app = floor(split, raised);
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(14., 1.5, 8.),
            Velocity3d {
                linear: Vec3::X * 4.,
                angular: Vec3::NEG_Z * 8.,
            },
        ))
        .id();
    (0..60)
        .map(|_| {
            step(&mut app);
            (
                physics(&app).body_pose(ball).unwrap().translation,
                app.world().get::<Velocity3d>(ball).unwrap().linear,
            )
        })
        .collect()
}
#[test]
fn multipart_rolling_ball_matches_seamless_floor() {
    let reference = roll(false, false);
    assert!(reference.last().unwrap().0.x > 17.5);
    compare(roll(true, false), reference);
}
#[test]
fn multipart_raised_wall_keeps_its_edge_impulse() {
    assert!(roll(true, true).iter().any(|(p, v)| p.x < 16. && v.x < 3.));
}

#[test]
fn mixed_products_admit_tiny_treads_and_leave_the_diagonal_notch_open() {
    let shapes = [
        Solid,
        Slab { height: 0.25 },
        Slope,
        Stairs { steps: 4 },
        Stairs { steps: 255 },
        CornerOuter,
        CornerInner,
        BridgeDeck { thickness: 0.1 },
    ];
    let mut map = grid(Vec3::splat(0.5), &shapes);
    let mut patch = GridMap3dPatch::new();
    for i in 0..shapes.len() {
        patch
            .set_cell(&map, P::new(i as i32, 0, 0), value(i as u16 + 1))
            .unwrap();
    }
    patch.apply(&mut map).unwrap();
    let products = synthesize_chunk_collision(&map.snapshot(C::default()).unwrap()).unwrap();
    assert_eq!(products.cuboids.len(), 3 + 4 + 16);
    assert_eq!(products.hulls.len(), 4);
    assert!(
        products
            .cuboids
            .iter()
            .all(|p| p.half_extents.min_element() * 2. >= MIN_SOLID_THICKNESS_3D)
    );
    let (mut app, owner) = setup(map);
    step(&mut app);
    let child = slot(&app, owner, 0);
    assert_eq!(
        app.world()
            .get::<CompoundCollider3d>(child)
            .unwrap()
            .parts()
            .len(),
        27
    );
    for (index, x, z, height) in [
        (0, 0.5, 0.5, 1.),
        (1, 0.5, 0.5, 0.25),
        (2, 0.4, 0.75, 0.75),
        (3, 0.4, 0.4, 0.5),
        (4, 0.4, 0.47, 0.5),
        (5, 0.25, 0.75, 0.25),
        (6, 0.3, 0.35, 0.35),
        (6, 0.75, 0.25, 0.75),
        (7, 0.25, 0.25, 1.),
    ] {
        assert_eq!(physics(&app).body_error(child), None);
        let hit = physics(&app)
            .cast_ray_all(
                Vec3::new((index as f32 + x) * 0.5, 1., z * 0.5),
                Vec3::NEG_Y,
                2.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("missed shape {index} x={x} z={z}"));
        assert_eq!(hit.entity, child);
        assert!(
            (hit.point.y - height * 0.5).abs() < 0.001,
            "{index} {hit:?}"
        );
    }
}

fn gate_map() -> GridMap3d {
    let mut map = grid(Vec3::ONE, &[Solid]);
    let mut gate = GridPaletteEntry::new(value(2).palette_id, "gate", Solid);
    gate.footprint = [3, 4, 1];
    map.insert_palette_entry(gate).unwrap();
    let mut patch = GridMap3dPatch::new();
    patch.set_cell(&map, P::new(14, 0, 2), value(1)).unwrap();
    patch
        .place_piece(&map, P::new(15, 0, 2), value(2), OverlapPolicy::Reject)
        .unwrap();
    patch.apply(&mut map).unwrap();
    map
}

fn remove_gate(app: &mut App, owner: Entity) {
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    let receipt = GridMap3dPatch::new()
        .clear_cell(&map, P::new(16, 1, 2))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    assert_eq!(receipt.changed_cells, 12);
    assert!(receipt.emptied_chunks.contains(&key(1).chunk));
}

#[test]
fn gate_rollback_retains_children_and_replays_every_body_bit() {
    let (mut app, owner) = setup(gate_map());
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.2),
            Transform::from_xyz(16.5, 1.8, 0.5),
            Velocity3d {
                linear: Vec3::Z * 30.,
                ..Default::default()
            },
        ))
        .id();
    step(&mut app);
    let handles = |app: &App| [slot(app, owner, 0), slot(app, owner, 1)];
    let children = handles(&app);
    let right = children[1];
    let clock = app.capture_fixed_clock().unwrap();
    let (grid, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    assert_eq!(grid.tick(), app.world().resource::<FixedTime>().tick());
    let actor = (
        *app.world().get::<Transform>(ball).unwrap(),
        *app.world().get::<Velocity3d>(ball).unwrap(),
    );
    let token = |app: &App| {
        app.world()
            .get::<GridMap3d>(owner)
            .unwrap()
            .publication_token(key(1).chunk)
            .unwrap()
    };
    let before = token(&app);
    let run = |app: &mut App| {
        remove_gate(app, owner);
        let mut trace = vec![];
        for _ in 0..5 {
            step(app);
            assert_eq!(handles(app), children);
            assert!(app.world().get::<Disabled>(right).is_some());
            assert!(app.world().get::<RetiredGridCollider3d>(right).is_some());
            assert!(physics(app).body_pose(right).is_none());
            let pose = physics(app).body_pose(ball).unwrap();
            let velocity = app.world().get::<Velocity3d>(ball).unwrap();
            trace.push((
                pose.translation.to_array().map(f32::to_bits),
                pose.rotation.to_array().map(f32::to_bits),
                velocity.linear.to_array().map(f32::to_bits),
                velocity.angular.to_array().map(f32::to_bits),
            ));
        }
        assert!(physics(app).body_pose(ball).unwrap().translation.z > 3.2);
        trace
    };
    let baseline = run(&mut app);
    for epoch in 1..=2 {
        grid.restore_pair(app.world_mut().unwrap(), &solver)
            .unwrap();
        app.restore_fixed_clock(clock).unwrap();
        app.world_mut().unwrap().entity_mut(ball).insert(actor);
        assert_eq!(handles(&app), children);
        assert!(app.world().get::<Disabled>(right).is_none());
        assert!(app.world().get::<RetiredGridCollider3d>(right).is_none());
        assert!(physics(&app).body_pose(right).is_some());
        assert_eq!(token(&app).rollback_epoch, before.rollback_epoch + epoch);
        assert_eq!(token(&app).chunk_revision, before.chunk_revision);
        assert_eq!(
            app.world()
                .get::<GridMap3d>(owner)
                .unwrap()
                .piece_spans()
                .pins(key(1).chunk),
            1
        );
        assert_eq!(run(&mut app), baseline);
    }
}

#[test]
fn rejected_batch_keeps_old_world_and_restores_pending_work() {
    let mut map = grid(Vec3::ONE, &[Solid, Slab { height: 0.004 }]);
    GridMap3dPatch::new()
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    step(&mut app);
    let left = slot(&app, owner, 0);
    let invalid = P::new(16, 0, 0);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    let mut patch = GridMap3dPatch::new();
    patch
        .clear_cell(&map, P::default())
        .unwrap()
        .set_cell(&map, invalid, value(2))
        .unwrap();
    patch.apply(&mut map).unwrap();
    app.step_fixed(STEP).unwrap();
    assert!(
        matches!(app.world().resource::<GridColliderDiagnostics3d>().rejected,Some((_,GridColliderError3d::Geometry(GridMap3dError::InvalidGeometry(p)))) if p == invalid)
    );
    let check = |app: &App| {
        let state = app.world().get::<GridMapColliders3d>(owner).unwrap();
        assert_eq!(state.pending().len(), 2);
        assert!(state.committed(C::default()).is_some());
        assert!(state.committed(key(1).chunk).is_none());
        assert!(physics(app).body_pose(left).is_some());
        assert!(app.world().get::<Disabled>(left).is_none());
    };
    check(&app);
    let (grid, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let repair = |app: &mut App| {
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        GridMap3dPatch::new()
            .set_cell(&map, invalid, value(1))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        step(app);
        assert!(physics(app).body_pose(left).is_none());
        slot(app, owner, 1)
    };
    let right = repair(&mut app);
    grid.restore_pair(app.world_mut().unwrap(), &solver)
        .unwrap();
    check(&app);
    assert!(app.world().get::<Disabled>(right).is_some());
    assert_eq!(repair(&mut app), right);
}

#[test]
fn hex_prisms_use_a_standalone_surface_partition() {
    for topology in [GridTopology::HexFlatPrism, GridTopology::HexPointyPrism] {
        let mut map =
            GridMap3d::new(Vec3::ONE, topology, GridCellPalette::for_topology(topology)).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(value(1).palette_id, "prism", Solid))
            .unwrap();
        GridMap3dPatch::new()
            .fill_box(&map, P::default(), P::new(1, 0, 0), value(1))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        let (mut app, owner) = setup(map);
        step(&mut app);
        let state = app.world().get::<GridMapColliders3d>(owner).unwrap();
        assert!(state.entity(key(0)).is_none());
        let mesh = state
            .entity(GridColliderPartitionKey {
                class: GridColliderClass::ConcaveTriMesh,
                ..key(0)
            })
            .unwrap();
        assert!(app.world().get::<CompoundCollider3d>(mesh).is_none());
        let Collider3d::TriMesh { vertices, indices } =
            app.world().get::<Collider3d>(mesh).unwrap()
        else {
            panic!()
        };
        assert_eq!((vertices.len(), indices.len()), (20, 36));
        assert!(physics(&app).body_pose(mesh).is_some());
    }
}

#[test]
fn kit_proxy_uses_a_second_slot_and_reuses_it_after_withdrawal() {
    let mut map = grid(Vec3::ONE, &[Solid]);
    let id = value(2).palette_id;
    let mut kit = GridPaletteEntry::new(id, "arch", Solid);
    kit.visual = VisualRepr::KitMesh {
        mesh: nara_core::source::AssetProductRef::primary(
            "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
        ),
        pivot_offset: Vec3::ZERO,
        visual_bounds_overshoot: Vec3::ZERO,
        double_sided: false,
    };
    map.insert_palette_entry(kit).unwrap();
    let mut patch = GridMap3dPatch::new();
    let mut tile = value(2);
    tile.orientation = GridOrientation::IDENTITY.with_mirror_x(true);
    patch
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .set_cell(&map, P::new(2, 0, 0), tile)
        .unwrap();
    patch.apply(&mut map).unwrap();
    let mut proxies = GridKitCollisionProxies::default();
    proxies.0.insert(
        id,
        GridTriMeshPart {
            vertices: vec![Vec3::ZERO, Vec3::Z, Vec3::X, Vec3::ONE],
            indices: vec![[0, 1, 2], [2, 1, 3]],
        },
    );
    let (mut app, owner) = setup(map);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(proxies.clone());
    step(&mut app);
    let mesh_key = GridColliderPartitionKey {
        class: GridColliderClass::ConcaveTriMesh,
        ..key(0)
    };
    let mesh = app
        .world()
        .get::<GridMapColliders3d>(owner)
        .unwrap()
        .entity(mesh_key)
        .unwrap();
    let compound = slot(&app, owner, 0);
    assert_ne!(mesh, compound);
    assert!(app.world().get::<CompoundCollider3d>(mesh).is_none());
    assert!(app.world().get::<Collider3d>(compound).is_none());
    let Collider3d::TriMesh { vertices, indices } = app.world().get::<Collider3d>(mesh).unwrap()
    else {
        panic!()
    };
    assert_eq!(vertices[0], Vec3::X * 3.);
    assert_eq!(indices[0], [0, 2, 1]);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<GridKitCollisionProxies>();
    step(&mut app);
    assert!(app.world().get::<Disabled>(mesh).is_some());
    assert!(physics(&app).body_pose(mesh).is_none());
    assert_eq!(slot(&app, owner, 0), compound);
    app.world_mut().unwrap().entity_mut(owner).insert(proxies);
    step(&mut app);
    assert_eq!(
        app.world()
            .get::<GridMapColliders3d>(owner)
            .unwrap()
            .entity(mesh_key),
        Some(mesh)
    );
    assert!(physics(&app).body_pose(mesh).is_some());
}

#[test]
fn broken_slot_rejects_restore_before_changing_map_or_solver() {
    let (mut app, owner) = setup(gate_map());
    step(&mut app);
    let (cp, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let right = slot(&app, owner, 1);
    remove_gate(&mut app, owner);
    step(&mut app);
    let current = app
        .world()
        .get::<GridMap3d>(owner)
        .unwrap()
        .publication_token(C::default())
        .unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(right)
        .remove::<GridCollider3d>();
    assert!(
        matches!(cp.restore_pair(app.world_mut().unwrap(),&solver),Err(GridColliderError3d::MissingEntity(e)) if e == right)
    );
    assert!(
        app.world()
            .get::<GridMap3d>(owner)
            .unwrap()
            .is_token_current(&current)
    );
    assert!(physics(&app).body_pose(right).is_none());
}

#[test]
fn streaming_and_disabling_preserve_the_retained_slot() {
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .set_cell(&map, P::new(-1, 0, 0), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    step(&mut app);
    let child = slot(&app, owner, -1);
    assert_eq!(
        physics(&app).body_pose(child).unwrap().translation,
        Vec3::NEG_X * 16.
    );
    let unloaded = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap()
        .unload_chunk(key(-1).chunk)
        .unwrap();
    step(&mut app);
    assert!(app.world().get::<Disabled>(child).is_some());
    app.world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap()
        .reload_chunks(unloaded)
        .unwrap();
    step(&mut app);
    assert_eq!(slot(&app, owner, -1), child);
    assert!(physics(&app).body_pose(child).is_some());
    app.world_mut().unwrap().entity_mut(owner).insert(Disabled);
    step(&mut app);
    assert!(physics(&app).body_pose(child).is_none());
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Disabled>();
    step(&mut app);
    assert_eq!(slot(&app, owner, -1), child);
    assert!(physics(&app).body_pose(child).is_some());
}

#[test]
fn explicit_backend_selection_builds_the_committed_hulls() {
    use nara_physics3d::{PhysicsBackend, PhysicsError3d};
    let mut exercised = vec![];
    for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
        match PhysicsWorld3d::try_with_backend(backend) {
            Err(PhysicsError3d::BackendUnavailable(_)) => continue,
            result => drop(result.unwrap()),
        }
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin::with_backend(backend))
            .unwrap();
        app.add_plugins(GridMap3dPlugins).unwrap();
        let mut map = grid(Vec3::new(0.5, 1., 2.), &[CornerInner]);
        GridMap3dPatch::new()
            .set_cell(&map, P::default(), value(1))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        let owner = app.world_mut().unwrap().spawn(map).id();
        step(&mut app);
        assert_eq!(physics(&app).backend(), backend);
        let child = slot(&app, owner, 0);
        assert!(physics(&app).body_pose(child).is_some());
        let hit = physics(&app)
            .cast_ray_all(
                Vec3::new(0.125, 2., 0.6),
                Vec3::NEG_Y,
                3.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap();
        assert_eq!(hit[0].entity, child);
        assert!((hit[0].point.y - 0.3).abs() < 0.001);
        exercised.push(backend);
    }
    assert!(exercised.contains(&Physics3dPlugin::default_backend()));
}

#[test]
fn first_motor_sweep_hits_initial_terrain() {
    first_sweep(1, false);
}

#[test]
fn tick_one_preserves_registered_scene_bodies_and_sensors() {
    first_sweep(1, true);
}

#[test]
fn tick_five_spawn_supports_the_motor_without_stepping_live_actors() {
    first_sweep(5, false);
}

fn first_sweep(tick: u64, preloaded: bool) {
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .fill_box(&map, P::default(), P::new(2, 0, 2), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    let world = app.world_mut().unwrap();
    let wall = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::sphere(0.5),
            Transform::from_xyz(6., 1., 0.),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(9., 1., 0.),
        ))
        .id();
    let sensor = world
        .spawn((
            nara_physics3d::Sensor3d,
            Collider3d::sphere(0.5),
            Transform::from_xyz(12., 1., 0.),
        ))
        .id();
    let owner = world.spawn_empty().id();
    let mut terrain = Some(map);
    let mut priming = preloaded;
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if std::mem::take(&mut priming) {
                return;
            }
            if world.resource::<FixedTime>().tick() == tick {
                world.entity_mut(owner).insert(terrain.take().unwrap());
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &World| {
            if world.resource::<FixedTime>().tick() != tick
                || world.get::<GridMap3d>(owner).is_none()
            {
                return;
            }
            let physics = world.resource::<PhysicsWorld3d>();
            let trace = |x, z| {
                physics
                    .cast_ray(
                        Vec3::new(x, 4., z),
                        Vec3::NEG_Y,
                        6.,
                        PhysicsQueryFilter3d::default(),
                    )
                    .unwrap()
                    .map(|hit| hit.entity)
            };
            assert_eq!(trace(6., 0.), Some(wall));
            assert_eq!(
                trace(1.5, 1.5),
                world
                    .get::<GridMapColliders3d>(owner)
                    .unwrap()
                    .entity(key(0))
            );
            assert!(physics.colliders().any(|c| c.entity == sensor && c.sensor));
            if preloaded || tick > 1 {
                assert_eq!(trace(9., 0.), Some(ball));
                assert_eq!(
                    physics.body_pose(ball).unwrap().translation,
                    world.get::<Transform>(ball).unwrap().translation
                );
            }
        })
        .in_set(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    if preloaded {
        // Start a new fixed timeline with the registered scene still live.
        let start = app.capture_fixed_clock().unwrap();
        step(&mut app);
        app.restore_fixed_clock(start).unwrap();
    }
    for _ in 1..tick {
        step(&mut app);
    }
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            CharacterMotor3d {
                velocity: Vec3::NEG_Y * 300.,
                ..Default::default()
            },
            Collider3d::sphere(0.5),
            Transform::from_xyz(1.5, 3., 1.5),
        ))
        .id();
    // Force the collider slot to reuse a nonzero entity generation.
    let world = app.world_mut().unwrap();
    let old = world.spawn_empty().id();
    world.despawn(old);
    step(&mut app);
    let state = app.world().get::<CharacterState3d>(actor).unwrap();
    assert_eq!(
        state.ground_entity(),
        Some(slot(&app, owner, 0)),
        "{state:?}"
    );
    let y = app.world().get::<Transform>(actor).unwrap().translation.y;
    assert!((1.5..1.54).contains(&y), "{y}");
}

#[test]
fn scaled_and_mirrored_parents_reject_publication() {
    for scale in [
        Vec3::splat(2.),
        Vec3::new(-1., 1., 1.),
        Vec3::new(1., 2., 1.),
    ] {
        let (mut app, owner) = setup(gate_map());
        let world = app.world_mut().unwrap();
        let parent = world
            .spawn(Transform {
                scale,
                ..Default::default()
            })
            .id();
        world.entity_mut(owner).insert((
            ChildOf(parent),
            Transform::from_rotation(Quat::from_rotation_z(0.4)),
        ));
        app.step_fixed(STEP).unwrap();
        assert!(
            matches!(app.world().resource::<GridColliderDiagnostics3d>().rejected,Some((e,GridColliderError3d::UnsupportedMapTransform)) if e==owner)
        );
        assert!(physics(&app).committed_bodies().is_empty());
    }
}

#[test]
fn prune_only_reclaims_retired_children() {
    let (mut app, owner) = setup(gate_map());
    step(&mut app);
    let live = slot(&app, owner, 0);
    let retired = slot(&app, owner, 1);
    remove_gate(&mut app, owner);
    step(&mut app);
    let world = app.world_mut().unwrap();
    assert_eq!(GridMapColliders3d::prune_retired_slots(world, owner), 1);
    assert_eq!(GridMapColliders3d::prune_retired_slots(world, owner), 0);
    assert!(!world.entities().contains_spawned(retired));
    assert_eq!(
        world
            .get::<GridMapColliders3d>(owner)
            .unwrap()
            .entity(key(1)),
        None
    );
    step(&mut app);
    assert_eq!(slot(&app, owner, 0), live);
}

#[test]
fn tick_zero_restore_preserves_absence_and_first_sweep() {
    first_restored_sweep(false);
}

#[test]
fn built_recipes_without_solver_commit_still_need_initial_sweep() {
    first_restored_sweep(true);
}

fn first_restored_sweep(built: bool) {
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .fill_box(&map, P::default(), P::new(2, 0, 2), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    let world = app.world_mut().unwrap();
    world.spawn((GridMap3d::default(), GridMapColliders3d::default()));
    let actor = world
        .spawn((
            CharacterMotor3d {
                velocity: Vec3::NEG_Y * 300.,
                ..Default::default()
            },
            Collider3d::sphere(0.5),
            Transform::from_xyz(1.5, 3., 1.5),
        ))
        .id();
    if built {
        sync_gridmap_colliders(world);
    }
    let (cp, solver) = GridMapColliderCheckpoint3d::capture_pair(world).unwrap();
    assert_eq!(cp.tick(), 0);
    sync_gridmap_colliders(world);
    let extra = world
        .get::<GridMapColliders3d>(owner)
        .unwrap()
        .entity(key(0))
        .unwrap();
    cp.restore_pair(world, &solver).unwrap();
    assert_eq!(world.get::<GridMapColliders3d>(owner).is_some(), built);
    assert_eq!(world.get::<Disabled>(extra).is_some(), !built);
    step(&mut app);
    assert_eq!(slot(&app, owner, 0), extra);
    assert_eq!(
        app.world()
            .get::<CharacterState3d>(actor)
            .unwrap()
            .ground_entity(),
        Some(extra)
    );
    assert!((1.5..1.54).contains(&app.world().get::<Transform>(actor).unwrap().translation.y));
}

#[cfg(not(feature = "nav"))]
fn reject_physics_rebase(delta: Vec3) {
    let (mut app, owner) = setup(grid(Vec3::ONE, &[Solid]));
    step(&mut app);
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(nara_scene::WorldOriginOffset3d {
        accumulated_offset: delta.as_dvec3().to_array(),
        ..Default::default()
    });
    world
        .entity_mut(owner)
        .insert(Transform::from_translation(-delta));
    let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
    GridMap3dPatch::new()
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let epoch = map.publication_epoch();
    step(&mut app);
    let child = slot(&app, owner, 0);
    let world = app.world_mut().unwrap();
    let bodies = world.resource::<PhysicsWorld3d>().committed_bodies();
    let pose = world.resource::<PhysicsWorld3d>().body_pose(child).unwrap();
    for paired in [true, false] {
        let result = if paired {
            checkpoint.restore_pair(world, &solver)
        } else {
            checkpoint.restore(world)
        };
        assert!(
            matches!(result,Err(GridColliderError3d::CheckpointOriginMismatch { saved,current }) if saved == [0.;3] && current == delta.as_dvec3().to_array())
        );
        assert_eq!(
            world.get::<GridMap3d>(owner).unwrap().publication_epoch(),
            epoch
        );
        assert_eq!(world.get::<Transform>(owner).unwrap().translation, -delta);
        assert_eq!(
            world.resource::<PhysicsWorld3d>().committed_bodies(),
            bodies
        );
        assert_eq!(
            world.resource::<PhysicsWorld3d>().body_pose(child),
            Some(pose)
        );
    }
}
#[cfg(not(feature = "nav"))]
#[test]
fn physics_checkpoint_rejects_horizontal_rebase() {
    reject_physics_rebase(Vec3::X * 64.);
}
#[cfg(not(feature = "nav"))]
#[test]
fn physics_checkpoint_rejects_vertical_rebase() {
    reject_physics_rebase(Vec3::Y * 64.);
}

#[test]
fn capture_without_fixed_time_returns_a_typed_error() {
    assert!(matches!(
        GridMapColliderCheckpoint3d::try_capture(&World::new()),
        Err(GridColliderError3d::MissingFixedTime)
    ));
}

#[test]
fn pre_sweep_edits_update_and_withdraw_the_same_slot() {
    let (mut app, owner) = setup(grid(Vec3::ONE, &[Solid]));
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &World| {
            let tick = world.resource::<FixedTime>().tick();
            let physics = world.resource::<PhysicsWorld3d>();
            let hit = physics
                .cast_ray(
                    Vec3::new(0.5, 5., 0.5),
                    Vec3::NEG_Y,
                    6.,
                    PhysicsQueryFilter3d::default(),
                )
                .unwrap();
            if tick == 1 || tick == 4 {
                assert!(hit.is_none());
            } else {
                let hit = hit.unwrap();
                assert_eq!(
                    hit.entity,
                    world
                        .get::<GridMapColliders3d>(owner)
                        .unwrap()
                        .entity(key(0))
                        .unwrap()
                );
                assert!((hit.point.y - (tick - 1) as f32).abs() < 1e-4);
            }
        })
        .in_set(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    step(&mut app);
    for y in 0..2 {
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        GridMap3dPatch::new()
            .set_cell(&map, P::new(0, y, 0), value(1))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        step(&mut app);
    }
    app.world_mut().unwrap().entity_mut(owner).insert(Disabled);
    step(&mut app);
}

#[test]
fn owner_despawn_survives_a_render_frame_without_a_fixed_step() {
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    app.add_systems(
        CoreStage::FixedUpdate,
        (|world: &World| {
            let first_tick = world.resource::<FixedTime>().tick() == 1;
            for x in [0.5, 16.5] {
                let hit = world
                    .resource::<PhysicsWorld3d>()
                    .cast_ray(Vec3::new(x, 2., 0.5), Vec3::NEG_Y, 3., Default::default())
                    .unwrap();
                assert_eq!(hit.is_some(), first_tick && x == 0.5);
            }
        })
        .in_set(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    // A second slot is first published by the late pass, after the sweep.
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 1 {
                let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
                GridMap3dPatch::new()
                    .set_cell(&map, P::new(16, 0, 0), value(1))
                    .unwrap()
                    .apply(&mut map)
                    .unwrap();
            }
        })
        .in_set(FixedSimSet::CharacterMotor)
        .after(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    step(&mut app);
    assert!(physics(&app).body_pose(slot(&app, owner, 1)).is_some());
    app.world_mut().unwrap().despawn(owner);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    app.world_mut().unwrap().clear_trackers();
    assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    step(&mut app);
}

#[test]
fn early_slot_physics_rejection_survives_the_late_pass_until_the_next_clean_tick() {
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 2 {
                let child = world
                    .get::<GridMapColliders3d>(owner)
                    .unwrap()
                    .entity(key(0))
                    .unwrap();
                assert!(matches!(
                    world.resource::<GridColliderDiagnostics3d>().rejected,
                    Some((id, GridColliderError3d::Physics(_))) if id == child
                ));
                world.entity_mut(child).remove::<Collider3d>();
            }
        })
        .in_set(FixedSimSet::CharacterMotor)
        .after(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    step(&mut app);
    let child = slot(&app, owner, 0);
    // A primitive conflicts with the generated compound. Repair it after the early pass.
    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .insert(Collider3d::sphere(1.));
    app.step_fixed(STEP).unwrap();
    assert!(matches!(
        app.world().resource::<GridColliderDiagnostics3d>().rejected,
        Some((id, GridColliderError3d::Physics(nara_physics3d::PhysicsError3d::ConflictingColliders))) if id == child
    ));
    assert_eq!(physics(&app).body_error(child), None);
    step(&mut app);
}

#[test]
fn replacing_slot_state_and_custom_disabling_do_not_leave_orphan_bodies() {
    #[derive(nara_ecs::Component)]
    struct Suspended;
    let mut map = grid(Vec3::ONE, &[Solid]);
    GridMap3dPatch::new()
        .set_cell(&map, P::default(), value(1))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let (mut app, owner) = setup(map);
    app.world_mut()
        .unwrap()
        .register_disabling_component::<Suspended>();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &World| {
            let hits = world
                .resource::<PhysicsWorld3d>()
                .colliders_at_point(Vec3::splat(0.5), Default::default())
                .unwrap();
            if world.get::<Suspended>(owner).is_some() {
                assert!(hits.is_empty());
            } else {
                let state = world.get::<GridMapColliders3d>(owner).unwrap();
                assert_eq!(hits, [state.entity(key(0)).unwrap()]);
            }
        })
        .in_set(Physics3dSet::DriveCharacters),
    )
    .unwrap();
    step(&mut app);
    let first = slot(&app, owner, 0);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<GridMapColliders3d>();
    step(&mut app);
    assert!(app.world().get_entity(first).is_err());
    let replacement = slot(&app, owner, 0);
    app.world_mut().unwrap().entity_mut(owner).insert(Suspended);
    step(&mut app);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Suspended>();
    step(&mut app);
    assert_eq!(slot(&app, owner, 0), replacement);
}
