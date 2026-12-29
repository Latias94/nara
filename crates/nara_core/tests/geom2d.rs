use Geom2dError::*;
use nara_core::{Vec2, geom2d::*, spline::Spline2d};
use std::f32::consts::TAU;

fn ring(path: &mut Path2d, points: &[Vec2]) {
    path.move_to(points[0]).unwrap();
    for &p in &points[1..] {
        path.line_to(p).unwrap();
    }
    path.close().unwrap();
}
fn rect(x: f32, y: f32, w: f32, h: f32) -> [Vec2; 4] {
    [
        Vec2::new(x, y),
        Vec2::new(x + w, y),
        Vec2::new(x + w, y + h),
        Vec2::new(x, y + h),
    ]
}
fn solid_area(mesh: &GeomMesh2d) -> f64 {
    assert!(!mesh.indices.is_empty());
    assert_eq!(mesh.indices.len() % 3, 0);
    mesh.indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let vs = t.map(|id| mesh.vertices[id as usize]);
            for v in vs {
                assert!(v.position.is_finite() && v.uv.is_finite());
                assert!(matches!(v.coverage, 0. | 1.));
            }
            let area = signed_area(&vs.map(|v| v.position));
            assert!(area > 0., "{vs:?}");
            if vs.iter().all(|v| v.coverage == 1.) {
                area
            } else {
                0.
            }
        })
        .sum()
}
fn bits(mesh: &GeomMesh2d) -> Vec<u32> {
    let mut data = mesh.indices.clone();
    for v in &mesh.vertices {
        data.extend([v.position.x, v.position.y, v.uv.x, v.uv.y, v.coverage].map(f32::to_bits));
    }
    data
}

#[test]
fn adaptive_hull_bounds_inflections_reversals_and_closure() {
    let mut p = Path2d::new();
    p.move_to(Vec2::ZERO).unwrap();
    p.quad_to(Vec2::new(1., 4.), Vec2::new(2., 0.)).unwrap();
    p.cubic_to(Vec2::new(3., 4.), Vec2::new(4., -4.), Vec2::new(5., 0.))
        .unwrap();
    p.move_to(Vec2::ZERO).unwrap();
    p.quad_to(4. * Vec2::X, Vec2::X).unwrap();
    ring(&mut p, &rect(0., 0., 1., 1.));
    let fine = flatten_path(&p, 0.01).unwrap();
    assert_eq!(fine.len(), 3);
    assert!(fine[0].len() > flatten_path(&p, 0.5).unwrap()[0].len());
    assert!(fine[1].iter().any(|v| v.x > 2.));
    assert_eq!(fine[2].len(), 5);
    for i in 0..=1000 {
        let t = i as f32 / 1000.;
        let q = Vec2::new(2. * t, 8. * t * (1. - t));
        let c = Vec2::new(2. + 3. * t, 12. * t * (1. - t) * (1. - 2. * t));
        for sample in [q, c] {
            assert!(fine[0].windows(2).any(|w| {
                let d = w[1] - w[0];
                let projected =
                    w[0] + d * ((sample - w[0]).dot(d) / d.length_squared()).clamp(0., 1.);
                projected.distance(sample) <= 0.01001
            }));
        }
    }
    assert_eq!(flatten_path(&p, 0.), Err(InvalidParameter));
    assert_eq!(flatten_path(&p, f32::NAN), Err(NonFinite));
    assert_eq!(flatten_path(&p, f32::MIN_POSITIVE), Err(Capacity));
    let spline =
        Spline2d::try_catmull_rom([Vec2::ZERO, Vec2::Y, Vec2::ONE], Default::default(), false)
            .unwrap();
    assert_eq!(Path2d::from_spline(&spline, 1e-30), Err(Capacity));
    let path = Path2d::from_spline(&spline, 0.01).unwrap();
    assert_eq!(
        flatten_path(&path, 0.01).unwrap()[0],
        spline.sample_adaptive_polyline(0.01, 16)
    );
}

#[test]
fn simple_rings_preserve_area_winding_and_indices() {
    let star: Vec<_> = (0..18)
        .map(|i| Vec2::from_angle(TAU * i as f32 / 18.) * if i % 2 == 0 { 5. } else { 1. })
        .collect();
    let u = [
        (0., 0.),
        (6., 0.),
        (6., 6.),
        (4., 6.),
        (4., 2.),
        (2., 2.),
        (2., 6.),
        (0., 6.),
    ]
    .map(Vec2::from);
    let l = [
        (0., 0.),
        (1., 0.),
        (3., 0.),
        (3., 1.),
        (1., 1.),
        (1., 3.),
        (0., 3.),
    ]
    .map(Vec2::from);
    for mut points in [star, u.to_vec(), l.to_vec()] {
        for _ in 0..2 {
            let path = Path2d::from_polygon(&points, true).unwrap();
            let mesh = triangulate_fill(&path, &Default::default()).unwrap();
            assert_eq!(mesh.indices.len(), 3 * (points.len() - 2));
            assert_eq!(
                mesh.indices.as_chunks::<3>().0,
                triangulate_polygon(&points).unwrap()
            );
            assert!((solid_area(&mesh) - signed_area(&points).abs()).abs() < 1e-8);
            points.reverse();
        }
    }
}

#[test]
fn holes_nested_islands_adjacent_and_disconnected_components() {
    let mut outer = rect(0., 0., 20., 20.);
    outer.reverse();
    let mut path = Path2d::new();
    for r in [
        rect(3., 3., 3., 3.),
        rect(1., 1., 8., 8.),
        rect(11., 1., 8., 8.),
        outer,
        rect(4., 4., 1., 1.),
        rect(21., 1., 2., 2.),
    ] {
        ring(&mut path, &r);
    }
    let mesh = triangulate_fill(&path, &Default::default()).unwrap();
    assert_eq!(solid_area(&mesh), 400. - 128. + 9. - 1. + 4.);
    assert_eq!(mesh.vertices.len(), 24);
    let mut rows = Path2d::new();
    ring(&mut rows, &outer);
    for i in 0..5 {
        for j in 0..5 {
            ring(
                &mut rows,
                &rect(1. + i as f32 * 3., 1. + j as f32 * 3., 2., 2.),
            );
        }
    }
    let grid = triangulate_fill(&rows, &Default::default()).unwrap();
    assert_eq!(solid_area(&grid), 300.);
}

#[test]
fn hole_fringe_points_into_void_and_bounds_exclude_skirt() {
    let mut path = Path2d::new();
    ring(&mut path, &rect(0., 0., 10., 10.));
    ring(&mut path, &rect(2., 2., 6., 6.));
    let style = FillStyle2d {
        feather_width: 1.,
        ..Default::default()
    };
    let mesh = triangulate_fill(&path, &style).unwrap();
    assert_eq!(solid_area(&mesh), 64.);
    assert_eq!(mesh.bounds_min, Vec2::ZERO);
    assert_eq!(mesh.bounds_max, Vec2::splat(10.));
    assert_eq!(mesh.vertices.len(), 16);
    for (i, v) in mesh.vertices.iter().enumerate() {
        if i < 8 {
            assert_eq!(v.coverage, 1.);
            assert_eq!(v.uv, v.position / 10.);
        } else {
            assert_eq!(v.coverage, 0.);
            let d = (v.position - Vec2::splat(5.)).abs();
            assert_eq!(d, Vec2::splat(if i < 12 { 6. } else { 2. }));
        }
    }
    assert_eq!(bits(&mesh), bits(&triangulate_fill(&path, &style).unwrap()));
}

#[test]
fn rejects_crossings_touches_degeneracy_and_bad_styles() {
    for ring in [
        vec![Vec2::X, Vec2::ZERO, Vec2::ONE, Vec2::Y],
        vec![Vec2::X, Vec2::ZERO, Vec2::X, Vec2::Y],
        vec![Vec2::ZERO, Vec2::X, Vec2::X],
        vec![Vec2::X, Vec2::ZERO, Vec2::NEG_X],
    ] {
        assert!(validate_simple_polygon(&ring).is_err());
    }
    assert_eq!(
        validate_simple_polygon(&[Vec2::ZERO, Vec2::X, Vec2::NAN]),
        Err(NonFinite)
    );
    for x in [0., 3.] {
        let mut p = Path2d::new();
        ring(&mut p, &rect(0., 0., 4., 4.));
        ring(&mut p, &rect(x, 1., 2., 2.));
        assert_eq!(
            triangulate_fill(&p, &Default::default()),
            Err(SelfIntersecting)
        );
    }
    let line = Path2d::from_polygon(&[Vec2::ZERO, Vec2::X], false).unwrap();
    for d in [0., -1., f32::NAN, f32::INFINITY] {
        let s = StrokeStyle2d {
            dash_pattern: vec![1., d],
            ..Default::default()
        };
        assert!(tessellate_stroke(&line, &s, 0.1).is_err());
    }
    let s = StrokeStyle2d {
        dash_pattern: vec![1e-30],
        ..Default::default()
    };
    assert_eq!(tessellate_stroke(&line, &s, 0.1), Err(Capacity));
}

#[test]
fn joins_caps_dashes_and_full_perimeter_aa() {
    let p =
        Path2d::from_polygon(&[Vec2::ZERO, Vec2::new(10., 0.), Vec2::splat(10.)], false).unwrap();
    for join in [
        LineJoin2d::Miter { limit: 4. },
        LineJoin2d::Miter { limit: 1. },
        LineJoin2d::Round,
        LineJoin2d::Bevel,
    ] {
        for cap in [LineCap2d::Butt, LineCap2d::Round, LineCap2d::Square] {
            let style = StrokeStyle2d {
                width: 2.,
                join,
                cap,
                feather_width: 0.5,
                ..Default::default()
            };
            let mesh = tessellate_stroke(&p, &style, 0.01).unwrap();
            let extra = if cap == LineCap2d::Butt { 0. } else { 1. };
            assert_eq!(mesh.bounds_min, Vec2::new(-extra, -1.));
            assert_eq!(mesh.bounds_max, Vec2::new(11., 10. + extra));
            assert!(
                mesh.vertices
                    .iter()
                    .any(|v| v.coverage == 0. && v.position.x < -extra)
            );
            assert!(
                mesh.vertices
                    .iter()
                    .any(|v| v.coverage == 0. && v.position.y > 10. + extra)
            );
            assert!(mesh.vertices.iter().all(|v| (0.0..=1.0).contains(&v.uv.y)));
            assert!(mesh.vertices.iter().any(|v| v.uv.x == 10.));
            let area = solid_area(&mesh);
            assert!((39.49..44.01).contains(&area), "{area}");
            assert_eq!(
                bits(&mesh),
                bits(&tessellate_stroke(&p, &style, 0.01).unwrap())
            );
        }
    }
    let style = StrokeStyle2d {
        width: 2.,
        dash_pattern: vec![3., 2.],
        dash_offset: 1.,
        ..Default::default()
    };
    let mesh = tessellate_stroke(&p, &style, 0.1).unwrap();
    assert_eq!(solid_area(&mesh), 24.);
    assert!(
        mesh.vertices
            .iter()
            .any(|v| v.position.x == 4. && v.uv.x == 2.)
    );
    let closed = Path2d::from_polygon(&rect(0., 0., 10., 10.), true).unwrap();
    let style = StrokeStyle2d {
        width: 2.,
        feather_width: 0.5,
        ..Default::default()
    };
    let mesh = tessellate_stroke(&closed, &style, 0.1).unwrap();
    assert_eq!(solid_area(&mesh), 80.);
    assert!(mesh.vertices.iter().any(|v| v.uv.x == 20.));
    assert!(
        mesh.vertices
            .iter()
            .any(|v| v.position == Vec2::splat(1.5) && v.coverage == 0.)
    );
}

#[test]
fn simplification_preserves_endpoints_simplicity_and_budget() {
    let line = [Vec2::ZERO, Vec2::X, Vec2::new(2., 0.001), 3. * Vec2::X];
    assert_eq!(simplify_rdp(&line, 0.01, 2).unwrap(), [line[0], line[3]]);
    let mut points: Vec<_> = (0..800)
        .map(|i| Vec2::from_angle(TAU * i as f32 / 800.) * if i % 2 == 0 { 4. } else { 3. })
        .collect();
    for cap in [3, 4, 17, 64] {
        let out = simplify_to_max_vertices(&points, true, cap).unwrap();
        assert!(out.len() <= cap);
        validate_simple_polygon(&out).unwrap();
        assert_eq!(out, simplify_to_max_vertices(&points, true, cap).unwrap());
    }
    points.push(points[0]);
    let reduced = simplify_rdp(&points, 2., 64).unwrap();
    assert_eq!(reduced.first(), reduced.last());
    assert!(reduced.len() <= 64);
}

#[test]
fn stable_predicates_across_exponents_and_capacity_rejection() {
    // Subtracting the large vertex from both small ones in f64 loses the turn.
    let points = [Vec2::splat(1e30), Vec2::ONE, Vec2::new(1., 2.)];
    validate_simple_polygon(&points).unwrap();
    assert!(signed_area(&points) < 0.);
    assert_eq!(triangulate_polygon(&points).unwrap(), [[0, 2, 1]]);
    let mut path = Path2d::new();
    for _ in 0..MAX_GEOM2D_SUBPATHS {
        path.move_to(Vec2::ZERO).unwrap();
    }
    assert_eq!(path.move_to(Vec2::ONE), Err(Capacity));
    let mut curve = Path2d::new();
    curve.move_to(Vec2::ZERO).unwrap();
    curve
        .cubic_to(Vec2::splat(f32::MAX), Vec2::splat(-f32::MAX), Vec2::Y)
        .unwrap();
    assert_eq!(flatten_path(&curve, 1e-30), Err(Capacity));
}

#[test]
fn concave_outer_and_holes_in_different_arms() {
    let outer = [
        (0., 0.),
        (10., 0.),
        (10., 10.),
        (6., 10.),
        (6., 4.),
        (4., 4.),
        (4., 10.),
        (0., 10.),
    ]
    .map(Vec2::from);
    let mut path = Path2d::new();
    ring(&mut path, &outer);
    for dx in [0., 6.] {
        let hole = [(1., 5.), (3., 5.), (3., 6.), (2., 6.), (2., 8.), (1., 8.)]
            .map(|(x, y)| Vec2::new(x + dx, y));
        ring(&mut path, &hole);
    }
    ring(&mut path, &rect(1., 1., 8., 2.));
    let mesh = triangulate_fill(&path, &Default::default()).unwrap();
    assert_eq!(solid_area(&mesh), 64.);
}

#[test]
fn odd_dash_repetition_and_closed_seam_join() {
    let path = Path2d::from_polygon(&rect(0., 0., 10., 10.), true).unwrap();
    let style = StrokeStyle2d {
        dash_pattern: vec![6.],
        dash_offset: -11.,
        ..Default::default()
    };
    let mesh = tessellate_stroke(&path, &style, 0.1).unwrap();
    let repeated = StrokeStyle2d {
        dash_pattern: vec![6., 6.],
        dash_offset: 1.,
        ..style
    };
    assert_eq!(mesh, tessellate_stroke(&path, &repeated, 0.1).unwrap());
    assert!(
        mesh.vertices
            .iter()
            .any(|v| v.position == Vec2::splat(-0.5))
    );
    assert_eq!(solid_area(&mesh), 22.);
}
