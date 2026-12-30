use nara_asset::tilemap::{TileDefinition, TilemapMutationLog};
use nara_core::Vec2;
use nara_nav::{
    hodox_avoid as avoid,
    hodox_grid::{self as h, GridCell as Cell, verim::DVec2},
    prelude::*,
};
use std::sync::Arc;

struct Zone;
impl h::GridRule for Zone {
    fn access(&self, _: &h::ChunkedGrid, c: Cell) -> h::CellAccess {
        match c.x {
            1 => h::CellAccess::PassThroughOnly,
            2 => h::CellAccess::StopOnEnter,
            _ => h::CellAccess::Passable,
        }
    }
}

#[test]
fn local_costs_visibility_and_replay() {
    let mut grid = GridNav2d::new(5, 3, 2., Vec2::splat(-1.)).unwrap();
    let raw = grid.as_hodox_grid();
    assert_eq!(raw.chunk_size(), 5);
    assert_eq!(
        raw.get_cell(Cell::new(4, 2)),
        Some(h::CellData {
            blocked: false,
            opaque: false,
            cost: 10,
            area_mask: 1
        })
    );
    assert_eq!(
        raw.get_cell(Cell::new(0, 3)),
        Some(h::CellData {
            blocked: true,
            opaque: true,
            cost: 10,
            area_mask: 0
        })
    );
    let a = GridCell::new(0, 1);
    let b = GridCell::new(4, 1);
    let mut scratch = GridScratch::with_capacity(15);
    let range = grid.compute_reachable(a, 20, 1, &mut scratch).unwrap();
    assert_eq!(range.cost(Cell::new(2, 1)), Some(20));
    assert_eq!(range.cost(Cell::new(3, 1)), None);
    let zone = grid
        .compute_reachable_with_rule(a, 100, &Zone, &mut scratch)
        .unwrap();
    assert!(!zone.can_stop(Cell::new(1, 1)));
    assert!(zone.can_stop(Cell::new(2, 1)));
    assert_eq!(zone.cost(Cell::new(3, 1)), None);
    let snapshot = grid.capture_snapshot();
    let before = grid.digest();
    let mut results = Vec::new();
    for _ in 0..2 {
        assert!(grid.has_line_of_sight(a, b));
        assert!(grid.set_rect_opaque(GridCell::new(2, 0), GridCell::new(2, 2), true));
        assert!(!grid.has_line_of_sight(a, b));
        assert!(grid.is_walkable(GridCell::new(2, 1), 1));
        let mut visible = Vec::new();
        grid.compute_fov_into(a, 6, &mut visible).unwrap();
        assert!(visible.contains(&Cell::new(2, 1)));
        assert!(!visible.contains(&Cell::new(3, 1)));
        assert!(visible.iter().all(|c| c.y < 3));
        grid.set_cost(GridCell::new(2, 1), 100);
        let astar = grid.find_path_astar(a, b, Default::default()).unwrap();
        assert_eq!(astar.total_cost, 48);
        assert_eq!(
            grid.find_path_jps(a, b, Default::default()),
            Some(astar.clone())
        );
        results.push((grid.digest(), astar, visible));
        let rev = grid.revision();
        assert!(grid.restore_snapshot(&snapshot));
        assert_eq!(grid.revision(), rev + 1);
        assert_eq!(grid.digest(), before);
    }
    assert_ne!(results[0].0, before);
    assert_eq!(results[0], results[1]);
}

#[test]
fn fixed_buffers_are_allocation_free_and_report_shortage() {
    let grid = GridNav2d::new(16, 16, 1., Vec2::ZERO).unwrap();
    let (a, b) = (GridCell::new(0, 0), GridCell::new(15, 15));
    let mut scratch = GridScratch::with_capacity(256);
    let mut out = Vec::with_capacity(32);
    let mut short = Vec::with_capacity(1);
    let mut range = h::ReachableRange::with_capacity(256);
    let mut field = GridFlowField::with_capacity(256);
    let mut visible = Vec::with_capacity(256);
    let mut walls = Vec::with_capacity(64);
    let allocations = allocation_counter::measure(|| {
        grid.compute_fov_with_scratch_into(a, 16, &mut scratch, &mut visible)
            .unwrap();
        assert_eq!(visible.len(), 256);
        grid.extract_wall_segments_with_scratch_into(a, b, &mut scratch, &mut walls)
            .unwrap();
        assert_eq!(walls.len(), 4);
        for diagonal in [true, false] {
            let opts = GridPathOptions {
                diagonal,
                ..Default::default()
            };
            let astar = grid
                .find_path_astar_into(a, b, opts, &mut scratch, &mut out)
                .unwrap()
                .unwrap();
            let jps = grid
                .find_path_jps_into(a, b, opts, &mut scratch, &mut out)
                .unwrap()
                .unwrap();
            assert_eq!(astar.total_cost, jps.total_cost);
            assert_eq!(jps.total_cost, if diagonal { 210 } else { 300 });
            assert_eq!(out.first(), Some(&a));
            assert_eq!(out.last(), Some(&b));
            assert_eq!(
                grid.find_path_astar_into(a, b, opts, &mut scratch, &mut short),
                Err(h::GridError::ScratchTooSmall)
            );
        }
        let opts = GridPathOptions {
            max_expansions: 0,
            ..Default::default()
        };
        assert_eq!(
            grid.find_path_jps_into(a, a, opts, &mut scratch, &mut out)
                .unwrap()
                .unwrap()
                .expansions,
            0
        );
        assert_eq!(
            grid.find_path_astar_into(a, b, opts, &mut scratch, &mut out),
            Err(h::GridError::InvalidBudget)
        );
        let rule = h::AreaMaskRule::default();
        h::compute_reachable_into(
            grid.as_hodox_grid(),
            Cell::default(),
            210,
            &rule,
            Default::default(),
            &mut scratch,
            &mut range,
        )
        .unwrap();
        h::compute_flow_field_into(
            grid.as_hodox_grid(),
            &[Cell::new(15, 15)],
            None,
            210,
            &rule,
            Default::default(),
            &mut scratch,
            &mut field,
        )
        .unwrap();
        assert_eq!(
            range.cost(Cell::new(15, 15)),
            field.integration_cost(Cell::default())
        );
    });
    assert_eq!(allocations.count_total, 0);
}

#[test]
fn flow_drives_orca_against_extracted_walls() {
    use avoid::{
        AvoidAgentId, AvoidAgentInput, AvoidBatchScratch, AvoidOutcome, WallClearanceConvention,
        WallSegment, verim::Vec2 as V,
    };
    let grid = GridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
    let goal = GridCell::new(4, 1);
    let agent = GridCell::new(3, 1);
    let field = grid.build_flow_field(&[goal], 1);
    let position = grid.cell_to_world(agent).unwrap();
    let dir = field.sample_blended_world_direction(&grid, position);
    assert_eq!(dir, Vec2::X);
    assert!(field.as_hodox_flow_field().is_goal(Cell::new(4, 1)));
    let mut segments = Vec::new();
    grid.extract_wall_segments_into(GridCell::default(), GridCell::new(4, 2), &mut segments)
        .unwrap();
    assert_eq!(segments.len(), 4);
    let walls: Vec<_> = segments
        .iter()
        .map(|wall| {
            WallSegment::new(
                wall.try_rebase_f32(DVec2::ZERO).unwrap(),
                WallClearanceConvention::SolidBoundary,
            )
        })
        .collect();
    let agents = [AvoidAgentInput::new(
        AvoidAgentId(1),
        V::new(position.x, position.y),
        0.25,
        2.,
        1.,
    )
    .preferred_velocity(V::new(dir.x, dir.y) * 2.)];
    let mut scratch = AvoidBatchScratch::with_capacity(1, 0, walls.len());
    let mut out = [AvoidOutcome::Feasible(V::ZERO)];
    let info = allocation_counter::measure(|| {
        avoid::solve_orca_batch(&agents, &[], &walls, 1. / 60., &mut scratch, &mut out).unwrap()
    });
    assert_eq!(info.count_total, 0);
    assert_eq!(out[0], AvoidOutcome::Feasible(V::new(1.25, 0.)));
}

#[test]
fn streamed_seams_and_tilemap_rollback_publish_both_views() {
    for (w, h) in [(4, 4), (5, 3), (65, 3)] {
        let mut nav = PartitionedGridNav2d::new(w, h, 1., Vec2::ZERO).unwrap();
        let left = NavChunkCoord2d::new(-1, 0);
        let right = NavChunkCoord2d::default();
        for coord in [left, right] {
            nav.mount_open_chunk(coord).unwrap();
        }
        if w == h {
            assert!(Arc::ptr_eq(
                &nav.chunk(left).unwrap().as_hodox_grid().resident_chunks()
                    [&h::ChunkCoord::default()],
                &nav.as_hodox_grid().resident_chunks()[&h::ChunkCoord::new(-1, 0)]
            ));
        }
        let (a, b) = (Cell::new(-2, 1), Cell::new(2, 1));
        let astar = nav.find_path_astar(a, b, Default::default()).unwrap();
        assert_eq!(astar.total_cost, 40);
        assert_eq!(
            nav.find_path_jps(a, b, Default::default()).unwrap().cells,
            astar.cells
        );
        assert_eq!(nav.build_flow_field(&[b], 1).integration_cost(a), Some(40));
        assert_eq!(
            nav.compute_reachable(a, 40, 1, &mut GridScratch::with_capacity(128))
                .unwrap()
                .cost(b),
            Some(40)
        );
        let mut visible = Vec::new();
        nav.compute_fov_into(a, 5, &mut visible).unwrap();
        assert!(visible.contains(&b));
        assert!(nav.has_line_of_sight(a, b));
        let saved = nav.capture_snapshot();
        let digest = nav.digest();
        let seam = Cell::new(0, 1);
        nav.edit_chunk(right, |chunk| {
            chunk.set_rect_opaque(GridCell::new(0, 0), GridCell::new(0, h - 1), true)
        })
        .unwrap();
        nav.compute_fov_into(a, 5, &mut visible).unwrap();
        assert!(!visible.contains(&b));
        assert!(!nav.has_line_of_sight(a, b));
        assert!(nav.set_cost(seam, 33));
        assert!(nav.set_area_mask(seam, 2));
        assert_eq!(nav.as_hodox_grid().get_cell(seam).unwrap().cost, 33);
        assert!(!nav.is_walkable(seam, 1));
        nav.unmount_chunk(right).unwrap();
        assert!(!nav.is_walkable(b, 1) && nav.is_opaque(b));
        nav.restore_snapshot(&saved);
        assert_eq!(nav.digest(), digest);
        assert!(nav.has_line_of_sight(a, b));
        let log = TilemapMutationLog::new(Vec2::ONE);
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        log.record((-1, 1), solid);
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 9);
        assert_eq!(log.revisions().nav.last_scanned_cells, 9);
        assert_eq!(log.revisions().nav_rev, log.revisions().edit_revision);
        assert_eq!(nav.chunk(left).unwrap().revision(), 6);
        assert_eq!(nav.chunk(right).unwrap().revision(), 3);
        assert!(
            !nav.chunk(right)
                .unwrap()
                .is_walkable(GridCell::new(0, 1), 1)
        );
        assert!(!nav.is_walkable(seam, 1));
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 0);
        let blocked = nav.digest();
        let checkpoint = log.checkpoint();
        log.record((-1, 1), TileDefinition::default());
        assert!(nav.update_tilemap_region(&log, f32::NAN).is_err());
        assert_eq!(nav.digest(), blocked);
        assert_ne!(log.revisions().nav_rev, log.revisions().edit_revision);
        nav.update_tilemap_region(&log, 1.).unwrap();
        assert_eq!(nav.digest(), digest);
        log.restore(&checkpoint);
        nav.update_tilemap_region(&log, 1.).unwrap();
        assert_eq!(nav.digest(), blocked);
        assert!(!nav.is_walkable(seam, 1));
    }
}

#[test]
fn shared_pages_evict_only_after_the_last_resident_and_failed_sync_is_atomic() {
    let mut nav = PartitionedGridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
    let (a, b) = (NavChunkCoord2d::default(), NavChunkCoord2d::new(1, 0));
    nav.mount_open_chunk(a).unwrap();
    nav.mount_open_chunk(b).unwrap();
    nav.unmount_chunk(a).unwrap();
    assert!(!nav.is_walkable(Cell::new(4, 1), 1));
    assert!(nav.is_opaque(Cell::new(4, 1)));
    assert!(nav.is_walkable(Cell::new(5, 1), 1));
    nav.unmount_chunk(b).unwrap();
    assert!(nav.as_hodox_grid().resident_chunks().is_empty());
    nav.mount_open_chunk(a).unwrap();
    nav.mount_chunk(
        NavChunkCoord2d::new(i32::MAX, 0),
        GridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap(),
    )
    .unwrap();
    let log = TilemapMutationLog::new(Vec2::ONE);
    log.record(
        (0, 0),
        TileDefinition {
            solid: true,
            ..Default::default()
        },
    );
    let before = (nav.revision(), nav.digest());
    assert!(nav.update_tilemap_region(&log, 0.).is_err());
    assert_eq!(before, (nav.revision(), nav.digest()));
    assert_eq!(log.revisions().nav_rev, 0);
    assert_eq!(nav.chunk(a).unwrap().revision(), 0);
}

#[test]
fn signed_hex_and_isometric_storage_round_trip_through_world_space() {
    use h::{GridProjection::*, StaggerAxis::*, StaggerParity::*};
    let origin = DVec2::new(-0.25, 1.5);
    for (axis, projection) in [
        (Y, HexPointy { origin, radius: 2. }),
        (X, HexFlat { origin, radius: 2. }),
    ] {
        projection.validate(h::GridTopology::Hex).unwrap();
        let iso = IsoDiamond {
            origin,
            tile_size: DVec2::new(4., 2.),
        };
        for parity in [Even, Odd] {
            let offset = h::HexOffsetAdapter { axis, parity };
            let stagger = h::StaggeredIsoAdapter { axis, parity };
            for (x, y) in [(-3, 2), (4, -1), (0, 0)] {
                let hex = offset.offset_to_logical(x, y).unwrap();
                assert_eq!(offset.logical_to_offset(hex), Some((x, y)));
                assert_eq!(
                    projection.world_to_cell(projection.cell_center(hex)),
                    Some(hex)
                );
                let cell = stagger.offset_to_logical(x, y).unwrap();
                assert_eq!(stagger.logical_to_offset(cell), Some((x, y)));
                assert_eq!(iso.world_to_cell(iso.cell_center(cell)), Some(cell));
            }
        }
    }
}

#[test]
fn sparse_halo_respects_tangent_and_unchanged_obstacles() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    nav.mount_open_chunk(NavChunkCoord2d::default()).unwrap();
    let log = TilemapMutationLog::new(Vec2::ONE);
    let solid = TileDefinition {
        solid: true,
        ..Default::default()
    };
    log.record((2048, 1), solid);
    nav.update_tilemap_region(&log, 2047.5).unwrap();
    assert!(nav.is_walkable(Cell::new(0, 1), 1));
    assert!(!nav.is_walkable(Cell::new(1, 1), 1));
    nav.update_tilemap_region(&log, f32::MAX).unwrap();
    assert!(!nav.is_walkable(Cell::new(0, 1), 1));
    log.record((2048, 1), TileDefinition::default());
    nav.update_tilemap_region(&log, f32::MAX).unwrap();
    assert!(nav.is_walkable(Cell::new(0, 1), 1));
}
