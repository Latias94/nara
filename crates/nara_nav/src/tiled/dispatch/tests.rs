use std::{collections::BTreeMap, sync::Mutex};

use nara_core::{Affine3A, Quat, Vec2};

use super::*;
use crate::{NavMesh3dAsset, NavObstacleShape3d};

const WEST: NavTileCoord = NavTileCoord::new(0, 0);
const EAST: NavTileCoord = NavTileCoord::new(1, 0);

fn tile(coord: NavTileCoord, height: f32) -> NavMeshTile3d {
    tile_in(
        super::super::NavTileConfig::default()
            .tile_bounds(coord)
            .unwrap(),
        height,
    )
}

fn tile_in(NavTileBounds { min, max }: NavTileBounds, height: f32) -> NavMeshTile3d {
    NavMeshTile3d::new(
        NavMesh3dAsset::new(
            vec![
                Vec3::new(min.x, height, min.y),
                Vec3::new(max.x, height, min.y),
                Vec3::new(max.x, height, max.y),
                Vec3::new(min.x, height, max.y),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap(),
    )
}

#[test]
fn variant_switch_reprojects_live_links_onto_the_selected_triangles() {
    use hodox::identity::TileVariantId;
    let mut grid = TiledNavMesh3d::default();
    let remote = NavTileCoord::new(2, 0);
    let base = tile(WEST, 0.);
    let variant = NavMesh3dAsset::new(base.mesh().vertices().to_vec(), vec![[0, 2, 3]]).unwrap();
    grid.insert_tile(WEST, base.with_variant(TileVariantId(1), variant).unwrap())
        .unwrap();
    grid.insert_tile(remote, tile(remote, 0.)).unwrap();
    let start = Vec3::new(2., 0., 6.);
    let end = Vec3::new(35., 0., 6.);
    let id = grid
        .add_off_mesh_link(
            crate::OffMeshLink3d {
                start,
                end,
                bidirectional: true,
                cost_multiplier: 1.,
                area: crate::NavAreaId(0),
                tag: 7,
            },
            0.,
        )
        .unwrap();
    for (variant, face) in [(0, 1), (1, 0), (0, 1)] {
        grid.set_tile_variant(WEST, TileVariantId(variant)).unwrap();
        let anchor = grid.links.entries[&id].anchors[0];
        assert_eq!(anchor.face.triangle, face);
        assert!(grid.walkable(anchor.face, grid.filter()));
        let path = grid.find_path(start, end, 0.).unwrap();
        assert_eq!(path.links()[0].id, id);
        assert!(grid.is_path_current(&path));
    }
}

#[test]
fn variant_switch_rejects_stale_corridors_and_invalid_ids_atomically() {
    use hodox::identity::TileVariantId;
    let mut grid = TiledNavMesh3d::default();
    let raised = TileVariantId(1);
    let product = tile(WEST, 0.)
        .with_variant(raised, tile(WEST, 2.).mesh().clone())
        .unwrap();
    grid.insert_tile(WEST, product).unwrap();
    let start = Vec3::new(2., 0., 2.);
    let path = grid.find_path(start, start + Vec3::X, 0.).unwrap();
    assert!(grid.is_path_current(&path));
    grid.set_tile_variant(WEST, raised).unwrap();
    assert!(!grid.is_path_current(&path));
    assert_eq!(grid.find_nearest_point(start, 0.), None);
    assert_eq!(
        grid.find_nearest_point(start, 2.),
        Some(start + Vec3::Y * 2.)
    );
    let count = grid.publications().len();
    assert!(grid.set_tile_variant(WEST, TileVariantId(2)).is_err());
    assert_eq!(grid.publications().len(), count);
    assert_eq!(grid.view().tile_variant(WEST.into()), Some(raised));
}

#[test]
fn completed_async_products_enter_the_world_only_at_the_fixed_barrier() {
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(1.));
    grid.insert_tile(WEST, tile(WEST, 0.)).unwrap();
    grid.mark_dirty(WEST).unwrap();
    let mut stats = TiledNavMeshStats::default();
    let mut state = BakeState::default();
    let count = grid.publications().len();
    state.run_frame_ordered::<false>(
        &mut grid,
        &mut stats,
        &Default::default(),
        Default::default(),
        EntityOrderKey::Runtime,
        |_, coord, _| BakeTask::Ready(Some(Box::new(Ok(Some(tile(coord, 1.)))))),
    );
    let p = Vec3::new(2., 0., 3.);
    assert_eq!(grid.find_nearest_point(p, 0.), Some(p));
    assert_eq!(grid.publications().len(), count);
    #[cfg(feature = "rollback")]
    assert_eq!(
        super::super::rollback::admit(Some(&grid), None, false),
        Err(crate::rollback::BakeCheckpointError::Unsettled)
    );
    grid.runtime.history.tick = 5;
    grid.publish_completed(&mut stats);
    assert_eq!(grid.find_nearest_point(p, 1.), Some(p + Vec3::Y));
    assert_eq!(grid.publications().back().unwrap().0, 5);
}

struct ShapeBake(f32);

impl NavTileBaker for ShapeBake {
    fn bake(&self, coord: NavTileCoord, request: NavTileBakeRequest) -> BakeResult {
        Ok(request.obstacles.is_empty().then(|| tile(coord, self.0)))
    }
}

#[derive(Default)]
struct Driver {
    state: BakeState,
    stats: TiledNavMeshStats,
    jobs: BTreeMap<u64, (NavTileBakeRequest, DeferredResult)>,
}

impl Driver {
    fn frame(&mut self, grid: &mut TiledNavMesh3d, capacity: usize) {
        self.state.run_frame(
            grid,
            &mut self.stats,
            &TiledNavMeshBakeSettings {
                max_concurrent_bakes: capacity,
                max_dispatches_per_frame: capacity,
                deterministic: false,
                obstacle_change_epsilon: 0.001,
            },
            NavTileBakeFocus::default(),
            |_, _, request| {
                let result = Arc::new(Mutex::new(None));
                self.jobs
                    .insert(request.generation, (request, Arc::clone(&result)));
                BakeTask::Deferred(result)
            },
        );
    }

    fn complete(&mut self, version: u64, tile: Option<NavMeshTile3d>) {
        *self.jobs.remove(&version).unwrap().1.lock().unwrap() = Some(Ok(tile));
    }
}

#[test]
fn replacing_a_grid_or_baker_releases_the_only_slot_before_the_old_task_finishes() {
    for replace_grid in [true, false] {
        let mut driver = Driver::default();
        let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.));
        grid.insert_tile(WEST, tile(WEST, 0.)).unwrap();
        let first = grid.mark_dirty(WEST).unwrap().generation();
        driver.frame(&mut grid, 1);
        let old = driver.jobs[&first].1.clone();
        if replace_grid {
            grid = TiledNavMesh3d::default().with_baker(ShapeBake(1.));
            grid.insert_tile(WEST, tile(WEST, 0.)).unwrap();
            grid.mark_dirty(WEST).unwrap();
        } else {
            grid.set_baker(ShapeBake(1.));
        }
        driver.frame(&mut grid, 1);
        assert_eq!(driver.stats.discarded_stale_bakes, 1);
        assert_eq!(driver.state.in_flight.len(), 1);
        assert!(!Arc::ptr_eq(&driver.jobs[&first].1, &old));
        driver.complete(first, Some(tile(WEST, 1.)));
        driver.frame(&mut grid, 1);
        assert_eq!(driver.stats.completed_swaps, 1);
    }
}

#[test]
fn out_of_order_publications_preserve_the_load_epoch_with_two_slots() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let old = grid.mark_dirty(WEST).unwrap().generation();
    driver.frame(&mut grid, 2);
    grid.remove_tile(WEST).unwrap();
    grid.insert_tile(WEST, tile(WEST, 1.0)).unwrap();
    let new = grid.mark_dirty(WEST).unwrap().generation();
    assert!(new > grid.tile_generation(WEST).unwrap());
    driver.frame(&mut grid, 2);
    driver.complete(new, Some(tile(WEST, 2.0)));
    driver.frame(&mut grid, 2);
    driver.complete(old, None);
    driver.frame(&mut grid, 2);
    assert_eq!(grid.tile_generation(WEST), Some(new));
    assert_eq!(driver.stats.completed_swaps, 1);
    assert_eq!(driver.stats.discarded_stale_bakes, 1);
}

#[test]
fn replacing_the_baker_requeues_running_tiles_and_discards_their_old_results() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    let west = grid.mark_dirty(WEST).unwrap().generation();
    let east = grid.mark_dirty(EAST).unwrap().generation();
    driver.frame(&mut grid, 2);
    let latest = grid.mark_dirty(WEST).unwrap().generation();

    grid.set_baker(ShapeBake(5.0));
    let new_east = Arc::new(Mutex::new(None));
    driver.state.run_frame(
        &mut grid,
        &mut driver.stats,
        &TiledNavMeshBakeSettings {
            max_concurrent_bakes: 4,
            max_dispatches_per_frame: 2,
            deterministic: true,
            obstacle_change_epsilon: 0.0,
        },
        NavTileBakeFocus::default(),
        |baker, coord, request| {
            if coord == EAST {
                assert_eq!(request.generation, east);
                *new_east.lock().unwrap() = Some(baker.bake(coord, request));
                BakeTask::Deferred(Arc::clone(&new_east))
            } else {
                BakeTask::spawn(baker, coord, request, true)
            }
        },
    );
    assert_eq!(grid.tile_generation(WEST), Some(latest));
    assert_eq!(grid.tile_generation(EAST), None);

    let east_result = new_east.lock().unwrap().take().unwrap();
    driver.complete(west, Some(tile(WEST, 0.0)));
    driver.complete(east, Some(tile(EAST, 0.0)));
    driver.frame(&mut grid, 4);
    assert_eq!(grid.tile_generation(EAST), None);
    *new_east.lock().unwrap() = Some(east_result);
    driver.frame(&mut grid, 4);
    assert_eq!(grid.tile_generation(EAST), Some(east));
    for coord in [WEST, EAST] {
        assert_eq!(grid.tile(coord).unwrap().mesh().vertices()[0].y, 5.0);
    }
    assert_eq!(driver.stats.completed_swaps, 2);
    assert_eq!(driver.stats.discarded_stale_bakes, 2);
    assert_eq!(driver.stats.dirty_queue_len, 0);
    assert!(driver.jobs.is_empty());
}

#[test]
fn rebasing_keeps_queued_and_in_flight_bakes_in_the_source_frame() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    let west = grid.mark_dirty(WEST).unwrap().generation();
    let east = grid.mark_dirty(EAST).unwrap().generation();
    driver.frame(&mut grid, 1);
    let source_bounds = grid.config().tile_bounds(EAST).unwrap();
    let delta = Vec3::new(-50_000.0, -5.0, 13.0);
    grid.set_source_to_local(delta.as_dvec3());
    driver.complete(west, Some(tile(WEST, 0.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(driver.jobs[&east].0.bounds, source_bounds);
    driver.complete(east, Some(tile(EAST, 0.0)));
    driver.frame(&mut grid, 1);
    let start = Vec3::new(2.0, 0.0, 4.0) + delta;
    let end = Vec3::new(30.0, 0.0, 4.0) + delta;
    assert_eq!(
        grid.find_path(start, end, 0.01).unwrap().points(),
        &[start, end]
    );
    assert_eq!(driver.stats.completed_swaps, 2);
    assert_eq!(driver.stats.discarded_stale_bakes, 0);
    assert_eq!(driver.stats.failed_bakes, 0);
    assert_eq!(driver.stats.dirty_queue_len, 0);
}

#[test]
fn queued_and_in_flight_requests_cannot_resurrect_unloaded_tiles_or_cross_scenes() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let running = grid.mark_dirty(WEST).unwrap().generation();
    let queued = grid.mark_dirty(EAST).unwrap();
    driver.frame(&mut grid, 1);
    grid.remove_tile(EAST);
    grid.remove_tile(WEST);
    driver.complete(running, Some(tile(WEST, 0.0)));
    driver.frame(&mut grid, 1);
    assert!(driver.jobs.is_empty());
    assert_eq!(grid.tile_count(), 0);
    assert!(grid.slots.is_empty());
    assert!(
        !grid
            .publish_dirty_tile(EAST, &queued, Some(tile(EAST, 0.0)))
            .unwrap()
    );

    let running = grid.mark_dirty(WEST).unwrap().generation();
    grid.mark_dirty(EAST).unwrap();
    driver.frame(&mut grid, 1);
    let mut replacement = TiledNavMesh3d::default();
    replacement.insert_tile(WEST, tile(WEST, 5.0)).unwrap();
    driver.complete(running, Some(tile(WEST, 0.0)));
    driver.frame(&mut replacement, 1);
    assert!(driver.jobs.is_empty());
    assert_eq!(replacement.tile(WEST).unwrap().mesh().vertices()[0].y, 5.0);
    assert_eq!(driver.stats.discarded_stale_bakes, 2);
}

fn door(entity: Entity, x: f32) -> NavTileObstacle {
    NavTileObstacle::new(
        entity,
        NavObstacle3d {
            carve: true,
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::splat(0.5),
            },
            ..Default::default()
        },
        Affine3A::from_translation(Vec3::new(x, 0.0, 8.0)),
    )
    .unwrap()
}

fn track(
    grid: &mut TiledNavMesh3d,
    epsilon: f32,
    obstacles: impl IntoIterator<Item = NavTileObstacle>,
) {
    grid.track_obstacles(
        epsilon,
        obstacles.into_iter().map(|obstacle| {
            (
                EntityOrderKey::Runtime(obstacle.entity),
                SourceObstacle::new(
                    obstacle.entity,
                    NavObstacle3d {
                        shape: obstacle.shape,
                        carve: obstacle.carve,
                        padding: obstacle.padding,
                        ..Default::default()
                    },
                    obstacle.world_transform,
                    Vec3::from(obstacle.world_transform.translation).as_dvec3(),
                )
                .unwrap(),
            )
        }),
    );
}

#[test]
fn queued_bake_uses_fractional_source_grid_without_inverting_the_local_config() {
    let config = super::super::NavTileConfig {
        origin: Vec2::new(0.002, 0.003),
        ..Default::default()
    };
    let mut grid = TiledNavMesh3d::new(config)
        .unwrap()
        .with_baker(ShapeBake(0.0));
    let mut driver = Driver::default();
    let source_bounds = config.tile_bounds(WEST).unwrap();
    let generation = grid.mark_dirty(WEST).unwrap().generation();
    let translation = DVec3::new(-50_000.0, -6.0, -50_000.0);
    grid.set_source_to_local(translation);
    assert_ne!(grid.config().origin, config.origin);
    driver.frame(&mut grid, 1);
    let request = &driver.jobs[&generation].0;
    assert_eq!(request.bounds, source_bounds);
    assert_eq!(
        request.expanded_bounds(),
        source_bounds.expanded(config.tile_border)
    );
    let strip = NavTileBounds {
        min: request.bounds.min,
        max: Vec2::new(source_bounds.min.x + 0.001, source_bounds.max.y),
    };
    driver.complete(generation, Some(tile_in(strip, 2.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(driver.stats.completed_swaps, 1);
    assert_eq!(driver.stats.failed_bakes, 0);
    let point = Vec3::new(0.0025, 2.0, 1.0);
    let local = (point.as_dvec3() + translation).as_vec3();
    assert_eq!(grid.find_nearest_point(local + Vec3::Y, 1.01), Some(local));
    grid.set_source_to_local(DVec3::ZERO);
    assert_eq!(grid.find_nearest_point(point, 0.0), Some(point));
}

#[test]
fn each_completed_snapshot_publishes_before_rebaking_the_latest_moving_obstacle() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let entity = nara_ecs::World::new().spawn_empty().id();
    track(&mut grid, 0.001, [door(entity, 2.0)]);
    let first = grid.dirty.desired_generation(WEST).unwrap();
    driver.frame(&mut grid, 1);
    for x in 3..=12 {
        track(&mut grid, 0.001, [door(entity, x as f32)]);
        driver.frame(&mut grid, 1);
    }
    let latest = grid.dirty.desired_generation(WEST).unwrap();
    assert!(latest > first);
    assert_eq!(driver.jobs.len(), 1);
    driver.complete(first, Some(tile(WEST, 0.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_generation(WEST), Some(first));
    assert_eq!(
        grid.find_nearest_point(Vec3::new(12.0, 0.0, 8.0), 0.0),
        None
    );
    assert_eq!(
        grid.find_nearest_point(Vec3::new(2.0, 0.0, 8.0), 0.0),
        Some(Vec3::new(2.0, 0.0, 8.0))
    );
    let request = &driver.jobs[&latest].0;
    assert_eq!(request.obstacles, [door(entity, 12.0)]);
    driver.complete(latest, Some(tile(WEST, 2.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_generation(WEST), Some(latest));
    assert_eq!(driver.stats.completed_swaps, 2);
    assert_eq!(driver.stats.discarded_stale_bakes, 0);
    assert_eq!(grid.dirty.queued(), 0);
}

#[test]
fn a_streamed_publication_supersedes_an_older_bake_in_the_same_load() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let first = grid.mark_dirty(WEST).unwrap().generation();
    driver.frame(&mut grid, 1);
    let latest = grid.mark_dirty(WEST).unwrap();
    assert!(
        grid.publish_dirty_tile(WEST, &latest, Some(tile(WEST, 2.0)))
            .unwrap()
    );
    driver.complete(first, Some(tile(WEST, 1.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_generation(WEST), Some(latest.generation()));
    assert_eq!(driver.stats.discarded_stale_bakes, 1);
}

#[test]
fn loading_or_replacing_a_tile_replays_a_static_door_after_an_epoch_conflict() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    let obstacle = door(nara_ecs::World::new().spawn_empty().id(), 8.0);
    track(&mut grid, 0.001, [obstacle]);
    assert_eq!(grid.dirty.queued(), 0);
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let old = grid.dirty.desired_generation(WEST).unwrap();
    driver.frame(&mut grid, 1);
    grid.insert_tile(WEST, tile(WEST, 1.0)).unwrap();
    let replay = grid.dirty.desired_generation(WEST).unwrap();
    driver.complete(old, Some(tile(WEST, 9.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(driver.jobs[&replay].0.obstacles, [obstacle]);
    assert_eq!(grid.tile(WEST).unwrap().mesh().vertices()[0].y, 1.0);
    driver.complete(replay, None);
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_count(), 0);
    assert_eq!(driver.stats.discarded_stale_bakes, 1);
    grid.track_obstacles(0.001, std::iter::empty());
    let restore = grid.dirty.desired_generation(WEST).unwrap();
    driver.frame(&mut grid, 1);
    assert!(driver.jobs[&restore].0.obstacles.is_empty());
    driver.complete(restore, Some(tile(WEST, 1.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_generation(WEST), Some(restore));
}

#[test]
fn replacing_a_grid_uses_only_that_grids_bake_source() {
    let mut app = App::new();
    let mut initial = TiledNavMesh3d::default().with_baker(ShapeBake(1.0));
    initial.mark_dirty(WEST).unwrap();
    app.insert_resource(initial).unwrap();
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(ShapeBake(0.0))
            .with_deterministic_bakes(true),
    )
    .unwrap();
    app.step_fixed(std::time::Duration::from_millis(16))
        .unwrap();
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(WEST)
            .unwrap()
            .mesh()
            .vertices()[0]
            .y,
        1.0
    );
    let mut replacement = TiledNavMesh3d::default().with_baker(ShapeBake(5.0));
    replacement.mark_dirty(WEST).unwrap();
    app.world_mut().unwrap().insert_resource(replacement);
    app.step_fixed(std::time::Duration::from_millis(16))
        .unwrap();
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .find_nearest_point(Vec3::new(8.0, 5.0, 8.0), 0.0),
        Some(Vec3::new(8.0, 5.0, 8.0))
    );
}

#[test]
fn avoidance_only_motion_leaves_the_restoration_ticket_unchanged() {
    let mut grid = TiledNavMesh3d::default();
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let entity = nara_ecs::World::new().spawn_empty().id();
    let avoidance_only = |x| NavTileObstacle {
        carve: false,
        ..door(entity, x)
    };
    track(&mut grid, 0.0, [avoidance_only(2.0)]);
    assert_eq!(grid.dirty.queued(), 0);
    track(&mut grid, 0.0, [door(entity, 3.0)]);
    let carved = grid.dirty.pending_ticket(WEST).unwrap();
    assert!(
        grid.publish_dirty_tile(WEST, &carved, Some(tile(WEST, 0.0)))
            .unwrap()
    );
    track(&mut grid, 0.0, [avoidance_only(4.0)]);
    let restored = grid.dirty.desired_generation(WEST).unwrap();
    assert!(restored > carved.generation());
    track(&mut grid, 0.0, [avoidance_only(5.0)]);
    assert_eq!(grid.dirty.desired_generation(WEST), Some(restored));
}

#[test]
fn a_small_rotation_of_a_long_wall_invalidates_its_baked_pose() {
    let mut grid = TiledNavMesh3d::default();
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let entity = nara_ecs::World::new().spawn_empty().id();
    let wall = |angle| {
        NavTileObstacle::new(
            entity,
            NavObstacle3d {
                carve: true,
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(1_000.0, 0.5, 0.05),
                },
                ..Default::default()
            },
            Affine3A::from_rotation_translation(
                Quat::from_rotation_y(angle),
                Vec3::new(8.0, 0.0, 8.0),
            ),
        )
        .unwrap()
    };
    track(&mut grid, 0.001, [wall(0.0)]);
    let original = grid.dirty.desired_generation(WEST).unwrap();
    track(&mut grid, 0.001, [wall(0.0009)]);
    assert!(grid.dirty.desired_generation(WEST).unwrap() > original);
}

#[test]
fn a_giant_obstacle_only_queues_loaded_coverage_and_footprints_stay_bounded() {
    let mut grid = TiledNavMesh3d::default();
    let entity = nara_ecs::World::new().spawn_empty().id();
    let giant = NavTileObstacle::new(
        entity,
        NavObstacle3d {
            carve: true,
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::new(8_000.0, 0.5, 8_000.0),
            },
            ..Default::default()
        },
        Affine3A::IDENTITY,
    )
    .unwrap();
    track(&mut grid, 0.0, [giant]);
    assert_eq!(grid.dirty.queued(), 0);
    assert!(grid.slots.is_empty());
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    for x in 2..=500 {
        track(&mut grid, 0.0, [door(entity, 2.0 + x as f32 / 100.0)]);
    }
    assert_eq!(grid.dirty.queued(), 1);
    assert_eq!(
        grid.dirty.footprint(WEST),
        &[NavTileBounds {
            min: Vec2::splat(-8_000.0),
            max: Vec2::splat(8_000.0)
        }]
    );
    let version = grid.dirty.pending_ticket(WEST).unwrap();
    assert!(
        grid.publish_dirty_tile(WEST, &version, Some(tile(WEST, 1.0)))
            .unwrap()
    );
    assert_eq!(grid.dirty.queued(), 0);
}

#[test]
fn permanent_errors_stop_and_retries_back_off_without_starving_distant_work() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    let middle = NavTileCoord::new(1, 1);
    let far = NavTileCoord::new(100, 100);
    for coord in [WEST, middle, far] {
        grid.mark_dirty(coord).unwrap();
    }
    let mut order = Vec::new();
    let settings = TiledNavMeshBakeSettings {
        max_concurrent_bakes: 1,
        max_dispatches_per_frame: 1,
        deterministic: true,
        obstacle_change_epsilon: 0.0,
    };
    for _ in 0..10 {
        driver.state.run_frame(
            &mut grid,
            &mut driver.stats,
            &settings,
            NavTileBakeFocus(Some(Vec3::ZERO)),
            |_, coord, _| {
                order.push(coord);
                BakeTask::Ready(Some(Box::new(match coord {
                    WEST => Err(NavTileBakeError::Failed("invalid source".into())),
                    coord if coord == middle => Err(NavTileBakeError::Retryable("busy".into())),
                    _ => Ok(None),
                })))
            },
        );
    }
    assert_eq!(&order[..4], &[WEST, middle, middle, far]);
    assert_eq!(order.iter().filter(|&&coord| coord == WEST).count(), 1);
    assert_eq!(order.iter().filter(|&&coord| coord == middle).count(), 4);
    assert_eq!(driver.stats.completed_swaps, 1);
    assert_eq!(grid.dirty.desired_generation(WEST), None);
}

#[test]
fn external_baker_errors_discard_stale_results_and_allow_explicit_rescheduling() {
    let mut driver = Driver::default();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.0));
    grid.insert_tile(WEST, tile(WEST, 0.0)).unwrap();
    let abandoned = grid.mark_dirty(WEST).unwrap().generation();
    driver.frame(&mut grid, 1);
    grid.insert_tile(WEST, tile(WEST, 1.0)).unwrap();
    let pending = grid.mark_dirty(WEST).unwrap().generation();
    let error = |message| {
        let source = std::io::Error::other(message);
        Err(NavTileBakeError::Baker(Box::new(source)))
    };
    *driver.jobs.remove(&abandoned).unwrap().1.lock().unwrap() = Some(error("abandoned"));
    driver.frame(&mut grid, 1);
    assert_eq!(driver.stats.discarded_stale_bakes, 1);
    assert_eq!(driver.stats.failed_bakes, 0);
    assert!(driver.stats.last_failure.is_none());

    *driver.jobs.remove(&pending).unwrap().1.lock().unwrap() = Some(error("invalid geometry"));
    driver.frame(&mut grid, 1);
    for _ in 0..3 {
        driver.frame(&mut grid, 1);
    }
    assert_eq!(driver.stats.failed_bakes, 1);
    assert_eq!(driver.stats.dirty_queue_len, 0);
    assert!(driver.jobs.is_empty());
    let failure = &driver.stats.last_failure.as_ref().unwrap().2;
    assert_eq!(
        std::error::Error::source(failure)
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .to_string(),
        "invalid geometry"
    );
    assert_eq!(grid.tile(WEST).unwrap().mesh().vertices()[0].y, 1.0);

    let refreshed = grid.mark_dirty(WEST).unwrap().generation();
    driver.frame(&mut grid, 1);
    driver.complete(refreshed, Some(tile(WEST, 2.0)));
    driver.frame(&mut grid, 1);
    assert_eq!(grid.tile_generation(WEST), Some(refreshed));
    assert_eq!(driver.stats.completed_swaps, 1);
    assert_eq!(driver.stats.dirty_queue_len, 0);
}

#[test]
fn sustained_nearby_requests_yield_to_an_older_distant_tile() {
    let mut grid = TiledNavMesh3d::default();
    let distant = NavTileCoord::new(100, 100);
    let focus = Some(glam::DVec2::splat(8.0));
    grid.mark_dirty(distant).unwrap();
    for _ in 0..8 {
        grid.mark_dirty(WEST).unwrap();
        grid.dirty.advance(grid.source_config);
        let (coord, entry) = grid.dirty.start(grid.source_config, focus).unwrap();
        grid.dirty.finish(coord, grid.source_config, entry, false);
        if coord == distant {
            break;
        }
    }
    assert!(grid.dirty.desired_generation(distant).is_none());
}

#[test]
fn every_rebake_inherits_the_partition_owner_before_the_first_obstacle() {
    let owner = hodox::TileOwner {
        region: 5,
        instance: 2,
        generation: 7,
    };
    for mode in 0..3 {
        let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(1.));
        grid.prepare_batch([(WEST, tile(WEST, 0.))], owner).unwrap();
        grid.decide_batch(true).unwrap();
        let ticket = grid.mark_dirty(WEST).unwrap();
        assert_eq!(grid.obstacles.revision(), 0);
        let mut stats = TiledNavMeshStats::default();
        let mut state = BakeState::default();
        let bake = |_: Arc<dyn NavTileBaker>, c, _: NavTileBakeRequest| {
            BakeTask::Ready(Some(Box::new(Ok(Some(tile(c, 1.))))))
        };
        match mode {
            0 => assert!(
                grid.publish_dirty_tile(WEST, &ticket, Some(tile(WEST, 1.)))
                    .unwrap()
            ),
            1 => state.run_frame(
                &mut grid,
                &mut stats,
                &Default::default(),
                Default::default(),
                bake,
            ),
            _ => {
                state.run_frame_ordered::<false>(
                    &mut grid,
                    &mut stats,
                    &Default::default(),
                    Default::default(),
                    EntityOrderKey::Runtime,
                    bake,
                );
                grid.publish_completed(&mut stats);
            }
        }
        assert_eq!(grid.tile_generation(WEST), Some(ticket.generation()));
        assert_eq!(grid.view().tile_owner(WEST.into()), Some(owner));
        assert!(grid.retire_owned(WEST, owner));
        assert!(grid.view().tile(WEST.into()).is_none());
    }
}

#[cfg(feature = "rollback")]
#[test]
fn admission_rejects_workers_and_missing_fingerprints_even_without_executor_state() {
    use crate::{
        portable::{PortableNavError::Bake, export_3d, import_3d},
        rollback::{BakeCheckpointError::*, NavCheckpoint3d},
    };
    let mut w = nara_ecs::World::new();
    let mut grid = TiledNavMesh3d::default().with_baker(ShapeBake(0.));
    grid.mark_dirty(WEST).unwrap();
    w.insert_resource(grid);
    assert!(NavCheckpoint3d::try_capture(&w, |_| true).is_ok());
    assert!(matches!(export_3d(&w, &[]), Err(Bake(MissingFingerprint))));
    assert!(matches!(
        import_3d(&mut w, &[], &[], Default::default()),
        Err(Bake(MissingFingerprint))
    ));
    w.insert_resource(TiledNavMeshBakeSettings::default());
    assert!(matches!(
        NavCheckpoint3d::try_capture(&w, |_| true),
        Err(Settings)
    ));
    w.resource_mut::<TiledNavMeshBakeSettings>().deterministic = true;
    let mut driver = Driver::default();
    driver.frame(&mut w.resource_mut::<TiledNavMesh3d>(), 1);
    assert_eq!(driver.state.in_flight.len(), 1);
    assert!(matches!(export_3d(&w, &[]), Err(Bake(Unsettled))));
    w.insert_resource(driver.state);
    assert!(matches!(export_3d(&w, &[]), Err(Bake(Unsettled))));
    assert!(matches!(
        import_3d(&mut w, &[], &[], Default::default()),
        Err(Bake(Unsettled))
    ));
    assert!(matches!(
        NavCheckpoint3d::try_capture(&w, |_| true),
        Err(Unsettled)
    ));
}

#[test]
fn profile_is_transactional_and_prepared_edges_rebase_before_acceptance() {
    let mut grid = TiledNavMesh3d::default();
    let initial = grid.runtime.profile;
    let owner = hodox::TileOwner {
        region: 5,
        instance: 2,
        generation: 7,
    };
    let custom = || {
        let mesh = tile(WEST, 0.);
        let mut product = mesh.mesh().profile_product();
        product.profile = hodox::identity::AgentProfile::new(0.6, 2.4, 0.1, 0.7).unwrap();
        NavMeshTile3d::new(
            NavMesh3dAsset::new_with_profile(
                mesh.mesh().vertices().to_vec(),
                mesh.mesh().triangles().to_vec(),
                product,
            )
            .unwrap(),
        )
    };
    assert!(
        custom()
            .with_variant(
                hodox::identity::TileVariantId(1),
                tile(WEST, 2.).mesh().clone()
            )
            .is_err()
    );
    assert!(
        grid.prepare_batch([(WEST, custom()), (EAST, tile(EAST, 0.))], owner)
            .is_err()
    );
    assert!(
        grid.prepare_batch([(WEST, custom()), (WEST, custom())], owner)
            .is_err()
    );
    assert_eq!(grid.runtime.profile, initial);
    grid.prepare_batch([(WEST, custom())], owner).unwrap();
    grid.decide_batch(false).unwrap();
    assert_eq!(grid.runtime.profile, initial);
    grid.prepare_batch([(WEST, custom())], owner).unwrap();
    let edge = grid.tile(WEST).unwrap().outward_edges()[0];
    let shift = DVec3::new(20., 5., -10.);
    grid.set_source_to_local(shift);
    grid.decide_batch(true).unwrap();
    let mounted = grid.tile(WEST).unwrap();
    assert_eq!(mounted.mesh().vertices()[0], shift.as_vec3());
    assert_eq!(
        mounted.outward_edges()[0].endpoints,
        edge.endpoints.map(|p| p + shift.as_vec3())
    );
    assert_eq!(grid.runtime.profile.radius(), 0.6);
    grid.set_source_to_local(DVec3::ZERO);
    assert!(grid.insert_tile(EAST, tile(EAST, 0.)).is_err());
    let request = grid.mark_dirty(WEST).unwrap();
    assert!(
        grid.publish_dirty_tile(WEST, &request, Some(tile(WEST, 0.)))
            .is_err()
    );
    assert!(grid.retire_owned(WEST, owner));
    grid.insert_tile(EAST, tile(EAST, 0.)).unwrap();
    assert_eq!(
        grid.runtime.profile.radius(),
        tile(EAST, 0.).mesh().agent_profile().radius()
    );
}

#[test]
fn empty_rebake_keeps_region_zero_until_explicit_retirement() {
    let owner = hodox::TileOwner {
        region: 0,
        instance: 42,
        generation: 7,
    };
    let mut grid = TiledNavMesh3d::default();
    grid.prepare_batch([(WEST, tile(WEST, 0.))], owner).unwrap();
    grid.decide_batch(true).unwrap();
    let ticket = grid.mark_dirty(WEST).unwrap();
    assert!(grid.publish_dirty_tile(WEST, &ticket, None).unwrap());
    #[cfg(feature = "rollback")]
    let mut grid = {
        let mut world = nara_ecs::World::new();
        world.insert_resource(grid);
        let data = crate::portable::export_3d(&world, &[]).unwrap();
        crate::portable::import_3d(&mut world, &[], &data, Default::default()).unwrap();
        world.remove_resource::<TiledNavMesh3d>().unwrap()
    };
    let ticket = grid.mark_dirty(WEST).unwrap();
    assert!(
        grid.publish_dirty_tile(WEST, &ticket, Some(tile(WEST, 1.)))
            .unwrap()
    );
    assert_eq!(grid.view().tile_owner(WEST.into()), Some(owner));
    assert!(grid.retire_owned(WEST, owner));
}

#[test]
fn positive_clearance_carves_both_sides_of_a_zero_border_seam() {
    struct Agent(f32);
    impl NavTileBaker for Agent {
        fn minimum_border(&self, _: f32) -> f32 {
            self.0
        }
        fn bake(&self, coord: NavTileCoord, request: NavTileBakeRequest) -> BakeResult {
            ShapeBake(0.).bake(coord, request)
        }
    }
    let mut grid = TiledNavMesh3d::new(super::super::NavTileConfig {
        tile_border: 0.,
        ..Default::default()
    })
    .unwrap()
    .with_baker(Agent(0.5));
    for coord in [WEST, EAST] {
        grid.insert_tile(coord, tile(coord, 0.)).unwrap();
    }
    let entity = Entity::PLACEHOLDER;
    track(&mut grid, 0., [door(entity, 15.25)]);
    let mut driver = Driver::default();
    driver.frame(&mut grid, 2);
    assert_eq!(driver.jobs.len(), 2);
    let jobs: Vec<_> = driver
        .jobs
        .iter()
        .map(|(&id, (req, _))| {
            assert_eq!(req.obstacles.len(), 1);
            assert_eq!(req.border_margin, 0.5);
            id
        })
        .collect();
    driver.complete(jobs[0], None);
    driver.frame(&mut grid, 2);
    assert!(!grid.obstacle_is_baked(entity));
    driver.complete(jobs[1], None);
    driver.frame(&mut grid, 2);
    assert!(grid.obstacle_is_baked(entity));
    grid.set_baker(Agent(0.));
    driver.frame(&mut grid, 2);
    assert_eq!(driver.jobs.len(), 2);
    for (req, _) in driver.jobs.values() {
        assert_eq!(req.border_margin, 0.);
        assert_eq!(req.obstacles.is_empty(), req.coord == EAST);
    }
}

#[test]
fn fractional_halo_at_large_origin_keeps_touching_obstacle_until_baked() {
    let origin = 16_777_216.;
    let config = super::super::NavTileConfig {
        origin: Vec2::new(origin, 0.),
        tile_border: 0.75,
        ..Default::default()
    };
    let mut grid = TiledNavMesh3d::new(config)
        .unwrap()
        .with_baker(ShapeBake(0.));
    for coord in [WEST, EAST] {
        grid.insert_tile(coord, tile_in(config.tile_bounds(coord).unwrap(), 0.))
            .unwrap();
    }
    let entity = Entity::PLACEHOLDER;
    let mut obstacle = door(entity, origin + 18.);
    obstacle.shape = NavObstacleShape3d::Box {
        half_extents: Vec3::splat(1.25),
    };
    track(&mut grid, 0., [obstacle]);
    let mut driver = Driver::default();
    driver.frame(&mut grid, 2);
    assert_eq!(driver.jobs.len(), 2);
    for (request, _) in driver.jobs.values() {
        assert_eq!(request.obstacles.len(), 1);
        assert_eq!(request.obstacles[0].entity, entity);
    }
    assert!(!grid.obstacle_is_baked(entity));
    for id in driver.jobs.keys().copied().collect::<Vec<_>>() {
        driver.complete(id, None);
    }
    driver.frame(&mut grid, 2);
    assert!(grid.obstacle_is_baked(entity));
}

#[test]
fn obstacle_tracking_despawn_keeps_identical_rtree_order_across_entity_indices() {
    use nara_core::EntityUuid;

    let run = |reverse: bool| {
        let mut world = nara_ecs::World::new();
        if reverse {
            for _ in 0..9 {
                world.spawn_empty();
            }
        }
        let specs: Vec<_> = (0..12_u32)
            .map(|i| {
                let id =
                    EntityUuid::try_from_bytes((700_u128 + u128::from(i)).to_be_bytes()).unwrap();
                let x = 2.0 + f32::from(i as u16) * 0.9;
                (id, x)
            })
            .collect();
        let mut indices: Vec<_> = (0..specs.len()).collect();
        if reverse {
            indices.reverse();
        }
        let mut entities = vec![Entity::PLACEHOLDER; specs.len()];
        let mut id_by_entity = std::collections::HashMap::new();
        for idx in indices {
            let e = world.spawn_empty().id();
            entities[idx] = e;
            id_by_entity.insert(e, specs[idx].0);
            if reverse {
                world.spawn_empty();
            }
        }
        let mut grid = TiledNavMesh3d::default();
        let all: Vec<_> = (0..specs.len())
            .map(|i| {
                let o = door(entities[i], specs[i].1);
                (
                    EntityOrderKey::Authored(specs[i].0),
                    SourceObstacle::new(
                        o.entity,
                        NavObstacle3d {
                            shape: o.shape,
                            carve: o.carve,
                            padding: o.padding,
                            ..Default::default()
                        },
                        o.world_transform,
                        Vec3::from(o.world_transform.translation).as_dvec3(),
                    )
                    .unwrap(),
                )
            })
            .collect();
        grid.track_obstacles(0.0, all.iter().copied());
        // Despawn half of the obstacles in one pass, triggering R-Tree removals/reinsertions.
        let kept: Vec<_> = all
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 2 == 0)
            .map(|(_, item)| item)
            .collect();
        grid.track_obstacles(0.0, kept.into_iter());
        let query_bounds = super::super::grid::SourceBounds {
            min: glam::DVec2::new(0.0, 0.0),
            max: glam::DVec2::new(20.0, 20.0),
        };
        grid.obstacles
            .intersecting(query_bounds)
            .map(|o| id_by_entity[&o.entity])
            .collect::<Vec<_>>()
    };

    assert_eq!(run(false), run(true));
}
