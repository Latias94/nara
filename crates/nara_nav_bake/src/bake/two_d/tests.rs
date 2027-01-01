use std::sync::Arc;

use nara_asset::tilemap::{TileAtlasLayout, TileDefinition};
use nara_nav::{NavMesh2dQuery, NavQueryFilter};

use super::*;

fn polygon<const N: usize>(points: [[f32; 2]; N]) -> Vec<Vec2> {
    points.map(Vec2::from_array).into()
}

fn rectangle(x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<Vec2> {
    polygon([[x0, y0], [x1, y0], [x1, y1], [x0, y1]])
}

fn room() -> NavBake2dInput {
    NavBake2dInput {
        walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
        holes: vec![rectangle(4.0, 4.0, 6.0, 6.0)],
        ..Default::default()
    }
}

#[test]
fn tilemap_and_polygon_obstacles_bake_in_the_same_xy_space() {
    let image = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::splat(16.0), 2, 1),
        sampler: Default::default(),
        tiles: vec![
            TileDefinition {
                solid: true,
                ..Default::default()
            },
            TileDefinition {
                solid: true,
                one_way: true,
                ..Default::default()
            },
        ],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let tilemap = TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(image),
        tile_size: Vec2::new(2.0, 3.0),
        width: 4,
        height: 3,
        origin_x: -2,
        origin_y: 1,
        layer: 0,
        cells: vec![0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0].into(),
    };
    let mut input = NavBake2dInput::from_tilemap(&tilemap, &tileset).unwrap();
    let cells = bake_nav_mesh_2d(input.clone(), NavBake2dSettings::default()).unwrap();
    assert_eq!(cells.triangles().len(), 22);
    assert_eq!(
        cells.wall_clearance(),
        WallClearanceConvention::SolidBoundary
    );
    assert_eq!(total_area(&cells, 0), 66.);
    assert!(area_at(&cells, Vec2::new(-1., 7.)).is_none());
    assert!(area_at(&cells, Vec2::new(1., 7.)).is_some());
    input
        .add_polygon_obstacle(&polygon([[2.5, 7.0], [3.5, 7.0], [3.0, 8.0]]))
        .unwrap();
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert!(area_at(&mesh, Vec2::new(-1.0, 7.0)).is_none());
    assert!(area_at(&mesh, Vec2::new(1.0, 7.0)).is_some());
    assert!(area_at(&mesh, Vec2::new(3.0, 7.5)).is_none());
    assert_eq!(total_area(&mesh, 0), 65.5);
}

#[test]
fn nonuniformly_scaled_rounded_obstacles_cover_their_runtime_colliders() {
    use nara_scene::{components::ColliderShapeSource, spatial::Transform};

    for (shape, half_segment) in [
        (ColliderShapeSource::Circle { radius: 1.0 }, Vec2::ZERO),
        (
            ColliderShapeSource::Capsule {
                radius: 1.0,
                half_height: 0.5,
                horizontal: true,
            },
            Vec2::X * 2.0,
        ),
        (
            ColliderShapeSource::Capsule {
                radius: 1.0,
                half_height: 0.5,
                horizontal: false,
            },
            Vec2::Y * 0.5,
        ),
    ] {
        let center = Vec2::new(1.0, -2.0);
        let angle = 0.3;
        let rotation = Vec2::from_angle(angle);
        let pose = Transform::from_xy(center.x, center.y)
            .with_rotation_z(angle)
            .with_scale(nara_core::Vec3::new(-4.0, 1.0, 2.0));
        let mut input = NavBake2dInput {
            walkable: vec![rectangle(-10.0, -10.0, 10.0, 10.0)],
            ..Default::default()
        };
        input.add_authored_obstacle(&shape, &pose, 0.0).unwrap();
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        for index in 0..64 {
            let direction = Vec2::from_angle((index as f32 + 0.25) * std::f32::consts::TAU / 64.0);
            let cap = if direction.dot(half_segment) > 0.0 {
                half_segment
            } else {
                -half_segment
            };
            let point = center + rotation.rotate(cap + direction * 3.999);
            assert!(
                area_at(&mesh, point).is_none(),
                "{shape:?} permits {point:?}"
            );
        }
        assert!(area_at(&mesh, center + rotation.rotate(Vec2::Y * 5.0)).is_some());
    }
}

fn area_at(mesh: &NavMesh2dAsset, point: Vec2) -> Option<NavAreaId> {
    let point = point.as_dvec2();
    mesh.triangles()
        .iter()
        .zip(mesh.triangle_areas())
        .find_map(|(triangle, &area)| {
            let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].as_dvec2());
            [(a, b), (b, c), (c, a)]
                .into_iter()
                .all(|(from, to)| (to - from).perp_dot(point - from) >= 0.0)
                .then_some(area)
        })
}

fn total_area(mesh: &NavMesh2dAsset, wanted: u8) -> f64 {
    mesh.triangles()
        .iter()
        .zip(mesh.triangle_areas())
        .filter(|&(_, area)| *area == NavAreaId(wanted))
        .map(|(triangle, _)| {
            let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].as_dvec2());
            (b - a).perp_dot(c - a) * 0.5
        })
        .sum()
}

#[test]
fn adjacent_grid_tiles_merge_and_boundary_tiles_trim_the_map() {
    let input = NavBake2dInput::from_solid_grid(6, 5, 2.0, Vec2::new(-6.0, -5.0), |column, row| {
        (2..=3).contains(&column) && row == 2 || column == 0 && row <= 1
    })
    .unwrap();
    assert_eq!(input.walkable.len(), 1);
    assert_eq!(input.holes.len(), 1);
    assert_eq!(input.holes[0].len(), 4);
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(total_area(&mesh, 0), 104.0);
    assert!(area_at(&mesh, Vec2::ZERO).is_none());
    assert!(area_at(&mesh, Vec2::new(-5.0, -4.0)).is_none());
}

#[test]
fn overlapping_and_touching_rectangles_form_one_l_shaped_wall() {
    let mut input = NavBake2dInput {
        walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
        ..Default::default()
    };
    input
        .add_rect_obstacle(Vec2::new(3.0, 4.0), Vec2::new(1.0, 2.0), 0.0)
        .unwrap()
        .add_rect_obstacle(Vec2::new(4.0, 3.0), Vec2::ONE, 0.0)
        .unwrap()
        .add_rect_obstacle(Vec2::new(5.5, 3.0), Vec2::new(0.5, 1.0), 0.0)
        .unwrap();
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(total_area(&mesh, 0), 88.0);
    assert!(area_at(&mesh, Vec2::new(3.0, 5.0)).is_none());
    assert!(area_at(&mesh, Vec2::new(5.5, 3.0)).is_none());
    assert!(area_at(&mesh, Vec2::new(5.5, 5.0)).is_some());
}

#[test]
fn courtyard_keeps_its_walkable_island_and_nested_solid_tile() {
    let solid = |column, row| {
        (1..=7).contains(&column)
            && (1..=7).contains(&row)
            && (column == 1 || column == 7 || row == 1 || row == 7 || (column == 4 && row == 4))
    };
    let grid = NavBake2dInput::from_solid_grid(9, 9, 1.0, Vec2::ZERO, solid).unwrap();
    let mut rectangles = NavBake2dInput {
        walkable: vec![rectangle(0.0, 0.0, 9.0, 9.0)],
        ..Default::default()
    };
    for row in 1..8 {
        for column in 1..8 {
            if solid(column, row) {
                rectangles
                    .add_rect_obstacle(
                        Vec2::new(column as f32, row as f32) + Vec2::splat(0.5),
                        Vec2::splat(0.5),
                        0.0,
                    )
                    .unwrap();
            }
        }
    }
    for (source, input) in [("grid", grid), ("rectangles", rectangles)] {
        let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
        for row in 0..9 {
            for column in 0..9 {
                let center = Vec2::new(column as f32, row as f32) + Vec2::splat(0.5);
                assert_eq!(
                    area_at(&mesh, center).is_none(),
                    solid(column, row),
                    "{source}: {center:?}"
                );
            }
        }
        assert_eq!(total_area(&mesh, 0), 56.0, "{source}");
        let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
        let filter = NavQueryFilter::default();
        let inside = Vec2::new(3.5, 4.5);
        let outside = Vec2::new(0.5, 4.5);
        assert!(query.contains_point(inside, &filter));
        assert!(query.contains_point(outside, &filter));
        assert!(!query.contains_point(Vec2::splat(4.5), &filter));
        assert!(
            query
                .find_path(inside, Vec2::new(5.5, 4.5), &filter)
                .unwrap()
                .points()
                .len()
                > 2
        );
        assert!(query.find_path(outside, inside, &filter).is_none());
    }
}

#[test]
fn diagonal_contacts_never_join_walkable_components() {
    let input = NavBake2dInput::from_solid_grid(2, 2, 1.0, Vec2::ZERO, |column, row| column != row)
        .unwrap();
    assert_eq!(input.walkable.len(), 2);
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(total_area(&mesh, 0), 2.0);
    let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    assert!(
        query
            .find_path(
                Vec2::splat(0.5),
                Vec2::splat(1.5),
                &NavQueryFilter::default()
            )
            .is_none()
    );
}

#[test]
fn rotated_rectangles_and_circles_preserve_their_polygonal_outline() {
    let mut input = NavBake2dInput {
        walkable: vec![rectangle(0.0, 0.0, 10.0, 10.0)],
        ..Default::default()
    };
    input
        .add_rect_obstacle(
            Vec2::splat(3.0),
            Vec2::new(1.5, 0.5),
            std::f32::consts::FRAC_PI_4,
        )
        .unwrap()
        .add_circle_obstacle(Vec2::splat(7.0), 1.0, 12)
        .unwrap();
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert!((total_area(&mesh, 0) - 94.0).abs() < 1e-5);
    assert!(area_at(&mesh, Vec2::splat(3.9)).is_none());
    assert!(area_at(&mesh, Vec2::new(3.9, 3.0)).is_some());
    assert!(area_at(&mesh, Vec2::splat(7.0)).is_none());
}

#[test]
fn small_grid_boundaries_match_every_tile_including_pinched_contours() {
    for mask in 0_u32..(1 << 9) {
        let solid = |column, row| mask & (1_u32 << (row * 3 + column)) != 0;
        let input = NavBake2dInput::from_solid_grid(3, 3, 1.0, Vec2::ZERO, solid).unwrap();
        let result = bake_nav_mesh_2d(input, NavBake2dSettings::default());
        if mask == 511 {
            assert!(matches!(result, Err(NavBake2dError::Empty)));
            continue;
        }
        let mesh = result.unwrap_or_else(|error| panic!("grid {mask:09b}: {error}"));
        assert_eq!(total_area(&mesh, 0), f64::from(9 - mask.count_ones()));
        for row in 0..3 {
            for column in 0..3 {
                let center = Vec2::new(column as f32, row as f32) + Vec2::splat(0.5);
                assert_eq!(
                    area_at(&mesh, center).is_none(),
                    solid(column, row),
                    "grid {mask:09b}"
                );
            }
        }
    }
}

#[test]
fn retains_an_ultra_thin_walkable_triangle_by_constraint_parity() {
    let ring = polygon([[0.0, 0.0], [1e-20, 0.0], [1.0, 1.0]]);
    let mesh = bake_nav_mesh_2d(
        NavBake2dInput {
            walkable: vec![ring.clone()],
            ..Default::default()
        },
        NavBake2dSettings { agent_radius: 0.0 },
    )
    .unwrap();
    assert_eq!(mesh.vertices().len(), 3);
    assert!(ring.iter().all(|vertex| mesh.vertices().contains(vertex)));
    assert_eq!(mesh.triangles().len(), 1);
    assert_eq!(mesh.triangle_areas(), [NavAreaId(0)]);
}

#[test]
fn keeps_portal_connected_routes_around_a_hole_and_concave_corner() {
    let input = NavBake2dInput {
        walkable: vec![polygon([
            [0.0, 0.0],
            [12.0, 0.0],
            [12.0, 6.0],
            [6.0, 6.0],
            [6.0, 12.0],
            [0.0, 12.0],
            [0.0, 0.0],
        ])],
        holes: vec![rectangle(3.0, 2.0, 5.0, 4.0)],
        ..Default::default()
    };
    let mut reversed = input.clone();
    reversed.walkable[0].reverse();
    reversed.holes[0].reverse();
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(
        mesh,
        bake_nav_mesh_2d(reversed, NavBake2dSettings::default()).unwrap()
    );
    assert_eq!(total_area(&mesh, 0), 104.0);
    assert!(area_at(&mesh, Vec2::new(4.0, 3.0)).is_none());
    assert!(area_at(&mesh, Vec2::new(8.0, 8.0)).is_none());
    assert!(
        (0..mesh.triangles().len() as u32).all(|triangle| mesh.component_id(triangle) == Some(0))
    );
    let query = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let filter = NavQueryFilter::default();
    for [start, goal] in [
        [Vec2::new(1.0, 3.0), Vec2::new(10.0, 3.0)],
        [Vec2::new(5.0, 10.0), Vec2::new(10.0, 5.0)],
    ] {
        assert!(query.raycast(start, goal, &filter).is_some());
        let path = query.find_path(start, goal, &filter).unwrap();
        assert_eq!(path.points().first(), Some(&start));
        assert_eq!(path.points().last(), Some(&goal));
        assert!(path.points().len() > 2);
        for [start, end] in path.points().windows(2).map(|pair| [pair[0], pair[1]]) {
            assert!(
                (0..=16).all(|i| query.contains_point(start.lerp(end, i as f32 / 16.0), &filter))
            );
        }
    }
}

#[test]
fn splits_region_constraints_at_walls_holes_and_overlaps() {
    let mut input = room();
    input.regions = vec![
        NavAreaPolygon2d {
            vertices: rectangle(2.0, -2.0, 8.0, 8.0),
            area: NavAreaId(1),
        },
        NavAreaPolygon2d {
            vertices: rectangle(-1.0, 5.0, 7.0, 12.0),
            area: NavAreaId(2),
        },
    ];
    input.area_costs[2] = 2.5;
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(mesh.area_cost(NavAreaId(2)), Some(2.5));
    assert_eq!(total_area(&mesh, 0), 32.0);
    assert_eq!(total_area(&mesh, 1), 31.0);
    assert_eq!(total_area(&mesh, 2), 33.0);
    assert_eq!(area_at(&mesh, Vec2::new(3.0, 1.0)), Some(NavAreaId(1)));
    assert_eq!(area_at(&mesh, Vec2::new(3.0, 7.0)), Some(NavAreaId(2)));
    assert_eq!(area_at(&mesh, Vec2::new(5.0, 5.5)), None);
}

#[test]
fn shares_collinear_constraints_and_splits_t_junctions() {
    let mut input = room();
    input.regions = vec![
        NavAreaPolygon2d {
            vertices: rectangle(0.0, 0.0, 4.0, 10.0),
            area: NavAreaId(1),
        },
        NavAreaPolygon2d {
            vertices: rectangle(0.0, 3.0, 4.0, 7.0),
            area: NavAreaId(2),
        },
    ];
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(total_area(&mesh, 0), 56.0);
    assert_eq!(total_area(&mesh, 1), 24.0);
    assert_eq!(total_area(&mesh, 2), 16.0);
}

#[test]
fn raises_clearance_at_walls_and_holes() {
    let settings = NavBake2dSettings { agent_radius: 1.0 };
    let mesh = bake_nav_mesh_2d(room(), settings).unwrap();
    assert_eq!(
        mesh.wall_clearance(),
        WallClearanceConvention::ErodedAgentCenter
    );
    assert_eq!(mesh.agent_profile().radius(), 1.);
    assert_eq!(total_area(&mesh, 0), 48.0);
    for point in [[1.0, 1.0], [9.0, 9.0], [3.0, 3.0], [7.0, 7.0]] {
        assert!(mesh.vertices().contains(&Vec2::from_array(point)));
    }
    assert!(area_at(&mesh, Vec2::new(0.75, 5.0)).is_none());
    assert!(area_at(&mesh, Vec2::new(2.75, 5.0)).is_some());
    assert!(area_at(&mesh, Vec2::new(3.25, 5.0)).is_none());

    let mut input = room();
    input.regions.push(NavAreaPolygon2d {
        vertices: polygon([[-1.0, 0.0], [11.0, 7.0], [11.0, 11.0], [-1.0, 11.0]]),
        area: NavAreaId(3),
    });
    let radius = 0.3_f32;
    let mesh = bake_nav_mesh_2d(
        input,
        NavBake2dSettings {
            agent_radius: radius,
        },
    )
    .unwrap();
    let r = f64::from(radius);
    for &point in mesh.vertices() {
        let point = point.as_dvec2();
        assert!(point.cmpge(DVec2::splat(r)).all());
        assert!(point.cmple(DVec2::splat(10.0 - r)).all());
        assert!(
            point.cmple(DVec2::splat(4.0 - r)).any() || point.cmpge(DVec2::splat(6.0 + r)).any()
        );
    }
    let expected_area = (10.0 - 2.0 * r).powi(2) - (2.0 + 2.0 * r).powi(2);
    assert!((total_area(&mesh, 0) + total_area(&mesh, 3) - expected_area).abs() < 0.001);
}

#[test]
fn forwards_off_mesh_links_between_islands() {
    let link = OffMeshLink2d {
        start: Vec2::new(1.0, 1.0),
        end: Vec2::new(5.0, 1.0),
        bidirectional: true,
        cost_multiplier: 1.75,
        max_snap_distance: 0.01,
        area: NavAreaId(3),
        tag: 21,
    };
    let input = NavBake2dInput {
        walkable: vec![rectangle(0.0, 0.0, 2.0, 2.0), rectangle(4.0, 0.0, 6.0, 2.0)],
        off_mesh_links: vec![link],
        ..Default::default()
    };
    let mesh = bake_nav_mesh_2d(input, NavBake2dSettings::default()).unwrap();
    assert_eq!(mesh.off_mesh_links().collect::<Vec<_>>(), [link]);
    assert_eq!(
        (0..mesh.triangles().len() as u32)
            .filter_map(|triangle| mesh.component_id(triangle))
            .collect::<BTreeSet<_>>()
            .len(),
        2
    );
}

#[test]
fn rejects_malformed_contours_and_collapsed_clearance() {
    let bake = |walkable| {
        bake_nav_mesh_2d(
            NavBake2dInput {
                walkable: vec![walkable],
                ..Default::default()
            },
            NavBake2dSettings::default(),
        )
    };
    assert!(matches!(
        bake(polygon([[0.0, 0.0], [4.0, 4.0], [4.0, 0.0], [0.0, 4.0]])),
        Err(NavBake2dError::SelfIntersectingContour(
            NavBake2dContour::Walkable(0)
        ))
    ));
    assert!(matches!(
        bake(polygon([[0.0, 0.0], [1.0, 1.0], [2.0, 2.0]])),
        Err(NavBake2dError::DegenerateContour(
            NavBake2dContour::Walkable(0)
        ))
    ));
    assert!(matches!(
        bake(polygon([[0.0, 0.0], [f32::NAN, 0.0], [0.0, 1.0]])),
        Err(NavBake2dError::InvalidVertex {
            contour: NavBake2dContour::Walkable(0),
            vertex: 1,
        })
    ));

    let mut input = room();
    input.holes[0] = rectangle(10.0, 4.0, 12.0, 6.0);
    assert!(matches!(
        bake_nav_mesh_2d(input, NavBake2dSettings::default()),
        Err(NavBake2dError::OverlappingBoundaries { .. })
    ));
    let mut input = room();
    input.holes[0] = rectangle(11.0, 4.0, 12.0, 6.0);
    assert!(matches!(
        bake_nav_mesh_2d(input, NavBake2dSettings::default()),
        Err(NavBake2dError::InvalidHole(0))
    ));
    assert!(matches!(
        bake_nav_mesh_2d(room(), NavBake2dSettings { agent_radius: 2.0 }),
        Err(NavBake2dError::Clearance)
    ));
}

#[test]
fn authored_obstacles_bake_scaled_hulls_capsules_and_open_edges() {
    use nara_scene::{components::ColliderShapeSource as Shape, spatial::Transform};
    let mut input = NavBake2dInput::default();
    let pose = Transform::from_xy(2.0, 3.0).with_scale(nara_core::Vec3::new(-2.0, 1.0, 1.0));
    let hull = Shape::ConvexPolygon {
        vertices: vec![Vec2::X, Vec2::ZERO, Vec2::splat(0.2), Vec2::Y],
    };
    input.add_authored_obstacle(&hull, &pose, 0.0).unwrap();
    assert_eq!(input.holes[0].len(), 3);
    assert!(input.holes[0].contains(&Vec2::new(0.0, 3.0)));
    input
        .add_authored_obstacle(&Shape::default(), &pose, 0.0)
        .unwrap();
    assert_eq!(input.holes[1].len(), 34);
    let path = Shape::Polyline {
        vertices: vec![Vec2::ZERO, Vec2::X, Vec2::ONE],
    };
    input.add_authored_obstacle(&path, &pose, 0.1).unwrap();
    assert_eq!(input.holes.len(), 4);
}

#[test]
fn malformed_authored_poses_are_atomic_for_every_shape() {
    use nara_core::{Quat, Vec3};
    use nara_scene::{components::ColliderShapeSource as Shape, spatial::Transform};
    let mut input = room();
    let before = input.holes.clone();
    for shape in [
        Shape::Rect {
            half_extents: Vec2::ONE,
        },
        Shape::Circle { radius: 1. },
        Shape::default(),
        Shape::Segment {
            a: Vec2::ZERO,
            b: Vec2::X,
        },
        Shape::Polyline {
            vertices: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
        },
        Shape::ConvexPolygon {
            vertices: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
        },
    ] {
        for pose in [
            Transform {
                rotation: Quat::NAN,
                ..Transform::IDENTITY
            },
            Transform::from_translation(Vec3::new(0., 0., f32::INFINITY)),
            Transform::IDENTITY.with_scale(Vec3::new(0., 1., 1.)),
            Transform::IDENTITY.with_scale(Vec3::new(1., -0., 1.)),
            Transform::IDENTITY.with_scale(Vec3::new(1., 1., f32::NAN)),
        ] {
            assert!(matches!(
                input.add_authored_obstacle(&shape, &pose, 0.1),
                Err(NavBake2dError::InvalidObstacle)
            ));
            assert_eq!(input.holes, before);
        }
    }
}
#[test]
fn union_rejects_outside_courtyards_at_the_original_hole_index() {
    let mut input = room();
    input.holes.extend([
        rectangle(5., 4., 7., 6.),
        rectangle(12., 1., 18., 2.),
        rectangle(12., 6., 18., 7.),
        rectangle(12., 2., 13., 6.),
        rectangle(17., 2., 18., 6.),
    ]);
    assert!(matches!(
        bake_nav_mesh_2d(input, Default::default()),
        Err(NavBake2dError::InvalidHole(2))
    ));
}
#[test]
fn crossing_a_walkable_edge_reports_the_authored_rectangle_before_union() {
    let mut input = room();
    input
        .holes
        .extend([rectangle(5., 4., 7., 6.), rectangle(6., 4., 8., 11.)]);
    assert!(matches!(
        bake_nav_mesh_2d(input, Default::default()),
        Err(NavBake2dError::OverlappingBoundaries {
            first: NavBake2dContour::Walkable(0),
            second: NavBake2dContour::Hole(2)
        })
    ));
}
#[test]
fn rectangles_inside_polygon_holes_keep_their_input_indices() {
    use NavBake2dContour::Hole;
    let mut input = room();
    input.holes = vec![
        rectangle(1., 1., 2., 2.),
        rectangle(2., 1., 3., 2.),
        polygon([[3., 3.], [9., 3.], [6., 9.]]),
        rectangle(5., 4., 6., 5.),
        rectangle(6., 4., 7., 5.),
    ];
    assert!(matches!(
        bake_nav_mesh_2d(input, Default::default()),
        Err(NavBake2dError::OverlappingBoundaries {
            first: Hole(3),
            second: Hole(2)
        })
    ));
}
#[test]
fn grid_and_contour_reject_the_same_area_cost_before_baking() {
    for mut input in [
        room(),
        NavBake2dInput::from_solid_grid(3, 3, 1., Vec2::ZERO, |_, _| false).unwrap(),
    ] {
        for cost in [0., -1., f32::NAN, f32::INFINITY] {
            input.area_costs[7] = cost;
            assert!(matches!(
                bake_nav_mesh_2d(input.clone(), Default::default()),
                Err(NavBake2dError::Asset(NavMeshError::InvalidAreaCost(
                    NavAreaId(7)
                )))
            ));
        }
    }
}

#[test]
fn backend_budget_and_empty_surface_have_typed_errors() {
    assert!(matches!(
        bake_2d_error(hodox_bake::BakeError::BudgetExceeded),
        NavBake2dError::TooLarge
    ));
    assert!(matches!(
        bake_2d_error(hodox_bake::BakeError::EmptySurface),
        NavBake2dError::Empty
    ));
}

#[test]
fn unions_on_nested_walkable_islands_remain_independent() {
    let input = NavBake2dInput {
        walkable: vec![rectangle(0., 0., 12., 12.), rectangle(3., 3., 9., 9.)],
        holes: vec![
            rectangle(1., 1., 11., 11.),
            rectangle(4., 4., 6., 6.),
            rectangle(5., 4., 7., 6.),
        ],
        ..Default::default()
    };
    let mesh = bake_nav_mesh_2d(input.clone(), Default::default()).unwrap();
    assert_eq!(total_area(&mesh, 0), 144. - 100. + 36. - 6.);
    let mut crossing = input;
    crossing.holes[2] = rectangle(5., 4., 10., 6.);
    assert!(matches!(
        bake_nav_mesh_2d(crossing, Default::default()),
        Err(NavBake2dError::OverlappingBoundaries {
            first: NavBake2dContour::Walkable(1),
            second: NavBake2dContour::Hole(2)
        })
    ));
}

#[test]
fn isolated_contact_uses_the_concave_corner_of_the_union() {
    for reverse in [false, true] {
        let mut input = room();
        input.holes = vec![rectangle(1., 1., 5., 3.), rectangle(1., 1., 3., 5.)];
        if reverse {
            input.holes.reverse();
        }
        input.holes.push(polygon([[3., 3.], [4., 3.5], [3.5, 4.]]));
        let mesh = bake_nav_mesh_2d(input.clone(), Default::default()).unwrap();
        assert!((total_area(&mesh, 0) - 87.625).abs() < 1e-6);
        input.holes[2][0] = Vec2::splat(2.9);
        assert!(matches!(
            bake_nav_mesh_2d(input, Default::default()),
            Err(NavBake2dError::OverlappingBoundaries { .. })
        ));
    }
}

#[test]
fn union_edge_contact_reports_the_original_polygon_index() {
    use NavBake2dContour::Hole;
    let mut input = room();
    input.holes = vec![
        rectangle(1., 1., 3., 3.),
        rectangle(3., 1., 5., 3.),
        polygon([[3., 3.], [4., 4.], [2., 4.]]),
    ];
    assert!(matches!(
        bake_nav_mesh_2d(input, Default::default()),
        Err(NavBake2dError::OverlappingBoundaries {
            first: Hole(2),
            second: Hole(0 | 1)
        })
    ));
}

#[test]
fn planar_obstacles_keep_the_scaled_physics_footprint_under_tilt() {
    use nara_core::{Quat, Vec3};
    use nara_scene::{components::ColliderShapeSource as Shape, spatial::Transform};
    for tilt in [
        Quat::from_rotation_x(1.047),
        Quat::from_rotation_y(1.047),
        Quat::IDENTITY,
    ] {
        let pose = Transform {
            rotation: Quat::from_rotation_z(0.4) * tilt,
            scale: Vec3::new(-2., 3., 4.),
            ..Transform::from_xy(2., -3.)
        };
        for shape in [
            Shape::Rect {
                half_extents: Vec2::ONE,
            },
            Shape::ConvexPolygon {
                vertices: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
            },
            Shape::Segment {
                a: Vec2::ZERO,
                b: Vec2::ONE,
            },
            Shape::Polyline {
                vertices: vec![Vec2::ZERO, Vec2::X, Vec2::ONE],
            },
        ] {
            let mut input = NavBake2dInput::default();
            input.add_authored_obstacle(&shape, &pose, 0.1).unwrap();
            let (mut points, closed) = shape.outline(pose.scale.truncate()).unwrap();
            for point in &mut points {
                *point = pose.xy() + Vec2::from_angle(pose.z_angle()).rotate(*point);
            }
            if closed {
                assert_eq!(input.holes, [points]);
            } else {
                assert_eq!(input.holes.len(), points.len() - 1);
                for (pair, bounds) in points.windows(2).zip(&input.holes) {
                    let min = pair[0].min(pair[1]) - Vec2::splat(0.1);
                    let max = pair[0].max(pair[1]) + Vec2::splat(0.1);
                    assert!(bounds[0].abs_diff_eq(min, 1e-6));
                    assert!(bounds[2].abs_diff_eq(max, 1e-6));
                }
            }
        }
    }
}
