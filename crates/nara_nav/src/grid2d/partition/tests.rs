use super::*;
use h::GridScratch;
use nara_asset::tilemap::TileDefinition;

#[test]
fn cardinal_storage_tracks_edits_and_evictions_across_a_seam() {
    for (width, height) in [(4, 4), (5, 3)] {
        let mut nav = PartitionedGridNav2d::new(width, height, 1., Vec2::ZERO).unwrap();
        let right = NavChunkCoord2d::new(1, 0);
        for coord in [Default::default(), right] {
            nav.mount_open_chunk(coord).unwrap();
        }
        let a = GlobalGridCell::new(width as i32 - 1, 1);
        let b = GlobalGridCell::new(width as i32, 1);
        let opts = GridPathOptions {
            diagonal: false,
            max_expansions: 1,
            ..Default::default()
        };
        let mut scratch = GridScratch::with_capacity(64);
        let mut out = Vec::with_capacity(8);
        let ptr = out.as_ptr();
        for _ in 0..4 {
            assert!(
                nav.find_path_astar_into(a, b, opts, &mut scratch, &mut out)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(out, [a, b]);
            assert_eq!(out.as_ptr(), ptr);
            nav.set_blocked(b, true);
            assert!(nav.find_path_astar(a, b, opts).is_none());
            nav.set_blocked(b, false);
        }
        nav.unmount_chunk(right).unwrap();
        assert!(nav.find_path_astar(a, b, opts).is_none());
    }
}
#[test]
fn partition_obeys_expansion_budget() {
    let mut grid = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    grid.mount_open_chunk(Default::default()).unwrap();
    for max_expansions in [1, 0] {
        let path = grid.find_path_astar(
            GlobalGridCell::new(0, 0),
            GlobalGridCell::new(1, 0),
            GridPathOptions {
                max_expansions,
                ..Default::default()
            },
        );
        assert_eq!(path.is_some(), max_expansions == 1);
    }
}

#[test]
fn misses_keep_snapshot_directory_shared() {
    let mut nav = PartitionedGridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
    nav.mount_open_chunk(Default::default()).unwrap();
    let snapshot = nav.capture_snapshot();
    let absent = NavChunkCoord2d::new(-1, 0);
    assert!(nav.edit_chunk(absent, |_| ()).is_none());
    assert!(nav.unmount_chunk(absent).is_none());
    assert!(!nav.set_blocked(GlobalGridCell::new(-1, 0), true));
    assert!(Arc::ptr_eq(&nav.chunks, &snapshot.chunks));
}

fn obstacle(x: i32, y: i32) -> TilemapMutationLog {
    let log = TilemapMutationLog::new(Vec2::ONE);
    log.record(
        (x, y),
        TileDefinition {
            solid: true,
            ..Default::default()
        },
    );
    log
}

#[test]
fn local_and_moved_cursors_cannot_skip_the_new_halo() {
    let log = obstacle(-1, 1);
    let mut local = GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    local.rebuild_tilemap(&log, 1.).unwrap();
    assert!(local.is_walkable(GridCell::new(0, 1), 1));
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    let origin = NavChunkCoord2d::default();
    nav.mount_chunk(origin, local).unwrap();
    assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
    assert!(!nav.is_walkable(GlobalGridCell::new(0, 1), 1));
    nav.edit_chunk(origin, |g| g.rebuild_tilemap(&log, 1.).unwrap())
        .unwrap();
    assert!(nav.is_walkable(GlobalGridCell::new(0, 1), 1));
    assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
    assert!(!nav.is_walkable(GlobalGridCell::new(0, 1), 1));
    let moved = nav.unmount_chunk(origin).unwrap();
    nav.mount_chunk(NavChunkCoord2d::new(1, 0), moved).unwrap();
    assert!(!nav.is_walkable(GlobalGridCell::new(4, 1), 1));
    assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
    assert!(nav.is_walkable(GlobalGridCell::new(4, 1), 1));
    assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 0);
}

#[test]
fn signed_partition_opacity_survives_sparse_halos_and_snapshot_resync() {
    for radius in [1., 900.] {
        let mut nav = PartitionedGridNav2d::new(67, 3, 1., Vec2::ZERO).unwrap();
        for x in [-1, 0] {
            nav.mount_open_chunk(NavChunkCoord2d::new(x, 0)).unwrap();
        }
        let c = |x| GlobalGridCell::new(x, 1);
        let log = obstacle(-1, 1);
        log.record(
            (-65, 1),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        nav.set_opaque(c(-65), false);
        nav.set_opaque(c(65), true);
        nav.update_tilemap_region(&log, radius).unwrap();
        assert_eq!(nav.rebuild_tilemap(&log, radius).unwrap(), 402);
        assert!(nav.is_opaque(c(-1)) && !nav.is_walkable(c(-1), 1));
        assert!(!nav.has_line_of_sight(c(-3), c(1)));
        assert!(!nav.is_opaque(c(0)) && !nav.is_walkable(c(0), 1));
        let saved = nav.capture_snapshot();
        nav.set_opaque(c(-65), true);
        nav.set_opaque(c(65), false);
        log.record((-1, 1), TileDefinition::default());
        nav.update_tilemap_region(&log, radius).unwrap();
        assert!(!nav.is_opaque(c(-1)));
        assert!(nav.has_line_of_sight(c(-3), c(1)));
        nav.restore_snapshot(&saved).unwrap();
        assert!(nav.is_opaque(c(-1)));
        nav.update_tilemap_region(&log, radius).unwrap();
        assert!(!nav.is_opaque(c(-1)) && !nav.is_opaque(c(-65)) && nav.is_opaque(c(65)));
    }
}

#[test]
fn overlapping_halos_stage_only_bounded_output_and_fail_atomically() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    for x in 0..256 {
        nav.mount_open_chunk(NavChunkCoord2d::new(x, 0)).unwrap();
    }
    let log = obstacle(0, 1);
    let before = (nav.digest(), nav.revision(), log.revisions());
    assert!(matches!(
        nav.update_with_budget(&log, 900., 3603, false),
        Err(GridNavError::InvalidDimensions { max_cells: 3603 })
    ));
    assert_eq!((nav.digest(), nav.revision(), log.revisions()), before);
    assert_eq!(nav.update_tilemap_region(&log, 900.).unwrap(), 901 * 4);
    assert_eq!(log.revisions().nav.last_scanned_cells, 901 * 4);
    for x in 0..1024 {
        for y in 0..4 {
            assert_eq!(nav.is_walkable(GlobalGridCell::new(x, y), 1), x > 900);
        }
    }
}

#[test]
fn exact_scale_and_pending_publications_are_protected() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    let coord = NavChunkCoord2d::default();
    let incompatible = GridNav2d::new(4, 4, 1. + f32::EPSILON, Vec2::ZERO).unwrap();
    assert!(matches!(
        nav.mount_chunk(coord, incompatible),
        Err(PartitionedGridNavError::ChunkLayoutMismatch { .. })
    ));
    let snapshot = nav.capture_snapshot();
    nav.mount_open_chunk(coord).unwrap();
    nav.staged = Some((
        NavChunkCoord2d::new(1, 0),
        GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap(),
    ));
    assert_eq!(
        nav.restore_snapshot(&snapshot),
        Err(PartitionedGridNavError::StagedPublishPending)
    );
    assert!(nav.staged.is_some());
    assert!(nav.chunk(coord).is_some());
    nav.staged.take();
    nav.restore_snapshot(&snapshot).unwrap();
    assert_eq!(nav.resident_chunk_count(), 0);
}

#[test]
fn fallback_mount_checks_cumulative_page_cost_before_publication() {
    let mut nav = PartitionedGridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
    // Share one template to exercise the worst-case CoW budget cheaply.
    let page = std::sync::Arc::new(GridChunk::new(64, vec![PADDING; 4096]).unwrap());
    let mut count = 0;
    while super::super::fits_pages(count + 1, 64, GridNav2d::MAX_CELLS) {
        nav.unified
            .mount_chunk(ChunkCoord::new(count as i32, 0), page.clone())
            .unwrap();
        count += 1;
    }
    let coord = NavChunkCoord2d::new(-1, 0);
    let grid = GridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
    assert!(matches!(
        nav.mount_chunk(coord, grid),
        Err(PartitionedGridNavError::InvalidChunkDimensions { .. })
    ));
    assert!(nav.mount_open_chunk(coord).is_err());
    assert_eq!(nav.resident_chunk_count(), 0);
    assert_eq!(nav.revision(), 0);
}

#[test]
fn streamed_page_tracking_can_be_drained_after_each_publication() {
    let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    for x in -128..128 {
        let coord = NavChunkCoord2d::new(x, 0);
        nav.mount_open_chunk(coord).unwrap();
        assert_eq!(
            nav.take_dirty_chunks(),
            BTreeSet::from([ChunkCoord::new(x, 0)])
        );
        nav.unmount_chunk(coord).unwrap();
        assert_eq!(nav.dirty_chunks().len(), 1);
        nav.clear_dirty_chunks();
        assert!(nav.dirty_chunks().is_empty());
    }
}
