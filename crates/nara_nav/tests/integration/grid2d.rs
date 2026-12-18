use glam::Vec2;
use nara_nav::prelude::{GridCell, GridNav2d, GridPathOptions};

fn cell(x: u32, y: u32) -> GridCell {
    GridCell::new(x, y)
}

fn grid(width: u32, height: u32) -> GridNav2d {
    GridNav2d::new(width, height, 2.0, Vec2::new(-8.0, 3.0)).unwrap()
}

#[test]
fn geometry_budgets_and_world_bounds_are_checked() {
    assert!(GridNav2d::new(u32::MAX, u32::MAX, 1.0, Vec2::ZERO).is_err());
    assert!(GridNav2d::with_max_cells(5, 5, 1.0, Vec2::ZERO, 24).is_err());
    assert!(GridNav2d::new(0, 2, 1.0, Vec2::ZERO).is_err());
    for size in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert!(GridNav2d::new(2, 2, size, Vec2::ZERO).is_err());
    }
    let grid = grid(3, 2);
    assert_eq!(grid.world_to_cell(grid.origin()), Some(cell(0, 0)));
    assert_eq!(grid.world_to_cell(Vec2::new(-2.0, 3.0)), None);
    assert_eq!(grid.world_to_cell(Vec2::new(-8.01, 3.0)), None);
    assert_eq!(grid.world_to_cell(Vec2::NAN), None);
    assert_eq!(grid.cell_to_world(cell(3, 0)), None);
    assert_eq!(
        grid.world_to_cell(grid.cell_to_world(cell(2, 1)).unwrap()),
        Some(cell(2, 1))
    );
}

#[test]
fn dynamic_door_changes_revision_and_reachability() {
    let mut grid = grid(7, 5);
    let door = cell(3, 2);
    let search =
        |grid: &GridNav2d| grid.find_path_jps(cell(0, 2), cell(6, 2), GridPathOptions::default());
    assert!(grid.set_rect_blocked(cell(3, 0), cell(3, 4), true));
    assert!(search(&grid).is_none());
    assert!(!grid.set_blocked(cell(7, 0), true));
    assert!(!grid.set_rect_blocked(cell(3, 0), cell(3, 5), false));
    assert_eq!(grid.revision(), 1);
    assert!(grid.set_blocked(door, false));
    assert!(search(&grid).unwrap().cells.contains(&door));
    assert!(grid.set_blocked(door, true));
    assert!(search(&grid).is_none());
    assert_eq!(grid.revision(), 3);
}

#[test]
fn mixed_block_edits_are_observed_in_order_by_concurrent_queries() {
    let mut grid = grid(5, 5);
    let center = cell(2, 2);
    grid.set_rect_blocked(cell(0, 0), cell(4, 4), true);
    grid.set_rect_blocked(cell(1, 1), cell(3, 3), false);
    grid.set_blocked(center, true);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert_eq!(
                grid.build_flow_field(&[center], 1).integration_cost(center),
                None
            )
        });
        scope.spawn(|| {
            assert!(!grid.is_walkable(center, 1));
            assert!(grid.is_walkable(cell(1, 1), 1));
            assert!(!grid.is_walkable(cell(4, 4), 1));
        });
    });
    grid.set_blocked(center, false);
    grid.set_rect_blocked(cell(1, 1), cell(1, 3), true);
    assert!(grid.is_walkable(center, 1));
    assert!(!grid.is_walkable(cell(1, 2), 1));
    assert_eq!(grid.revision(), 5);
}

#[test]
fn blocked_zero_cost_and_masked_neighbors_prevent_corner_cutting() {
    let mut grid = grid(2, 2);
    let start = cell(0, 0);
    let goal = cell(1, 1);
    let options = GridPathOptions {
        area_mask: 1,
        ..Default::default()
    };
    grid.set_cost(cell(1, 0), 0);
    assert_eq!(
        grid.find_path_jps(start, goal, options).unwrap().total_cost,
        20
    );
    grid.set_area_mask(cell(0, 1), 2);
    assert!(grid.find_path_astar(start, goal, options).is_none());
    assert!(grid.find_path_jps(start, goal, options).is_none());
    assert_eq!(
        grid.build_flow_field(&[goal], 1).integration_cost(start),
        None
    );
    grid.set_blocked(cell(0, 1), true);
    assert!(
        grid.find_path_jps(start, goal, Default::default())
            .is_none()
    );
}

#[test]
fn swamp_detour_and_reverse_integration_charge_the_entered_cell() {
    let mut grid = grid(5, 3);
    let start = cell(0, 1);
    let goal = cell(4, 1);
    grid.set_cost(cell(2, 1), 200);
    grid.set_cost(goal, 7);
    for diagonal in [false, true] {
        let options = GridPathOptions {
            diagonal,
            ..Default::default()
        };
        let path = grid.find_path_astar(start, goal, options).unwrap();
        assert!(!path.cells.contains(&cell(2, 1)));
        assert_eq!(path.total_cost, if diagonal { 44 } else { 57 });
        assert_eq!(grid.find_path_jps(start, goal, options), Some(path));
    }
    let field = grid.build_flow_field(&[goal], 1);
    assert_eq!(field.integration_cost(start), Some(44));
    assert_eq!(field.integration_cost(cell(3, 1)), Some(7));
}

#[test]
fn equal_cost_routes_prefer_the_lower_row_and_replay_identically() {
    let mut grid = grid(5, 3);
    let start = cell(0, 1);
    let goal = cell(4, 1);
    grid.set_blocked(cell(2, 1), true);
    let options = GridPathOptions::default();
    let path = grid.find_path_astar(start, goal, options).unwrap();
    assert!(path.cells.contains(&cell(2, 0)));
    assert_eq!(grid.find_path_astar(start, goal, options), Some(path));
    let jumps = grid.find_path_jps(start, goal, options).unwrap();
    assert_eq!(grid.find_path_jps(start, goal, options), Some(jumps));
}

#[test]
fn jump_points_skip_open_rooms_and_obey_expansion_limits() {
    let grid = grid(80, 50);
    let start = cell(0, 0);
    let goal = cell(79, 49);
    let options = GridPathOptions::default();
    let a = grid.find_path_astar(start, goal, options).unwrap();
    let j = grid.find_path_jps(start, goal, options).unwrap();
    assert_eq!(a.total_cost, j.total_cost);
    assert_eq!(j.cells.len(), 80);
    assert!(j.expansions < a.expansions);
    let limited = GridPathOptions {
        max_expansions: j.expansions,
        smooth: true,
        ..options
    };
    assert!(grid.find_path_astar(start, goal, limited).is_none());
    assert_eq!(
        grid.find_path_jps(start, goal, limited).unwrap().cells,
        [start, cell(49, 49), goal]
    );
    let cardinal = GridPathOptions {
        diagonal: false,
        smooth: true,
        ..options
    };
    assert_eq!(
        grid.find_path_astar(start, goal, cardinal),
        grid.find_path_jps(start, goal, cardinal)
    );
    assert_eq!(
        grid.find_path_jps(start, start, options).unwrap().cells,
        [start]
    );
}

#[test]
fn jump_search_matches_astar_through_mazes_and_disconnected_rooms() {
    let mut seed = 739_u32;
    for _ in 0..256 {
        let mut grid = grid(13, 11);
        for y in 0..11 {
            for x in 0..13 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                grid.set_blocked(cell(x, y), seed >> 24 < 69);
            }
        }
        for (start, goal) in [
            (cell(0, 0), cell(12, 10)),
            (cell(10, 0), cell(2, 8)),
            (cell(12, 5), cell(0, 5)),
        ] {
            grid.set_blocked(start, false);
            grid.set_blocked(goal, false);
            let options = GridPathOptions::default();
            let a = grid.find_path_astar(start, goal, options);
            let j = grid.find_path_jps(start, goal, options);
            assert_eq!(
                a.as_ref().map(|p| p.total_cost),
                j.as_ref().map(|p| p.total_cost),
                "seed {seed}, {start:?} to {goal:?}"
            );
            if let Some(path) = j {
                assert_eq!(path.cells.first(), Some(&start));
                assert_eq!(path.cells.last(), Some(&goal));
                let mut cost = 0;
                for pair in path.cells.windows(2) {
                    let [a, b] = [pair[0], pair[1]];
                    assert_eq!(a.x.abs_diff(b.x).max(a.y.abs_diff(b.y)), 1);
                    assert!(
                        grid.is_walkable(cell(a.x, b.y), 1) && grid.is_walkable(cell(b.x, a.y), 1)
                    );
                    assert!(grid.is_walkable(b, 1));
                    cost += if a.x != b.x && a.y != b.y { 14 } else { 10 };
                }
                assert_eq!(cost, path.total_cost);
            }
        }
    }
}

#[test]
fn flow_is_deterministic_and_strictly_descends_to_the_cheapest_goal() {
    let mut grid = grid(11, 9);
    grid.set_rect_blocked(cell(3, 0), cell(3, 7), true);
    let goals = [cell(2, 0), cell(10, 1)];
    let field = grid.build_flow_field(&goals, 1);
    let reversed =
        grid.build_flow_field(&[goals[1], goals[0], goals[1], cell(3, 0), cell(50, 1)], 1);
    assert_eq!(field.sample_world_direction(Vec2::NAN), Vec2::ZERO);
    for y in 0..9 {
        for x in 0..11 {
            let mut current = cell(x, y);
            let direction = field.sample_direction(current);
            assert!(direction.is_finite());
            assert_eq!(direction, reversed.sample_direction(current));
            assert_eq!(
                direction,
                field.sample_world_direction(grid.cell_to_world(current).unwrap())
            );
            let cheapest = goals
                .iter()
                .filter_map(|&goal| grid.find_path_astar(current, goal, Default::default()))
                .map(|p| p.total_cost as u32)
                .min();
            assert_eq!(field.integration_cost(current), cheapest);
            if cheapest.is_none() {
                assert_eq!(direction, Vec2::ZERO);
                continue;
            }
            while !goals.contains(&current) {
                let dir = field.sample_direction(current);
                assert!((dir.length() - 1.0).abs() < 1e-6);
                let next = cell(
                    current.x.checked_add_signed(dir.x.round() as i32).unwrap(),
                    current.y.checked_add_signed(dir.y.round() as i32).unwrap(),
                );
                assert!(
                    grid.is_walkable(cell(next.x, current.y), 1)
                        && grid.is_walkable(cell(current.x, next.y), 1)
                );
                assert!(
                    field.integration_cost(next).unwrap()
                        < field.integration_cost(current).unwrap()
                );
                current = next;
            }
            assert_eq!(field.sample_direction(current), Vec2::ZERO);
            if (x, y) == (4, 0) {
                assert_eq!(current, goals[1]);
            }
        }
    }
}
