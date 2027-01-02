use nara_app::{App, CoreStage, FixedSimSet};
use nara_core::Vec3;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource};
use nara_gridmap_3d::{GridCellCoord as P, prelude::*};
use nara_gridmap_3d_bridge::{GridMap3dNavBridgePlugin, nav::*};
use nara_nav::{NavTileCoord, TiledNavMesh3d, TiledNavMesh3dPlugin};
use nara_scene::WorldOriginOffset3d;

fn fixture(size: f32, topology: GridTopology) -> GridMap3d {
    let mut palette = GridCellPalette::for_topology(topology);
    for (id, shape) in [
        (1, GridBlockShape::Solid),
        (2, GridBlockShape::BridgeDeck { thickness: 0.5 }),
        (3, GridBlockShape::Slab { height: 0.5 }),
        (4, GridBlockShape::Solid),
        (5, GridBlockShape::Stairs { steps: 4 }),
        (6, GridBlockShape::Slope),
        (7, GridBlockShape::BridgeDeck { thickness: 1. }),
    ] {
        if topology.is_hex() && matches!(shape, GridBlockShape::Slope) {
            continue;
        }
        let mut e = GridPaletteEntry::new(PaletteId::new(id).unwrap(), "block", shape);
        if id == 4 {
            e.nav_cover = GridCoverClass::Half;
        }
        palette.insert(e).unwrap();
    }
    GridMap3d::new(Vec3::splat(size), topology, palette).unwrap()
}
fn edit(map: &mut GridMap3d, a: P, b: P, id: u16) {
    let mut patch = GridMap3dPatch::new();
    if id == 0 {
        patch.clear_box(map, a, b).unwrap();
    } else {
        patch
            .fill_box(map, a, b, GridCellValue::new(PaletteId::new(id).unwrap()))
            .unwrap();
    }
    patch.apply(map).unwrap();
}
fn cell(map: &mut GridMap3d, p: P, id: u16) {
    edit(map, p, p, id);
}
fn span(a: i32, b: i32, floor_substeps: i64) -> TacticalSpanId {
    TacticalSpanId {
        column: ColumnCoord { a, b },
        floor_substeps,
    }
}
#[test]
fn stacked_decks_high_y_cover_peek_and_reverse_invalidation() {
    let mut map = fixture(1., GridTopology::Cube);
    edit(&mut map, P::new(-1, 0, -1), P::new(1, 0, 1), 1);
    cell(&mut map, P::new(0, 4, 0), 2);
    cell(&mut map, P::new(0, 4, -1), 7);
    cell(&mut map, P::new(-1, 4, 0), 1);
    cell(&mut map, P::new(0, 5000, 2), 1);
    cell(&mut map, P::new(1, 1, 0), 1);
    cell(&mut map, P::new(-1, 1, 0), 3);
    cell(&mut map, P::new(0, 1, 1), 4);
    cell(&mut map, P::new(2, 0, -1), 1);
    let rules = TacticalRules::default();
    let mut graph = TacticalGridGraph::build_from_map(&map, &rules);
    let start = span(0, 0, 8);
    assert_eq!(
        graph.span(start).unwrap().clearance,
        TacticalClearance::Bounded(28)
    );
    assert_eq!(
        graph.span(span(-1, 0, 12)).unwrap().clearance,
        TacticalClearance::Bounded(20)
    );
    assert_eq!(
        graph.span(span(0, 0, 40)).unwrap().clearance,
        TacticalClearance::Unbounded
    );
    assert!(graph.has_clearance(span(0, 2, 40008), u32::MAX));
    assert_eq!(
        graph.span(span(0, -1, 8)).unwrap().clearance,
        TacticalClearance::Bounded(24)
    );
    assert_eq!(graph.directional_cover(start, 0), (GridCoverClass::Full, 1));
    for d in [2, 3] {
        assert_eq!(graph.directional_cover(start, d), (GridCoverClass::Half, 0));
    }
    let edge = graph
        .neighbors(start)
        .iter()
        .find(|e| e.direction == 0)
        .unwrap();
    assert_eq!(
        (edge.move_kind, edge.cover, edge.corner_peek_mask),
        (TacticalMoveKind::StepUp(8), GridCoverClass::Full, 1)
    );
    assert!(!graph.line_of_sight(start, span(2, -1, 8), 6, None));
    assert!(graph.line_of_sight(start, span(2, -1, 8), 6, Some(0)));
    let bridge = span(0, 0, 40);
    assert!(
        graph
            .neighbors(span(-1, 0, 40))
            .iter()
            .any(|e| e.target == bridge)
    );
    cell(&mut map, P::new(0, 4, 0), 0);
    graph.update_dirty_columns(&map, &[start.column], &rules);
    assert!(graph.neighbors(span(-1, 0, 40)).is_empty());
    assert_eq!(graph, TacticalGridGraph::build_from_map(&map, &rules));
}
#[test]
fn axial_jump_launchers_refresh_at_maximum_reach() {
    let mut map = fixture(1., GridTopology::HexPointyPrism);
    let rules = TacticalRules {
        max_jump_gap: 2,
        ..Default::default()
    };
    cell(&mut map, P::new(-3, 0, 3), 1);
    cell(&mut map, P::new(0, 0, 0), 1);
    let mut graph = TacticalGridGraph::build_from_map(&map, &rules);
    let start = span(-3, 3, 8);
    let edge = graph.neighbors(start)[0];
    assert_eq!(edge.direction, 1);
    assert_eq!(
        edge.move_kind,
        TacticalMoveKind::JumpGap {
            horizontal: 2,
            dy_substeps: 0
        }
    );
    assert_eq!(graph.cost(&edge), 24);
    cell(&mut map, P::new(0, 0, 0), 0);
    graph.update_dirty_columns(&map, &[ColumnCoord::default()], &rules);
    assert!(graph.neighbors(start).is_empty());
}
fn point(x: f32, y: f32) -> Vec3 {
    Vec3::new(x, y, 1.5)
}
fn crosses(grid: &TiledNavMesh3d) -> bool {
    grid.find_path(point(1., 1.), point(11., 1.), 0.01)
        .is_some()
}
fn river() -> GridMap3d {
    let mut map = fixture(1., GridTopology::Cube);
    edit(&mut map, P::new(0, 0, 0), P::new(3, 0, 3), 1);
    edit(&mut map, P::new(8, 0, 0), P::new(11, 0, 3), 1);
    map
}
fn bridge(map: &mut GridMap3d, id: u16) {
    edit(map, P::new(4, 0, 0), P::new(7, 0, 3), id);
}
fn config() -> GridMapNavBridgeConfig {
    GridMapNavBridgeConfig {
        tile_size: 4.,
        ..Default::default()
    }
}
#[derive(Resource, Default)]
struct Observed(Vec<bool>);
fn plan(grid: Res<TiledNavMesh3d>, mut seen: ResMut<Observed>) {
    seen.0.push(crosses(&grid));
}
#[test]
fn fixed_tick_hydration_connects_and_invalidates_crossers() {
    let mut app = nav_app();
    app.init_resource::<Observed>()
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, plan.in_set(FixedSimSet::NavPlan))
        .unwrap();
    let entity = app.world_mut().unwrap().spawn((river(), config())).id();
    let step = |app: &mut App| {
        app.step_fixed(std::time::Duration::from_millis(16))
            .unwrap()
    };
    step(&mut app);
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 2);
    bridge(
        &mut app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(entity)
            .unwrap(),
        2,
    );
    step(&mut app);
    let grid = app.world().resource::<TiledNavMesh3d>();
    let path = grid.find_path(point(1., 1.), point(11., 1.), 0.01).unwrap();
    assert!(grid.is_path_current(&path));
    bridge(
        &mut app
            .world_mut()
            .unwrap()
            .get_mut::<GridMap3d>(entity)
            .unwrap(),
        0,
    );
    step(&mut app);
    let grid = app.world().resource::<TiledNavMesh3d>();
    assert!(!crosses(grid));
    assert!(!grid.is_path_current(&path));
    assert!(grid.find_nearest_point(point(6., 1.), 0.1).is_none());
    assert_eq!(app.world().resource::<Observed>().0, [false, false, true]);
    let state = app.world().get::<GridMapTacticalState>(entity).unwrap();
    assert_eq!(state.generation, 3);
    assert!(state.graph.span(span(5, 1, 8)).is_none());
    app.world_mut().unwrap().despawn(entity);
    step(&mut app);
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 0);
}
fn publish(
    state: &mut GridMapTacticalState,
    map: &mut GridMap3d,
    grid: &mut TiledNavMesh3d,
    config: GridMapNavBridgeConfig,
) {
    state
        .prepare(map, config, Vec3::ZERO, Default::default(), grid)
        .unwrap()
        .unwrap()
        .decide(map, true)
        .unwrap();
}
#[test]
fn mixed_withdrawal_rejection_and_aba_leave_previous_generation_intact() {
    let mut map = river();
    bridge(&mut map, 2);
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    publish(&mut state, &mut map, &mut grid, config());
    bridge(&mut map, 0);
    cell(&mut map, P::new(3, 0, 1), 0);
    let c = map.occupied_chunks().next().unwrap();
    let batch = state
        .prepare(&map, config(), Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap();
    assert!(crosses(batch.grid()));
    batch.decide(&mut map, false).unwrap();
    assert!(crosses(&grid));
    let batch = state
        .prepare(&map, config(), Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap();
    bridge(&mut map, 2);
    bridge(&mut map, 0);
    assert!(matches!(
        batch.decide(&mut map, true),
        Err(GridMapNavError::Stale)
    ));
    assert!(crosses(&grid));
    assert_eq!(state.generation, 1);
    assert!(
        map.chunk(c)
            .unwrap()
            .dirty
            .contains(ChunkDirtyDomains::NAV_TACTICAL)
    );
    publish(&mut state, &mut map, &mut grid, config());
    assert!(!crosses(&grid));
    assert_eq!(grid.tile_count(), 2);
    assert!(
        !map.chunk(c)
            .unwrap()
            .dirty
            .contains(ChunkDirtyDomains::NAV_TACTICAL)
    );
    assert!(
        map.chunk(c)
            .unwrap()
            .dirty
            .contains(ChunkDirtyDomains::PHYSICS_COLLIDER)
    );
}
#[test]
fn clearance_across_y_chunks_and_distinct_overpass_sheets() {
    let mut map = fixture(1., GridTopology::Cube);
    for y in [14, 18] {
        edit(
            &mut map,
            P::new(0, y, 0),
            P::new(7, y, 2),
            if y == 14 { 1 } else { 2 },
        );
    }
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    publish(&mut state, &mut map, &mut grid, config());
    for h in [15., 19.] {
        assert!(grid.find_path(point(1., h), point(7., h), 0.01).is_some());
    }
    assert!(
        grid.find_path(point(1., 15.), point(7., 19.), 0.01)
            .is_none()
    );
    edit(&mut map, P::new(3, 16, 0), P::new(4, 16, 2), 1);
    publish(&mut state, &mut map, &mut grid, config());
    assert!(grid.find_nearest_point(point(3.5, 15.), 0.1).is_none());
    assert!(grid.find_nearest_point(point(1., 15.), 0.1).is_some());
    assert!(
        grid.find_path(point(1., 15.), point(7., 15.), 0.01)
            .is_none()
    );
    assert!(
        grid.find_path(point(1., 19.), point(7., 19.), 0.01)
            .is_some()
    );
}
#[test]
fn half_meter_chunks_share_tiles_and_rebases_preserve_source_coordinates() {
    let mut map = fixture(0.5, GridTopology::Cube);
    edit(&mut map, P::new(-2, 0, 0), P::new(35, 0, 5), 1);
    let mut state = GridMapTacticalState::default();
    let mut grid = TiledNavMesh3d::default();
    let first = WorldOriginOffset3d {
        accumulated_offset: [64., 2., -16.],
        ..Default::default()
    };
    let second = WorldOriginOffset3d {
        accumulated_offset: [-128., -4., 32.],
        generation: 2,
        ..Default::default()
    };
    let local = |o: WorldOriginOffset3d| o.world_f64_to_local([0.; 3]);
    let mut batch = state
        .prepare(&map, Default::default(), local(first), first, &mut grid)
        .unwrap()
        .unwrap();
    batch.sync_world_origin(&second);
    batch.decide(&mut map, true).unwrap();
    assert_eq!(grid.tile_count(), 3);
    for x in [-1, 0, 1] {
        assert!(grid.tile(NavTileCoord::new(x, 0)).is_some());
    }
    let path = |grid: &TiledNavMesh3d| {
        grid.find_path(
            local(second) + point(-0.5, 0.5),
            local(second) + point(17., 0.5),
            0.01,
        )
    };
    assert!(path(&grid).is_some());
    edit(&mut map, P::new(16, 0, 0), P::new(16, 0, 5), 0);
    state
        .prepare(&map, Default::default(), local(second), second, &mut grid)
        .unwrap()
        .unwrap()
        .decide(&mut map, true)
        .unwrap();
    assert!(path(&grid).is_none());
    assert!(
        grid.find_nearest_point(local(second) + point(1., 0.5), 0.01)
            .is_some()
    );
}

#[test]
fn withdrawal_of_last_chunk_checks_rollback_epoch_and_releases_staged_batch() {
    let mut map = river();
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    publish(&mut state, &mut map, &mut grid, config());
    let unloaded = map.unload_chunk(GridChunkCoord::default()).unwrap();
    let batch = state
        .prepare(&map, config(), Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap();
    map.advance_rollback_epoch().unwrap();
    assert!(matches!(
        batch.decide(&mut map, true),
        Err(GridMapNavError::Stale)
    ));
    assert_eq!(grid.tile_count(), 2);
    assert!(grid.provisional_view().is_none());
    publish(&mut state, &mut map, &mut grid, config());
    assert_eq!(grid.tile_count(), 0);
    assert!(state.graph.column(ColumnCoord::default()).is_none());
    assert!(map.reload_chunks(unloaded).is_err());
}

#[test]
fn fractional_boundaries_clip_faces_and_moving_the_root_retires_old_bounds() {
    let mut map = fixture(1., GridTopology::Cube);
    edit(&mut map, P::new(0, 0, 0), P::new(6, 0, 2), 1);
    let cfg = GridMapNavBridgeConfig {
        tile_size: 2.5,
        ..Default::default()
    };
    let mut grid = cfg.create_grid().unwrap();
    let mut state = GridMapTacticalState::default();
    publish(&mut state, &mut map, &mut grid, cfg);
    let path =
        |g: &TiledNavMesh3d, x: f32| g.find_path(point(x + 0.5, 1.), point(x + 6.5, 1.), 0.01);
    assert!(path(&grid, 0.).is_some());
    state
        .prepare(&map, cfg, Vec3::X * 20.25, Default::default(), &mut grid)
        .unwrap()
        .unwrap()
        .decide(&mut map, true)
        .unwrap();
    assert!(path(&grid, 0.).is_none());
    assert!(path(&grid, 20.25).is_some());
    assert!(grid.tile(NavTileCoord::default()).is_none());
}

#[test]
fn profile_rejects_steep_slopes_and_stairs_only_publish_treads() {
    let mut map = fixture(1., GridTopology::Cube);
    cell(&mut map, P::new(0, 0, 0), 5);
    cell(&mut map, P::new(2, 0, 0), 6);
    let cfg = GridMapNavBridgeConfig {
        agent_profile: NavMeshProfile::new(0.2, 1.4, 0.4, 0.4).unwrap(),
        ..config()
    };
    let mut grid = cfg.create_grid().unwrap();
    let mut state = GridMapTacticalState::default();
    publish(&mut state, &mut map, &mut grid, cfg);
    let mesh = grid.tile(NavTileCoord::default()).unwrap().mesh();
    assert_eq!(mesh.agent_profile(), cfg.agent_profile);
    assert_eq!(mesh.triangles().len(), 8);
    assert!(
        grid.find_nearest_point(Vec3::new(2.5, 0.5, 0.5), 0.01)
            .is_none()
    );
    for i in 0..4 {
        let p = Vec3::new(0.5, (i as f32 + 1.) / 4., (i as f32 + 0.5) / 4.);
        assert!(grid.find_nearest_point(p, 0.01).is_some());
    }
}

#[test]
fn hex_tiles_cover_translated_negative_axial_chunks() {
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut map = fixture(1., topology);
        let p = P::new(-18, 0, 19);
        cell(&mut map, p, 1);
        let mut grid = config().create_grid().unwrap();
        let mut state = GridMapTacticalState::default();
        let translation = Vec3::new(1., 2., 3.);
        state
            .prepare(&map, config(), translation, Default::default(), &mut grid)
            .unwrap()
            .unwrap()
            .decide(&mut map, true)
            .unwrap();
        let center = topology.local_origin(p, Vec3::ONE).unwrap();
        let top = translation + Vec3::from_array(center.map(|v| v as f32)) + Vec3::Y;
        assert!(
            grid.find_nearest_point(top, 0.01).is_some(),
            "{topology:?} {top}"
        );
        cell(&mut map, p, 0);
        state
            .prepare(&map, config(), translation, Default::default(), &mut grid)
            .unwrap()
            .unwrap()
            .decide(&mut map, true)
            .unwrap();
        assert_eq!(grid.tile_count(), 0);
    }
}

fn external_change(change: impl FnOnce(&mut nara_ecs::World), conflict: bool) {
    let mut app = App::new();
    app.insert_resource(config().create_grid().unwrap())
        .unwrap();
    app.add_plugins((
        GridMap3dPlugin,
        TiledNavMesh3dPlugin::default(),
        GridMap3dNavBridgePlugin,
    ))
    .unwrap();
    let entity = app.world_mut().unwrap().spawn((river(), config())).id();
    let step = |app: &mut App| {
        app.step_fixed(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap()
    };
    step(&mut app);
    step(&mut app);
    let world = app.world_mut().unwrap();
    world.clear_trackers();
    change(world);
    step(&mut app);
    let state = app.world().get::<GridMapTacticalState>(entity).unwrap();
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 2);
    if conflict {
        assert!(matches!(
            state.last_error,
            Some(GridMapNavError::TileConflict(_))
        ));
        assert_eq!(state.generation, 1);
    } else {
        assert!(state.last_error.is_none());
        assert_eq!(state.generation, 2);
    }
}
#[test]
fn removed_owned_tile_rebuilds_without_map_edit() {
    external_change(
        |w| {
            w.resource_mut::<TiledNavMesh3d>()
                .remove_tile(NavTileCoord::default())
                .unwrap();
        },
        false,
    );
}
#[test]
fn replaced_grid_rebuilds_without_map_edit() {
    external_change(
        |w| w.insert_resource(config().create_grid().unwrap()),
        false,
    );
}
#[test]
fn external_replacement_conflicts_without_map_edit() {
    external_change(
        |w| {
            let mut grid = w.resource_mut::<TiledNavMesh3d>();
            let coord = NavTileCoord::default();
            let tile = grid.tile(coord).unwrap().clone();
            grid.insert_tile(coord, tile).unwrap();
        },
        true,
    );
}

#[test]
fn cumulative_sparse_ranges_reject_before_publication() {
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    let mut map = river();
    publish(&mut state, &mut map, &mut grid, config());
    let owner = grid.view().tile_owner(NavTileCoord::default().into());
    let mut sparse = fixture(48., GridTopology::Cube);
    for x in [0, 48] {
        cell(&mut sparse, P::new(x, 0, 0), 1);
    }
    assert!(matches!(
        state.prepare(&sparse, config(), Vec3::ZERO, Default::default(), &mut grid),
        Err(GridMapNavError::Tile(nara_nav::NavTileError::TooLarge))
    ));
    assert_eq!(state.generation, 1);
    assert_eq!(grid.tile_count(), 2);
    assert_eq!(
        grid.view().tile_owner(NavTileCoord::default().into()),
        owner
    );
    assert!(grid.provisional_view().is_none());
}

#[test]
fn rebased_prepare_defers_projection_until_acceptance() {
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    let mut map = river();
    publish(&mut state, &mut map, &mut grid, config());
    let before = grid.view();
    let offset = WorldOriginOffset3d {
        accumulated_offset: [64., 32., 0.],
        ..Default::default()
    };
    cell(&mut map, P::new(0, 4, 0), 1);
    for accept in [false, true] {
        let batch = state
            .prepare(
                &map,
                config(),
                offset.world_f64_to_local([0.; 3]),
                offset,
                &mut grid,
            )
            .unwrap()
            .unwrap();
        assert_eq!(batch.grid().view().origin(), before.origin());
        assert_eq!(batch.grid().view().pose_revision(), before.pose_revision());
        batch.decide(&mut map, accept).unwrap();
        assert_eq!(
            grid.view().pose_revision().0,
            before.pose_revision().0 + u64::from(accept)
        );
        assert_eq!(grid.view().origin().x, if accept { 64. } else { 0. });
    }
}

#[test]
fn nav_budget_rejects_quadratic_tactical_edges_before_allocation() {
    let mut config = config();
    config.tactical_rules.max_step_up = 32768;
    config.tactical_rules.max_drop_down = 32768;
    let mut map = fixture(1., GridTopology::Cube);
    let mut deck = GridPaletteEntry::new(PaletteId::new(8).unwrap(), "deck", GridBlockShape::Solid);
    deck.solid_collider = false;
    deck.walkable_nav = true;
    map.insert_palette_entry(deck).unwrap();
    edit(&mut map, P::default(), P::new(1, 0, 0), 8);
    let mut grid = config.create_grid().unwrap();
    let mut state = GridMapTacticalState::default();
    publish(&mut state, &mut map, &mut grid, config);
    let graph = state.graph.clone();
    let before = grid.view();
    let coord = NavTileCoord::default();
    let chunk = GridChunkCoord::default();
    let token = *state.token(chunk).unwrap();
    edit(&mut map, P::new(0, 1, 0), P::new(1, 63, 0), 8);
    let dirty = map.chunk(chunk).unwrap().dirty;
    for reset in [true, false] {
        let mut next = config;
        if reset {
            next.owner_id += 1;
        }
        for budget in [
            TacticalBuildBudget {
                bytes: 1,
                ..Default::default()
            },
            TacticalBuildBudget {
                candidate_pairs: 64,
                ..Default::default()
            },
            TacticalBuildBudget {
                edges: 64,
                ..Default::default()
            },
            TacticalBuildBudget {
                floors: 64,
                ..Default::default()
            },
        ] {
            assert!(matches!(
                state.prepare_with_budget(
                    &map,
                    next,
                    Vec3::ZERO,
                    Default::default(),
                    &mut grid,
                    budget
                ),
                Err(GridMapNavError::Tile(nara_nav::NavTileError::TooLarge))
            ));
            assert_eq!(state.graph, graph);
            assert_eq!(state.generation, 1);
            assert_eq!(state.token(chunk), Some(&token));
            assert_eq!(map.chunk(chunk).unwrap().dirty, dirty);
            assert_eq!(grid.view().topology_revision(), before.topology_revision());
            assert_eq!(
                grid.view().tile_owner(coord.into()),
                before.tile_owner(coord.into())
            );
            assert!(
                grid.find_nearest_point(Vec3::new(0.5, 1., 0.5), 0.05)
                    .is_some()
            );
            assert!(grid.provisional_view().is_none());
        }
    }

    // The full audit fixture passes the patch and tile-range limits. Admission
    // must stop while counting links, before materializing 33,554,432 edges.
    edit(&mut map, P::new(0, 64, 0), P::new(1, 4095, 0), 8);
    assert_eq!(map.cells().count(), 8192);
    assert_eq!(map.occupied_chunks().count(), 256);
    assert!(matches!(
        state.prepare(&map, config, Vec3::ZERO, Default::default(), &mut grid),
        Err(GridMapNavError::Tile(nara_nav::NavTileError::TooLarge))
    ));
    assert_eq!(state.graph, graph);
    assert_eq!(grid.view().topology_revision(), before.topology_revision());
}

fn nav_app() -> App {
    let mut app = App::new();
    app.insert_resource(config().create_grid().unwrap())
        .unwrap();
    app.add_plugin(GridMap3dPlugin).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    app.add_plugin(GridMap3dNavBridgePlugin).unwrap();
    app
}

#[test]
fn navigation_follows_ancestor_edits_through_transformless_relays() {
    use nara_scene::spatial::{ChildOf, Transform};
    let mut app = nav_app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(16., 0., 0.)).id();
    let relay = world.spawn(ChildOf(parent)).id();
    world.spawn((
        river(),
        config(),
        ChildOf(relay),
        Transform::from_xyz(4., 0., 0.),
    ));
    for x in [16., 32.] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(parent)
            .unwrap()
            .translation
            .x = x;
        app.step_fixed(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        let grid = app.world().resource::<TiledNavMesh3d>();
        assert_eq!(grid.tile_count(), 2);
        assert!(grid.find_nearest_point(point(x + 5., 1.), 0.05).is_some());
        assert!(grid.find_nearest_point(point(5., 1.), 0.05).is_none());
    }
}

#[test]
fn disabled_map_can_shrink_and_return_after_another_owner_claims_its_tile() {
    use nara_ecs::Disabled;
    let mut app = nav_app();
    let owner = app.world_mut().unwrap().spawn((river(), config())).id();
    let step = |app: &mut App| {
        app.step_fixed(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap()
    };
    step(&mut app);
    app.world_mut().unwrap().entity_mut(owner).insert(Disabled);
    step(&mut app);
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 0);
    let world = app.world_mut().unwrap();
    edit(
        &mut world.get_mut::<GridMap3d>(owner).unwrap(),
        P::new(8, 0, 0),
        P::new(11, 0, 3),
        0,
    );
    let mut other = river();
    edit(&mut other, P::default(), P::new(3, 0, 3), 0);
    world.spawn((
        other,
        GridMapNavBridgeConfig {
            owner_id: 2,
            ..config()
        },
    ));
    step(&mut app);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Disabled>();
    step(&mut app);
    let world = app.world();
    let state = world.get::<GridMapTacticalState>(owner).unwrap();
    assert!(state.last_error.is_none(), "{:?}", state.last_error);
    assert_eq!(world.resource::<TiledNavMesh3d>().tile_count(), 2);
}

#[test]
fn nav_tiles_succeed_when_render_only_load_exceeds_full_bake_budget() {
    for topology in [GridTopology::Cube, GridTopology::HexPointyPrism] {
        let mut pal = GridCellPalette::for_topology(topology);
        pal.insert(GridPaletteEntry::new(
            PaletteId::new(1).unwrap(),
            "floor",
            GridBlockShape::Solid,
        ))
        .unwrap();
        let mut decor = GridPaletteEntry::new(
            PaletteId::new(2).unwrap(),
            "heavy_decor",
            GridBlockShape::Stairs { steps: 255 },
        );
        decor.walkable_nav = false;
        decor.solid_collider = false;
        pal.insert(decor).unwrap();

        let mut map = GridMap3d::new(Vec3::splat(2.), topology, pal).unwrap();
        let mut patch = GridMap3dPatch::new();
        for p in (0..CHUNK_VOLUME)
            .map(|i| GridChunkCoord::default().cell(i).unwrap())
            .filter(|p| (p.x + p.y + p.z) % 2 == 0)
            .take(1000)
        {
            patch
                .set_cell(&map, p, GridCellValue::new(PaletteId::new(2).unwrap()))
                .unwrap();
        }
        patch
            .set_cell(
                &map,
                P::new(1, 0, 2),
                GridCellValue::new(PaletteId::new(1).unwrap()),
            )
            .unwrap();
        patch.apply(&mut map).unwrap();

        let snap = map.snapshot(GridChunkCoord::default()).unwrap();
        assert!(matches!(
            bake_chunk(&snap),
            Err(GridMap3dError::BakeBudgetExceeded(_))
        ));

        let mut grid = config().create_grid().unwrap();
        let mut state = GridMapTacticalState::default();
        publish(&mut state, &mut map, &mut grid, config());
        assert!(grid.tile_count() >= 1, "{topology:?}");
    }
}

#[test]
fn transient_links_survive_rejected_terrain_and_nav_configuration_changes() {
    let mut map = river();
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    publish(&mut state, &mut map, &mut grid, config());
    let link = DynamicTacticalEdge {
        id: DynamicTacticalEdgeId(1),
        from: span(3, 1, 8),
        to: span(8, 1, 8),
        move_kind: TacticalMoveKind::Walk,
        bidirectional: true,
    };
    state.graph.add_dynamic_edge(link).unwrap();
    let mut revised = config();
    revised.tactical_rules.diagonals = true;
    publish(&mut state, &mut map, &mut grid, revised);
    assert_eq!(state.graph.dynamic_edges()[&link.id], link);
    cell(&mut map, P::new(3, 0, 1), 0);
    state
        .prepare(&map, revised, Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap()
        .decide(&mut map, false)
        .unwrap();
    assert!(
        state
            .graph
            .edges_from(link.to)
            .any(|e| e.target == link.from)
    );
    publish(&mut state, &mut map, &mut grid, revised);
    assert!(state.graph.dynamic_edges().is_empty());
}

#[test]
fn committed_pruning_is_ordered_survives_rejection_and_clears_on_next_commit() {
    let mut map = river();
    let mut state = GridMapTacticalState::default();
    let mut grid = config().create_grid().unwrap();
    publish(&mut state, &mut map, &mut grid, config());
    for (id, x) in [(7, 3), (4, 2), (1, 3)] {
        state
            .graph
            .add_dynamic_edge(DynamicTacticalEdge {
                id: DynamicTacticalEdgeId(id),
                from: span(x, 1, 8),
                to: span(8, 1, 8),
                move_kind: TacticalMoveKind::Walk,
                bidirectional: id != 1,
            })
            .unwrap();
    }
    cell(&mut map, P::new(3, 0, 1), 0);
    publish(&mut state, &mut map, &mut grid, config());
    let pruned = [DynamicTacticalEdgeId(1), DynamicTacticalEdgeId(7)];
    assert_eq!(state.last_pruned_dynamic_edges, pruned);
    assert_eq!(state.graph.dynamic_edges().len(), 1);
    cell(&mut map, P::new(2, 0, 1), 0);
    state
        .prepare(&map, config(), Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap()
        .decide(&mut map, false)
        .unwrap();
    assert_eq!(state.last_pruned_dynamic_edges, pruned);
    let stale = state
        .prepare(&map, config(), Vec3::ZERO, Default::default(), &mut grid)
        .unwrap()
        .unwrap();
    cell(&mut map, P::new(2, 0, 1), 1);
    assert!(matches!(
        stale.decide(&mut map, true),
        Err(GridMapNavError::Stale)
    ));
    assert_eq!(state.last_pruned_dynamic_edges, pruned);
    publish(&mut state, &mut map, &mut grid, config());
    assert!(state.last_pruned_dynamic_edges.is_empty());
    assert!(
        state
            .graph
            .dynamic_edges()
            .contains_key(&DynamicTacticalEdgeId(4))
    );
}
