use std::{sync::Arc, time::Duration};

use nara_app::{App, CoreStage, FixedUpdateSet};
use nara_core::{Vec2, Vec3};
use nara_ecs::{Component, IntoScheduleConfigs, Query, ResMut};
use nara_nav::{
    MotionMode, NavAgent3d, NavMesh3dAsset, NavMesh3dQuery, NavMeshTile3d, NavObstacle3d,
    NavObstacleShape3d, NavRaycastOutcome3d, NavTileBakeError, NavTileBakeRequest, NavTileBaker,
    NavTileBounds, NavTileConfig, NavTileCoord, NavTileError, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshStats, TiledNavRaycastOutcome,
};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{ChildOf, Spatial3dPlugin, Transform3d},
};

const TILE: NavTileCoord = NavTileCoord::new(0, 0);

fn offset(translation: Vec3) -> WorldOriginOffset3d {
    WorldOriginOffset3d {
        accumulated_offset: translation.as_dvec3().to_array(),
        ..Default::default()
    }
}

fn rectangle(NavTileBounds { min, max }: NavTileBounds, y: f32) -> NavMesh3dAsset {
    NavMesh3dAsset::new(
        vec![
            Vec3::new(min.x, y, min.y),
            Vec3::new(max.x, y, min.y),
            Vec3::new(max.x, y, max.y),
            Vec3::new(min.x, y, max.y),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}

fn current_grid(app: &App) -> &TiledNavMesh3d {
    app.world().resource::<TiledNavMesh3d>()
}

#[test]
fn rounded_local_views_never_damage_a_thin_surface_or_its_tile_seam() {
    let mesh = rectangle(
        NavTileBounds {
            min: Vec2::new(0.0, 1.0),
            max: Vec2::new(0.001, 7.0),
        },
        2.0,
    );
    let mut query = NavMesh3dQuery::new(Arc::new(mesh.clone())).unwrap();
    let mut grid = TiledNavMesh3d::from_mesh(
        NavTileConfig {
            tile_size: 4.0,
            ..Default::default()
        },
        &mesh,
    )
    .unwrap();
    let start = Vec3::new(0.0005, 2.0, 2.0);
    let goal = Vec3::new(0.0005, 2.0, 6.0);
    let mut retained = grid.find_path(start, goal, 0.001).unwrap();
    let original_points = retained.points().to_vec();
    let original_tiles = retained.tile_corridor().to_vec();
    assert_eq!(original_tiles.len(), 2);
    let vertices = grid.tile(TILE).unwrap().mesh().vertices().to_vec();
    let edges = grid.tile(TILE).unwrap().outward_edges().to_vec();

    let mut applied = Vec3::ZERO;
    let far = Vec3::new(50_000.0, 32.0, -50_000.0);
    for shift in [far, Vec3::ZERO, -far, Vec3::ZERO, far, Vec3::ZERO] {
        query.sync_world_origin(&offset(shift));
        grid.sync_world_origin(&offset(shift));
        retained.translate_origin(applied - shift);
        applied = shift;
        let from = start - shift;
        let to = goal - shift;
        assert_eq!(query.project(to + Vec3::Y, 1.01), Some(to));
        assert_eq!(grid.find_nearest_point(to + Vec3::Y, 1.01), Some(to));
        assert_eq!(query.raycast_outcome(from, to), NavRaycastOutcome3d::Clear);
        assert_eq!(grid.raycast(from, to), TiledNavRaycastOutcome::Clear);
        assert_eq!(
            query.find_path(from, to, 0.001).unwrap().points(),
            &[from, to]
        );
        let path = grid.find_path(from, to, 0.001).unwrap();
        assert_eq!(path.points(), &[from, to]);
        assert_eq!(path.tile_corridor(), original_tiles);
        assert!(grid.is_path_current(&retained));
        assert_eq!(retained.points().last(), Some(&to));
        if shift != Vec3::ZERO {
            let local = query.mesh().unwrap().vertices();
            assert_eq!(local[0].x, local[1].x);
        } else {
            assert_eq!(query.mesh().unwrap().vertices(), mesh.vertices());
            assert_eq!(query.mesh().unwrap().encode_cooked(), mesh.encode_cooked());
            assert_eq!(grid.tile(TILE).unwrap().mesh().vertices(), vertices);
            assert_eq!(grid.tile(TILE).unwrap().outward_edges(), edges);
            assert_eq!(retained.points(), original_points);
        }
    }
}

#[test]
fn public_tile_tickets_keep_their_input_basis_and_reject_stale_generations() {
    let config = NavTileConfig {
        origin: Vec2::new(0.0015, 0.002),
        tile_size: 4.0,
        ..Default::default()
    };
    let east = NavTileCoord::new(1, 0);
    let source = config.tile_bounds(TILE).unwrap();
    let mut grid = TiledNavMesh3d::new(config).unwrap();
    let ticket = grid.mark_dirty(TILE).unwrap();
    let shift = Vec3::new(50_000.0, 100.0, 50_000.0);
    grid.sync_world_origin(&offset(shift));
    let east_input = grid.config().tile_bounds(east).unwrap();
    assert!((east_input.min.x + shift.x - config.tile_bounds(east).unwrap().min.x).abs() > 0.001);
    let east_ticket = grid.mark_dirty(east).unwrap();

    let current_shift = Vec3::new(-32.0, -7.0, 16.0);
    grid.sync_world_origin(&offset(current_shift));
    assert!(
        grid.publish_dirty_tile(
            TILE,
            &ticket,
            Some(NavMeshTile3d::new(rectangle(source, 4.0)))
        )
        .unwrap()
    );
    let outside = NavTileBounds {
        min: east_input.min - Vec2::X,
        ..east_input
    };
    assert!(matches!(
        grid.publish_dirty_tile(east, &east_ticket, Some(NavMeshTile3d::new(rectangle(outside, 4.0 - shift.y)))),
        Err(NavTileError::OutsideTile(coord)) if coord == east
    ));
    assert!(
        grid.publish_dirty_tile(
            east,
            &east_ticket,
            Some(NavMeshTile3d::new(rectangle(east_input, 4.0 - shift.y)))
        )
        .unwrap()
    );
    let from = Vec3::new(2.0, 4.0, 2.0) - current_shift;
    let to = Vec3::new(6.0, 4.0, 2.0) - current_shift;
    assert_eq!(grid.find_nearest_point(to + Vec3::Y, 1.0), Some(to));
    assert_eq!(grid.raycast(from, to), TiledNavRaycastOutcome::Clear);
    assert_eq!(grid.find_path(from, to, 0.0).unwrap().points(), &[from, to]);
    assert_eq!(grid.tile_generation(TILE), Some(ticket.generation()));
    assert_eq!(grid.tile_generation(east), Some(east_ticket.generation()));

    let older = grid.mark_dirty(TILE).unwrap();
    let newer = grid.mark_dirty(TILE).unwrap();
    assert!(!grid.publish_dirty_tile(TILE, &older, None).unwrap());
    let local_bounds = grid.config().tile_bounds(TILE).unwrap();
    grid.insert_tile(TILE, NavMeshTile3d::new(rectangle(local_bounds, from.y)))
        .unwrap();
    let replacement = grid.tile_generation(TILE);
    assert!(!grid.publish_dirty_tile(TILE, &newer, None).unwrap());
    assert_eq!(grid.tile_generation(TILE), replacement);
    let unloaded = grid.mark_dirty(TILE).unwrap();
    grid.remove_tile(TILE).unwrap();
    assert!(!grid.publish_dirty_tile(TILE, &unloaded, None).unwrap());
    let mut new_grid = TiledNavMesh3d::new(config).unwrap();
    new_grid.mark_dirty(TILE).unwrap();
    assert!(!new_grid.publish_dirty_tile(TILE, &unloaded, None).unwrap());
}

#[derive(Component)]
struct Hidden;

#[test]
fn custom_disabled_agents_rebase_and_an_active_child_resolves_its_hidden_parent() {
    let source = Vec3::new(50_000.0, 0.0, 0.0);
    let config = NavTileConfig {
        origin: Vec2::new(source.x, 0.0),
        ..Default::default()
    };
    let mesh = rectangle(config.tile_bounds(TILE).unwrap(), 0.0);
    let grid = TiledNavMesh3d::from_mesh(config, &mesh).unwrap();
    let start = source + Vec3::new(2.0, 0.0, 2.0);
    let goal = source + Vec3::new(10.0, 0.0, 2.0);
    let mut manual = NavAgent3d::default().with_motion_mode(MotionMode::Manual);
    manual.follow_path(grid.find_path(start, goal, 0.0).unwrap());
    let mut app = App::new();
    app.world_mut()
        .unwrap()
        .register_disabling_component::<Hidden>();
    app.insert_resource(grid).unwrap();
    app.add_plugins((Spatial3dPlugin, TiledNavMesh3dPlugin::default()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((Hidden, Transform3d::from_translation(source)))
        .id();
    let anchor = world.spawn(FloatingOrigin3d).id();
    let active = world
        .spawn((
            ChildOf(parent),
            Transform3d::from_translation(start - source),
            NavAgent3d::autonomous(goal).with_motion_mode(MotionMode::Velocity),
        ))
        .id();
    let paused = world.spawn((Hidden, NavAgent3d::autonomous(goal))).id();
    let manual = world.spawn((Hidden, manual)).id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(app.world().get::<NavAgent3d>(active).unwrap().has_path());
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(anchor)
        .unwrap()
        .translation = source;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(paused).remove::<Hidden>();
    world.entity_mut(manual).remove::<Hidden>();
    assert_eq!(
        world.get::<NavAgent3d>(paused).unwrap().destination(),
        Some(goal - source)
    );
    assert_eq!(
        world.get::<NavAgent3d>(manual).unwrap().remaining(),
        &[start - source, goal - source]
    );
    assert_eq!(
        world.get::<Transform3d>(parent).unwrap().translation,
        Vec3::ZERO
    );
    assert_eq!(
        world.get::<Transform3d>(active).unwrap().translation,
        start - source
    );
}

#[test]
fn replacements_use_the_existing_offset_before_frame_and_fixed_consumers() {
    let shift = Vec3::new(50_000.0, 32.0, 16.0);
    let config = NavTileConfig {
        origin: Vec2::new(shift.x, shift.z),
        ..Default::default()
    };
    let mesh = Arc::new(rectangle(config.tile_bounds(TILE).unwrap(), shift.y));
    let mut app = App::new();
    app.add_plugins((Spatial3dPlugin, TiledNavMesh3dPlugin::default()))
        .unwrap();
    let mut replacement = TiledNavMesh3d::from_mesh(config, &mesh).unwrap();
    let tile = NavMeshTile3d::new(rectangle(config.tile_bounds(TILE).unwrap(), shift.y));
    replacement.insert_tile(TILE, tile).unwrap();
    let fixed_generation = replacement.tile_generation(TILE);
    let mut fixed_grid = Some(replacement);
    let fixed_mesh = Arc::clone(&mesh);
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |mut grid: ResMut<TiledNavMesh3d>, mut query: ResMut<NavMesh3dQuery>| {
            if let Some(replacement) = fixed_grid.take() {
                *grid = replacement;
                *query = NavMesh3dQuery::new(Arc::clone(&fixed_mesh)).unwrap();
            }
        })
        .in_set(FixedUpdateSet::Prepare),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform3d::from_translation(shift)));
    app.update_with_delta(Duration::ZERO).unwrap();
    let start = Vec3::new(2.0, 0.0, 2.0);
    let goal = Vec3::new(10.0, 0.0, 2.0);
    let world = app.world_mut().unwrap();
    world.insert_resource(TiledNavMesh3d::from_mesh(config, &mesh).unwrap());
    world.insert_resource(NavMesh3dQuery::new(mesh).unwrap());
    assert_eq!(
        world
            .resource::<TiledNavMesh3d>()
            .find_nearest_point(start, 0.0),
        Some(start)
    );
    assert_eq!(
        world.resource::<NavMesh3dQuery>().project(goal, 0.0),
        Some(goal)
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        current_grid(&app).find_nearest_point(start, 0.0),
        Some(start)
    );
    assert_eq!(
        app.world().resource::<NavMesh3dQuery>().project(goal, 0.0),
        Some(goal)
    );
    let frame_generation = current_grid(&app).tile_generation(TILE);
    let walker = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_translation(start),
            NavAgent3d::autonomous(goal),
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(current_grid(&app).tile_generation(TILE), fixed_generation);
    assert_ne!(current_grid(&app).tile_generation(TILE), frame_generation);
    assert!(app.world().get::<NavAgent3d>(walker).unwrap().has_path());
    assert!(
        app.world()
            .get::<Transform3d>(walker)
            .unwrap()
            .translation
            .x
            > start.x
    );
    assert_eq!(
        app.world().resource::<NavMesh3dQuery>().project(goal, 0.0),
        Some(goal)
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(current_grid(&app).find_nearest_point(goal, 0.0), Some(goal));
}

struct FlatBaker;

impl NavTileBaker for FlatBaker {
    fn bake(
        &self,
        _: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        assert_eq!(request.obstacles.len(), 1);
        Ok(Some(NavMeshTile3d::new(rectangle(request.bounds, 0.0))))
    }
}

#[test]
fn a_small_child_offset_does_not_rebake_but_motion_during_rebase_does() {
    let base = Vec3::X * 50_000.0;
    let shift = base + Vec3::Y * 50_000.0;
    let config = NavTileConfig {
        origin: Vec2::new(base.x, 0.0),
        ..Default::default()
    };
    let mesh = rectangle(config.tile_bounds(TILE).unwrap(), 0.0);
    let grid = TiledNavMesh3d::from_mesh(config, &mesh)
        .unwrap()
        .with_baker(FlatBaker);
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugins((
        Spatial3dPlugin,
        TiledNavMesh3dPlugin::default().with_deterministic_bakes(true),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform3d::from_translation(base + Vec3::Y * 0.002))
        .id();
    let obstacle = world
        .spawn((
            ChildOf(parent),
            Transform3d::from_translation(Vec3::new(0.0018, 0.0, 2.0)),
            NavObstacle3d {
                carve: true,
                shape: NavObstacleShape3d::Sphere { radius: 0.25 },
                ..Default::default()
            },
        ))
        .id();
    let anchor = world.spawn(FloatingOrigin3d).id();
    app.add_systems(
        CoreStage::Update,
        move |mut poses: Query<&mut Transform3d>| {
            if poses.get(anchor).unwrap().translation.x == -base.x {
                poses.get_mut(obstacle).unwrap().translation.x += 0.004;
            }
        },
    )
    .unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let initial = current_grid(&app).tile_generation(TILE).unwrap();
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().completed_swaps,
        1
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(anchor)
        .unwrap()
        .translation = shift;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(current_grid(&app).tile_generation(TILE), Some(initial));
    assert_eq!(
        current_grid(&app).dirty_tiles().desired_generation(TILE),
        None
    );
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().completed_swaps,
        1
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(anchor)
        .unwrap()
        .translation = -shift;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(current_grid(&app).tile_generation(TILE), Some(initial));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(current_grid(&app).tile_generation(TILE).unwrap() > initial);
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().completed_swaps,
        2
    );
    assert_eq!(app.world().resource::<TiledNavMeshStats>().failed_bakes, 0);
}
