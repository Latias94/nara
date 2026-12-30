use nara_core::Vec2;
use nara_nav::{
    GridCell, GridNav2d, NavMesh2dAsset, NavMesh2dQuery, NavQueryFilter,
    hodox::{
        self,
        filter::{NavAreaId, NavAreaMask},
        identity::{AgentProfile, TileCoord, WallClearanceConvention},
        verim::DVec2,
    },
    hodox_cook::{self as cook, TileGridSpec, TilemapMeshMode},
};
use std::sync::Arc;

fn crosses(world: &hodox::NavWorld2d) -> bool {
    let filter =
        hodox::filter::NavQueryFilter::new(AgentProfile::humanoid_default(), NavAreaMask::ALL);
    world.view().query().find_path(
        DVec2::new(0.5, 0.5),
        DVec2::new(3.5, 0.5),
        filter,
        hodox::QueryBudget(1000),
        &mut hodox::QueryScratch::with_capacity(256, 128),
        &mut hodox::PathOutput2d::with_capacity(64),
    ) == hodox::SearchOutcome::Complete
}

#[test]
fn incremental_gate_matches_full_compile_and_checkpoint_v2() {
    let spec = TileGridSpec::origin_zero(2.);
    for mode in [TilemapMeshMode::GreedyRectMerged, TilemapMeshMode::PerCell] {
        let mut map = cook::Tilemap2d::from_bool_grid(4, 2, 1., &[true; 8], None);
        let initial = cook::compile_tilemap_2d(&map, spec, mode).unwrap();
        let mut world = cook::mount_bundle_2d(&initial).unwrap();
        assert!(crosses(&world));
        let compile = |map: &cook::Tilemap2d, x: usize| {
            let chunk = cook::TilemapChunk2d {
                coord: TileCoord(x as i32, 0),
                width: 2,
                height: 2,
                cell_size: map.cell_size,
                cells: [0, 1, 4, 5].map(|i| map.cells[i + 2 * x]).to_vec(),
                layer_id: 0,
                profile: map.profile,
                wall_clearance: map.wall_clearance,
                area_costs: map.area_costs,
            };
            cook::compile_tilemap_2d_tile(&chunk, spec, mode).unwrap()
        };
        let mut tiles = [compile(&map, 0), compile(&map, 1)];
        for open in [false, true] {
            map.cells[1] = open.then_some(NavAreaId::DEFAULT);
            map.cells[5] = None;
            tiles[0] = compile(&map, 0);
            let seams = cook::reconcile_tilemap_seams_2d(&tiles).unwrap();
            assert_eq!(seams.len(), usize::from(open));
            let mut tx = world.begin_transaction();
            cook::apply_tilemap_tiles_2d(
                &mut tx,
                &[&tiles[0]],
                &seams.values().cloned().collect::<Vec<_>>(),
            )
            .unwrap();
            world.commit(tx).unwrap();
            assert_eq!(crosses(&world), open);
            let full = cook::compile_tilemap_2d(&map, spec, mode).unwrap();
            assert_eq!(seams, full.seams);
            let bytes = cook::export_checkpoint_2d(&world, &full)
                .unwrap()
                .encode()
                .unwrap();
            assert!(bytes.starts_with(b"HODXCP\x02\0"));
            let cp = cook::PortableCheckpoint::decode(&bytes).unwrap();
            assert_eq!(cp.encode().unwrap(), bytes);
            let restored = cook::restore_checkpoint_2d(&cp, &full).unwrap();
            assert_eq!(restored.digest(), world.digest());
            assert_eq!(crosses(&restored), open);
            world = restored;
            let mut grid = GridNav2d::new(4, 2, 1., Vec2::ZERO).unwrap();
            grid.set_blocked(GridCell::new(1, 0), !open);
            grid.set_blocked(GridCell::new(1, 1), true);
            let asset = grid
                .compile_nav_mesh(1, spec, mode, map.profile, map.wall_clearance)
                .unwrap();
            assert_eq!(asset.digest(), full.digest().unwrap());
            let query = NavMesh2dQuery::new(Arc::new(asset)).unwrap();
            assert_eq!(
                query
                    .find_path(
                        Vec2::splat(0.5),
                        Vec2::new(3.5, 0.5),
                        &NavQueryFilter::default()
                    )
                    .is_some(),
                open
            );
        }
    }
}

#[test]
fn axial_hex_maps_mount_as_runtime_surfaces() {
    for orientation in [cook::HexOrientation::Pointy, cook::HexOrientation::Flat] {
        let map = cook::HexTilemap2d {
            orientation,
            origin: [0.; 2],
            radius: 1.,
            cells: vec![([0, 0], NavAreaId::DEFAULT), ([1, 0], NavAreaId::DEFAULT)],
            profile: AgentProfile::humanoid_default(),
            wall_clearance: WallClearanceConvention::SolidBoundary,
            area_costs: [1.; hodox::filter::AREA_COUNT],
        };
        let bundle = cook::compile_hex_tilemap_2d(&map, TileGridSpec::new([-4.; 2], 8.)).unwrap();
        let query =
            NavMesh2dQuery::new(Arc::new(NavMesh2dAsset::from_bundle(bundle).unwrap())).unwrap();
        let end = match orientation {
            cook::HexOrientation::Pointy => Vec2::new(3f32.sqrt(), 0.),
            cook::HexOrientation::Flat => Vec2::new(1.5, 3f32.sqrt() / 2.),
        };
        assert!(
            query
                .find_path(Vec2::ZERO, end, &NavQueryFilter::default())
                .is_some()
        );
    }
}

#[test]
fn grid_mesh_preserves_explicit_profile_and_clearance() {
    let grid = GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    let profile = AgentProfile::new(0.625, 1.75, 0.25, 0.75).unwrap();
    for clearance in [
        WallClearanceConvention::SolidBoundary,
        WallClearanceConvention::ErodedAgentCenter,
    ] {
        let asset = grid
            .compile_nav_mesh(
                1,
                TileGridSpec::origin_zero(4.),
                TilemapMeshMode::GreedyRectMerged,
                profile,
                clearance,
            )
            .unwrap();
        assert_eq!(asset.agent_profile(), profile);
        assert_eq!(asset.agent_profile().radius(), 0.625);
        assert_eq!(asset.wall_clearance(), clearance);
    }
}
