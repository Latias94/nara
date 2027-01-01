use glam::Vec2;
use nara_nav::prelude::{
    GlobalGridCell, GridCell, GridNav2d, GridPathOptions, NavChunkCoord2d, PartitionedGridNav2d,
    PartitionedGridNavError,
};

fn chunk(x: i32, y: i32) -> NavChunkCoord2d {
    NavChunkCoord2d::new(x, y)
}

fn gcell(x: i32, y: i32) -> GlobalGridCell {
    GlobalGridCell::new(x, y)
}

#[test]
fn unresident_chunks_are_strictly_non_walkable_and_block_paths() {
    let mut nav = PartitionedGridNav2d::new(8, 8, 2.0, Vec2::ZERO).unwrap();

    // Mount (-2, -1) and (0, -1), leaving the middle chunk (-1, -1) unresident.
    nav.mount_open_chunk(chunk(-2, -1)).unwrap();
    nav.mount_open_chunk(chunk(0, -1)).unwrap();

    let start = gcell(-15, -4); // inside (-2, -1)
    let unresident_cell = gcell(-4, -4); // inside (-1, -1)
    let goal = gcell(4, -4); // inside (0, -1)

    assert!(nav.is_walkable(start, 1));
    assert!(!nav.is_walkable(unresident_cell, 1));
    assert!(nav.is_walkable(goal, 1));
    assert!(!nav.is_world_walkable(nav.global_cell_to_world(unresident_cell), 1));
    assert!(!nav.set_blocked(unresident_cell, false));

    let options = GridPathOptions::default();
    assert!(
        nav.find_path_astar(start, unresident_cell, options)
            .is_none()
    );
    assert!(
        nav.find_path_astar(unresident_cell, goal, options)
            .is_none()
    );
    assert!(nav.find_path_astar(start, goal, options).is_none());

    // Mounting the middle chunk (-1, -1) stitches all three chunks seamlessly.
    nav.mount_open_chunk(chunk(-1, -1)).unwrap();
    assert!(nav.is_walkable(unresident_cell, 1));
    let stitched = nav.find_path_astar(start, goal, options).unwrap();
    assert_eq!(stitched.cells.first(), Some(&start));
    assert_eq!(stitched.cells.last(), Some(&goal));
    assert_eq!(stitched.cells.len(), 20);
    assert_eq!(stitched.total_cost, 190);
    for pair in stitched.cells.windows(2) {
        assert_eq!(
            pair[0]
                .x
                .abs_diff(pair[1].x)
                .max(pair[0].y.abs_diff(pair[1].y)),
            1
        );
        assert!(nav.is_walkable(pair[1], 1));
    }

    // Unmounting (-1, -1) immediately restores the unresident boundary and blocks the path.
    assert!(nav.unmount_chunk(chunk(-1, -1)).is_some());
    assert!(!nav.is_walkable(unresident_cell, 1));
    assert!(nav.find_path_astar(start, goal, options).is_none());
}

#[test]
fn negative_and_positive_chunks_stitch_across_three_boundaries_with_zero_seams() {
    let mut nav = PartitionedGridNav2d::new(8, 8, 1.0, Vec2::ZERO).unwrap();
    for x in [-2, -1, 0, 1] {
        nav.mount_open_chunk(chunk(x, -1)).unwrap();
    }

    // Verify exact Euclidean coordinate splitting at every seam between -16..16.
    for (global_x, expected_chunk_x, expected_local_x) in [
        (-16, -2, 0),
        (-9, -2, 7),
        (-8, -1, 0),
        (-1, -1, 7),
        (0, 0, 0),
        (7, 0, 7),
        (8, 1, 0),
        (15, 1, 7),
    ] {
        let cell = gcell(global_x, -1);
        let (c, local) = nav.split_global_cell(cell).unwrap();
        assert_eq!(c, chunk(expected_chunk_x, -1));
        assert_eq!(local, GridCell::new(expected_local_x, 7));
        assert_eq!(nav.compose_global_cell(c, local), Some(cell));
        let world = nav.global_cell_to_world(cell);
        assert_eq!(nav.world_to_global_cell(world), Some(cell));
        assert_eq!(nav.world_to_chunk(world), Some(c));
    }

    // Traverse across 3 consecutive chunk boundaries: (-2,-1) -> (-1,-1) -> (0,-1) -> (1,-1).
    let start_world = Vec2::new(-15.5, -4.5); // global (-16, -5) in chunk (-2, -1)
    let goal_world = Vec2::new(15.5, -4.5); // global (15, -5) in chunk (1, -1)
    let path = nav
        .find_world_path(start_world, goal_world, GridPathOptions::default())
        .unwrap();
    assert_eq!(path.cells.first(), Some(&gcell(-16, -5)));
    assert_eq!(path.cells.last(), Some(&gcell(15, -5)));
    assert_eq!(path.cells.len(), 32);
    assert_eq!(path.total_cost, 310);

    let visited_chunks: Vec<NavChunkCoord2d> = path
        .cells
        .iter()
        .map(|&cell| nav.split_global_cell(cell).unwrap().0)
        .fold(Vec::new(), |mut acc, coord| {
            if acc.last() != Some(&coord) {
                acc.push(coord);
            }
            acc
        });
    assert_eq!(
        visited_chunks,
        vec![chunk(-2, -1), chunk(-1, -1), chunk(0, -1), chunk(1, -1)]
    );

    // Backtracking in reverse uses the exact same total cost and seamless steps.
    let reverse = nav
        .find_world_path(goal_world, start_world, GridPathOptions::default())
        .unwrap();
    assert_eq!(reverse.total_cost, path.total_cost);
    assert_eq!(reverse.cells.len(), path.cells.len());
}

#[test]
fn diagonal_steps_cannot_cut_corners_across_unresident_chunk_seams() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1.0, Vec2::ZERO).unwrap();

    // Only diagonally touching (-1, -1) and (0, 0) are resident; (-1, 0) and (0, -1) are unloaded.
    nav.mount_open_chunk(chunk(-1, -1)).unwrap();
    nav.mount_open_chunk(chunk(0, 0)).unwrap();

    let corner_neg = gcell(-1, -1); // top-right of (-1, -1)
    let corner_pos = gcell(0, 0); // bottom-left of (0, 0)
    assert!(nav.is_walkable(corner_neg, 1));
    assert!(nav.is_walkable(corner_pos, 1));
    assert!(!nav.is_walkable(gcell(-1, 0), 1));
    assert!(!nav.is_walkable(gcell(0, -1), 1));

    // Must NOT cut diagonally through the two unresident orthogonal neighbors!
    assert!(
        nav.find_path_astar(corner_neg, corner_pos, GridPathOptions::default())
            .is_none()
    );

    // Mounting one orthogonal neighbor allows a 2-step cardinal bend (cost 20), not diagonal (14).
    nav.mount_open_chunk(chunk(0, -1)).unwrap();
    let bent = nav
        .find_path_astar(corner_neg, corner_pos, GridPathOptions::default())
        .unwrap();
    assert_eq!(bent.cells, vec![corner_neg, gcell(0, -1), corner_pos]);
    assert_eq!(bent.total_cost, 20);

    // Mounting the second orthogonal neighbor opens the true diagonal step (cost 14).
    nav.mount_open_chunk(chunk(-1, 0)).unwrap();
    let diagonal_path = nav
        .find_path_astar(corner_neg, corner_pos, GridPathOptions::default())
        .unwrap();
    assert_eq!(diagonal_path.cells, vec![corner_neg, corner_pos]);
    assert_eq!(diagonal_path.total_cost, 14);
}

#[test]
fn path_detours_around_unmounted_chunk_through_resident_bridge_and_validates_chunk_layout() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1.0, Vec2::ZERO).unwrap();
    // Mount a U-shaped bridge around unresident center chunk (0, 0):
    // (-1, 0) -> (-1, 1) -> (0, 1) -> (1, 1) -> (1, 0)
    for coord in [
        chunk(-1, 0),
        chunk(-1, 1),
        chunk(0, 1),
        chunk(1, 1),
        chunk(1, 0),
    ] {
        nav.mount_open_chunk(coord).unwrap();
    }
    let start = gcell(-2, 1);
    let goal = gcell(5, 1);
    let detour = nav
        .find_path_astar(start, goal, GridPathOptions::default())
        .unwrap();
    for &cell in &detour.cells {
        let (c, _) = nav.split_global_cell(cell).unwrap();
        assert_ne!(c, chunk(0, 0), "path entered unresident chunk (0, 0)");
        assert!(nav.is_walkable(cell, 1));
    }

    // Mounting a mismatched chunk grid is rejected with a typed error.
    let wrong_size = GridNav2d::new(8, 4, 1.0, Vec2::ZERO).unwrap();
    assert_eq!(
        nav.mount_chunk(chunk(0, 0), wrong_size).unwrap_err(),
        PartitionedGridNavError::ChunkLayoutMismatch {
            width: 8,
            height: 4,
            expected_width: 4,
            expected_height: 4,
        }
    );

    // Mounting the valid (0, 0) chunk shortens the route straight across (0, 0).
    let valid_center = GridNav2d::new(4, 4, 1.0, nav.chunk_origin_world(chunk(0, 0))).unwrap();
    nav.mount_chunk(chunk(0, 0), valid_center).unwrap();
    let direct = nav
        .find_path_astar(start, goal, GridPathOptions::default())
        .unwrap();
    assert!(direct.total_cost < detour.total_cost);
    assert!(
        direct
            .cells
            .iter()
            .any(|&cell| nav.split_global_cell(cell).unwrap().0 == chunk(0, 0))
    );
}

#[test]
fn chunks_outside_signed_cell_space_never_become_resident() {
    let mut nav = PartitionedGridNav2d::new(3, 5, 1., Vec2::ZERO).unwrap();
    let last_x = i32::MAX.div_euclid(3);
    let first_y = i32::MIN.div_euclid(5);
    for invalid in [chunk(last_x + 1, 0), chunk(0, first_y - 1)] {
        let grid = GridNav2d::new(3, 5, 1., Vec2::ZERO).unwrap();
        assert!(nav.mount_chunk(invalid, grid).is_err());
        assert!(nav.mount_open_chunk(invalid).is_err());
    }
    assert_eq!(nav.resident_chunk_count(), 0);
    nav.mount_chunk(
        chunk(last_x, first_y),
        GridNav2d::new(3, 5, 1., Vec2::ZERO).unwrap(),
    )
    .unwrap();
    assert!(nav.is_walkable(gcell(i32::MAX, i32::MIN), 1));
}
