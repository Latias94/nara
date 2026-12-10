#![cfg(feature = "nav-bake")]

use std::time::Duration;

use nara_app::App;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::World;
use nara_nav::{
    NavAreaId, NavAreaMask, NavObstacle3d, NavObstacleShape3d, NavQueryFilter, NavTileBakeRequest,
    NavTileBaker, NavTileConfig, NavTileCoord, NavTileObstacle, RerecastTileBaker, TiledNavMesh3d,
    TiledNavMesh3dPlugin,
    bake::{NavBakeGeometry, NavBakeRegion, NavBakeSettings},
};
use nara_scene::spatial::Transform3d;

const FACES: [[u32; 3]; 2] = [[0, 2, 1], [0, 3, 2]];
const CENTER: NavTileCoord = NavTileCoord::new(0, 0);

fn quad(min: f32, max: f32) -> [Vec3; 4] {
    [
        Vec3::new(min, 0.0, min),
        Vec3::new(max, 0.0, min),
        Vec3::new(max, 0.0, max),
        Vec3::new(min, 0.0, max),
    ]
}

fn floor(min: f32, max: f32) -> NavBakeGeometry {
    let mut geometry = NavBakeGeometry::default();
    geometry
        .extend_triangles(&quad(min, max), &FACES, Affine3A::IDENTITY)
        .unwrap();
    geometry
}

#[test]
fn a_two_centimeter_wall_between_voxel_centers_blocks_a_clearance_column() {
    let settings = NavBakeSettings {
        agent_radius: 0.375,
        ..Default::default()
    };
    let baker = RerecastTileBaker::new(floor(-1.0, 5.0), settings).unwrap();
    let config = NavTileConfig {
        tile_size: 4.0,
        tile_border: 0.625,
        ..Default::default()
    };
    let mut grid = TiledNavMesh3d::new(config).unwrap();
    let bounds = config.tile_bounds(CENTER).unwrap();
    let west = Vec3::new(0.75, 0.0, 2.0);
    let east = Vec3::new(3.25, 0.0, 2.0);
    let obstacle = NavObstacle3d {
        shape: NavObstacleShape3d::Box {
            half_extents: Vec3::new(0.01, 0.3, 3.0),
        },
        carve: true,
        ..Default::default()
    };
    // A 0.125-unit cell has its center 0.0625 units off this grid line. The wall
    // floats above the floor so the test also exercises the span's headroom.
    for (height, open) in [(3.0, true), (1.1, false)] {
        let wall = NavTileObstacle::new(
            World::new().spawn_empty().id(),
            obstacle,
            Affine3A::from_translation(Vec3::new(2.0, height, 2.0)),
        )
        .unwrap();
        let tile = baker
            .bake(
                CENTER,
                NavTileBakeRequest {
                    bounds,
                    border_margin: config.tile_border,
                    generation: 1,
                    obstacles: vec![wall],
                },
            )
            .unwrap()
            .unwrap();
        grid.insert_tile(CENTER, tile).unwrap();
        for side in [west, east] {
            assert!(grid.find_nearest_point(side, 0.15).is_some());
        }
        assert_eq!(grid.find_path(west, east, 0.15).is_some(), open);
    }
}

#[test]
fn obstacle_rebakes_retain_authored_areas_override_order_and_costs() {
    let regions =
        [(-1.0, 9.0, 1), (3.0, 7.0, 2), (5.0, 7.0, 0)].map(|(min, max, area)| NavBakeRegion {
            min: [min, -1.0, -1.0],
            max: [max, 2.0, 9.0],
            area,
        });
    let mut costs = [1.0; 64];
    costs[0] = 1.5;
    costs[1] = 2.5;
    costs[2] = 3.5;
    let geometry = floor(0.0, 8.0).with_areas(regions.into(), costs).unwrap();
    let settings = NavBakeSettings::default();
    let cooked = geometry.clone().bake(settings).unwrap();
    let config = NavTileConfig {
        tile_size: 8.0,
        ..Default::default()
    };
    let baker = RerecastTileBaker::new(geometry, settings).unwrap();
    let grid = baker.bake_initial(config).unwrap();
    let probe_areas = |grid: &TiledNavMesh3d| {
        let mesh = grid.tile(CENTER).unwrap().mesh();
        for (index, cost) in costs.into_iter().enumerate() {
            assert_eq!(mesh.area_cost(NavAreaId(index as u8)), Some(cost));
        }
        for (x, area) in [(2.0, 1), (4.0, 2), (6.0, 0)] {
            let point = Vec3::new(x, 0.0, 6.0);
            let mut filter = NavQueryFilter::default();
            filter.area_mask = NavAreaMask::from_area(NavAreaId(area));
            assert!(
                grid.find_nearest_point_with_filter(point, 0.15, &filter)
                    .is_some(),
                "{point:?}, area {area}"
            );
        }
    };
    probe_areas(&TiledNavMesh3d::from_mesh(config, &cooked).unwrap());
    probe_areas(&grid);
    let previous = grid.tile_generation(CENTER).unwrap();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
        .unwrap();
    let door = Vec3::new(4.0, 0.0, 2.0);
    app.world_mut().unwrap().spawn((
        Transform3d::from_translation(door),
        NavObstacle3d {
            carve: true,
            ..Default::default()
        },
    ));
    app.update_with_delta(Duration::from_millis(1)).unwrap();
    let rebuilt = app.world().resource::<TiledNavMesh3d>();
    assert!(rebuilt.tile_generation(CENTER).unwrap() > previous);
    assert!(rebuilt.find_nearest_point(door, 0.15).is_none());
    probe_areas(rebuilt);
}

#[test]
fn sparse_platforms_only_bake_the_two_tiles_with_source_coverage() {
    let mut geometry = floor(2.0, 8.0);
    geometry
        .extend_triangles(&quad(10_002.0, 10_008.0), &FACES, Affine3A::IDENTITY)
        .unwrap();
    let grid = RerecastTileBaker::new(geometry, Default::default())
        .unwrap()
        .bake_initial(NavTileConfig::default())
        .unwrap();
    let mut coords: Vec<_> = grid.tiles().map(|(coord, _)| coord).collect();
    coords.sort_unstable();
    assert_eq!(coords, [CENTER, NavTileCoord::new(625, 625)]);
    for point in [Vec3::new(4.0, 0.0, 4.0), Vec3::new(10_004.0, 0.0, 10_004.0)] {
        assert!(grid.find_nearest_point(point, 0.2).is_some());
    }
}

#[test]
fn tile_height_origins_ignore_unreferenced_vertices_and_remote_low_geometry() {
    let mut geometry = NavBakeGeometry::default();
    let mut upper = quad(2.0, 8.0).to_vec();
    upper.push(Vec3::new(4.0, -5_000.0, 4.0));
    geometry
        .extend_triangles(&upper, &FACES, Affine3A::IDENTITY)
        .unwrap();
    assert!(geometry.clone().bake(NavBakeSettings::default()).is_ok());
    // This low triangle's bounding box overlaps the upper tile's bake bounds.
    // Its nearest edge runs along x + z = 50, well outside the upper tile.
    let lowered = [
        Vec3::new(10.0, -5_000.0, 40.0),
        Vec3::new(40.0, -5_000.0, 10.0),
        Vec3::new(40.0, -5_000.0, 40.0),
    ];
    geometry
        .extend_triangles(&lowered, &[[0, 2, 1]], Affine3A::IDENTITY)
        .unwrap();
    let grid = RerecastTileBaker::new(geometry, Default::default())
        .unwrap()
        .bake_initial(NavTileConfig::default())
        .unwrap();
    assert!(
        grid.find_nearest_point(Vec3::new(4.0, 0.0, 4.0), 0.2)
            .is_some()
    );
    assert!(
        grid.find_nearest_point(Vec3::new(36.0, -5_000.0, 36.0), 0.2)
            .is_some()
    );
}

#[test]
fn minimum_border_keeps_small_interior_tiles_on_continuous_ground() {
    let settings = NavBakeSettings {
        agent_radius: 0.375,
        ..Default::default()
    };
    let config = NavTileConfig {
        tile_size: 0.125,
        tile_border: 0.625,
        origin: Vec2::ZERO,
        ..Default::default()
    };
    let baker = RerecastTileBaker::new(floor(-1.25, 1.25), settings).unwrap();
    let grid = baker.bake_initial(config).unwrap();
    assert!(
        grid.find_path(Vec3::new(-0.3, 0.0, 0.03), Vec3::new(0.3, 0.0, 0.03), 0.15)
            .is_some()
    );
}

#[test]
fn a_dense_tile_bakes_with_the_source_vertices_shared() {
    const QUADS: u32 = 256;
    let width = QUADS + 1;
    let vertices: Vec<_> = (0..width)
        .flat_map(|z| {
            (0..width).map(move |x| Vec3::new(2.0 + x as f32 / 32.0, 0.0, 2.0 + z as f32 / 32.0))
        })
        .collect();
    let faces: Vec<_> = (0..QUADS)
        .flat_map(|z| {
            (0..QUADS).flat_map(move |x| {
                let a = z * width + x;
                [[a, a + width + 1, a + 1], [a, a + width, a + width + 1]]
            })
        })
        .collect();
    let mut geometry = NavBakeGeometry::default();
    geometry
        .extend_triangles(&vertices, &faces, Affine3A::IDENTITY)
        .unwrap();
    let grid = RerecastTileBaker::new(geometry, Default::default())
        .unwrap()
        .bake_initial(NavTileConfig::default())
        .unwrap();
    assert_eq!(grid.tile_count(), 1);
    assert!(
        grid.find_nearest_point(Vec3::new(4.0, 0.0, 4.0), 0.15)
            .is_some()
    );
}
