use nara_app::{App, FixedTime};
use nara_core::{Ray3d, Vec3};
use nara_ecs::{ChildOf, Disabled, Entity, With, World};
use nara_gridmap_3d::{GridCellCoord as P, GridChunkCoord as C, prelude::*};
use nara_gridmap_3d_bridge::{GridMap3dPlugins, nav::*, physics::*, render::GridMapRenderProxy};
use nara_nav::{TiledNavMesh3d, TiledNavMesh3dPlugin};
use nara_physics3d::{Physics3dPlugin, PhysicsBackend, PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_render_data_3d::{Mesh3d, RenderData3dPlugin};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{SpatialPlugin, Transform},
};
use std::sync::Arc;

fn settle(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<GridColliderDiagnostics3d>()
            .rejected
            .is_none()
    );
}
fn chunks() -> [C; 2] {
    [C::default(), C::new(1, 0, 0)]
}
fn gate(backend: PhysicsBackend) -> (App, Entity) {
    let mut app = App::new();
    let config = GridMapNavBridgeConfig {
        tile_size: 16.,
        ..Default::default()
    };
    app.insert_resource(config.create_grid().unwrap()).unwrap();
    app.add_plugins((
        SpatialPlugin,
        RenderData3dPlugin,
        Physics3dPlugin::with_backend(backend),
        TiledNavMesh3dPlugin::default(),
    ))
    .unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    let mut map = GridMap3d::default();
    let id = PaletteId::new(1).unwrap();
    let mut entry = GridPaletteEntry::new(id, "gate", GridBlockShape::Solid);
    entry.footprint = [3, 4, 1];
    if let VisualRepr::ProceduralBlock { uv_scale, .. } = &mut entry.visual {
        *uv_scale = 0.37;
    }
    map.insert_palette_entry(entry).unwrap();
    GridMap3dPatch::new()
        .place_piece(
            &map,
            P::new(15, 0, 2),
            GridCellValue::new(id),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let owner = app.world_mut().unwrap().spawn((map, config)).id();
    settle(&mut app);
    (app, owner)
}
fn proxies(w: &mut World) -> Vec<Entity> {
    w.query_filtered::<Entity, With<GridMapRenderProxy>>()
        .iter(w)
        .collect()
}
fn check(app: &mut App, owner: Entity, present: bool) -> [Entity; 2] {
    let world = app.world_mut().unwrap();
    let renders = proxies(world);
    let active = world
        .query_filtered::<Entity, With<GridCollider3d>>()
        .iter(world)
        .collect::<Vec<_>>();
    let expected = if present { 2 } else { 0 };
    assert_eq!(renders.len(), expected);
    assert_eq!(active.len(), expected);
    for e in renders {
        assert_eq!(world.get::<ChildOf>(e).unwrap().parent(), owner);
        assert!(world.get::<Mesh3d>(e).is_some());
    }
    let nav = world.resource::<TiledNavMesh3d>();
    let state = world.get::<GridMapTacticalState>(owner).unwrap();
    assert!(state.last_error.is_none(), "{:?}", state.last_error);
    assert_eq!(nav.tile_count(), expected);
    let map = world.get::<GridMap3d>(owner).unwrap();
    assert_eq!(map.cells().count(), if present { 12 } else { 0 });
    let physics = world.resource::<PhysicsWorld3d>();
    let slots = world.get::<GridMapColliders3d>(owner).unwrap();
    let origin = *world.resource::<WorldOriginOffset3d>();
    let children = chunks().map(|chunk| {
        let child = slots
            .entity(GridColliderPartitionKey {
                chunk,
                class: GridColliderClass::ConvexCompound,
                ordinal: 0,
            })
            .unwrap();
        assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), owner);
        assert_eq!(world.get::<Disabled>(child).is_none(), present);
        assert_eq!(world.get::<RetiredGridCollider3d>(child).is_none(), present);
        assert_eq!(physics.body_pose(child).is_some(), present);
        if present {
            let token = map.publication_token(chunk).unwrap();
            assert_eq!(state.token(chunk), Some(&token));
            assert_eq!(slots.committed(chunk), Some(&token));
        }
        child
    });
    for x in 15..=17 {
        let top = origin.world_f64_to_local([f64::from(x) + 0.5, 4., 2.5]);
        assert_eq!(
            state
                .graph
                .span(TacticalSpanId {
                    column: ColumnCoord { a: x, b: 2 },
                    floor_substeps: 32
                })
                .is_some(),
            present
        );
        assert_eq!(nav.find_nearest_point(top, 0.05).is_some(), present);
        let hit = physics
            .cast_ray(
                top + Vec3::Y,
                Vec3::NEG_Y,
                6.,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap();
        assert_eq!(
            hit.map(|h| h.entity),
            present.then_some(children[(x / 16) as usize])
        );
    }
    children
}
#[test]
fn destruction_and_paired_rollback() {
    for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
        if matches!(
            PhysicsWorld3d::try_with_backend(backend),
            Err(nara_physics3d::PhysicsError3d::BackendUnavailable(_))
        ) {
            continue;
        }
        let (mut app, owner) = gate(backend);
        let children = check(&mut app, owner, true);
        let clock = app.capture_fixed_clock().unwrap();
        let (grid, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        let token = map.publication_token(C::default()).unwrap();
        let receipt = GridMap3dPatch::new()
            .clear_cell(&map, P::new(16, 1, 2))
            .unwrap()
            .apply(&mut map)
            .unwrap();
        assert_eq!(receipt.changed_cells, 12);
        settle(&mut app);
        assert_eq!(check(&mut app, owner, false), children);
        grid.restore_pair(app.world_mut().unwrap(), &solver)
            .unwrap();
        app.restore_fixed_clock(clock).unwrap();
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        assert!(!map.acknowledge(&token, ChunkDirtyDomains::ALL));
        settle(&mut app);
        assert_eq!(check(&mut app, owner, true), children);
    }
}
#[test]
fn whole_piece_streaming() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let children = check(&mut app, owner, true);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    let tokens = chunks().map(|c| map.publication_token(c).unwrap());
    for c in chunks() {
        assert!(matches!(
            map.unload_chunk(c),
            Err(GridMap3dError::ChunkPinned(_))
        ));
    }
    assert!(tokens.iter().all(|t| map.is_token_current(t)));
    let batch = map.unload_chunks(&chunks()).unwrap();
    settle(&mut app);
    assert_eq!(check(&mut app, owner, false), children);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    map.reload_chunks(batch).unwrap();
    for t in tokens {
        assert!(map.publication_token(t.chunk).unwrap().residency_gen > t.residency_gen);
        assert!(!map.acknowledge(&t, ChunkDirtyDomains::ALL));
    }
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);
}
#[test]
fn floating_origin_preserves_tiles_meshes_and_local_dda() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let children = check(&mut app, owner, true);
    let tiles = |w: &World| {
        w.resource::<TiledNavMesh3d>()
            .tiles()
            .map(|(c, _)| c)
            .collect::<Vec<_>>()
    };
    let coords = tiles(app.world());
    let w = app.world_mut().unwrap();
    let meshes = proxies(w)
        .into_iter()
        .map(|e| {
            (
                e,
                w.get::<Mesh3d>(e)
                    .unwrap()
                    .0
                    .inline_asset()
                    .unwrap()
                    .clone(),
            )
        })
        .collect::<Vec<_>>();
    w.resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 256.;
    w.spawn((FloatingOrigin3d, Transform::from_xyz(512., 0., 512.)));
    settle(&mut app);
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);
    let w = app.world();
    assert_eq!(tiles(w), coords);
    let origin = *w.resource::<WorldOriginOffset3d>();
    let root = w.get::<Transform>(owner).unwrap().translation;
    assert_eq!(root, Vec3::new(-512., 0., -512.));
    for (e, mesh) in meshes {
        assert!(Arc::ptr_eq(
            &mesh,
            w.get::<Mesh3d>(e).unwrap().0.inline_asset().unwrap()
        ));
        let offset = w.get::<Transform>(e).unwrap().translation;
        assert_eq!(
            uv_phase(origin.local_to_world_f64(root + offset), Vec3::X, 0.37),
            uv_phase(offset.as_dvec3().to_array(), Vec3::X, 0.37)
        );
    }
    let ray = Ray3d::new(
        origin.world_f64_to_local([16.5, 2.5, -48.25]) - root,
        Vec3::Z,
    )
    .unwrap();
    let hit = raycast_grid(w.get::<GridMap3d>(owner).unwrap(), ray, 100., None)
        .unwrap()
        .unwrap();
    assert_eq!(hit.coord, P::new(16, 2, 2));
    assert!((hit.distance - 50.25).abs() < 1e-4);
}

fn destroy(app: &mut App, owner: Entity) {
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    GridMap3dPatch::new()
        .clear_cell(&map, P::new(16, 1, 2))
        .unwrap()
        .apply(&mut map)
        .unwrap();
}

fn assert_gate_queries(app: &App, owner: Entity, present: bool) {
    let world = app.world();
    let point = Vec3::new(16.5, 4., 2.5);
    assert_eq!(
        world
            .resource::<TiledNavMesh3d>()
            .find_nearest_point(point, 0.05)
            .is_some(),
        present
    );
    let state = world.get::<GridMapTacticalState>(owner).unwrap();
    assert_eq!(
        state
            .graph
            .span(TacticalSpanId {
                column: ColumnCoord { a: 16, b: 2 },
                floor_substeps: 32
            })
            .is_some(),
        present
    );
    assert_eq!(
        world
            .resource::<PhysicsWorld3d>()
            .cast_ray(point + Vec3::Y, Vec3::NEG_Y, 6., Default::default())
            .unwrap()
            .is_some(),
        present
    );
}

#[test]
fn mismatched_pair_is_inert_and_repeated_restore_is_immediately_queryable() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    for _ in 0..3 {
        destroy(&mut app, owner);
        settle(&mut app);
        assert_gate_queries(&app, owner, false);
        let (_, wrong) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
        let epoch = app
            .world()
            .get::<GridMap3d>(owner)
            .unwrap()
            .publication_epoch();
        assert!(
            matches!(checkpoint.restore_pair(app.world_mut().unwrap(),&wrong), Err(GridColliderError3d::CheckpointTickMismatch{grid,physics}) if grid == checkpoint.tick() && physics == wrong.tick())
        );
        assert_gate_queries(&app, owner, false);
        assert_eq!(
            epoch,
            app.world()
                .get::<GridMap3d>(owner)
                .unwrap()
                .publication_epoch()
        );
        checkpoint
            .restore_pair(app.world_mut().unwrap(), &solver)
            .unwrap();
        assert_gate_queries(&app, owner, true);
        let state = app.world().get::<GridMapTacticalState>(owner).unwrap();
        assert_eq!(state.generation, 1);
        assert!(state.last_error.is_none());
        assert_eq!(
            state.token(C::default()),
            Some(
                &app.world()
                    .get::<GridMap3d>(owner)
                    .unwrap()
                    .publication_token(C::default())
                    .unwrap()
            )
        );
    }
}

#[test]
fn invalid_slab_blocks_bridge_withdrawal_in_both_domains() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    destroy(&mut app, owner);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    let id = PaletteId::new(2).unwrap();
    map.insert_palette_entry(GridPaletteEntry::new(
        id,
        "thin",
        GridBlockShape::Slab { height: 0.004 },
    ))
    .unwrap();
    GridMap3dPatch::new()
        .set_cell(&map, P::new(40, 0, 2), GridCellValue::new(id))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(matches!(
        app.world().resource::<GridColliderDiagnostics3d>().rejected,
        Some((
            _,
            GridColliderError3d::Geometry(GridMap3dError::InvalidGeometry(_))
        ))
    ));
    assert_gate_queries(&app, owner, true);
    assert_eq!(
        app.world()
            .get::<GridMapTacticalState>(owner)
            .unwrap()
            .generation,
        1
    );
}

#[test]
fn foreign_nav_tile_blocks_collider_withdrawal_until_released() {
    use nara_nav::{NavMesh3dAsset, NavMeshTile3d, NavTileCoord};
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let world = app.world_mut().unwrap();
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    let product = grid.tiles().next().unwrap().1.mesh().profile_product();
    let coord = NavTileCoord::new(2, 0);
    let mesh = NavMesh3dAsset::new_with_profile(
        vec![
            Vec3::new(33., 0., 3.),
            Vec3::new(33., 0., 4.),
            Vec3::new(34., 0., 3.),
        ],
        vec![[0, 1, 2]],
        product,
    )
    .unwrap();
    grid.insert_tile(coord, NavMeshTile3d::new(mesh)).unwrap();
    destroy(&mut app, owner);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    GridMap3dPatch::new()
        .place_piece(
            &map,
            P::new(34, 0, 2),
            GridCellValue::new(PaletteId::new(1).unwrap()),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .apply(&mut map)
        .unwrap();
    settle(&mut app);
    assert!(
        matches!(app.world().get::<GridMapTacticalState>(owner).unwrap().last_error,Some(GridMapNavError::TileConflict(c)) if c == coord)
    );
    assert_gate_queries(&app, owner, true);
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .remove_tile(coord)
        .unwrap();
    settle(&mut app);
    assert_gate_queries(&app, owner, false);
    assert!(
        app.world()
            .get::<GridMapTacticalState>(owner)
            .unwrap()
            .last_error
            .is_none()
    );
}

#[test]
fn independent_worlds_have_identical_nav_ownership_and_products() {
    let snapshot = || {
        let (app, _) = gate(Physics3dPlugin::default_backend());
        let nav = app.world().resource::<TiledNavMesh3d>();
        let view = nav.view();
        nav.tiles()
            .map(|(c, t)| {
                (
                    c,
                    (
                        view.tile_owner(c.into()).unwrap(),
                        t.mesh().digest(),
                        t.generation(),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let first = snapshot();
    for _ in 0..9 {
        drop(GridMap3d::default());
    }
    assert_eq!(first, snapshot());
}

#[test]
fn transform_repair_retries_pending_edits_without_another_map_change() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(owner).unwrap().scale.x = 2.;
    destroy(&mut app, owner);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(matches!(
        app.world().resource::<GridColliderDiagnostics3d>().rejected,
        Some((_, GridColliderError3d::UnsupportedMapTransform))
    ));
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 2);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(owner)
        .unwrap()
        .scale
        .x = 1.;
    settle(&mut app);
    assert_gate_queries(&app, owner, false);
}

#[test]
fn rollback_conflict_keeps_the_live_solver_and_foreign_tiles() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let (coord, tile) = app
        .world()
        .resource::<TiledNavMesh3d>()
        .tiles()
        .next()
        .map(|(c, t)| (c, t.clone()))
        .unwrap();
    destroy(&mut app, owner);
    settle(&mut app);
    let world = app.world_mut().unwrap();
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    grid.insert_tile(coord, tile).unwrap();
    let foreign = grid.view().tile_owner(coord.into()).unwrap();
    let epoch = world.get::<GridMap3d>(owner).unwrap().publication_epoch();
    assert!(
        matches!(checkpoint.restore_pair(world,&solver),Err(GridColliderError3d::Navigation(GridMapNavError::TileConflict(c))) if c == coord)
    );
    assert_eq!(
        world.get::<GridMap3d>(owner).unwrap().publication_epoch(),
        epoch
    );
    assert!(
        world
            .resource::<PhysicsWorld3d>()
            .committed_bodies()
            .is_empty()
    );
    assert_eq!(
        world
            .resource::<TiledNavMesh3d>()
            .view()
            .tile_owner(coord.into()),
        Some(foreign)
    );
    assert_eq!(
        world.get::<GridMapTacticalState>(owner).unwrap().generation,
        2
    );
}

#[test]
fn one_rewind_restores_distinct_map_owners_and_generations() {
    let (mut app, first) = gate(Physics3dPlugin::default_backend());
    let world = app.world_mut().unwrap();
    let map = world.get::<GridMap3d>(first).unwrap().clone();
    let config = GridMapNavBridgeConfig {
        owner_id: 42,
        ..*world.get::<GridMapNavBridgeConfig>(first).unwrap()
    };
    let second = world
        .spawn((map, config, Transform::from_xyz(64., 0., 0.)))
        .id();
    settle(&mut app);
    let owners = |world: &World| {
        let grid = world.resource::<TiledNavMesh3d>();
        let view = grid.view();
        grid.tiles()
            .map(|(c, _)| (c, view.tile_owner(c.into()).unwrap()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = owners(app.world());
    assert_eq!(before.len(), 4);
    assert_eq!(before.values().filter(|v| v.region == 42).count(), 2);
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    for _ in 0..2 {
        destroy(&mut app, first);
        destroy(&mut app, second);
        settle(&mut app);
        assert!(owners(app.world()).is_empty());
        checkpoint
            .restore_pair(app.world_mut().unwrap(), &solver)
            .unwrap();
        assert_eq!(owners(app.world()), before);
    }
}

#[test]
fn partition_release_retires_and_rehydrates_all_consumers() {
    use super::streaming::snapshot;
    use nara_gridmap_3d_bridge::streaming::GridMapPartitionResidencyBridge;
    for backend in [PhysicsBackend::Rapier, PhysicsBackend::Baryx] {
        if matches!(
            PhysicsWorld3d::try_with_backend(backend),
            Err(nara_physics3d::PhysicsError3d::BackendUnavailable(_))
        ) {
            continue;
        }
        let (mut app, owner) = gate(backend);
        let children = check(&mut app, owner, true);
        let mut bridge = GridMapPartitionResidencyBridge::default();
        // First one enclosing partition, then two partitions sharing the same piece.
        for size in [32., 16.] {
            let mut map = app
                .world_mut()
                .unwrap()
                .get_mut::<GridMap3d>(owner)
                .unwrap();
            let tokens = chunks().map(|c| map.publication_token(c).unwrap());
            if size == 16. {
                for (a, b, pinned) in [(0, 1, 0), (1, 0, 1)] {
                    let partial = snapshot(size, &[(0, a, false), (1, b, false)]);
                    let changes = bridge.sync(&mut map, &partial, [0.; 3]).unwrap();
                    assert_eq!(changes.pinned, [chunks()[pinned]].into());
                    assert!(tokens.iter().all(|t| map.is_token_current(t)));
                    settle(&mut app);
                    assert_eq!(check(&mut app, owner, true), children);
                    map = app
                        .world_mut()
                        .unwrap()
                        .get_mut::<GridMap3d>(owner)
                        .unwrap();
                }
            }
            let released = snapshot(size, &[(0, 0, false), (1, 0, false)]);
            assert_eq!(
                bridge.sync(&mut map, &released, [0.; 3]).unwrap().unloaded,
                chunks().into()
            );
            settle(&mut app);
            assert_eq!(check(&mut app, owner, false), children);
            let mut map = app
                .world_mut()
                .unwrap()
                .get_mut::<GridMap3d>(owner)
                .unwrap();
            let live = snapshot(size, &[(0, 2, false), (1, 0, false)]);
            assert_eq!(
                bridge.sync(&mut map, &live, [0.; 3]).unwrap().reloaded,
                chunks().into()
            );
            for token in tokens {
                assert!(
                    map.publication_token(token.chunk).unwrap().residency_gen > token.residency_gen
                );
                assert!(!map.acknowledge(&token, ChunkDirtyDomains::ALL));
            }
            settle(&mut app);
            assert_eq!(check(&mut app, owner, true), children);
        }
    }
}

#[test]
fn suspended_checkpoint_rebinds_whole_piece_and_republishes_all_consumers() {
    use nara_gridmap_3d_bridge::streaming::GridMapPartitionResidencyBridge as Bridge;
    use nara_scene::PartitionResidencySnapshot;
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let children = check(&mut app, owner, true);
    let initial = GridMapColliderCheckpoint3d::try_capture(app.world()).unwrap();
    let map = app.world().get::<GridMap3d>(owner).unwrap();
    let expected = map.cells().collect::<Vec<_>>();
    let mut stale_edit = GridMap3dPatch::new();
    stale_edit.clear_cell(map, P::new(15, 0, 2)).unwrap();
    let sync = |app: &mut App, snapshot: &PartitionResidencySnapshot| {
        let world = app.world_mut().unwrap();
        let (mut map, mut bridge) = world
            .query::<(&mut GridMap3d, &mut Bridge)>()
            .get_mut(world, owner)
            .unwrap();
        bridge.sync(&mut map, snapshot, [0.; 3]).unwrap()
    };
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(Bridge::default());
    // A published visit and then its retirement barrier both retain the same bodies.
    for visit in [(0, 1, false), (0, 0, true)] {
        let retained = super::streaming::snapshot(32., &[visit]);
        assert_eq!(sync(&mut app, &retained), Default::default());
        settle(&mut app);
        assert_eq!(check(&mut app, owner, true), children);
    }
    let released = super::streaming::snapshot(32., &[(0, 0, false)]);
    assert_eq!(sync(&mut app, &released).unloaded, chunks().into());
    settle(&mut app);
    assert_eq!(check(&mut app, owner, false), children);
    let mut stale = app.world().get::<Bridge>(owner).unwrap().clone();
    let clock = app.capture_fixed_clock().unwrap();
    let (grid, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let live = PartitionResidencySnapshot::default();
    assert_eq!(sync(&mut app, &live).reloaded, chunks().into());
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Bridge>();
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);

    grid.restore_pair(app.world_mut().unwrap(), &solver)
        .unwrap();
    app.restore_fixed_clock(clock).unwrap();
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    assert!(map.has_unloaded_chunks());
    assert!(matches!(
        stale.sync(&mut map, &live, [0.; 3]),
        Err(GridMap3dError::StalePatch)
    ));
    settle(&mut app);
    assert_eq!(check(&mut app, owner, false), children);
    assert_eq!(sync(&mut app, &live).reloaded, chunks().into());
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap();
    assert!(matches!(
        stale_edit.apply(&mut map),
        Err(GridMap3dError::StalePatch)
    ));
    assert_eq!(map.cells().collect::<Vec<_>>(), expected);
    assert_eq!(chunks().map(|c| map.piece_spans().pins(c)), [1, 1]);
    settle(&mut app);
    assert_eq!(check(&mut app, owner, true), children);
    initial.restore(app.world_mut().unwrap()).unwrap();
    assert!(app.world().get::<Bridge>(owner).is_none());
}

#[test]
fn checkpoint_rejects_unowned_and_partially_covered_destinations() {
    use nara_gridmap_3d_bridge::streaming::GridMapPartitionResidencyBridge as Bridge;
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let payload = app
        .world_mut()
        .unwrap()
        .get_mut::<GridMap3d>(owner)
        .unwrap()
        .unload_chunks(&chunks())
        .unwrap();
    assert!(
        matches!(GridMapColliderCheckpoint3d::try_capture(app.world()), Err(GridColliderError3d::MissingResidencyBridge(id)) if id == owner)
    );
    let world = app.world_mut().unwrap();
    let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
    map.reload_chunks(payload).unwrap();
    let mut bridge = Bridge::default();
    bridge
        .sync(
            &mut map,
            &super::streaming::snapshot(32., &[(0, 0, false)]),
            [0.; 3],
        )
        .unwrap();
    let external = C::new(3, 0, 0);
    let empty = map.unload_chunk(external).unwrap();
    world.entity_mut(owner).insert(bridge);
    assert!(matches!(GridMapColliderCheckpoint3d::capture_pair(world),
        Err(GridColliderError3d::Geometry(GridMap3dError::ChunkUnloaded(c))) if c == external));
    let mut map = world.get_mut::<GridMap3d>(owner).unwrap();
    map.reload_chunks(empty).unwrap();
    map.advance_rollback_epoch().unwrap();
    assert!(matches!(
        GridMapColliderCheckpoint3d::try_capture(world),
        Err(GridColliderError3d::Geometry(GridMap3dError::StalePatch))
    ));
}

#[test]
fn same_tick_cross_branch_pair_is_inert() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let (a, solver_a) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    destroy(&mut app, owner);
    settle(&mut app);
    let (b, solver_b) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    a.restore_pair(app.world_mut().unwrap(), &solver_a).unwrap();
    let (c, solver_c) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    assert_eq!(c.tick(), solver_b.tick());
    b.restore_pair(app.world_mut().unwrap(), &solver_b).unwrap();
    assert_gate_queries(&app, owner, false);
    let world = app.world_mut().unwrap();
    let epoch = world.get::<GridMap3d>(owner).unwrap().publication_epoch();
    assert!(matches!(
        c.restore_pair(world, &solver_b),
        Err(GridColliderError3d::CheckpointCaptureMismatch)
    ));
    assert_eq!(
        world.get::<GridMap3d>(owner).unwrap().publication_epoch(),
        epoch
    );
    assert_gate_queries(&app, owner, false);
    c.restore_pair(app.world_mut().unwrap(), &solver_c).unwrap();
    assert_gate_queries(&app, owner, true);
}

fn reject_rebased_restore(delta: Vec3) {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 32.;
    world.spawn((FloatingOrigin3d, Transform::from_translation(delta)));
    settle(&mut app);
    settle(&mut app);
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().accumulated_offset,
        delta.as_dvec3().to_array()
    );
    let epoch = world.get::<GridMap3d>(owner).unwrap().publication_epoch();
    let bodies = world.resource::<PhysicsWorld3d>().committed_bodies();
    let point = Vec3::new(16.5, 4., 2.5) - delta;
    assert!(matches!(
        checkpoint.restore_pair(world, &solver),
        Err(GridColliderError3d::Navigation(
            GridMapNavError::CheckpointOriginMismatch { .. }
        ))
    ));
    assert_eq!(
        world.get::<GridMap3d>(owner).unwrap().publication_epoch(),
        epoch
    );
    assert_eq!(
        world.resource::<PhysicsWorld3d>().committed_bodies(),
        bodies
    );
    assert!(
        world
            .resource::<TiledNavMesh3d>()
            .find_nearest_point(point, 0.05)
            .is_some()
    );
    *world.resource_mut::<WorldOriginOffset3d>() = WorldOriginOffset3d::default();
    checkpoint.restore_pair(world, &solver).unwrap();
    assert_gate_queries(&app, owner, true);
}

#[test]
fn checkpoint_rejects_horizontal_rebase() {
    reject_rebased_restore(Vec3::X * 64.);
}
#[test]
fn checkpoint_rejects_vertical_rebase() {
    reject_rebased_restore(Vec3::Y * 64.);
}

#[test]
fn incomplete_multi_owner_capture_is_rejected() {
    let (mut app, first) = gate(Physics3dPlugin::default_backend());
    let world = app.world_mut().unwrap();
    let map = world.get::<GridMap3d>(first).unwrap().clone();
    let config = GridMapNavBridgeConfig {
        owner_id: 42,
        ..*world.get::<GridMapNavBridgeConfig>(first).unwrap()
    };
    world.spawn((map, config, Transform::from_xyz(64., 0., 0.)));
    settle(&mut app);
    let world = app.world_mut().unwrap();
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    assert_eq!(grid.tile_count(), 4);
    grid.remove_tile(nara_nav::NavTileCoord::new(4, 0)).unwrap();
    assert!(matches!(
        GridMapColliderCheckpoint3d::capture_pair(world),
        Err(GridColliderError3d::Navigation(_))
    ));
    assert_eq!(world.resource::<TiledNavMesh3d>().tile_count(), 3);
}

#[test]
fn cumulative_range_failure_keeps_committed_solver_and_pending_edit() {
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let world = app.world_mut().unwrap();
    let chunk = C::default();
    let before = *world
        .get::<GridMapColliders3d>(owner)
        .unwrap()
        .committed(chunk)
        .unwrap();
    let original = world.get::<GridMap3d>(owner).unwrap().clone();
    let mut sparse = GridMap3d::new(
        Vec3::splat(800.),
        GridTopology::Cube,
        original.palette().clone(),
    )
    .unwrap();
    GridMap3dPatch::new()
        .place_piece(
            &sparse,
            P::new(15, 0, 2),
            GridCellValue::new(PaletteId::new(1).unwrap()),
            OverlapPolicy::Reject,
        )
        .unwrap()
        .apply(&mut sparse)
        .unwrap();
    world.entity_mut(owner).insert(sparse);
    settle(&mut app);
    let state = app.world().get::<GridMapTacticalState>(owner).unwrap();
    assert!(matches!(
        state.last_error,
        Some(GridMapNavError::Tile(nara_nav::NavTileError::TooLarge))
    ));
    assert_eq!(state.generation, 1);
    let colliders = app.world().get::<GridMapColliders3d>(owner).unwrap();
    assert_eq!(colliders.committed(chunk), Some(&before));
    assert!(colliders.pending().contains(&chunk));
    assert_gate_queries(&app, owner, true);
    app.world_mut().unwrap().entity_mut(owner).insert(original);
    settle(&mut app);
    assert!(
        app.world()
            .get::<GridMapColliders3d>(owner)
            .unwrap()
            .pending()
            .is_empty()
    );
    assert_eq!(
        app.world()
            .get::<GridMapTacticalState>(owner)
            .unwrap()
            .generation,
        2
    );
}

#[test]
fn failed_rebased_restore_preserves_live_and_provisional_navigation() {
    use nara_nav::{
        NavTileCoord, NavTileError,
        hodox::{TileOwner, TransactionError},
    };
    let (mut app, owner) = gate(Physics3dPlugin::default_backend());
    let (checkpoint, solver) = GridMapColliderCheckpoint3d::capture_pair(app.world()).unwrap();
    // Force a real replacement even if the mesh digest is projection-independent.
    destroy(&mut app, owner);
    settle(&mut app);
    {
        let mut map = app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(owner)
            .unwrap();
        GridMap3dPatch::new()
            .place_piece(
                &map,
                P::new(15, 0, 2),
                GridCellValue::new(PaletteId::new(1).unwrap()),
                OverlapPolicy::Reject,
            )
            .unwrap()
            .apply(&mut map)
            .unwrap();
    }
    settle(&mut app);
    let world = app.world_mut().unwrap();
    let coord = NavTileCoord::default();
    let delta = Vec3::new(64., 32., 0.);
    let offset = WorldOriginOffset3d {
        accumulated_offset: delta.as_dvec3().to_array(),
        ..Default::default()
    };
    let external = TileOwner {
        region: 42,
        instance: 1,
        generation: 2,
    };
    let point = Vec3::new(15.5, 4., 2.5) - delta;
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    grid.sync_world_origin(&offset);
    let tile = grid.tile(coord).unwrap().clone();
    grid.prepare_batch([(coord, tile)], external).unwrap();
    let live = grid.view();
    let pending = grid.provisional_view().unwrap();
    let epoch = world.get::<GridMap3d>(owner).unwrap().publication_epoch();
    assert!(matches!(
        checkpoint.restore_pair(world, &solver),
        Err(GridColliderError3d::Navigation(GridMapNavError::Tile(
            NavTileError::Publication(TransactionError::ProvisionalConflict)
        )))
    ));
    assert_eq!(
        world.get::<GridMap3d>(owner).unwrap().publication_epoch(),
        epoch
    );
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    for (before, after) in [
        (live, grid.view()),
        (pending, grid.provisional_view().unwrap()),
    ] {
        assert_eq!(before.origin(), after.origin());
        assert_eq!(before.pose_revision(), after.pose_revision());
        assert_eq!(before.topology_revision(), after.topology_revision());
        assert_eq!(
            before.tile_owner(coord.into()),
            after.tile_owner(coord.into())
        );
        assert_eq!(before.tile(coord.into()), after.tile(coord.into()));
    }
    assert!(grid.find_nearest_point(point, 0.05).is_some());
    grid.decide_batch(true).unwrap();
    assert_eq!(grid.view().tile_owner(coord.into()), Some(external));
    assert!(grid.find_nearest_point(point, 0.05).is_some());
}
