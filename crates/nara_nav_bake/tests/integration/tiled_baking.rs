use std::{error::Error, time::Duration};

use glam::DVec3;
use nara_app::App;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_input::replay::CanonicalDigest;
use nara_nav::{
    NavAreaId, NavAreaMask, NavMesh3dAsset, NavMeshTile3d, NavObstacle3d, NavObstacleShape3d,
    NavQueryFilter, NavTileBakeRequest, NavTileBaker, NavTileBounds, NavTileConfig, NavTileCoord,
    NavTileObstacle, TiledNavMesh3d, TiledNavMesh3dPlugin, TiledNavMeshBakeSettings,
    TiledNavMeshStats, rollback::NavCheckpoint3d,
};
use nara_nav_bake::{
    NavBake3dGeometry, NavBake3dSettings, NavBakeError, NavBakeRegion, RerecastTileBaker,
};
use nara_scene::{WorldOriginOffset3d, spatial::Transform};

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

fn floor(min: f32, max: f32) -> NavBake3dGeometry {
    let mut geometry = NavBake3dGeometry::default();
    geometry
        .extend_triangles(&quad(min, max), &FACES, Affine3A::IDENTITY)
        .unwrap();
    geometry
}

fn deterministic_app() -> App {
    let mut app = App::new();
    app.insert_resource(TiledNavMeshBakeSettings {
        deterministic: true,
        ..Default::default()
    })
    .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    app
}

fn navigation_digest(world: &World, ordinal: impl Fn(Entity) -> Option<u64>) -> [u8; 32] {
    let mut digest = CanonicalDigest::new("tiled-test");
    NavCheckpoint3d::write_digest(world, ordinal, &mut digest).unwrap();
    digest.finish()
}

#[test]
fn a_two_centimeter_wall_between_voxel_centers_blocks_a_clearance_column() {
    let settings = NavBake3dSettings {
        agent_radius: 0.375,
        ..Default::default()
    };
    let baker = RerecastTileBaker::new(floor(-1.0, 5.0), settings).unwrap();
    let config = NavTileConfig {
        tile_size: 4.0,
        tile_border: 0.625,
        ..Default::default()
    };
    // The fixed source covers the agent, but standalone baking still has to
    // widen this authored margin to the fitted voxel halo.
    assert!(config.tile_border >= settings.agent_radius);
    assert!(config.tile_border < baker.minimum_border(config.tile_size));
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
                    grid: config,
                    coord: CENTER,
                    bounds,
                    border_margin: config.tile_border,
                    generation: 1,
                    obstacles: vec![wall],
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            tile.mesh().agent_profile().radius(),
            f64::from(settings.agent_radius)
        );
        assert_eq!(
            tile.mesh().wall_clearance(),
            hodox_bake::WallClearanceConvention::ErodedAgentCenter
        );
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
    let settings = NavBake3dSettings::default();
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
        Transform::from_translation(door),
        NavObstacle3d {
            carve: true,
            ..Default::default()
        },
    ));
    app.step_fixed(Duration::from_millis(16)).unwrap();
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
    let mut geometry = NavBake3dGeometry::default();
    let mut upper = quad(2.0, 8.0).to_vec();
    upper.push(Vec3::new(4.0, -5_000.0, 4.0));
    geometry
        .extend_triangles(&upper, &FACES, Affine3A::IDENTITY)
        .unwrap();
    assert!(geometry.clone().bake(NavBake3dSettings::default()).is_ok());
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
fn digest_distinguishes_baker_geometry_and_agent_radius_on_identical_tiles() {
    let digest = |extent, agent_radius| {
        let mut geometry = NavBake3dGeometry::default();
        geometry
            .extend_triangles(
                &[Vec3::ZERO, Vec3::Z * extent, Vec3::X * extent],
                &[[0, 1, 2]],
                nara_core::Affine3A::IDENTITY,
            )
            .unwrap();
        let mut grid = TiledNavMesh3d::default().with_baker(
            RerecastTileBaker::new(
                geometry,
                NavBake3dSettings {
                    agent_radius,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let mesh = NavMesh3dAsset::new(
            vec![Vec3::ZERO, Vec3::X * 4.0, Vec3::Z * 4.0],
            vec![[0, 1, 2]],
        )
        .unwrap();
        grid.insert_tile(CENTER, NavMeshTile3d::new(mesh)).unwrap();
        let mut world = World::new();
        world.insert_resource(grid);
        navigation_digest(&world, |_| None)
    };
    let initial = digest(4.0, 0.3);
    assert_eq!(initial, digest(4.0, 0.3));
    assert_ne!(initial, digest(5.0, 0.3));
    assert_ne!(initial, digest(4.0, 0.4));
}

#[test]
fn minimum_border_keeps_small_interior_tiles_on_continuous_ground() {
    let settings = NavBake3dSettings {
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
    let mut geometry = NavBake3dGeometry::default();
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

#[test]
fn clipping_keys_share_indexed_edges_and_keep_coincident_unlinked_edges_separate() {
    let bounds = NavTileBounds {
        min: Vec2::ZERO,
        max: Vec2::splat(4.0),
    };
    let left = DVec3::new(-1.0, 0.0, 1.0);
    let right = DVec3::new(2.0, 0.0, 1.0);
    let seam = DVec3::new(0.0, 0.0, 1.0);
    let clipped_edge = |triangle| {
        bounds
            .clip_triangle(triangle)
            .into_iter()
            .find(|vertex| vertex.position() == seam)
            .unwrap()
    };
    let first = clipped_edge([left, right, DVec3::new(2.0, 0.0, 0.0)]);
    let second = clipped_edge([right, left, DVec3::new(2.0, 0.0, 3.0)]);
    let first_key = first.vertex_key([0, 1, 2], 0);
    assert!(first_key == second.vertex_key([1, 0, 3], 1));
    assert!(first_key != second.vertex_key([4, 5, 6], 2));
}

#[test]
fn clipped_tile_publication_preserves_interior_edges_inside_the_seam_tolerance() {
    let config = NavTileConfig::default();
    let width = config.portal_edge_tolerance * 0.25;
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::new(width, 0.0, 1.0),
            Vec3::new(width, 0.0, 3.0),
            Vec3::new(2.0, 0.0, 2.0),
        ],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let tile = NavMeshTile3d::from_clipped_mesh(&mesh, config.tile_bounds(CENTER).unwrap())
        .unwrap()
        .unwrap();
    let mut grid = TiledNavMesh3d::new(config).unwrap();
    grid.insert_tile(CENTER, tile).unwrap();
    let tile = grid.tile(CENTER).unwrap();
    assert_eq!(
        tile.mesh()
            .vertices()
            .iter()
            .filter(|point| point.x == width)
            .count(),
        2
    );
    assert!(tile.outward_edges().is_empty());
}

#[test]
fn a_terminal_recast_error_keeps_the_last_tile_and_the_typed_source() {
    let config = NavTileConfig {
        tile_size: 8.0,
        tile_border: 0.0,
        ..Default::default()
    };
    let mesh = NavMesh3dAsset::new(quad(0.0, 8.0).into(), FACES.into()).unwrap();
    let baker = RerecastTileBaker::new(floor(0.0, 8.0), Default::default()).unwrap();
    let mut grid = TiledNavMesh3d::from_mesh(config, &mesh)
        .unwrap()
        .with_baker(baker);
    let previous = grid.tile_generation(CENTER).unwrap();
    let ticket = grid.mark_dirty(CENTER).unwrap();
    let mut app = deterministic_app();
    app.insert_resource(grid).unwrap();

    for _ in 0..3 {
        app.step_fixed_simulation(Duration::from_millis(16))
            .unwrap();
    }
    let world = app.world();
    let stats = world.resource::<TiledNavMeshStats>();
    assert_eq!(stats.failed_bakes, 1);
    assert_eq!(stats.completed_swaps, 0);
    assert_eq!(stats.dirty_queue_len, 0);
    let (coord, generation, error) = stats.last_failure.as_ref().unwrap();
    assert_eq!(*coord, CENTER);
    assert_eq!(*generation, ticket.generation());
    assert!(matches!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<NavBakeError>()),
        Some(NavBakeError::TileBorder { .. })
    ));
    assert_eq!(
        world.resource::<TiledNavMesh3d>().tile_generation(CENTER),
        Some(previous)
    );
}

#[test]
fn the_world_bound_baker_replays_a_carved_tile_in_the_source_basis() {
    let baker = RerecastTileBaker::new(floor(0.0, 8.0), Default::default()).unwrap();
    let config = NavTileConfig {
        tile_size: 8.0,
        ..Default::default()
    };
    let mut grid = baker.bake_initial(config).unwrap();
    let initial_generation = grid.tile_generation(CENTER).unwrap();
    let source_door = Vec3::new(4.0, 0.0, 2.0);
    assert!(grid.find_nearest_point(source_door, 0.15).is_some());
    let ticket = grid.mark_dirty(CENTER).unwrap();
    let offset = Vec3::new(64.0, 16.0, -32.0);
    let door = source_door - offset;
    let side = Vec3::new(4.0, 0.0, 6.0) - offset;
    let mut app = deterministic_app();
    app.insert_resource(grid).unwrap();
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(source_door),
            NavObstacle3d {
                carve: true,
                ..Default::default()
            },
        ))
        .id();
    let set_origin = |app: &mut App, offset: Vec3| {
        let world = app.world_mut().unwrap();
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: offset.as_dvec3().to_array(),
            ..Default::default()
        });
        world.get_mut::<Transform>(obstacle).unwrap().translation = source_door - offset;
    };
    set_origin(&mut app, Vec3::ZERO);
    app.initialize_simulation().unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let checkpoint = NavCheckpoint3d::capture(app.world(), |entity| entity == obstacle);
    let ordinal = |entity| (entity == obstacle).then_some(0);
    let before = navigation_digest(app.world(), ordinal);
    let verify_carve = |app: &App| {
        let grid = app.world().resource::<TiledNavMesh3d>();
        assert!(grid.tile_generation(CENTER).unwrap() > initial_generation);
        assert!(grid.find_nearest_point(door, 0.15).is_none());
        assert!(grid.find_nearest_point(side, 0.15).is_some());
    };

    set_origin(&mut app, offset);
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    verify_carve(&app);
    let after = navigation_digest(app.world(), ordinal);
    app.restore_fixed_clock(clock).unwrap();
    set_origin(&mut app, Vec3::ZERO);
    let world = app.world_mut().unwrap();
    checkpoint.restore(world);
    assert_eq!(navigation_digest(world, ordinal), before);
    let mut grid = world.resource_mut::<TiledNavMesh3d>();
    let restored = grid.dirty_tiles().pending_ticket(CENTER).unwrap();
    assert_eq!(restored.generation(), ticket.generation());
    assert!(!grid.publish_dirty_tile(CENTER, &ticket, None).unwrap());

    set_origin(&mut app, offset);
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    verify_carve(&app);
    assert_eq!(navigation_digest(app.world(), ordinal), after);
}

#[test]
fn initial_grid_mounts_the_baked_agent_envelope_with_grid_seam_policy() {
    let settings = NavBake3dSettings {
        agent_radius: 0.375,
        agent_height: 2.25,
        ..Default::default()
    };
    let config = NavTileConfig {
        tile_size: 8.,
        tile_border: 1.,
        portal_height_tolerance: 0.125,
        ..Default::default()
    };
    let grid = RerecastTileBaker::new(floor(-1., 9.), settings)
        .unwrap()
        .bake_initial(config)
        .unwrap();
    let view = grid.view();
    let profile = view.tile(CENTER.into()).unwrap().profile();
    assert_eq!(profile.radius(), f64::from(settings.agent_radius));
    assert_eq!(profile.height(), f64::from(settings.agent_height));
    assert_eq!(
        profile.max_climb(),
        f64::from(config.portal_height_tolerance)
    );
}

#[test]
fn gridmap_hex_tiles_bake_beyond_cartesian_chunk_bounds() {
    use nara_gridmap_3d::{GridCellCoord as P, prelude::*};
    use nara_nav_bake::{GridMapNavSnapshot, GridMapNavTileBaker};
    for topology in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        let mut map = GridMap3d::new(Vec3::ONE, topology, GridCellPalette::new()).unwrap();
        let id = PaletteId::new(1).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(id, "floor", GridBlockShape::Solid))
            .unwrap();
        GridMap3dPatch::new()
            .fill_box(
                &map,
                P::new(7, 0, 7),
                P::new(15, 0, 15),
                GridCellValue::new(id),
            )
            .unwrap()
            .apply(&mut map)
            .unwrap();
        let snapshot = GridMapNavSnapshot::from_map(&map).unwrap();
        let baker =
            GridMapNavTileBaker::new(snapshot.into(), NavBake3dSettings::default()).unwrap();
        let min = if topology == GridTopology::HexPointyPrism {
            Vec2::new(26., 17.)
        } else {
            Vec2::new(17., 26.)
        };
        let request = NavTileBakeRequest {
            grid: NavTileConfig {
                origin: min,
                tile_size: 4.,
                tile_border: 0.,
                ..Default::default()
            },
            coord: CENTER,
            bounds: NavTileBounds {
                min,
                max: min + Vec2::splat(4.),
            },
            border_margin: 0.,
            obstacles: vec![],
            generation: 1,
        };
        assert!(baker.bake(CENTER, request).unwrap().is_some());
    }
}

#[test]
fn gridmap_zero_border_carves_across_the_seam_for_positive_radius() {
    gridmap_seam(0.);
}

#[test]
fn large_origin_gridmap_carves_and_restores_across_the_seam() {
    gridmap_seam(262_144.);
}

fn gridmap_seam(origin: f32) {
    use nara_gridmap_3d::{GridCellCoord as P, prelude::*};
    use nara_nav_bake::{GridMapNavSnapshot, GridMapNavTileBaker};
    let mut map = GridMap3d::default();
    let id = PaletteId::new(1).unwrap();
    map.insert_palette_entry(GridPaletteEntry::new(id, "floor", GridBlockShape::Solid))
        .unwrap();
    GridMap3dPatch::new()
        .fill_box(
            &map,
            P::new(0, 0, 0),
            P::new(15, 0, 7),
            GridCellValue::new(id),
        )
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let settings = NavBake3dSettings {
        agent_radius: 0.375,
        ..Default::default()
    };
    let baker = GridMapNavTileBaker::new(
        GridMapNavSnapshot::translated(&map, Vec3::X * origin)
            .unwrap()
            .into(),
        settings,
    )
    .unwrap();
    let mut grid = TiledNavMesh3d::new(NavTileConfig {
        origin: Vec2::new(origin, 0.),
        tile_size: 8.,
        tile_border: 0.,
        ..Default::default()
    })
    .unwrap()
    .with_baker(baker);
    assert_eq!(grid.config().tile_border, 0.75);
    let east = NavTileCoord::new(1, 0);
    grid.mark_dirty(CENTER).unwrap();
    grid.mark_dirty(east).unwrap();
    let mut app = deterministic_app();
    app.insert_resource(grid).unwrap();
    let step = Duration::from_millis(16);
    app.step_fixed_simulation(step).unwrap();
    let grid = app.world().resource::<TiledNavMesh3d>();
    let generation = grid.tile_generation(east).unwrap();
    let probe = Vec3::new(origin + 8.06, 1., 4.);
    assert!(grid.find_nearest_point(probe, 0.1).is_some());
    // The box ends at x=7.95. Only its clearance overlaps the east tile.
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(Vec3::new(origin + 7.85, 1.5, 4.)),
            NavObstacle3d {
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.1, 1., 1.),
                },
                carve: true,
                padding: 0.,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed_simulation(step).unwrap();
    let grid = app.world().resource::<TiledNavMesh3d>();
    assert!(grid.tile_generation(east).unwrap() > generation);
    assert!(grid.find_nearest_point(probe, 0.1).is_none());
    app.world_mut().unwrap().despawn(obstacle);
    app.step_fixed_simulation(step).unwrap();
    let grid = app.world().resource::<TiledNavMesh3d>();
    assert!(grid.find_nearest_point(probe, 0.1).is_some());
    assert_eq!(app.world().resource::<TiledNavMeshStats>().failed_bakes, 0);
}

#[test]
fn fractional_grid_rebuild_uses_installed_spacing() {
    let config = NavTileConfig {
        origin: Vec2::splat(512.),
        tile_size: 8.133333,
        tile_border: 0.75,
        ..Default::default()
    };
    let settings = NavBake3dSettings {
        agent_radius: 0.4,
        ..Default::default()
    };
    let baker = RerecastTileBaker::new(floor(510., 524.), settings).unwrap();
    let mut grid = TiledNavMesh3d::new(config).unwrap().with_baker(baker);
    let pending = grid.mark_dirty(CENTER).unwrap();
    let mut app = deterministic_app();
    app.insert_resource(grid).unwrap();
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    let stats = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(stats.failed_bakes, 0, "{:?}", stats.last_failure);
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(CENTER),
        Some(pending.generation())
    );
}

#[test]
fn gridmap_baker_swap_preserves_authored_portable_binding() {
    use nara_gridmap_3d::GridMap3d;
    use nara_nav::portable::{export_3d, import_3d};
    use nara_nav_bake::{GridMapNavSnapshot, GridMapNavTileBaker};
    let create = |swap| {
        let config = NavTileConfig {
            tile_border: 0.,
            tile_size: 8.,
            ..Default::default()
        };
        let mut grid = TiledNavMesh3d::new(config).unwrap();
        let snapshot =
            std::sync::Arc::new(GridMapNavSnapshot::from_map(&GridMap3d::default()).unwrap());
        let baker = |agent_radius| {
            GridMapNavTileBaker::new(
                snapshot.clone(),
                NavBake3dSettings {
                    agent_radius,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        if swap {
            grid.set_baker(baker(0.75));
            assert!(grid.config().tile_border > 0.75);
        }
        grid.set_baker(baker(0.375));
        assert_eq!(grid.config().tile_border, 0.75);
        let mut world = World::new();
        world.insert_resource(grid);
        world
    };
    let source = create(true);
    let mut target = create(false);
    let bytes = export_3d(&source, &[]).unwrap();
    assert_eq!(export_3d(&target, &[]).unwrap(), bytes);
    import_3d(&mut target, &[], &bytes, Default::default()).unwrap();
    assert_eq!(export_3d(&target, &[]).unwrap(), bytes);
}

fn empty_gridmap_baker(
    translation: Vec3,
    settings: NavBake3dSettings,
) -> nara_nav_bake::GridMapNavTileBaker {
    let map = nara_gridmap_3d::GridMap3d::default();
    let snapshot = nara_nav_bake::GridMapNavSnapshot::translated(&map, translation).unwrap();
    nara_nav_bake::GridMapNavTileBaker::new(snapshot.into(), settings).unwrap()
}
#[test]
fn gridmap_source_rejects_nonfinite_translation_even_without_chunks() {
    for translation in [Vec3::NAN, Vec3::splat(f32::INFINITY)] {
        assert!(
            nara_nav_bake::GridMapNavSnapshot::translated(
                &nara_gridmap_3d::GridMap3d::default(),
                translation
            )
            .is_err()
        );
    }
}
#[test]
fn both_baker_fingerprints_canonicalize_signed_zero() {
    let digest = |zero| {
        let settings = NavBake3dSettings {
            max_step_height: zero,
            ..Default::default()
        };
        (
            empty_gridmap_baker(Vec3::splat(zero), settings).fingerprint(),
            RerecastTileBaker::new(floor(zero, 8.), settings)
                .unwrap()
                .fingerprint(),
        )
    };
    assert_eq!(digest(0.), digest(-0.));
}
#[test]
fn minimum_border_is_total_for_all_tile_sizes() {
    let gridmap = empty_gridmap_baker(Vec3::ZERO, Default::default());
    let fixed = RerecastTileBaker::new(floor(0., 8.), Default::default()).unwrap();
    for size in [
        0.,
        -0.,
        -1.,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(1),
        f32::MIN_POSITIVE,
        f32::MAX,
    ] {
        for margin in [gridmap.minimum_border(size), fixed.minimum_border(size)] {
            assert!(margin.is_finite() && margin >= 0., "{size} -> {margin}");
        }
    }
}
#[test]
fn invalid_tile_requests_fail_before_widening_or_empty_source_lookup() {
    let map = empty_gridmap_baker(Vec3::ZERO, Default::default());
    let fixed = RerecastTileBaker::new(floor(0., 8.), Default::default()).unwrap();
    for (size, border, margin) in [
        (8., 1., 2.),
        (8., -1., -1.),
        (8., f32::INFINITY, f32::INFINITY),
        (8., 0., f32::NAN),
        (0., 1., 1.),
        (f32::NAN, 1., 1.),
        (f32::from_bits(1), 1., 1.),
    ] {
        let grid = NavTileConfig {
            tile_size: size,
            tile_border: border,
            ..Default::default()
        };
        let request = NavTileBakeRequest {
            grid,
            coord: CENTER,
            bounds: grid.tile_bounds(CENTER).unwrap_or(NavTileBounds {
                min: Vec2::ZERO,
                max: Vec2::ONE,
            }),
            border_margin: margin,
            generation: 1,
            obstacles: vec![],
        };
        for baker in [&map as &dyn NavTileBaker, &fixed] {
            assert!(baker.bake(CENTER, request.clone()).is_err());
            assert!(baker.bake_prepared(CENTER, request.clone()).is_err());
        }
    }
}
#[test]
fn zero_authored_border_dispatch_widens_gridmap_but_rejects_fixed_source() {
    let config = NavTileConfig {
        tile_size: 8.,
        tile_border: 0.,
        ..Default::default()
    };
    let map = empty_gridmap_baker(Vec3::ZERO, Default::default());
    let fixed = RerecastTileBaker::new(floor(0., 8.), Default::default()).unwrap();
    assert!(fixed.border_error(0.).is_some());
    assert!(map.border_error(0.).is_none());
    let minimum = map.minimum_border(config.tile_size);
    let mut grid = TiledNavMesh3d::new(config).unwrap().with_baker(map);
    assert_eq!(grid.config().tile_border, minimum);
    grid.mark_dirty(CENTER).unwrap();
    let mut app = deterministic_app();
    app.insert_resource(grid).unwrap();
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    let stats = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(stats.failed_bakes, 0);
    assert_eq!(stats.completed_swaps, 1);
    assert_eq!(stats.dirty_queue_len, 0);
    assert!(
        empty_gridmap_baker(Vec3::ZERO, Default::default())
            .border_error(-1.)
            .is_some()
    );
}

#[test]
fn empty_geometry_fingerprint_uses_the_v1_domain() {
    let settings = NavBake3dSettings::default();
    let baker = RerecastTileBaker::new(NavBake3dGeometry::default(), settings).unwrap();
    let mut bytes = b"nara.nav.hodox-tile-baker.v1".to_vec();
    for value in [
        settings.agent_radius,
        settings.agent_height,
        settings.max_slope_degrees,
        settings.max_step_height,
    ] {
        bytes.extend(value.to_le_bytes());
    }
    bytes.extend([0; 16]); // vertex and triangle counts
    for cost in nara_nav::DEFAULT_AREA_COSTS {
        bytes.extend(cost.to_le_bytes());
    }
    bytes.extend([0; 8]); // region count
    assert_eq!(
        baker.fingerprint(),
        Some(nara_asset::source::content_digest(&bytes))
    );
}

#[test]
fn populated_gridmap_pivot_signed_zero_preserves_portable_binding() {
    use nara_gridmap_3d::prelude::*;
    use nara_nav::portable::{export_3d, import_3d};
    use nara_nav_bake::{GridMapNavSnapshot, GridMapNavTileBaker};
    let build = |pivot| {
        let mut map = GridMap3d::default();
        let floor = PaletteId::new(1).unwrap();
        let kit = PaletteId::new(2).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(floor, "floor", GridBlockShape::Solid))
            .unwrap();
        let mut entry = GridPaletteEntry::new(kit, "kit", GridBlockShape::Solid);
        entry.visual = VisualRepr::KitMesh {
            mesh: nara_asset::AssetProductRef::primary(
                "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
            ),
            pivot_offset: Vec3::splat(pivot),
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        map.insert_palette_entry(entry).unwrap();
        let mut patch = GridMap3dPatch::new();
        patch
            .set_cell(&map, GridCellCoord::new(0, 0, 0), GridCellValue::new(floor))
            .unwrap();
        patch
            .set_cell(&map, GridCellCoord::new(1, 0, 0), GridCellValue::new(kit))
            .unwrap();
        patch.apply(&mut map).unwrap();
        let snapshot = GridMapNavSnapshot::from_map(&map).unwrap();
        let baker = GridMapNavTileBaker::new(snapshot.into(), Default::default()).unwrap();
        let fingerprint = baker.fingerprint().unwrap();
        let mut world = World::new();
        world.insert_resource(TiledNavMesh3d::default().with_baker(baker));
        (fingerprint, world)
    };
    let (positive, source) = build(0.0);
    let (negative, mut target) = build(-0.0);
    assert_ne!(positive, build(0.25).0);
    assert_eq!(positive, negative);
    let checkpoint = export_3d(&source, &[]).unwrap();
    import_3d(&mut target, &[], &checkpoint, Default::default()).unwrap();
    assert_eq!(export_3d(&target, &[]).unwrap(), checkpoint);
}
