use glam::Vec2;
use nara_nav::{
    GlobalGridCell as C, GridCell as L, GridNav2d, GridPathOptions, GridScratch,
    NavChunkCoord2d as Chunk, PartitionedGridNav2d,
    hodox::identity::{AgentProfile, TileCoord, WallClearanceConvention},
    hodox_cook::{self as cook, TileGridSpec, TilemapMeshMode as Mode},
    hodox_grid::{
        self as h, CellData, GridError, GridProjection as P, GridTopology as T, GridWallClearance,
        verim::DVec2,
    },
};

#[test]
fn ordered_batch_matches_scalar_writes_and_rejects_padding_atomically() {
    let mut grid = GridNav2d::new(128, 64, 1., Vec2::ZERO).unwrap();
    grid.clear_dirty_chunks();
    let mut scalar = grid.clone();
    let open = CellData {
        area_mask: 1,
        ..Default::default()
    };
    let wall = CellData {
        blocked: true,
        ..open
    };
    let expensive = CellData { cost: 30, ..open };
    let a = L::new(63, 3);
    let b = L::new(64, 3);
    grid.edit_batch(&[(a, wall), (b, wall), (a, expensive)])
        .unwrap();
    scalar.set_blocked(a, true);
    scalar.set_blocked(b, true);
    scalar.set_blocked(a, false);
    scalar.set_cost(a, 30);
    assert_eq!(grid.revision(), 3);
    assert_eq!(grid.digest(), scalar.digest());
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(1), Some((10, 30)));
    assert_eq!(grid.dirty_chunks(), scalar.dirty_chunks());
    assert_eq!(grid.take_dirty_chunks().len(), 2);
    assert_eq!(
        grid.edit_batch(&[(a, wall), (L::new(128, 0), open)]),
        Err(GridError::OutOfBounds)
    );
    assert_eq!(grid.digest(), scalar.digest());
    assert!(grid.dirty_chunks().is_empty());
    for height in [4, 3] {
        let mut nav = PartitionedGridNav2d::new(4, height, 1., Vec2::ZERO).unwrap();
        for x in [-1, 0, 1] {
            nav.mount_open_chunk(Chunk::new(x, 0)).unwrap();
        }
        nav.clear_dirty_chunks();
        let mut scalar = nav.clone();
        let a = C::new(-1, 0);
        let b = C::new(4, 0);
        nav.edit_batch(&[(a, wall), (b, wall), (a, expensive)])
            .unwrap();
        scalar.set_blocked(b, true);
        scalar.set_cost(a, 30);
        assert_eq!(nav.digest(), scalar.digest());
        assert_eq!(nav.dirty_chunks(), scalar.dirty_chunks());
        assert_eq!(nav.dirty_chunks().len(), 2);
        let snap = nav.capture_snapshot();
        let rev = nav.revision();
        assert_eq!(
            nav.edit_batch(&[(b, open), (C::new(9, 0), wall)]),
            Err(GridError::OutOfBounds)
        );
        assert_eq!(nav.digest(), scalar.digest());
        nav.set_blocked(b, false);
        nav.unmount_chunk(Chunk::new(-1, 0));
        nav.clear_dirty_chunks();
        nav.restore_snapshot(&snap).unwrap();
        assert_eq!(nav.revision(), rev);
        assert_eq!(nav.digest(), scalar.digest());
        assert_eq!(nav.dirty_chunks(), scalar.dirty_chunks());
        assert!(
            !nav.chunk(Chunk::new(1, 0))
                .unwrap()
                .is_walkable(L::default(), 1)
        );
    }
}

struct Zone;
impl h::GridRule for Zone {
    fn access(&self, _: &h::ChunkedGrid, c: C) -> h::CellAccess {
        use h::CellAccess::*;
        match c.x {
            1 => PassThroughOnly,
            3 => StopOnEnter,
            5 => Blocked,
            _ => Passable,
        }
    }
    fn extra_cost(&self, _: &h::ChunkedGrid, _: C, to: C) -> u64 {
        if to.x == 2 { 7 } else { 0 }
    }
}

#[test]
fn tactical_paths_ranges_and_flow_agree_across_a_partition_seam() {
    let grid = GridNav2d::new(6, 1, 1., Vec2::ZERO).unwrap();
    let mut nav = PartitionedGridNav2d::new(3, 1, 1., Vec2::ZERO).unwrap();
    for x in 0..2 {
        nav.mount_open_chunk(Chunk::new(x, 0)).unwrap();
    }
    let mut scratch = GridScratch::with_capacity(32);
    let opts = GridPathOptions::default();
    let local = |x| L::new(x, 0);
    let global = |x| C::new(x, 0);
    for x in [1, 3, 4, 5] {
        let cost = (x == 3).then_some(37);
        assert_eq!(
            grid.find_path_astar_with_rule(local(0), local(x), opts, &Zone)
                .map(|p| p.total_cost),
            cost
        );
        assert_eq!(
            nav.find_path_astar_with_rule(global(0), global(x as i32), opts, &Zone)
                .map(|p| p.total_cost),
            cost
        );
    }
    let mut path = Vec::with_capacity(8);
    let mut signed = Vec::with_capacity(8);
    let a = grid
        .find_path_astar_with_rule_into(local(0), local(3), opts, &Zone, &mut scratch, &mut path)
        .unwrap();
    let b = nav
        .find_path_astar_with_rule_into(
            global(0),
            global(3),
            opts,
            &Zone,
            &mut scratch,
            &mut signed,
        )
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(a.unwrap().total_cost, 37);
    let mut left = grid
        .compute_reachable_with_rule(local(0), 36, &Zone, &mut scratch)
        .unwrap();
    let mut right = nav
        .compute_reachable_with_rule(global(0), 36, &Zone, &mut scratch)
        .unwrap();
    assert_eq!(left.cells(), right.cells());
    assert_eq!(left.cost(global(3)), None);
    grid.compute_reachable_with_rule_into(local(0), 100, &Zone, &mut scratch, &mut left)
        .unwrap();
    nav.compute_reachable_with_rule_into(global(0), 100, &Zone, &mut scratch, &mut right)
        .unwrap();
    assert_eq!(left.cells(), right.cells());
    assert!(!left.can_stop(global(1)));
    assert_eq!(left.cost(global(3)), Some(37));
    assert_eq!(right.cost(global(4)), None);
    let mut field = grid
        .build_flow_field_with_rule(&[local(2)], &Zone, &mut scratch)
        .unwrap();
    let mut other = nav
        .build_flow_field_with_rule(&[global(2)], &Zone, &mut scratch)
        .unwrap();
    assert_eq!(field.integration_cost(local(0)), Some(27));
    grid.build_flow_field_with_rule_into(&[local(3)], &Zone, &mut scratch, &mut field)
        .unwrap();
    nav.build_flow_field_with_rule_into(&[global(3)], &Zone, &mut scratch, &mut other)
        .unwrap();
    assert_eq!(field.integration_cost(local(0)), Some(37));
    assert_eq!(other.integration_cost(global(0)), Some(37));
    assert_eq!(
        nav.sample_blended_world_direction(&other, Vec2::splat(0.5), 1),
        Vec2::X
    );
}

#[test]
fn footprint_and_jps_fallback_respect_a_one_cell_gap() {
    let mut grid = GridNav2d::new(8, 4, 1., Vec2::ZERO).unwrap();
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    for x in 0..2 {
        nav.mount_open_chunk(Chunk::new(x, 0)).unwrap();
    }
    let wide = GridPathOptions {
        footprint: 2,
        ..Default::default()
    };
    for y in [0, 2, 3] {
        grid.set_blocked(L::new(4, y), true);
        nav.set_blocked(C::new(4, y as i32), true);
    }
    for gap in [1, 2] {
        if gap == 2 {
            grid.set_blocked(L::new(4, 2), false);
            nav.set_blocked(C::new(4, 2), false);
        }
        for opts in [
            wide,
            GridPathOptions {
                footprint: 0,
                ..wide
            },
        ] {
            let (a, b) = (L::new(0, 1), L::new(6, 1));
            let (x, y) = (C::new(0, 1), C::new(6, 1));
            let expected = gap == 2 || opts.footprint == 0;
            assert_eq!(grid.find_path_astar(a, b, opts).is_some(), expected);
            assert_eq!(grid.find_path_jps(a, b, opts).is_some(), expected);
            assert_eq!(nav.find_path_astar(x, y, opts).is_some(), expected);
            assert_eq!(nav.find_path_jps(x, y, opts).is_some(), expected);
        }
    }
}

fn projections() -> [(T, P); 3] {
    let origin = DVec2::new(10., 10.);
    [
        (
            T::Square4,
            P::IsoDiamond {
                origin,
                tile_size: DVec2::new(4., 2.),
            },
        ),
        (T::Hex, P::HexPointy { origin, radius: 1. }),
        (T::Hex, P::HexFlat { origin, radius: 1. }),
    ]
}

#[test]
fn projected_search_visibility_and_clipped_walls_agree_with_signed_partitions() {
    for (topology, projection) in projections() {
        let mut grid = GridNav2d::with_projection(5, 5, topology, projection).unwrap();
        let mut nav = PartitionedGridNav2d::with_projection(5, 5, topology, projection).unwrap();
        nav.mount_open_chunk(Default::default()).unwrap();
        let mut scratch = GridScratch::with_capacity(128);
        let mut visible = Vec::with_capacity(128);
        let mut partition_visible = Vec::with_capacity(128);
        let point = L::new(2, 2);
        let world = grid.cell_to_world(point).unwrap();
        assert_eq!(grid.world_to_cell(world), Some(point));
        assert_eq!(nav.world_to_global_cell(world), Some(C::new(2, 2)));
        let opts = GridPathOptions {
            diagonal: false,
            ..Default::default()
        };
        let target = L::new(3, 1);
        let path = grid.find_path_astar(point, target, opts).unwrap();
        assert_eq!(path.total_cost, if topology == T::Hex { 10 } else { 20 });
        assert_eq!(grid.find_path_jps(point, target, opts).unwrap(), path);
        let flow = grid.build_flow_field(&[L::new(3, 2)], 1);
        let d = (grid.cell_to_world(L::new(3, 2)).unwrap() - world).normalize();
        assert!(flow.sample_direction(point).abs_diff_eq(d, 1e-5));
        assert!(
            flow.sample_blended_world_direction(&grid, world)
                .abs_diff_eq(d, 1e-5)
        );
        for (metric, square_count) in [
            (h::RadiusMetric::Chebyshev, 25),
            (h::RadiusMetric::Manhattan, 13),
            (h::RadiusMetric::EuclideanSquared, 13),
        ] {
            let fov = h::FovOptions {
                metric,
                ..Default::default()
            };
            grid.compute_fov_with_options_into(point, 2, fov, &mut scratch, &mut visible)
                .unwrap();
            nav.compute_fov_with_options_into(
                C::new(2, 2),
                2,
                fov,
                &mut scratch,
                &mut partition_visible,
            )
            .unwrap();
            assert_eq!(visible, partition_visible);
            assert_eq!(
                visible.len(),
                if topology == T::Hex { 19 } else { square_count }
            );
        }
        grid.set_opaque(L::new(3, 2), true);
        nav.set_opaque(C::new(3, 2), true);
        assert!(grid.has_line_of_sight(point, L::new(3, 2)));
        assert!(!grid.has_line_of_sight(point, L::new(4, 2)));
        assert!(!nav.has_line_of_sight(C::new(2, 2), C::new(4, 2)));
        assert_eq!(
            grid.raycast_into(point, L::new(4, 2), &mut visible)
                .unwrap(),
            Some(C::new(3, 2))
        );
        assert_eq!(
            nav.raycast_into(C::new(2, 2), C::new(4, 2), &mut partition_visible)
                .unwrap(),
            Some(C::new(3, 2))
        );
        assert_eq!(visible, partition_visible);
        grid.compute_fov_into(point, 2, &mut visible).unwrap();
        assert!(visible.contains(&C::new(3, 2)));
        assert!(!visible.contains(&C::new(4, 2)));
        grid.set_blocked(point, true);
        nav.set_blocked(C::new(2, 2), true);
        let mut walls = Vec::new();
        let mut other = Vec::new();
        let clearance = GridWallClearance::SolidBoundary;
        grid.extract_wall_segments_into(L::new(1, 1), L::new(3, 3), clearance, &mut walls)
            .unwrap();
        nav.extract_wall_segments_into(C::new(1, 1), C::new(3, 3), clearance, &mut other)
            .unwrap();
        assert_eq!(walls, other);
        assert!(!walls.is_empty());
        let (corners, n) = projection.cell_corners(C::new(2, 2));
        let mut lo = DVec2::splat(f64::INFINITY);
        let mut hi = -lo;
        for x in [1, 3] {
            for y in [1, 3] {
                let (v, m) = projection.cell_corners(C::new(x, y));
                for p in &v[..m] {
                    lo = DVec2::new(lo.x.min(p.x), lo.y.min(p.y));
                    hi = DVec2::new(hi.x.max(p.x), hi.y.max(p.y));
                }
            }
        }
        for wall in walls {
            let delta = wall.end - wall.start;
            assert!(delta.length() > 0.);
            assert!((0..n).any(|i| delta.perp_dot(corners[(i + 1) % n] - corners[i]).abs() < 1e-9));
            for v in [wall.start, wall.end] {
                assert!(
                    v.x >= lo.x - 1e-9
                        && v.x <= hi.x + 1e-9
                        && v.y >= lo.y - 1e-9
                        && v.y <= hi.y + 1e-9
                );
            }
        }
        if topology == T::Hex {
            let mut path = Vec::with_capacity(8);
            assert_eq!(
                grid.find_path_jps_into(
                    point,
                    target,
                    GridPathOptions {
                        footprint: 2,
                        ..opts
                    },
                    &mut scratch,
                    &mut path
                ),
                Err(GridError::InvalidFootprint)
            );
        }
    }
}

#[test]
fn full_mesh_and_incremental_tiles_preserve_area_cost_and_border_witnesses() {
    let profile = AgentProfile::humanoid_default();
    let clearance = WallClearanceConvention::SolidBoundary;
    let spec = TileGridSpec::origin_zero(2.);
    let mut grid = GridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
    grid.set_area_mask(L::new(0, 1), 4);
    grid.set_cost(L::new(0, 1), 25);
    grid.set_cost(L::new(1, 0), 5);
    grid.set_blocked(L::new(1, 1), true);
    for mode in [Mode::PerCell, Mode::GreedyRectMerged] {
        let mesh = grid
            .compile_nav_mesh(5, spec, mode, profile, clearance)
            .unwrap();
        assert!(
            mesh.triangle_areas()
                .iter()
                .any(|&a| a.0 >= 32 && mesh.area_cost(a) == Some(2.5))
        );
        let mut costs: Vec<_> = mesh
            .triangle_areas()
            .iter()
            .map(|&a| (10. * mesh.area_cost(a).unwrap()) as u16)
            .collect();
        costs.sort();
        costs.dedup();
        assert_eq!(costs, [5, 10, 25]);
        let mut products = [0, 1].map(|x| {
            grid.compile_nav_tile(5, TileCoord(x, 0), spec, mode, profile, clearance)
                .unwrap()
        });
        assert_eq!(products[0].tile.as_ref().unwrap().triangles.len(), 6);
        assert_eq!(
            cook::reconcile_tilemap_seams_2d(&products).unwrap().len(),
            1
        );
        let mut closed = grid.clone();
        closed.set_rect_blocked(L::default(), L::new(1, 1), true);
        products[0] = closed
            .compile_nav_tile(5, TileCoord(0, 0), spec, mode, profile, clearance)
            .unwrap();
        assert!(products[0].tile.is_none() && products[0].borders.is_empty());
        assert!(
            cook::reconcile_tilemap_seams_2d(&products)
                .unwrap()
                .is_empty()
        );
    }
    for (topology, p) in projections() {
        let mut grid = GridNav2d::with_projection(2, 2, topology, p).unwrap();
        grid.set_cost(L::new(0, 1), 25);
        grid.set_blocked(L::new(1, 1), true);
        let mesh = grid
            .compile_nav_mesh(
                1,
                TileGridSpec::origin_zero(32.),
                Mode::PerCell,
                profile,
                clearance,
            )
            .unwrap();
        assert_eq!(
            mesh.triangles().len(),
            if topology == T::Hex { 12 } else { 6 }
        );
        assert!(
            mesh.triangle_areas()
                .iter()
                .any(|&a| mesh.area_cost(a) == Some(2.5))
        );
    }
}

#[test]
fn prepared_crowd_crosses_a_single_cell_breach_without_touching_solid_walls() {
    use nara_nav::{
        GridCrowd2d,
        hodox_avoid::{
            AvoidAgentId, AvoidAgentInput, AvoidError, PassiveObstacle, verim::Vec2 as V,
        },
    };
    let mut grid = GridNav2d::new(14, 7, 1., Vec2::ZERO).unwrap();
    for y in [0, 1, 2, 4, 5, 6] {
        grid.set_blocked(L::new(6, y), true);
    }
    let mut walls = Vec::new();
    grid.extract_wall_segments_into(
        L::default(),
        L::new(13, 6),
        GridWallClearance::SolidBoundary,
        &mut walls,
    )
    .unwrap();
    let flow = grid.build_flow_field(&[L::new(12, 3)], 1);
    let mut crowd = GridCrowd2d::default();
    let passive = PassiveObstacle::new(V::new(9., 2.9), 0.25);
    let mut agents = core::array::from_fn::<_, 4, _>(|i| {
        AvoidAgentInput::new(
            AvoidAgentId(i as u64),
            V::new(4.7 - i as f32 * 0.75, 3.25 + (i % 2) as f32 * 0.5),
            0.16,
            1.5,
            0.5,
        )
        .wall_horizon(0.3)
    });
    crowd
        .prepare(&walls, DVec2::ZERO, &[passive], agents.len())
        .unwrap();
    let dt = 1. / 30.;
    let mut invalid = agents;
    invalid[1].agent.id = invalid[0].agent.id;
    assert_eq!(
        crowd.step(&grid, &flow, &mut invalid, dt),
        Err(AvoidError::InvalidInput)
    );
    assert_eq!(invalid[0].agent.position, agents[0].agent.position);
    for step in 0..270 {
        let prev = agents;
        crowd.step(&grid, &flow, &mut agents, dt).unwrap();
        if step == 0 {
            assert!(agents[0].agent.priority > agents[3].agent.priority);
        }
        for (i, input) in agents.iter().enumerate() {
            let p = input.agent.position;
            assert!((p - prev[i].agent.position).length() <= dt * input.speed_limit + 1e-5);
            assert!((p - passive.position).length() >= passive.radius + input.agent.radius - 1e-4);
            for wall in &walls {
                let pos = DVec2::new(p.x.into(), p.y.into());
                let d = wall.end - wall.start;
                let t = ((pos - wall.start).dot(d) / d.dot(d)).clamp(0., 1.);
                assert!(
                    (pos - wall.start - d * t).length() >= f64::from(input.agent.radius) - 1e-5
                );
            }
        }
    }
    assert!(
        agents.iter().all(|a| a.agent.position.x > 10.),
        "{agents:?}"
    );
}

#[test]
fn authored_projection_validates_the_graph_and_metric_changes_the_radius() {
    let grid = GridNav2d::with_projection(7, 7, T::Square4, projections()[0].1).unwrap();
    assert!(GridNav2d::with_projection(7, 7, T::Hex, grid.projection()).is_err());
    let mut scratch = GridScratch::with_capacity(128);
    let mut cells = Vec::with_capacity(128);
    for (metric, count) in [
        (h::RadiusMetric::Manhattan, 25),
        (h::RadiusMetric::EuclideanSquared, 29),
        (h::RadiusMetric::Chebyshev, 49),
    ] {
        grid.compute_fov_with_options_into(
            L::new(3, 3),
            3,
            h::FovOptions {
                metric,
                ..Default::default()
            },
            &mut scratch,
            &mut cells,
        )
        .unwrap();
        assert_eq!(cells.len(), count);
    }
}

#[test]
fn authored_rect_round_trips_every_storage_cell_and_blocks_padding() {
    use nara_asset::{
        TileCoord as Tile, TileGridProjection2d as Tiles, TileStaggerAxis as Axis,
        TileStaggerIndex as Index, tilemap::TileRect,
    };
    use nara_nav::TileGridProjectionExt;
    let rect = TileRect {
        min: (0, 0),
        max: (7, 7),
    };
    let origin = Vec2::new(-12., 23.);
    let size = Vec2::new(4., 2.);
    let mut cases = vec![(Tiles::Orthogonal, size), (Tiles::IsometricDiamond, size)];
    for index in [Index::Odd, Index::Even] {
        for axis in [Axis::X, Axis::Y] {
            cases.push((Tiles::IsometricStaggered { axis, index }, size));
        }
        cases.push((
            Tiles::HexPointy {
                stagger_index: index,
                hex_side_length: 1.,
            },
            Vec2::new(3f32.sqrt(), 2.),
        ));
        cases.push((
            Tiles::HexFlat {
                stagger_index: index,
                hex_side_length: 1.,
            },
            Vec2::new(2., 3f32.sqrt()),
        ));
    }
    for (tiles, size) in cases {
        let mut nav =
            PartitionedGridNav2d::from_tile_projection(rect, size, origin, tiles, false).unwrap();
        assert_eq!(nav.topology(), tiles.topology(false));
        let start = tiles.storage_to_logical(Tile::new(0, 0)).unwrap();
        for y in 0..8 {
            for x in 0..8 {
                let tile = Tile::new(x, y);
                let cell = tiles.storage_to_logical(tile).unwrap();
                assert_eq!(tiles.logical_to_storage(cell), Some(tile));
                let world = origin + tiles.cell_center_local(tile, size);
                assert_eq!(
                    nav.world_to_global_cell(world),
                    Some(cell),
                    "{tiles:?} {tile:?}"
                );
                assert!(nav.is_walkable(cell, 1));
                assert!(nav.set_blocked(cell, true));
                assert!(!nav.is_walkable(cell, 1));
                nav.edit_batch(&[(
                    cell,
                    CellData {
                        area_mask: 1,
                        ..Default::default()
                    },
                )])
                .unwrap();
                let path = nav
                    .find_path_astar(start, cell, Default::default())
                    .unwrap();
                assert_eq!(path.cells.last(), Some(&cell));
            }
        }
        let mut open = 0;
        for chunk in nav.resident_chunks() {
            for y in 0..nav.chunk_height() {
                for x in 0..nav.chunk_width() {
                    let c = nav.compose_global_cell(chunk, L::new(x, y)).unwrap();
                    let tile = tiles.logical_to_storage(c).unwrap();
                    let inside = rect.contains((tile.x, tile.y));
                    assert_eq!(nav.is_walkable(c, u32::MAX), inside);
                    assert_eq!(nav.is_opaque(c), !inside);
                    open += usize::from(inside);
                }
            }
        }
        assert_eq!(open, 64);
    }
}

#[test]
fn projections_reject_f32_collapse_on_either_axis() {
    let origin = DVec2::splat(1e10);
    let size = DVec2::splat(1.);
    for (t, p) in [
        (
            T::Square4,
            P::Orthogonal {
                origin,
                cell_size: size,
            },
        ),
        (
            T::Square4,
            P::IsoDiamond {
                origin,
                tile_size: size,
            },
        ),
        (T::Hex, P::HexPointy { origin, radius: 1. }),
        (T::Hex, P::HexFlat { origin, radius: 1. }),
    ] {
        assert!(GridNav2d::with_projection(8, 8, t, p).is_err());
    }
    for y in [1e-100, 1e100] {
        let s = DVec2::new(1., y);
        for p in [
            P::Orthogonal {
                origin: DVec2::ZERO,
                cell_size: s,
            },
            P::IsoDiamond {
                origin: DVec2::ZERO,
                tile_size: s,
            },
        ] {
            assert!(GridNav2d::with_projection(2, 2, T::Square4, p).is_err());
        }
    }
}

#[test]
fn reusable_field_reserves_multiple_goals_and_replaces_old_seeds() {
    let grid = GridNav2d::new(5, 1, 1., Vec2::ZERO).unwrap();
    let mut field = nara_nav::FlowField2d::with_capacity(&grid, 2);
    let mut scratch = GridScratch::with_capacity(5);
    let goals = [L::default(), L::new(4, 0), L::new(3, 0)];
    let rule = h::AreaMaskRule(h::GridFilter::default());
    for pair in goals.windows(2) {
        grid.build_flow_field_with_rule_into(pair, &rule, &mut scratch, &mut field)
            .unwrap();
        for &c in &goals {
            assert_eq!(field.integration_cost(c) == Some(0), pair.contains(&c));
        }
    }
    assert_eq!(
        grid.build_flow_field_with_rule_into(&goals, &rule, &mut scratch, &mut field),
        Err(GridError::ScratchTooSmall)
    );
}

#[test]
fn canonical_water_and_muddy_land_keep_distinct_ids_across_tiles() {
    let mut land = GridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
    land.set_cost(L::new(1, 0), 20);
    let mut water = GridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
    water.set_area_mask(L::default(), 2);
    let [a, b] = [(land, 0), (water, 1)].map(|(grid, x)| {
        grid.compile_nav_tile(
            3,
            TileCoord(x, 0),
            TileGridSpec::origin_zero(2.),
            Mode::PerCell,
            AgentProfile::humanoid_default(),
            WallClearanceConvention::SolidBoundary,
        )
        .unwrap()
        .tile
        .unwrap()
    });
    assert!(a.areas.iter().any(|id| id.index() == 0));
    assert!(
        a.areas
            .iter()
            .any(|id| id.index() == 32 && a.area_costs[id.index()] == 2.)
    );
    assert!(a.areas.iter().all(|id| id.index() != 1));
    assert!(
        b.areas
            .iter()
            .any(|id| id.index() == 1 && b.area_costs[id.index()] == 1.)
    );
}

#[test]
fn projected_wall_queries_exclude_exterior_edges_and_own_chunk_seams_once() {
    for (t, p) in projections() {
        let mut nav = PartitionedGridNav2d::with_projection(5, 5, t, p).unwrap();
        for x in -1..=1 {
            for y in -1..=1 {
                nav.mount_open_chunk(Chunk::new(x, y)).unwrap();
            }
        }
        let mut walls = Vec::new();
        let clearance = GridWallClearance::SolidBoundary;
        let (lo, hi) = if t == T::Hex {
            // The outer edges of (5,0) and (-1,4) lie in the world AABB.
            nav.set_blocked(C::new(6, 0), true);
            nav.set_blocked(C::new(-2, 4), true);
            (C::new(0, 0), C::new(4, 4))
        } else {
            // Exterior edge of (0,2), parallel to the diamond's left side.
            nav.set_blocked(C::new(-1, 2), true);
            (C::new(1, 1), C::new(3, 3))
        };
        nav.extract_wall_segments_into(lo, hi, clearance, &mut walls)
            .unwrap();
        assert!(walls.is_empty(), "{p:?} {walls:?}");
        nav.set_blocked(C::new(5, 2), true);
        let mut right = Vec::new();
        nav.extract_wall_segments_into(C::default(), C::new(4, 4), clearance, &mut walls)
            .unwrap();
        nav.extract_wall_segments_into(C::new(5, 0), C::new(9, 4), clearance, &mut right)
            .unwrap();
        assert!(!walls.is_empty() && !right.is_empty());
        assert!(walls.iter().all(|w| !right.contains(w)));
        if t == T::Hex {
            assert!(
                walls
                    .iter()
                    .chain(&right)
                    .all(|w| ((w.end - w.start).length() - 1.).abs() < 1e-9)
            );
            nav.extract_wall_segments_into(C::new(5, 2), C::new(5, 2), clearance, &mut walls)
                .unwrap();
            assert_eq!(walls.len(), 6);
        }
    }
}

#[test]
fn rebased_wall_overlap_applies_infeasible_recovery_and_rejects_wrong_layout() {
    use nara_nav::{
        GridCrowd2d,
        hodox_avoid::{AvoidAgentId, AvoidAgentInput, AvoidError, AvoidOutcome, verim::Vec2 as V},
    };
    let origin = DVec2::new(1_000_000.125, -10_000.25);
    let grid = GridNav2d::with_projection(
        6,
        3,
        T::Square4,
        P::Orthogonal {
            origin,
            cell_size: DVec2::splat(1.),
        },
    )
    .unwrap();
    let mut walls = Vec::new();
    grid.extract_wall_segments_into(
        L::default(),
        L::new(5, 2),
        GridWallClearance::SolidBoundary,
        &mut walls,
    )
    .unwrap();
    let flow = grid.build_flow_field(&[L::new(5, 1)], 1);
    let mut crowd = GridCrowd2d::default();
    crowd.prepare(&walls, origin, &[], 1).unwrap();
    let start = V::new(0.16, 1.5);
    let mut agent = [AvoidAgentInput::new(AvoidAgentId(1), start, 0.2, 1., 0.5)];
    let other = GridNav2d::new(6, 3, 1., Vec2::ZERO).unwrap();
    assert_eq!(
        crowd.step(&other, &flow, &mut agent, 0.05),
        Err(AvoidError::InvalidInput)
    );
    assert_eq!(agent[0].agent.position, start);
    let result = crowd.step(&grid, &flow, &mut agent, 0.05).unwrap();
    assert!(matches!(result[0], AvoidOutcome::Infeasible { .. }));
    assert!(agent[0].agent.position.x > start.x);
    assert!(agent[0].agent.velocity.length() <= 1.00001);
    assert!(agent[0].preferred_velocity.x > 0.9);
}

#[test]
fn distant_breach_keeps_relative_priority_and_goal_occupants_yield() {
    use nara_nav::{
        GridCrowd2d,
        hodox_avoid::{AvoidAgentId, AvoidAgentInput, AvoidError, verim::Vec2 as V},
    };
    let mut grid = GridNav2d::new(330, 3, 1., Vec2::ZERO).unwrap();
    for y in [0, 2] {
        grid.set_blocked(L::new(5, y), true);
    }
    let mut crowd = GridCrowd2d::default();
    crowd.prepare(&[], DVec2::ZERO, &[], 4).unwrap();
    for goal in [15, 325] {
        let flow = grid.build_flow_field(&[L::new(goal, 1)], 1);
        let mut agents = [4.5, 3.5, goal as f32 - 0.1, goal as f32 + 0.2]
            .map(|x| AvoidAgentInput::new(AvoidAgentId(x as u64), V::new(x, 1.5), 0.2, 1., 0.5));
        let mut bad = agents;
        bad[3].agent.id = bad[0].agent.id;
        assert_eq!(
            crowd.step(&grid, &flow, &mut bad, 0.1),
            Err(AvoidError::InvalidInput)
        );
        crowd.step(&grid, &flow, &mut agents[..2], 0.1).unwrap();
        assert_eq!(
            agents[..2]
                .iter()
                .map(|a| a.agent.priority)
                .collect::<Vec<_>>(),
            [255, 254]
        );
        crowd.step(&grid, &flow, &mut agents[2..], 0.1).unwrap();
        assert_eq!(agents[3].agent.priority, 0);
        assert_eq!(agents[3].preferred_velocity, V::ZERO);
        assert!(agents[3].agent.velocity.x > 0.);
    }
}

#[test]
fn outside_walkable_islands_do_not_leak_into_whole_chunk_queries() {
    for (topology, p) in projections() {
        let (min, max, outside) = if topology == T::Hex {
            (
                C::default(),
                C::new(4, 4),
                vec![C::new(5, 0), C::new(-1, 4)],
            )
        } else {
            (C::new(1, 1), C::new(3, 3), vec![C::new(0, 2)])
        };
        let mut nav = PartitionedGridNav2d::with_projection(1, 1, topology, p).unwrap();
        for c in outside {
            nav.mount_open_chunk(Chunk::new(c.x, c.y)).unwrap();
            let mut walls = Vec::new();
            nav.extract_wall_segments_into(c, c, GridWallClearance::SolidBoundary, &mut walls)
                .unwrap();
            assert_eq!(walls.len(), if topology == T::Hex { 6 } else { 4 });
            nav.extract_wall_segments_into(min, max, GridWallClearance::SolidBoundary, &mut walls)
                .unwrap();
            assert!(walls.is_empty(), "{p:?} {c:?} {walls:?}");
        }
    }
}
