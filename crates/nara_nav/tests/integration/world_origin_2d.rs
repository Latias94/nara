use std::{sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Affine3A, Vec2};
use nara_ecs::Entity;
use nara_nav::{Nav2dPlugin, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d, OffMeshLink2d};
use nara_scene::spatial::{
    ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform, OriginExempt,
    SpatialAffineOverride, SpatialPlugin, Transform, WorldOriginOffset3d,
};

const STEP: Duration = Duration::from_millis(16);

fn rectangle(min: Vec2, max: Vec2) -> [Vec2; 4] {
    [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
}

fn app(mesh: NavMesh2dAsset) -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Nav2dPlugin))
        .unwrap();
    app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 0.5;
    settings.grid_snap = 1.0;
    app
}

fn room() -> App {
    app(NavMesh2dAsset::new(
        rectangle(Vec2::ZERO, Vec2::new(64.0, 16.0)).into(),
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap())
}

fn rebase(app: &mut App, x: f32) {
    let world = app.world_mut().unwrap();
    let generation = world.resource::<WorldOriginOffset3d>().generation;
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xy(x, 0.0)))
        .id();
    assert_eq!(
        app.update_with_delta(Duration::ZERO)
            .unwrap()
            .status
            .fixed_steps,
        0
    );
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().generation,
        generation + 1
    );
    assert!(world.despawn(anchor));
}

fn walkable(app: &App, point: Vec2) -> bool {
    let query = app.world().resource::<NavMesh2dQuery>();
    query.contains_point(point, query.filter())
}

#[cfg(feature = "rollback")]
#[test]
fn nav_checkpoint_restores_queries_immediately_after_a_rebase_only_interval() {
    use nara_nav::rollback::NavCheckpoint2d;
    let mut app = room();
    let point = Vec2::new(50.0, 8.0);
    assert!(walkable(&app, point));
    let offset = *app.world().resource::<WorldOriginOffset3d>();
    let checkpoint = NavCheckpoint2d::capture(app.world(), |_| true);
    rebase(&mut app, 32.0);
    assert!(!walkable(&app, point));
    let world = app.world_mut().unwrap();
    world.insert_resource(offset);
    checkpoint.restore(world);
    assert!(walkable(&app, point));
    assert!(!walkable(&app, Vec2::new(-20.0, 8.0)));
}

#[test]
fn frame_rebase_rebuilds_exempt_carves_before_the_next_fixed_step() {
    let mut app = room();
    let world = app.world_mut().unwrap();
    let obstacle = NavObstacle2d::rectangle(Vec2::ONE).with_carve(true);
    world.spawn((OriginExempt, Transform::from_xy(8.0, 8.0), obstacle));
    world.spawn((Transform::from_xy(20.0, 8.0), obstacle));
    app.step_fixed(STEP).unwrap();
    assert!(!walkable(&app, Vec2::new(8.0, 8.0)));
    rebase(&mut app, 32.0);
    assert!(!walkable(&app, Vec2::new(8.0, 8.0)));
    assert!(!walkable(&app, Vec2::new(-12.0, 8.0)));
    assert!(walkable(&app, Vec2::new(-24.0, 8.0)));
}

#[test]
fn planar_carves_follow_sheared_attachment_affines() {
    let mut app = room();
    let world = app.world_mut().unwrap();
    let mut exact = Affine3A::IDENTITY.as_daffine3();
    exact.matrix3.y_axis.x = 2.0;
    let socket = world
        .spawn((Transform::IDENTITY, SpatialAffineOverride(exact)))
        .id();
    let obstacle: Entity = world
        .spawn((
            ChildOf(socket),
            Transform::from_xy(4.0, 2.0),
            NavObstacle2d::rectangle(Vec2::splat(0.25)).with_carve(true),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let center = app
        .world()
        .get::<GlobalTransform>(obstacle)
        .unwrap()
        .translation()
        .truncate();
    assert_eq!(center, Vec2::new(8.0, 2.0));
    assert!(!walkable(&app, center));
    assert!(walkable(&app, Vec2::new(4.0, 2.0)));
}

#[test]
fn cooked_and_runtime_links_survive_large_origin_round_trips() {
    let start = Vec2::new(1.5, 0.5);
    let end = Vec2::new(3.5, 0.5);
    let spec = OffMeshLink2d {
        start,
        end,
        bidirectional: true,
        cost_multiplier: 1.0,
        max_snap_distance: 0.1,
        area: Default::default(),
        tag: 7,
    };
    for cooked in [false, true] {
        let mesh = NavMesh2dAsset::new(
            [
                rectangle(Vec2::new(1.0, 0.0), Vec2::new(2.0, 1.0)),
                rectangle(Vec2::new(3.0, 0.0), Vec2::new(4.0, 1.0)),
            ]
            .concat(),
            vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]],
        )
        .unwrap();
        let mut app = app(if cooked {
            mesh.with_navigation(
                vec![Default::default(); 4],
                nara_nav::DEFAULT_AREA_COSTS,
                vec![spec],
            )
            .unwrap()
        } else {
            mesh
        });
        let id = if cooked {
            app.world().resource::<NavMesh2dQuery>().off_mesh_link_ids()[0]
        } else {
            app.world_mut()
                .unwrap()
                .resource_mut::<NavMesh2dQuery>()
                .add_off_mesh_link(spec)
                .unwrap()
        };
        for shift in [100_000_000.0, -100_000_000.0, -100_000_000.0, 100_000_000.0] {
            rebase(&mut app, shift);
            let world = app.world();
            if world.resource::<WorldOriginOffset3d>().accumulated_offset[0] == 0.0 {
                let query = world.resource::<NavMesh2dQuery>();
                let path = query.find_path(start, end, query.filter()).unwrap();
                assert_eq!(path.links()[0].id, id);
                assert_eq!(path.points(), &[start, end]);
                if cooked {
                    assert_eq!(
                        query.mesh().unwrap().off_mesh_links().collect::<Vec<_>>(),
                        [spec]
                    );
                }
            }
        }
    }
}

#[test]
fn simultaneous_rebase_and_obstacle_edits_keep_the_moving_deck_binding() {
    use nara_nav::hodox::{
        IslandPose2d,
        identity::{IslandId, TileCoord},
        verim::DVec2,
    };
    let mut app = room();
    let island = IslandId(3);
    let pose = |x| IslandPose2d::new(DVec2::X * x, 0.).unwrap();
    let obstacle = NavObstacle2d::rectangle(Vec2::ONE).with_carve(true);
    let world = app.world_mut().unwrap();
    let mut nav = world.resource_mut::<NavMesh2dQuery>();
    let coord = TileCoord(0, 0);
    let tile = nav.view().tile(coord).unwrap().clone();
    nav.mount_island(island, pose(80.)).unwrap();
    nav.mount_tile_on_island(island, coord, tile).unwrap();
    world.spawn((Transform::from_xy(88., 8.), obstacle.on_island(island)));
    let removed = world.spawn((Transform::from_xy(16., 8.), obstacle)).id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<NavMesh2dQuery>()
        .set_island_pose(island, pose(84.))
        .unwrap();
    world.despawn(removed);
    world.spawn((Transform::from_xy(24., 8.), obstacle));
    rebase(&mut app, 32.);
    let check = |app: &App| {
        assert!(!walkable(app, Vec2::new(60., 8.)));
        assert!(walkable(app, Vec2::new(56., 8.)));
        assert!(walkable(app, Vec2::new(-16., 8.)));
        assert!(!walkable(app, Vec2::new(-8., 8.)));
    };
    check(&app);
    app.step_fixed(STEP).unwrap();
    check(&app);
}

#[test]
fn newly_inserted_planar_query_uses_accumulated_xy_immediately() {
    let mut app = room();
    rebase(&mut app, 128.);
    let mesh = NavMesh2dAsset::new(
        rectangle(Vec2::ZERO, Vec2::new(64., 16.)).into(),
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap());
    assert!(walkable(&app, Vec2::new(-124., 4.)));
    assert!(!walkable(&app, Vec2::splat(4.)));
}

#[test]
fn active_planar_agent_resolves_a_custom_disabled_parent() {
    use nara_nav::{MotionMode, NavAgent2d};
    #[derive(nara_ecs::Component)]
    struct Hidden;
    let mut app = App::new();
    app.world_mut()
        .unwrap()
        .register_disabling_component::<Hidden>();
    app.add_plugins((SpatialPlugin, Nav2dPlugin)).unwrap();
    let mesh = NavMesh2dAsset::new(
        rectangle(Vec2::ZERO, Vec2::new(64., 16.)).into(),
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap());
    let parent = world.spawn((Hidden, Transform::from_xy(32., 0.))).id();
    let agent = world
        .spawn((
            ChildOf(parent),
            Transform::from_xy(4., 4.),
            NavAgent2d::autonomous(Vec2::new(20., 4.)).with_motion_mode(MotionMode::Velocity),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<NavAgent2d>(agent).unwrap().velocity().x < 0.);
}
