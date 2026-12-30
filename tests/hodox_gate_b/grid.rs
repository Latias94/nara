use nara_asset::{
    HexAxial, TileCoord, TileGridProjection2d as Layout, TileStaggerAxis as Axis,
    TileStaggerIndex as Index,
    tilemap::{TileDefinition, TileRect, TilemapMutationLog},
};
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
        grid.restore_snapshot(&snapshot).unwrap();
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
        grid.extract_wall_segments_with_scratch_into(
            a,
            b,
            h::GridWallClearance::SolidBoundary,
            &mut scratch,
            &mut walls,
        )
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
    grid.extract_wall_segments_into(
        GridCell::default(),
        GridCell::new(4, 2),
        h::GridWallClearance::SolidBoundary,
        &mut segments,
    )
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
        nav.restore_snapshot(&saved).unwrap();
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
        let idle = allocation_counter::measure(|| {
            assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 0);
        });
        assert_eq!(idle.count_total, 0);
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

#[test]
fn tile_storage_and_world_centers_agree_for_all_layouts() {
    let size = Vec2::new(27.5, 13.25);
    check_projection(Layout::Orthogonal, size, false);
    check_projection(Layout::IsometricDiamond, size, false);
    for index in [Index::Odd, Index::Even] {
        for axis in [Axis::X, Axis::Y] {
            check_projection(Layout::IsometricStaggered { axis, index }, size, false);
        }
        for hex_side_length in [0., 8.] {
            let span = 3.0_f32.sqrt() * 8.;
            check_projection(
                Layout::HexPointy {
                    stagger_index: index,
                    hex_side_length,
                },
                Vec2::new(span, 16.),
                true,
            );
            check_projection(
                Layout::HexFlat {
                    stagger_index: index,
                    hex_side_length,
                },
                Vec2::new(16., span),
                true,
            );
        }
    }
}

fn check_projection(layout: Layout, size: Vec2, hex: bool) {
    let origin = DVec2::new(-103.25, 57.125);
    let projection = layout.hodox_projection(size, origin).unwrap();
    for diagonal in [false, true] {
        let expected = if hex {
            h::GridTopology::Hex
        } else if diagonal {
            h::GridTopology::Square8 {
                corner_cutting: h::CornerCutting::Never,
            }
        } else {
            h::GridTopology::Square4
        };
        assert_eq!(layout.topology(diagonal), expected);
        projection.validate(expected).unwrap();
    }
    let dirty = TileRect {
        min: (-5, -2),
        max: (4, 5),
    };
    let mut lo = Cell::new(i32::MAX, i32::MAX);
    let mut hi = Cell::new(i32::MIN, i32::MIN);
    for y in -5..=5 {
        for x in -5..=5 {
            let tile = TileCoord::new(x, y);
            let cell = layout.storage_to_logical(tile).unwrap();
            assert_eq!(layout.logical_to_storage(cell), Some(tile));
            if hex {
                let axial = HexAxial::from_offset(tile, layout);
                assert_eq!(hex_axial_to_cell(axial), cell);
                assert_eq!(cell_to_hex_axial(cell), axial);
                assert_eq!(axial.to_offset(layout), tile);
            }
            let local = layout.cell_center_local(tile, size);
            let world = origin + DVec2::new(local.x.into(), local.y.into());
            let center = projection.cell_center(cell);
            assert!(
                (center - world).length() < 1e-5,
                "{layout:?} {tile:?}: {center:?} vs {world:?}"
            );
            assert_eq!(projection.world_to_cell(world), Some(cell));
            assert_eq!(layout.world_to_cell_local(local, size), Some(tile));
            assert_eq!(layout.world_to_logical(local, size), Some(cell));
            let delta = center - origin;
            assert_eq!(
                layout.world_to_cell_local_f64([delta.x, delta.y], size),
                Some(tile)
            );
            if dirty.contains(tile.point()) {
                lo = Cell::new(lo.x.min(cell.x), lo.y.min(cell.y));
                hi = Cell::new(hi.x.max(cell.x), hi.y.max(cell.y));
            }
        }
    }
    assert_eq!(layout.dirty_rect_to_logical_bounds(dirty), Some((lo, hi)));
    assert_eq!(
        layout.dirty_rect_to_logical_bounds(TileRect {
            min: (1, 0),
            max: (0, 1)
        }),
        None
    );
}

#[test]
fn stretched_hexes_keep_checked_storage_without_projecting_distorted_geometry() {
    let span = 3.0_f32.sqrt() * 10.;
    for hex_side_length in [
        0.,
        10.,
        10.00005,
        10.005,
        10.02,
        -1.,
        f32::NAN,
        f32::INFINITY,
    ] {
        let stagger_index = Index::Even;
        for (layout, size) in [
            (
                Layout::HexPointy {
                    stagger_index,
                    hex_side_length,
                },
                Vec2::new(span, 20.),
            ),
            (
                Layout::HexFlat {
                    stagger_index,
                    hex_side_length,
                },
                Vec2::new(20., span),
            ),
        ] {
            let tile = TileCoord::new(-7, 4);
            let cell = layout.storage_to_logical(tile).unwrap();
            assert_eq!(layout.logical_to_storage(cell), Some(tile));
            assert_eq!(layout.hodox_projection(Vec2::splat(20.), DVec2::ZERO), None);
            assert_eq!(
                layout.hodox_projection(size, DVec2::ZERO).is_some(),
                matches!(hex_side_length, 0. | 10. | 10.00005)
            );
        }
    }
    for size in [
        Vec2::ZERO,
        Vec2::NEG_X,
        Vec2::splat(f32::NAN),
        Vec2::splat(f32::INFINITY),
    ] {
        assert_eq!(Layout::Orthogonal.hodox_projection(size, DVec2::ZERO), None);
    }
    assert_eq!(
        Layout::IsometricDiamond.hodox_projection(Vec2::ONE, DVec2::splat(f64::NAN)),
        None
    );
}

#[test]
fn storage_conversions_reject_overflow_in_both_directions() {
    let diamond = Layout::IsometricDiamond;
    assert_eq!(
        diamond.storage_to_logical(TileCoord::new(i32::MIN, 1)),
        None
    );
    assert_eq!(diamond.logical_to_storage(Cell::new(1, i32::MIN)), None);
    assert_eq!(
        diamond.dirty_rect_to_logical_bounds(TileRect::cell(i32::MIN, 0)),
        None
    );
    assert_eq!(
        diamond.storage_to_logical(TileCoord::new(i32::MAX, i32::MIN)),
        Some(Cell::new(i32::MIN, -i32::MAX))
    );
    let max = i32::MAX;
    let min = i32::MIN;
    for index in [Index::Odd, Index::Even] {
        for (layout, tile, cell) in [
            (
                Layout::HexPointy {
                    stagger_index: index,
                    hex_side_length: 0.,
                },
                TileCoord::new(max, -2),
                Cell::new(max, 2),
            ),
            (
                Layout::HexFlat {
                    stagger_index: index,
                    hex_side_length: 0.,
                },
                TileCoord::new(-2, max),
                Cell::new(2, max),
            ),
            (
                Layout::IsometricStaggered {
                    axis: Axis::Y,
                    index,
                },
                TileCoord::new(max, 2),
                Cell::new(max, 1),
            ),
            (
                Layout::IsometricStaggered {
                    axis: Axis::X,
                    index,
                },
                TileCoord::new(2, max),
                Cell::new(max, min),
            ),
        ] {
            assert_eq!(layout.storage_to_logical(tile), None);
            assert_eq!(
                layout.dirty_rect_to_logical_bounds(TileRect::cell(tile.x, tile.y)),
                None
            );
            assert_eq!(layout.logical_to_storage(cell), None);
        }
    }
}

#[test]
fn staggered_and_hex_tile_obstacles_guide_paths_flow_and_projected_walls() {
    // Both storage layouts describe a barrier at logical (3, 3) between (1, 3) and (5, 3).
    for (layout, size, tiles, detour_cost) in [
        (
            Layout::IsometricStaggered {
                axis: Axis::Y,
                index: Index::Even,
            },
            Vec2::new(8., 4.),
            [(-1, 4), (0, 6), (1, 8)],
            60,
        ),
        (
            Layout::HexPointy {
                stagger_index: Index::Even,
                hex_side_length: 2.,
            },
            Vec2::new(3.0_f32.sqrt() * 2., 4.),
            [(3, 3), (5, 3), (7, 3)],
            50,
        ),
    ] {
        let origin = DVec2::new(73., -41.);
        let projection = layout.hodox_projection(size, origin).unwrap();
        let mut grid = h::ChunkedGrid::from_dimensions(layout.topology(false), 7, 7, 7).unwrap();
        let [start, obstacle, goal] =
            tiles.map(|(x, y)| layout.storage_to_logical(TileCoord::new(x, y)).unwrap());
        assert_eq!(obstacle, Cell::new(3, 3));
        grid.set_rect_blocked(obstacle, obstacle, true).unwrap();
        let mut scratch = GridScratch::with_capacity(49);
        let rule = h::AreaMaskRule::default();
        let path = grid
            .find_path_astar(start, goal, &rule, Default::default(), &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(path.total_cost, detour_cost);
        assert!(!path.cells.contains(&obstacle));
        let flow = h::compute_flow_field(
            &grid,
            &[goal],
            None,
            u64::MAX,
            &rule,
            Default::default(),
            &mut scratch,
        )
        .unwrap();
        assert_eq!(flow.integration_cost(start), Some(detour_cost));
        assert_eq!(flow.integration_cost(obstacle), None);
        let world = |cell| {
            let local = layout.cell_center_local(layout.logical_to_storage(cell).unwrap(), size);
            origin + DVec2::new(local.x.into(), local.y.into())
        };
        let mut cell = start;
        for step in 0..detour_cost / 10 {
            assert_eq!(flow.integration_cost(cell), Some(detour_cost - 10 * step));
            let next = flow.best_neighbor(cell).unwrap();
            let direction =
                h::sample_flow_direction(&flow, &grid, projection, world(cell), u32::MAX);
            let expected = (world(next) - world(cell)).normalize_or_zero();
            assert!(
                (DVec2::new(direction.x.into(), direction.y.into()) - expected).length() < 1e-5
            );
            cell = next;
        }
        assert_eq!(cell, goal);
        let mut walls = Vec::with_capacity(64);
        h::extract_wall_segments_into(
            &grid,
            projection,
            world(obstacle),
            2.,
            u32::MAX,
            h::GridWallClearance::SolidBoundary,
            &mut scratch,
            &mut walls,
        )
        .unwrap();
        // The isolated obstacle's edges run clockwise, with free space on the left.
        let (corners, count) = projection.cell_corners(obstacle);
        assert_eq!(walls.len(), count);
        for i in 0..count {
            assert!(
                walls
                    .iter()
                    .any(|w| w.start == corners[(i + 1) % count] && w.end == corners[i])
            );
        }
    }
}

#[test]
fn distant_hex_picking_preserves_authored_pitch_and_diamond_edge_ownership() {
    for (layout, rounded, regular) in [
        (
            Layout::HexPointy {
                stagger_index: Index::Odd,
                hex_side_length: 15.,
            },
            Vec2::new(26., 30.),
            Vec2::new(15. * 3_f32.sqrt(), 30.),
        ),
        (
            Layout::HexFlat {
                stagger_index: Index::Even,
                hex_side_length: 15.,
            },
            Vec2::new(30., 26.),
            Vec2::new(30., 15. * 3_f32.sqrt()),
        ),
    ] {
        assert_eq!(layout.hodox_projection(rounded, DVec2::ZERO), None);
        let projection = layout.hodox_projection(regular, DVec2::ZERO).unwrap();
        for tile in [
            TileCoord::new(700, 0),
            TileCoord::new(-700, 350),
            TileCoord::new(0, 700),
        ] {
            let cell = layout.storage_to_logical(tile).unwrap();
            let local = layout.cell_center_local(tile, rounded);
            assert_eq!(layout.world_to_logical(local, rounded), Some(cell));
            let local = layout.cell_center_local(tile, regular);
            assert_eq!(
                projection.world_to_cell(DVec2::new(local.x.into(), local.y.into())),
                Some(cell)
            );
            let center = projection.cell_center(cell);
            assert_eq!(
                layout.world_to_logical_f64([center.x, center.y], regular),
                Some(cell)
            );
        }
    }
    let layout = Layout::IsometricDiamond;
    let size = Vec2::splat(2.);
    assert_eq!(
        layout.world_to_cell_local(Vec2::new(1.5, 0.5), size),
        Some(TileCoord::new(1, 0))
    );
    assert_eq!(
        layout.world_to_logical(Vec2::new(1.5, 0.5), size),
        Some(Cell::new(0, -1))
    );
    assert_eq!(
        layout.world_to_logical_f64([1.5, 0.5], size),
        Some(Cell::new(0, -1))
    );
    assert_eq!(
        layout
            .hodox_projection(size, DVec2::ZERO)
            .unwrap()
            .world_to_cell(DVec2::new(1.5, 0.5)),
        Some(Cell::new(0, 0))
    );
}

#[test]
fn explicit_wall_conventions_survive_manual_edits_and_mixed_dilation() {
    use h::GridWallClearance::{ErodedAgentCenter, SolidBoundary};
    let log = TilemapMutationLog::new(Vec2::ONE);
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    for (x, radius) in [(0, 0.4), (1, 1.2)] {
        let mut grid = GridNav2d::new(4, 4, 1., Vec2::new(4. * x as f32, 0.)).unwrap();
        grid.rebuild_tilemap(&log, radius).unwrap();
        grid.set_blocked(GridCell::new(1, 1), true);
        for clearance in [SolidBoundary, ErodedAgentCenter] {
            let mut walls = Vec::new();
            grid.extract_wall_segments_into(
                GridCell::default(),
                GridCell::new(3, 3),
                clearance,
                &mut walls,
            )
            .unwrap();
            assert_eq!(walls.len(), 8);
            assert!(walls.iter().all(|w| w.clearance == clearance));
        }
        nav.mount_chunk(NavChunkCoord2d::new(x, 0), grid).unwrap();
    }
    for clearance in [SolidBoundary, ErodedAgentCenter] {
        let mut walls = Vec::new();
        nav.extract_wall_segments_into(Cell::default(), Cell::new(7, 3), clearance, &mut walls)
            .unwrap();
        assert_eq!(walls.len(), 12);
        assert!(walls.iter().all(|w| w.clearance == clearance));
    }
}

#[test]
fn cardinal_search_uses_manhattan_and_zero_budget_never_scans_neighbors() {
    for (side, budget) in [(3, 4), (64, 126)] {
        let grid = GridNav2d::new(side, side, 1., Vec2::ZERO).unwrap();
        let start = GridCell::default();
        let goal = GridCell::new(side - 1, side - 1);
        let options = GridPathOptions {
            diagonal: false,
            max_expansions: budget,
            ..Default::default()
        };
        let mut out = Vec::with_capacity(budget + 1);
        let mut scratch = GridScratch::with_capacity(256);
        for path in [
            grid.find_path_astar(start, goal, options),
            grid.find_path_jps(start, goal, options),
        ] {
            let path = path.unwrap();
            assert_eq!(path.expansions, budget);
            assert_eq!(path.total_cost, 10 * budget as u64);
        }
        let stats = allocation_counter::measure(|| {
            for find in [
                GridNav2d::find_path_astar_into,
                GridNav2d::find_path_jps_into,
            ] {
                let result = find(&grid, start, goal, options, &mut scratch, &mut out)
                    .unwrap()
                    .unwrap();
                assert_eq!(result.expansions, budget);
                assert_eq!(out.len(), budget + 1);
            }
        });
        assert_eq!(stats.count_total, 0);
        let mut nav = PartitionedGridNav2d::new(side, side, 1., Vec2::ZERO).unwrap();
        nav.mount_chunk(Default::default(), grid).unwrap();
        let goal = Cell::new(side as i32 - 1, side as i32 - 1);
        assert_eq!(
            nav.find_path_astar(Cell::default(), goal, options)
                .unwrap()
                .expansions,
            budget
        );
    }
    let mut grid = GridNav2d::new(3, 1, 1., Vec2::ZERO).unwrap();
    grid.set_blocked(GridCell::new(1, 0), true);
    let start = GridCell::default();
    let goal = GridCell::new(2, 0);
    let mut scratch = GridScratch::with_capacity(1);
    let mut out = vec![goal];
    for diagonal in [false, true] {
        let options = GridPathOptions {
            diagonal,
            max_expansions: 0,
            ..Default::default()
        };
        for find in [GridNav2d::find_path_astar, GridNav2d::find_path_jps] {
            assert!(find(&grid, start, goal, options).is_none());
            assert_eq!(find(&grid, start, start, options).unwrap().expansions, 0);
        }
        for find in [
            GridNav2d::find_path_astar_into,
            GridNav2d::find_path_jps_into,
        ] {
            assert_eq!(
                find(&grid, start, goal, options, &mut scratch, &mut out),
                Err(h::GridError::InvalidBudget)
            );
            assert!(out.is_empty());
            assert_eq!(
                find(&grid, start, start, options, &mut scratch, &mut out).unwrap(),
                Some(h::PathStats::default())
            );
            assert_eq!(out, [start]);
            assert_eq!(
                find(
                    &grid,
                    start,
                    start,
                    GridPathOptions {
                        area_mask: 0,
                        ..options
                    },
                    &mut scratch,
                    &mut out
                ),
                Err(h::GridError::InvalidBudget)
            );
        }
    }
}

#[test]
fn world_queries_agree_just_below_a_projected_edge() {
    let origin = Vec2::new(-1., 0.);
    let point = Vec2::new(-1e-20, 0.5);
    let mut grid = GridNav2d::new(2, 2, 1., origin).unwrap();
    grid.set_blocked(GridCell::new(1, 0), true);
    let field = grid.build_flow_field(&[GridCell::new(0, 1)], 1);
    assert_eq!(grid.world_to_cell(point), Some(GridCell::default()));
    assert!(grid.is_world_walkable(point, 1));
    assert_eq!(field.sample_world_direction(point), Vec2::Y);
    assert_eq!(field.sample_blended_world_direction(&grid, point), Vec2::Y);
    let mut nav = PartitionedGridNav2d::new(2, 2, 1., origin).unwrap();
    nav.mount_chunk(Default::default(), grid).unwrap();
    assert_eq!(nav.world_to_global_cell(point), Some(Cell::default()));
    assert!(nav.is_world_walkable(point, 1));
}
