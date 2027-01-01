use nara_core::{
    Vec2,
    geom2d::{self, GeomMesh2d},
    spline::{BezierKnot2d, Spline2d},
};
use nara_geometry_gen::{
    Profile2d, SplineTerrainBuildConfig, TerrainCornerStyle2d, TerrainEdgeSpec2d,
    build_spline_terrain,
};

fn polygon(points: &[Vec2], closed: bool) -> Spline2d {
    let knots: Vec<_> = points
        .iter()
        .map(|&position| BezierKnot2d {
            position,
            handle_in: position,
            handle_out: position,
        })
        .collect();
    Spline2d::try_bezier(knots, closed).unwrap()
}
fn edge(min: f32, max: f32, priority: i32) -> TerrainEdgeSpec2d {
    TerrainEdgeSpec2d {
        min_angle_deg: min,
        max_angle_deg: max,
        thickness: 0.4,
        offset: 0.,
        uv_scale: 2.,
        priority,
    }
}
fn rectangle() -> [Vec2; 4] {
    [(0., 0.), (8., 0.), (8., 4.), (0., 4.)].map(Vec2::from)
}
fn check(mesh: &GeomMesh2d) {
    assert!(!mesh.indices.is_empty());
    for t in mesh.indices.as_chunks::<3>().0 {
        let p = t.map(|i| mesh.vertices[i as usize]);
        assert!(p.iter().all(|v| v.uv.is_finite() && v.position.is_finite()));
        assert!(geom2d::signed_area(&p.map(|v| v.position)) > 0.);
    }
}

#[test]
fn classification_in_both_windings_and_priority_ties() {
    let config = SplineTerrainBuildConfig {
        edges: vec![
            edge(-180., 180., 0),
            edge(45., 135., 2),
            edge(-135., -45., 2),
            edge(315., 45., 3),
            edge(45., 135., 2),
        ],
        fill_uv_scale: Vec2::new(2., 0.5),
        feather_width: 0.1,
        ..Default::default()
    };
    let mut points = rectangle();
    for _ in 0..2 {
        let terrain = build_spline_terrain(&polygon(&points, true), &config).unwrap();
        let fill = terrain.fill.unwrap();
        check(&fill);
        assert!(fill.vertices.iter().any(|v| v.uv == Vec2::new(16., 2.)));
        assert_eq!(terrain.collider_outline, points);
        assert_eq!(terrain.occluder_outline.unwrap(), points);
        assert_eq!(terrain.edge_strips.len(), 4);
        for (id, mesh) in &terrain.edge_strips {
            check(mesh);
            let center = (mesh.bounds_min + mesh.bounds_max) * 0.5;
            match id {
                0 => assert_eq!(center.x, 0.),
                1 => assert_eq!(center.y, 4.),
                2 => assert_eq!(center.y, 0.),
                3 => assert_eq!(center.x, 8.),
                _ => panic!("wrong priority"),
            }
            let u = mesh.vertices.iter().map(|v| v.uv.x).fold(0., f32::max);
            assert_eq!(u, if matches!(id, 1 | 2) { 16. } else { 8. });
        }
        points.reverse();
    }
}

#[test]
fn materials_share_cross_sections_and_seam_runs_stay_continuous() {
    let mut points = rectangle().to_vec();
    points.insert(0, Vec2::new(0., 2.));
    let spline = polygon(&points, true);
    for corner_style in [
        TerrainCornerStyle2d::Sharp,
        TerrainCornerStyle2d::Bevel,
        TerrainCornerStyle2d::Smooth,
    ] {
        let config = SplineTerrainBuildConfig {
            edges: vec![
                edge(0., 360., 0),
                TerrainEdgeSpec2d {
                    offset: 0.1,
                    thickness: 0.6,
                    ..edge(45., 135., 1)
                },
            ],
            feather_width: 0.,
            corner_style,
            ..Default::default()
        };
        let built = build_spline_terrain(&spline, &config).unwrap();
        assert_eq!(built.edge_strips.len(), 2);
        let a = &built.edge_strips[0].1.vertices;
        let b = &built.edge_strips[1].1.vertices;
        for i in 0..2 {
            assert_eq!(a[i].position, b[b.len() - 2 + i].position);
            assert_eq!(b[i].position, a[a.len() - 2 + i].position);
        }
        for (_, mesh) in &built.edge_strips {
            check(mesh);
            assert!(mesh.vertices.windows(2).all(|w| w[1].uv.x >= w[0].uv.x));
        }
    }
}

#[test]
fn concave_overhangs_profile_parity_and_physics_ignore_visual_layers() {
    let points = [
        (0., 0.),
        (8., 0.),
        (8., 8.),
        (5., 8.),
        (6., 2.),
        (2., 2.),
        (3., 8.),
        (0., 8.),
    ]
    .map(Vec2::from);
    let spline = polygon(&points, true);
    let baseline = build_spline_terrain(
        &spline,
        &SplineTerrainBuildConfig {
            feather_width: 0.,
            ..Default::default()
        },
    )
    .unwrap();
    let profile = Profile2d::from_points(points, true).unwrap();
    assert_eq!(
        profile.triangles().unwrap(),
        baseline.fill.unwrap().indices.as_chunks::<3>().0
    );
    let mut counts = Vec::new();
    for corner_style in [
        TerrainCornerStyle2d::Sharp,
        TerrainCornerStyle2d::Bevel,
        TerrainCornerStyle2d::Smooth,
    ] {
        let config = SplineTerrainBuildConfig {
            edges: vec![edge(0., 360., 0)],
            corner_style,
            feather_width: 0.2,
            ..Default::default()
        };
        let built = build_spline_terrain(&spline, &config).unwrap();
        let fill = built.fill.as_ref().unwrap();
        assert_eq!(fill.bounds_min, Vec2::ZERO);
        assert_eq!(fill.bounds_max, Vec2::splat(8.));
        assert!(
            fill.vertices
                .iter()
                .any(|v| v.coverage == 0. && v.position.x < 0.)
        );
        assert_eq!(built.collider_outline, baseline.collider_outline);
        assert_eq!(built.occluder_outline, baseline.occluder_outline);
        let strip = &built.edge_strips[0].1;
        check(strip);
        counts.push(strip.vertices.len());
        let bits = |mesh: &GeomMesh2d| {
            mesh.vertices
                .iter()
                .flat_map(|v| {
                    [v.position.x, v.position.y, v.uv.x, v.uv.y, v.coverage].map(f32::to_bits)
                })
                .collect::<Vec<_>>()
        };
        let again = build_spline_terrain(&spline, &config).unwrap();
        assert_eq!(built, again);
        assert_eq!(bits(strip), bits(&again.edge_strips[0].1));
    }
    assert!(counts[0] < counts[1] && counts[1] < counts[2]);
}

#[test]
fn open_frieze_uses_left_normal_offset_and_skips_unmatched_edges() {
    let line = polygon(
        &[Vec2::ZERO, Vec2::X, 2. * Vec2::X, Vec2::new(2., 1.)],
        false,
    );
    let config = SplineTerrainBuildConfig {
        edges: vec![TerrainEdgeSpec2d {
            offset: 1.,
            ..edge(85., 95., 1)
        }],
        ..Default::default()
    };
    let built = build_spline_terrain(&line, &config).unwrap();
    assert!(built.fill.is_none() && built.occluder_outline.is_none());
    assert_eq!(
        built.collider_outline,
        [Vec2::ZERO, 2. * Vec2::X, Vec2::new(2., 1.)]
    );
    assert_eq!(built.edge_strips.len(), 1);
    let strip = &built.edge_strips[0].1;
    assert_eq!(strip.bounds_min, Vec2::new(0., 0.8));
    assert_eq!(strip.bounds_max, Vec2::new(2., 1.2));
    assert!(strip.vertices.iter().any(|v| v.uv.x == 4.));
}

#[test]
fn curved_terrain_occluder_caps_and_invalid_config() {
    let spline = Spline2d::try_catmull_rom(rectangle(), Default::default(), true).unwrap();
    for limit in [3, 16, 64, 99] {
        let config = SplineTerrainBuildConfig {
            curve_tolerance: 0.0001,
            occluder_max_vertices: limit,
            ..Default::default()
        };
        let built = build_spline_terrain(&spline, &config).unwrap();
        let outline = built.occluder_outline.unwrap();
        assert!(outline.len() <= limit.min(64));
        geom2d::validate_simple_polygon(&outline).unwrap();
    }
    for config in [
        SplineTerrainBuildConfig {
            occluder_max_vertices: 2,
            ..Default::default()
        },
        SplineTerrainBuildConfig {
            feather_width: f32::NAN,
            ..Default::default()
        },
        SplineTerrainBuildConfig {
            edges: vec![edge(f32::INFINITY, 30., 0)],
            ..Default::default()
        },
    ] {
        assert!(build_spline_terrain(&spline, &config).is_err());
    }
}

#[test]
fn sharp_joins_preserve_different_material_thickness_and_offset() {
    let config = SplineTerrainBuildConfig {
        edges: vec![
            edge(0., 360., 0),
            TerrainEdgeSpec2d {
                offset: 0.25,
                thickness: 1.,
                ..edge(45., 135., 1)
            },
        ],
        ..Default::default()
    };
    let built = build_spline_terrain(&polygon(&rectangle(), true), &config).unwrap();
    let (_, top) = built.edge_strips.iter().find(|(i, _)| *i == 1).unwrap();
    assert_eq!(top.bounds_min.y, 3.75);
    assert_eq!(top.bounds_max.y, 4.75);
    assert_eq!(top.bounds_max.x, 8.2);
}

#[test]
fn corner_fans_advance_by_the_mean_rail_chord() {
    let path = polygon(&rectangle()[..3], false);
    for corner_style in [TerrainCornerStyle2d::Smooth, TerrainCornerStyle2d::Bevel] {
        let terrain = build_spline_terrain(
            &path,
            &SplineTerrainBuildConfig {
                corner_style,
                feather_width: 0.,
                edges: vec![edge(0., 360., 0)],
                ..Default::default()
            },
        )
        .unwrap();
        let sections = terrain.edge_strips[0].1.vertices.as_chunks::<2>().0;
        assert!(sections.len() >= 5);
        for pair in sections[1..sections.len() - 1].windows(2) {
            let du = pair[1][0].uv.x - pair[0][0].uv.x;
            let chords: f32 = (0..2)
                .map(|i| pair[0][i].position.distance(pair[1][i].position))
                .sum();
            assert!(du > 0. && (du - chords).abs() < 3e-6);
            assert_eq!(pair[1][0].uv.x, pair[1][1].uv.x);
        }
    }
}

#[test]
fn open_coincident_knots_produce_only_finite_classified_segments() {
    for x in [1., 1_f32.next_up()] {
        // The middle segment has nonzero arc length but lies inside the
        // flattening tolerance, so only its two endpoints survive.
        let mut knots =
            [Vec2::ZERO, Vec2::X, Vec2::X * x, Vec2::X * 3.].map(|position| BezierKnot2d {
                position,
                handle_in: position,
                handle_out: position,
            });
        knots[1].handle_out.y = 0.05;
        knots[2].handle_in.y = 0.05;
        let path = Spline2d::try_bezier(knots, false).unwrap();
        let terrain = build_spline_terrain(
            &path,
            &SplineTerrainBuildConfig {
                edges: vec![edge(0., 360., 0), edge(89., 91., 1)],
                feather_width: 0.,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(terrain.fill.is_none());
        assert_eq!(terrain.edge_strips.len(), 1);
        assert_eq!(terrain.edge_strips[0].0, 1);
        check(&terrain.edge_strips[0].1);
    }
}
