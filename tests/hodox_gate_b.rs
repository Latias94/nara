//! ADR-0006 Gate B. All commands are recorded at fixed boundaries.
#![forbid(unsafe_code)]
use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_nav::{
    hodox::{
        self,
        identity::{IslandId, TileCoord},
        verim::DVec3 as Point,
    },
    *,
};
use nara_nav_bake::*;
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::{sync::Arc, time::Duration};
const DT: Duration = Duration::from_millis(100);
#[path = "hodox_gate_b/grid.rs"]
mod grid;
#[path = "hodox_gate_b/rollback.rs"]
mod rollback_gate;
#[path = "hodox_gate_b/tilemap.rs"]
mod tilemap;

#[test]
fn gate_b_anchor_1_2d_map_with_holes() {
    let mut input = NavBake2dInput::from_solid_grid(20, 12, 1., Vec2::ZERO, |x, y| {
        ((3..=7).contains(&x) && (3..=7).contains(&y) && (x, y) != (5, 5)) || (x == 12 && y != 5)
    })
    .unwrap();
    input.regions.push(NavAreaPolygon2d {
        vertices: vec![
            Vec2::new(3., 1.),
            Vec2::new(8., 1.),
            Vec2::new(8., 2.75),
            Vec2::new(3., 2.75),
        ],
        area: NavAreaId(1),
    });
    input.area_costs[1] = 50.;
    let bake = || {
        bake_nav_mesh_2d(
            input.clone(),
            NavBake2dSettings {
                agent_radius: 0.3125,
            },
        )
        .unwrap()
    };
    let asset = bake();
    let bytes = asset.encode_cooked();
    assert!(bytes.starts_with(b"HODXBN\x01\0"));
    assert_eq!(asset.digest(), bake().bundle().digest().unwrap());
    let nav = NavMesh2dQuery::new(Arc::new(NavMesh2dAsset::from_cooked(&bytes).unwrap())).unwrap();
    let filter = NavQueryFilter::default();
    let a = Vec2::new(1.5, 5.5);
    let b = Vec2::new(17.5, 5.5);
    assert!(nav.contains_point(Vec2::splat(5.5), &filter));
    assert!(!nav.contains_point(Vec2::splat(4.5), &filter));
    assert!(nav.find_path(a, Vec2::splat(5.5), &filter).is_none());
    assert!(!nav.contains_point(Vec2::new(12.5, 5.25), &filter));
    assert!(nav.contains_point(Vec2::new(12.5, 5.375), &filter));
    let path = nav.find_path(a, b, &filter).unwrap();
    assert_eq!(nav.pull_funnel(&path).unwrap().points(), path.points());
    let mut cheap = filter.clone();
    cheap.set_area_cost(NavAreaId(1), 0.01).unwrap();
    let shortcut = nav.find_path(a, b, &cheap).unwrap();
    assert!(
        path.points().iter().any(|p| p.y > 8.) && shortcut.points().iter().any(|p| p.y < 3.),
        "{:?} vs {:?}",
        path.points(),
        shortcut.points()
    );
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(nav);
    let ids = [5.5, 6.5].map(|y| {
        world
            .spawn((
                Transform::from_xyz(9., y, 0.),
                NavAgent2d::autonomous(b)
                    .with_speed(2.)
                    .with_radius(0.3)
                    .with_arrival_distance(0.1),
            ))
            .id()
    });
    let barrier = world
        .spawn((
            Transform::from_xyz(16., 9., 0.),
            NavObstacle2d::circle(0.5)
                .with_carve(true)
                .with_enabled(false),
        ))
        .id();
    let mut neighbors = 0;
    for enabled in [false, false, true, true, true, true, true, true, true, true] {
        let start = app.world().get::<Transform>(ids[0]).unwrap().xy();
        app.world_mut()
            .unwrap()
            .get_mut::<NavObstacle2d>(barrier)
            .unwrap()
            .enabled = enabled;
        app.step_fixed(DT).unwrap();
        let w = app.world();
        let q = w.resource::<NavMesh2dQuery>();
        let end = w.get::<Transform>(ids[0]).unwrap().xy();
        neighbors += w.resource::<NavStepMetrics2d>().avoidance_neighbors_tested;
        let v = q.view();
        let point = |p: Vec2| hodox::verim::DVec2::new(p.x.into(), p.y.into());
        let hit = v
            .query()
            .nearest_surface(point(start), point(Vec2::splat(0.001)), q.view_filter())
            .unwrap();
        let ray = v.query().nav_raycast_from(
            hodox::SurfaceLocation {
                key: hit.key,
                point: hit.point,
            },
            point(end),
            q.view_filter(),
        );
        assert_eq!(ray.outcome, hodox::NavRaycastOutcome::Clear);
        assert!(start.distance(end) <= 0.201);
        assert_eq!(q.contains_point(Vec2::new(16., 9.), &filter), !enabled);
    }
    assert!(neighbors > 0);
    assert!(app.world().get::<Transform>(ids[0]).unwrap().translation.x > 9.5);
}
fn square(x: f32, y: f32, size: f32) -> NavMesh3dAsset {
    NavMesh3dAsset::new(
        vec![
            Vec3::new(x, y, 0.),
            Vec3::new(x + size, y, 0.),
            Vec3::new(x + size, y, size),
            Vec3::new(x, y, size),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}
#[test]
fn gate_b_anchor_2_3d_layered_and_moving_island() {
    let mut geometry = NavBake3dGeometry::default();
    for (y, rise) in [(0., 1.), (5., 0.)] {
        geometry
            .extend_triangles(
                &[
                    Vec3::new(0., y, 0.),
                    Vec3::new(10., y + rise, 0.),
                    Vec3::new(10., y + rise, 10.),
                    Vec3::new(0., y, 10.),
                ],
                &[[0, 2, 1], [0, 3, 2]],
                Affine3A::IDENTITY,
            )
            .unwrap();
    }
    let mesh = geometry.bake(Default::default()).unwrap();
    let q = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let v = q.view();
    let probe = |x, y| {
        v.query()
            .nearest_surface(
                Point::new(x, y, 5.),
                Point::new(0.1, 1., 0.1),
                q.view_filter(),
            )
            .unwrap()
    };
    let low = probe(2., 0.);
    let high = probe(2., 5.);
    assert_ne!(low.key.sheet, high.key.sheet);
    assert!(probe(8., 1.).point.y > low.point.y + 0.3);
    let giant = hodox::identity::AgentProfile::new(2., 5., 0.1, 0.1).unwrap();
    assert!(
        v.query()
            .nearest_surface(
                low.point,
                Point::splat(0.1),
                hodox::filter::NavQueryFilter::all(giant)
            )
            .is_none()
    );
    let mut nav = NavMesh3dQuery::new(Arc::new(square(0., 0., 4.))).unwrap();
    let ship = IslandId(1);
    let pose = |x| hodox::IslandPose3d::new(Point::X * x, 0.).unwrap();
    let tile = nav.view().tile(TileCoord(0, 0)).unwrap().clone();
    nav.mount_island(ship, pose(5.)).unwrap();
    nav.mount_tile_on_island(ship, TileCoord(0, 0), tile)
        .unwrap();
    let revision = nav.view().pose_revision();
    assert!(!nav.set_island_pose(ship, pose(5.0005)).unwrap());
    assert_eq!(nav.view().pose_revision(), revision);
    let id = nav
        .add_gangplank(
            hodox::OffMeshLinkDesc::new(
                hodox::LinkAnchor3d::World(Point::new(3.5, 0., 1.)),
                hodox::LinkAnchor3d::IslandLocal {
                    island: ship,
                    point: Point::new(0.5, 0., 1.),
                },
            ),
            GangplankSettings {
                engage: 2.,
                release: 2.5,
                min_dwell_ticks: 2,
            },
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    let w = app.world_mut().unwrap();
    let start = Vec3::new(3.5, 0., 1.);
    let end = Vec3::new(5.5, 0., 1.);
    let mut passenger = NavAgent3d::default()
        .with_motion_mode(MotionMode::Transform)
        .with_speed(5.)
        .with_acceleration(50.);
    passenger.follow_path(
        nav.find_path(Vec3::new(6., 0., 2.), Vec3::new(6.125, 0., 2.), 0.)
            .unwrap(),
    );
    let standing = w.spawn((Transform::from_xyz(6., 0., 2.), passenger)).id();
    let rider = w
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::default().with_speed(2.5).with_acceleration(40.),
        ))
        .id();
    w.insert_resource(nav);
    for (frame, x) in [
        5., 5., 5., 5.25, 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6., 6.,
    ]
    .into_iter()
    .enumerate()
    {
        let w = app.world_mut().unwrap();
        w.resource_mut::<NavMesh3dQuery>()
            .set_island_pose(ship, pose(x))
            .unwrap();
        if frame == 2 {
            let path = w
                .resource::<NavMesh3dQuery>()
                .find_path(start, end, 0.)
                .unwrap();
            let mut agent = w.get_mut::<NavAgent3d>(rider).unwrap();
            agent.motion_mode = MotionMode::Transform;
            agent.follow_path(path);
        }
        app.step_fixed(DT).unwrap();
        let w = app.world();
        let q = w.resource::<NavMesh3dQuery>();
        let policy = q.off_mesh_link_policy(id).unwrap();
        let active = w.get::<NavAgent3d>(rider).unwrap().active_off_mesh_link();
        assert_eq!(
            w.get::<Transform>(standing).unwrap().translation.x,
            1.125 + x as f32
        );
        if frame == 0 || frame == 19 {
            assert_eq!(policy, OffMeshLinkPolicy::Closed)
        } else if frame < 4 {
            assert_eq!(policy, OffMeshLinkPolicy::Open)
        } else if frame == 4 {
            assert_eq!(policy, OffMeshLinkPolicy::DrainOnly);
            let bytes = portable::export_3d(w, &[standing, rider]).unwrap();
            let mut other = App::new();
            other.add_plugins(Nav3dPlugin).unwrap();
            let candidate = other.world_mut().unwrap();
            let mut installed = NavMesh3dQuery::new(Arc::new(square(0., 0., 4.))).unwrap();
            let deck = installed.view().tile(TileCoord(0, 0)).unwrap().clone();
            installed.mount_island(ship, pose(5.)).unwrap();
            installed
                .mount_tile_on_island(ship, TileCoord(0, 0), deck)
                .unwrap();
            candidate.insert_resource(installed);
            let bindings = [
                candidate.spawn(NavAgent3d::default()).id(),
                candidate.spawn(NavAgent3d::default()).id(),
            ];
            portable::import_3d(candidate, &bindings, &bytes, Default::default()).unwrap();
            let recovered = candidate.resource::<NavMesh3dQuery>();
            assert_eq!(recovered.world_digest(), q.world_digest());
            assert_eq!(recovered.publications(), q.publications());
            assert_eq!(
                candidate
                    .get::<NavAgent3d>(bindings[1])
                    .unwrap()
                    .active_off_mesh_link()
                    .unwrap()
                    .progress
                    .to_bits(),
                active.unwrap().progress.to_bits()
            );
            assert!(active.is_some_and(|p| p.progress > 0. && p.progress < 1.));
            assert!(q.find_path(start, end + Vec3::X, 0.).is_none())
        }
    }
    assert_eq!(
        app.world().get::<Transform>(rider).unwrap().translation,
        end + Vec3::X
    );
}
fn products(y: f32) -> Vec<(NavTileCoord, NavMeshTile3d)> {
    (0..2)
        .map(|x| {
            (
                NavTileCoord::new(x, 0),
                NavMeshTile3d::new(square(x as f32 * 8., y, 8.)),
            )
        })
        .collect()
}
fn grid_config() -> NavTileConfig {
    NavTileConfig {
        tile_size: 8.,
        ..Default::default()
    }
}
#[test]
fn gate_b_anchor_3_streaming_cancel_and_retire() {
    use nara_ecs::Messages;
    use nara_scene::{
        ComponentRegistryPlugin, RegionId, SceneActivationGate, SceneActivationKey,
        SceneChunkLifecycleEvent, SceneChunkLifecyclePhase::*, SceneInstanceId, ScenePlugin,
    };
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav3dBridgePlugin,
        TiledNavMesh3dPlugin::default().with_deterministic_bakes(true),
    ))
    .unwrap();
    let mut grid = TiledNavMesh3d::new(grid_config()).unwrap();
    grid.set_carve_budget(0, Default::default());
    app.insert_resource(grid).unwrap();
    let region = RegionId::new(
        "0193fb00-1111-7000-8000-000000000005".parse().unwrap(),
        [0, 0, 0],
    );
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            NavObstacle3d {
                carve: true,
                enabled: false,
                ..NavObstacle3d::cylinder(0.5, 1.)
            },
            Transform::from_xyz(8., 0.5, 4.),
        ))
        .id();
    let coord = TileCoord(0, 0);
    let mut old = None;
    for (generation, phase) in [
        (1, PrePublish),
        (2, PrePublish),
        (2, Cancelled),
        (3, PrePublish),
        (3, Ready),
        (1, Retiring),
    ] {
        let instance = SceneInstanceId::from_raw(generation);
        let key = SceneActivationKey::new(region, instance, generation);
        let w = app.world_mut().unwrap();
        if phase == PrePublish {
            w.resource_mut::<PartitionNav3dProvider>()
                .register_tiles(region, products(if generation == 1 { 0. } else { 2. }));
            if generation > 1 {
                assert!(w.resource_mut::<SceneActivationGate>().prepare_publish(key));
            }
        }
        if phase == Cancelled {
            w.resource_mut::<SceneActivationGate>().cancel_publish(key)
        }
        if phase == Ready {
            assert!(w.resource_mut::<SceneActivationGate>().commit_publish(key));
        }
        w.get_mut::<NavObstacle3d>(obstacle).unwrap().enabled = generation == 2;
        w.resource_mut::<Messages<SceneChunkLifecycleEvent>>()
            .write(SceneChunkLifecycleEvent {
                region,
                instance,
                generation,
                phase,
            });
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let g = app.world().resource::<TiledNavMesh3d>();
        match (generation, phase) {
            (1, PrePublish) => {
                old = g.view().tile_owner(coord);
                assert!(
                    g.find_path(Vec3::new(1., 0., 1.), Vec3::new(15., 0., 1.), 0.1)
                        .is_some()
                );
            }
            (2, PrePublish) | (3, PrePublish) => {
                assert_eq!(g.view().tile_owner(coord), old);
                assert_ne!(g.provisional_view().unwrap().tile_owner(coord), old);
            }
            (_, Cancelled) => {
                assert!(g.provisional_view().is_none());
                assert_eq!(g.view().tile_owner(coord), old);
                assert!(!g.view().masked_faces(coord).is_empty());
            }
            (_, Ready) | (_, Retiring) => {
                assert_ne!(g.view().tile_owner(coord), old);
                assert!(
                    g.find_path(Vec3::new(1., 2., 1.), Vec3::new(15., 2., 1.), 0.1)
                        .is_some()
                );
            }
            _ => unreachable!(),
        }
    }
    // T05: the navigation participant has acknowledged its provisional tiles.
    // Abort after ACK without a terminal lifecycle message, as happens with a late reader.
    let instance = SceneInstanceId::from_raw(4);
    let key = SceneActivationKey::new(region, instance, 4);
    let world = app.world_mut().unwrap();
    let mut gate = world.resource_mut::<SceneActivationGate>();
    assert!(!gate.is_publish_acked(key));
    assert!(!gate.ack_publish(key, "late"));
    gate.register_publish_participant("late");
    assert!(gate.prepare_publish(key));
    world
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region,
            instance,
            generation: 4,
            phase: PrePublish,
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<TiledNavMesh3d>()
            .provisional_view()
            .is_some()
    );
    let mut gate = world.resource_mut::<SceneActivationGate>();
    assert!(gate.ack_publish(key, "late"));
    assert!(gate.is_publish_acked(key));
    gate.abort(key);
    assert!(
        gate.take_cancelled_publishes("nara.nav.partition-bridge-3d")
            .contains(&key)
    );
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .provisional_view()
            .is_none()
    );
    let g = app.world().resource::<TiledNavMesh3d>();
    let log = g.publications();
    assert!(
        log.iter()
            .zip(log.iter().skip(1))
            .all(|(a, b)| a.0 <= b.0 && a.1 + 1 == b.1)
    );
    assert!(
        log.iter()
            .any(|p| p.2.static_tiles().eq([coord, TileCoord(1, 0)]) && !p.3.portals.is_empty())
    );
    assert!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .stale_retire_ignored()
            > 0
    );
}
#[test]
fn gate_b_anchor_4_rollback_pending_carve_traversal_and_flowfield() {
    rollback_gate::qualify()
}
