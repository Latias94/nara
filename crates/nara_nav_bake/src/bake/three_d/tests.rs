use std::sync::Arc;

#[cfg(feature = "physics-3d")]
use nara_app::{App, FixedTime};
#[cfg(feature = "physics-3d")]
use nara_core::Quat;
use nara_nav::NavMesh3dQuery;
#[cfg(feature = "physics-3d")]
use nara_physics3d::{
    ColliderOffset3d, CompoundCollider3d, Physics3dPlugin, RigidBody3d, Sensor3d,
};

use super::*;

#[cfg(feature = "physics-3d")]
mod authored_scene;

#[test]
fn heightfield_geometry_keeps_the_source_diagonal_and_upward_winding() {
    let field = Heightfield3dAsset::new(
        2,
        2,
        nara_core::Vec2::new(4.0, 2.0),
        2.0,
        Arc::from([0.0, 2.0, 1.0, 9.0]),
    )
    .unwrap();
    let mut geometry = NavBake3dGeometry::default();
    geometry
        .extend_heightfield(&field, Transform::IDENTITY)
        .unwrap();
    assert_eq!(geometry.indices, [UVec3::new(0, 2, 1), UVec3::new(1, 2, 3)]);
    let local = geometry.vertices.clone();
    assert_eq!(
        local,
        [
            Vec3A::new(-2.0, 0.0, -1.0),
            Vec3A::new(2.0, 4.0, -1.0),
            Vec3A::new(-2.0, 2.0, 1.0),
            Vec3A::new(2.0, 18.0, 1.0)
        ]
    );
    let reflected = Transform::from_xyz(1.0, 2.0, 3.0).with_scale(Vec3::new(-1.0, 1.0, 1.0));
    geometry.extend_heightfield(&field, reflected).unwrap();
    assert_eq!(
        geometry.indices[2..],
        [UVec3::new(4, 5, 6), UVec3::new(5, 7, 6)]
    );
    for (actual, expected) in geometry.vertices[4..].iter().zip(local) {
        assert_eq!(*actual, reflected.transform_point(expected.into()).into());
    }
    for triangle in &geometry.indices {
        let [a, b, c] = triangle
            .to_array()
            .map(|index| geometry.vertices[index as usize]);
        assert!((b - a).cross(c - a).y > 0.0);
    }
}

#[cfg(feature = "physics-3d")]
fn obstacle() -> NavBake3dGeometry {
    let mut geometry = NavBake3dGeometry::default();
    for (center, half_extents) in [
        (Vec3::new(0.0, -0.1, 0.0), Vec3::new(4.0, 0.1, 4.0)),
        (Vec3::new(0.0, 0.7, 0.0), Vec3::new(0.65, 0.7, 1.2)),
    ] {
        geometry
            .extend_collider(
                &Collider3d::Cuboid { half_extents },
                PhysicsPose3d::new(center, Quat::IDENTITY),
            )
            .unwrap();
    }
    geometry
}

#[test]
fn loose_contour_faces_are_filtered_without_losing_shared_portals() {
    let mut geometry = NavBake3dGeometry::default();
    let vertices = [
        Vec3::ZERO,
        Vec3::X * 8.,
        Vec3::Z * 8.,
        Vec3::new(8., 0., 8.),
    ];
    geometry
        .extend_triangles(
            &vertices,
            &[[0, 1, 1], [0, 2, 1], [2, 3, 1]],
            Affine3A::IDENTITY,
        )
        .unwrap();
    assert_eq!(geometry.indices.len(), 2);
    let mesh = geometry
        .with_areas(
            vec![NavBakeRegion {
                min: [4., -1., 0.],
                max: [8., 1., 8.],
                area: 7,
            }],
            DEFAULT_AREA_COSTS,
        )
        .unwrap()
        .bake(Default::default())
        .unwrap();
    assert!(mesh.triangle_areas().contains(&NavAreaId(0)));
    assert!(mesh.triangle_areas().contains(&NavAreaId(7)));
    let query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    assert!(
        query
            .find_path(Vec3::new(1., 0., 4.), Vec3::new(7., 0., 4.), 1.)
            .is_some()
    );
}

#[cfg(feature = "physics-3d")]
#[test]
fn recast_cooks_a_deterministic_route_around_a_solid_obstacle() {
    let settings = NavBake3dSettings {
        agent_radius: 0.25,
        agent_height: 0.8,
        ..Default::default()
    };
    let geometry = obstacle();
    let mesh = geometry.clone().bake(settings).unwrap();
    assert_eq!(
        mesh.encode_cooked(),
        geometry.bake(settings).unwrap().encode_cooked()
    );
    let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let route = nav
        .find_path(Vec3::NEG_X * 2.5, Vec3::X * 2.5, 0.3)
        .unwrap();
    assert!(route.points().len() > 2, "{route:?}");
    assert!(
        route.points().iter().any(|point| point.z.abs() >= 1.2),
        "{route:?}"
    );
    assert!(
        route.points().iter().all(|point| point.y < 0.3),
        "{route:?}"
    );
}

#[test]
fn excessively_fine_voxels_are_rejected_before_building_the_heightfield() {
    let field = Heightfield3dAsset::flat(2, 2, nara_core::Vec2::splat(8.), 0.).unwrap();
    assert!(matches!(
        bake_nav_mesh_from_heightfield(
            &field,
            Transform::IDENTITY,
            NavBake3dSettings {
                agent_radius: 1e-8,
                ..Default::default()
            }
        ),
        Err(NavBakeError::TooLarge)
    ));
}

#[test]
fn a_thin_tall_agent_can_cross_every_region_portal_on_a_sloped_ramp() {
    // Two wide landings give the watershed separate regions on either side of the narrow ramp.
    let mut geometry = NavBake3dGeometry::default();
    for (x0, x1, y0, y1, half_width) in [
        (-0.9, -0.3, 0.0, 0.0, 0.28),
        (-0.3, 0.3, 0.0, 0.24, 0.08),
        (0.3, 0.9, 0.24, 0.24, 0.28),
    ] {
        geometry
            .extend_triangles(
                &[
                    Vec3::new(x0, y0, -half_width),
                    Vec3::new(x0, y0, half_width),
                    Vec3::new(x1, y1, half_width),
                    Vec3::new(x1, y1, -half_width),
                ],
                &[[0, 1, 2], [0, 2, 3]],
                Affine3A::IDENTITY,
            )
            .unwrap();
    }
    let settings = NavBake3dSettings {
        agent_radius: 0.02,
        agent_height: 1.75,
        ..Default::default()
    };
    let mesh = geometry.bake(settings).unwrap();
    // Detail triangulation can subdivide a Recast polygon. Every output face
    // must still be connected across both landings and the narrow ramp.
    let tile = mesh.bundle().tiles.values().next().unwrap();
    assert!(tile.sheets.iter().all(|s| *s == tile.sheets[0]));
    assert!(mesh.edges().filter(|(_, portal)| *portal).count() >= mesh.triangles().len() - 1);

    let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let low = Vec3::new(-0.7, 0.0, 0.0);
    let high = Vec3::new(0.7, 0.24, 0.0);
    for (from, to) in [(low, high), (high, low)] {
        let route = nav.find_path(from, to, 0.025).unwrap();
        assert!(route.points().first().unwrap().distance(from) <= 0.025);
        assert!(route.points().last().unwrap().distance(to) <= 0.025);
    }
}

#[test]
fn voxel_bounds_distinguish_empty_grids_from_elevation_overflow() {
    let settings = NavBake3dSettings {
        agent_radius: 0.25,
        agent_height: 0.75,
        max_step_height: 0.25,
        ..Default::default()
    };
    for extent in [Vec3::new(0.01, 1.0, 1.0), Vec3::new(1.0, 1.0, 0.01)] {
        assert!(matches!(
            settings.check_extent(
                extent.into(),
                &settings.bake_settings(&Default::default()).unwrap()
            ),
            Err(NavBakeError::Empty)
        ));
    }
    // With 1/16-unit voxels the padded height is exact at the supported ceiling.
    let cell_height = 0.0625;
    let top = 65_000.0 * cell_height - settings.agent_height - cell_height;
    let bounds = |y| Vec3A::new(1., y, 1.);
    let bake = settings.bake_settings(&Default::default()).unwrap();
    assert!(settings.check_extent(bounds(top), &bake).is_ok());
    assert!(matches!(
        settings.check_extent(bounds(top + cell_height), &bake),
        Err(NavBakeError::TooLarge)
    ));
}

#[test]
fn clearance_requires_three_voxels_and_a_step_below_agent_height() {
    let areas = BakeAreas::default();
    let settings = NavBake3dSettings {
        agent_radius: 0.25,
        agent_height: 3.0 / 16.0,
        max_step_height: 0.0,
        ..Default::default()
    };
    assert_eq!(
        settings.agent_height / settings.bake_settings(&areas).unwrap().cell_height,
        3.
    );
    let thin_agent = NavBake3dSettings {
        agent_radius: 0.02,
        agent_height: 1.75,
        max_step_height: 1.7,
        ..settings
    };
    let config = thin_agent.bake_settings(&areas).unwrap();
    assert!(
        (thin_agent.agent_height / config.cell_height).ceil()
            + (thin_agent.max_step_height / config.cell_height).floor()
            <= 255.
    );
    for invalid in [
        NavBake3dSettings {
            agent_height: 2.0 / 16.0,
            ..settings
        },
        NavBake3dSettings {
            max_step_height: settings.agent_height,
            ..settings
        },
    ] {
        assert!(matches!(
            invalid.bake_settings(&areas),
            Err(NavBakeError::InvalidSettings)
        ));
    }
}

#[cfg(feature = "physics-3d")]
#[test]
fn static_physics_appends_only_solid_static_colliders_in_entity_order() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let mut solids: Vec<_> = (1..=8)
        .map(|size| {
            let shape = Collider3d::Cuboid {
                half_extents: Vec3::splat(size as f32 * 0.1),
            };
            (world.spawn(shape.clone()).id(), shape)
        })
        .collect();
    world.entity_mut(solids[0].0).insert(RigidBody3d::Static);
    let sphere = Collider3d::Sphere { radius: 1.0 };
    world.spawn((sphere.clone(), Sensor3d));
    let dynamic = world.spawn((sphere.clone(), RigidBody3d::Dynamic)).id();
    let kinematic = world.spawn((sphere, RigidBody3d::KinematicPosition)).id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(physics.colliders().count(), solids.len() + 3);
    for (entity, kind) in [
        (dynamic, RigidBody3d::Dynamic),
        (kinematic, RigidBody3d::KinematicPosition),
    ] {
        assert_eq!(
            physics
                .colliders()
                .find(|c| c.entity == entity)
                .unwrap()
                .body,
            kind
        );
    }
    let mut actual = obstacle();
    let mut expected = actual.clone();
    solids.sort_unstable_by_key(|(entity, _)| *entity);
    for (_, shape) in solids {
        expected
            .extend_collider(&shape, PhysicsPose3d::IDENTITY)
            .unwrap();
    }
    actual.extend_static_physics(physics).unwrap();
    assert_eq!(actual.vertices, expected.vertices);
    assert_eq!(actual.indices, expected.indices);
}

#[test]
fn large_source_triangle_stream_is_bounded_before_allocation() {
    let mut geometry = NavBake3dGeometry::default();
    let mut append = |count| {
        geometry.append(
            [Vec3::ZERO, Vec3::Z, Vec3::X].into_iter(),
            std::iter::repeat_n([0, 1, 2], count),
            count,
            Affine3A::IDENTITY,
        )
    };
    append(600_001).unwrap();
    assert!(matches!(append(usize::MAX), Err(NavBakeError::TooLarge)));
    assert_eq!(geometry.indices.len(), 600_001);
    assert_eq!(geometry.vertices.len(), 3);
}

#[cfg(feature = "physics-3d")]
#[test]
fn static_physics_restores_the_input_when_a_later_collider_exceeds_the_limit() {
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::ONE,
    };
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .spawn(CompoundCollider3d::new(vec![(PhysicsPose3d::IDENTITY, shape.clone()); 2]).unwrap());
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

    let mut geometry = NavBake3dGeometry::default();
    geometry
        .extend_collider(&shape, PhysicsPose3d::IDENTITY)
        .unwrap();
    let count = MAX_SOURCE_ROWS - geometry.indices.len();
    geometry.indices.resize(count, geometry.indices[0]);
    let vertices = geometry.vertices.clone();
    assert!(matches!(
        geometry.extend_static_physics(app.world().resource::<PhysicsWorld3d>()),
        Err(NavBakeError::TooLarge)
    ));
    assert_eq!(geometry.vertices, vertices);
    assert_eq!(geometry.indices.len(), count);
}

#[cfg(feature = "physics-3d")]
#[test]
fn static_compound_bake_composes_body_collider_and_part_poses() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = Collider3d::Cuboid {
        half_extents: Vec3::new(4.0, 0.25, 3.0),
    };
    let wall = Collider3d::Cuboid {
        half_extents: Vec3::new(0.25, 2.0, 3.0),
    };
    let turn = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
    let parts = vec![
        (PhysicsPose3d::IDENTITY, floor),
        (PhysicsPose3d::new(Vec3::new(3.0, 1.0, 0.0), turn), wall),
    ];
    let compound = CompoundCollider3d::new(parts.clone()).unwrap();
    let solid = world
        .spawn((
            compound.clone(),
            Transform::from_translation(Vec3::new(3.0, 0.0, 4.0)),
            ColliderOffset3d(PhysicsPose3d::new(Vec3::Y, turn)),
        ))
        .id();
    world.spawn((compound.clone(), RigidBody3d::Dynamic));
    world.spawn((compound, Sensor3d));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    // Query the committed type even if the authored ECS body has changed since that tick.
    app.world_mut()
        .unwrap()
        .entity_mut(solid)
        .insert(RigidBody3d::Dynamic);
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        physics
            .static_geometry()
            .map(|part| (part.entity, part.part_index, part.body))
            .collect::<Vec<_>>(),
        [
            (solid, 0, RigidBody3d::Static),
            (solid, 1, RigidBody3d::Static)
        ]
    );
    let mut actual = NavBake3dGeometry::default();
    actual.extend_static_physics(physics).unwrap();
    let mut expected = NavBake3dGeometry::default();
    expected
        .extend_collider(
            &parts[0].1,
            PhysicsPose3d::new(Vec3::new(3.0, 1.0, 4.0), turn),
        )
        .unwrap();
    expected
        .extend_collider(
            &parts[1].1,
            PhysicsPose3d::new(Vec3::new(3.0, 2.0, 1.0), turn * turn),
        )
        .unwrap();
    assert_eq!(actual.indices, expected.indices);
    assert!(
        actual
            .vertices
            .iter()
            .zip(expected.vertices)
            .all(|(a, b)| a.abs_diff_eq(b, 1e-5))
    );
}

#[test]
fn zero_radius_keeps_physical_walls_and_zero_climb_stays_zero_in_voxels() {
    let field = Heightfield3dAsset::flat(2, 2, nara_core::Vec2::splat(8.), 0.).unwrap();
    let settings = NavBake3dSettings {
        agent_radius: 0.,
        max_step_height: 0.,
        ..Default::default()
    };
    let mesh = bake_nav_mesh_from_heightfield(&field, Transform::IDENTITY, settings).unwrap();
    assert_eq!(mesh.agent_profile().max_climb() as f32, 0.);
    assert_eq!(mesh.agent_profile().max_climb(), 0.0);
    assert!(mesh.agent_profile().max_climb().is_sign_positive());
    assert_eq!(
        mesh.wall_clearance(),
        WallClearanceConvention::SolidBoundary
    );
    let eroded =
        bake_nav_mesh_from_heightfield(&field, Transform::IDENTITY, NavBake3dSettings::default())
            .unwrap();
    assert_eq!(
        eroded.wall_clearance(),
        WallClearanceConvention::ErodedAgentCenter
    );
    let width = |m: &NavMesh3dAsset| {
        m.vertices()
            .iter()
            .map(|p| p.x)
            .fold(f32::NEG_INFINITY, f32::max)
    };
    assert!(width(&mesh) > width(&eroded));
}

#[test]
fn gridmap_snapshot_swap_rebuilds_elevated_deck_and_demolishes_street() {
    use nara_gridmap_3d::{
        GridBlockShape, GridCellCoord as P, GridCellValue, GridMap3d, GridMap3dPatch,
        GridPaletteEntry, PaletteId,
    };
    use nara_nav::{
        NavTileBaker, NavTileCoord, TiledNavMesh3d, TiledNavMesh3dPlugin, TiledNavMeshStats,
    };
    let mut app = nara_app::App::new();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
        .unwrap();
    let mut map = GridMap3d::default();
    let id = PaletteId::new(1).unwrap();
    map.insert_palette_entry(GridPaletteEntry::new(id, "floor", GridBlockShape::Solid))
        .unwrap();
    let bridge = PaletteId::new(2).unwrap();
    map.insert_palette_entry(GridPaletteEntry::new(
        bridge,
        "bridge",
        GridBlockShape::BridgeDeck { thickness: 0.5 },
    ))
    .unwrap();
    // This distant cluster must not enlarge the requested tile's vertical raster range.
    let mut remote = GridMap3dPatch::new();
    remote
        .set_cell(&map, P::new(1000, 10000, 1000), GridCellValue::new(id))
        .unwrap();
    remote.apply(&mut map).unwrap();
    let mut previous = None;
    for (y, add, street, deck) in [
        (0, true, true, false),
        (4, true, true, true),
        (0, false, false, true),
        (4, false, false, false),
    ] {
        let mut patch = GridMap3dPatch::new();
        let (a, b) = (P::new(2, y, 2), P::new(11, y, 11));
        if add {
            let material = if y == 0 { id } else { bridge };
            patch
                .fill_box(&map, a, b, GridCellValue::new(material))
                .unwrap();
        } else {
            patch.clear_box(&map, a, b).unwrap();
        }
        patch.apply(&mut map).unwrap();
        let snapshot = Arc::new(GridMapNavSnapshot::from_map(&map).unwrap());
        let baker = GridMapNavTileBaker::new(snapshot, NavBake3dSettings::default()).unwrap();
        let copy = GridMapNavSnapshot::from_map(&map.clone()).unwrap();
        let same = GridMapNavTileBaker::new(Arc::new(copy), NavBake3dSettings::default()).unwrap();
        assert_eq!(same.fingerprint(), baker.fingerprint());
        assert_ne!(previous, baker.fingerprint());
        previous = baker.fingerprint();
        {
            let mut grid = app.world_mut().unwrap().resource_mut::<TiledNavMesh3d>();
            grid.set_baker(baker);
            grid.mark_dirty(NavTileCoord::new(0, 0)).unwrap();
        }
        app.step_fixed(std::time::Duration::from_millis(16))
            .unwrap();
        let stats = app.world().resource::<TiledNavMeshStats>();
        assert_eq!(stats.failed_bakes, 0, "{stats:?}");
        let grid = app.world().resource::<TiledNavMesh3d>();
        for (height, present) in [(1., street), (5., deck)] {
            assert_eq!(
                grid.find_path(Vec3::new(4., height, 4.), Vec3::new(9., height, 9.), 0.2)
                    .is_some(),
                present,
                "{height} {stats:?}"
            );
        }
        assert_eq!(grid.tile_count(), usize::from(street || deck));
    }
}
