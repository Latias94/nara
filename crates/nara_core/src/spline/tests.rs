use std::f32::consts::TAU;

use super::{
    BezierKnot2d, BezierKnot3d, CatmullRomKind, Spline2d, Spline3d, SplineError, SplineFrame3d,
};
use crate::{Vec2, Vec3};

fn near(actual: f32, expected: f32, tolerance: f32) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{actual} differs from {expected} by more than {tolerance}"
    );
}

fn circle(radius: f32) -> Spline2d {
    let arc = TAU / 8.0;
    let handle_length = (4.0 / 3.0) * (arc / 4.0).tan() * radius;
    let knots = std::array::from_fn::<_, 8, _>(|i| {
        let direction = Vec2::from_angle(arc * i as f32);
        let position = direction * radius;
        let handle = direction.perp() * handle_length;
        BezierKnot2d {
            position,
            handle_in: position - handle,
            handle_out: position + handle,
        }
    });
    Spline2d::try_bezier(knots, true).unwrap()
}

fn cubic_2d(points: [Vec2; 4]) -> Spline2d {
    let [a, b, c, d] = points;
    Spline2d::try_bezier(
        [
            BezierKnot2d {
                position: a,
                handle_in: a,
                handle_out: b,
            },
            BezierKnot2d {
                position: d,
                handle_in: c,
                handle_out: d,
            },
        ],
        false,
    )
    .unwrap()
}

fn cubic_3d(points: [Vec3; 4]) -> Spline3d {
    let [a, b, c, d] = points;
    Spline3d::try_bezier(
        [
            BezierKnot3d {
                position: a,
                handle_in: a,
                handle_out: b,
            },
            BezierKnot3d {
                position: d,
                handle_in: c,
                handle_out: d,
            },
        ],
        false,
    )
    .unwrap()
}

#[test]
fn straight_lines_have_exact_geometry_and_parameter_scaling() {
    let points = [
        Vec2::new(2.0, 3.0),
        Vec2::new(5.0, 7.0),
        Vec2::new(8.0, 11.0),
    ];
    for kind in [
        CatmullRomKind::Centripetal,
        CatmullRomKind::Uniform,
        CatmullRomKind::Chordal,
    ] {
        let line = Spline2d::try_catmull_rom(points, kind, false).unwrap();
        assert!(!line.is_closed());
        assert_eq!(line.segment_count(), 2);
        assert_eq!(line.total_length(), 10.0);
        assert_eq!(line.sample_position(0.25), Vec2::new(3.5, 5.0));
        assert_eq!(line.sample_velocity(0.25), Vec2::new(6.0, 8.0));
        assert_eq!(line.sample_acceleration(0.25), Vec2::ZERO);
        assert_eq!(line.sample_signed_curvature(0.25), 0.0);
        assert_eq!(line.sample_at_distance(7.5), Vec2::new(6.5, 9.0));
        assert_eq!(line.sample_at_distance(-1.0), points[0]);
        assert_eq!(line.sample_at_distance(f32::INFINITY), points[2]);
        assert_eq!(line.sample_position(f32::NAN), points[0]);
        assert_eq!(line.t_to_distance(0.25), 2.5);
        assert_eq!(line.distance_to_t(2.5), 0.25);
        assert_eq!(line.sample_uniform_points(0), []);
        assert_eq!(line.sample_uniform_points(1), [points[0]]);
        assert_eq!(line.sample_uniform_points(3), points);
        assert_eq!(line.sample_adaptive_polyline(1.0e-6, 8), points);
        assert_eq!(line.bounds(), (points[0], points[2]));
        let frame = line.sample_at_distance_frame(2.5);
        assert_eq!((frame.distance, frame.t), (2.5, 0.25));
        assert_eq!(frame.tangent, Vec2::new(0.6, 0.8));
        assert_eq!(frame.normal, Vec2::new(-0.8, 0.6));
    }

    let line = Spline3d::try_catmull_rom(
        [Vec3::ZERO, Vec3::Z * 7.0],
        CatmullRomKind::default(),
        false,
    )
    .unwrap()
    .try_with_up_hint(Vec3::Z)
    .unwrap();
    assert_eq!(line.total_length(), 7.0);
    assert_eq!(line.sample_position(0.5), Vec3::Z * 3.5);
    assert_eq!(line.sample_velocity(0.5), Vec3::Z * 7.0);
    assert_frame(line.sample_frame(0.5));
    assert_eq!(line.sample_frame(0.5).normal, line.sample_frame(0.0).normal);
}

#[test]
fn catmull_rom_kinds_match_the_nonuniform_reference_curve() {
    let points = [
        Vec2::new(-2.0, 0.0),
        Vec2::ZERO,
        Vec2::new(1.0, 3.0),
        Vec2::new(6.0, 4.0),
    ];
    for (kind, alpha) in [
        (CatmullRomKind::Uniform, 0.0),
        (CatmullRomKind::Centripetal, 0.5),
        (CatmullRomKind::Chordal, 1.0),
    ] {
        let spline = Spline2d::try_catmull_rom(points, kind, false).unwrap();
        let knot_times = points
            .windows(2)
            .scan(0.0, |time, pair| {
                *time += pair[0].distance(pair[1]).powf(alpha);
                Some(*time)
            })
            .collect::<Vec<_>>();
        let (t0, t1, t2, t3) = (0.0, knot_times[0], knot_times[1], knot_times[2]);
        let t = t1.midpoint(t2);
        let blend = |p: Vec2, q, start, end| p.lerp(q, (t - start) / (end - start));
        let a = blend(points[0], points[1], t0, t1);
        let b = blend(points[1], points[2], t1, t2);
        let c = blend(points[2], points[3], t2, t3);
        let expected = blend(blend(a, b, t0, t2), blend(b, c, t1, t3), t1, t2);
        near(spline.sample_position(0.5).distance(expected), 0.0, 1.0e-6);
        assert!(
            spline
                .sample_tangent(1.0 / 3.0 - 1.0e-5)
                .dot(spline.sample_tangent(1.0 / 3.0 + 1.0e-5))
                > 0.9999
        );
    }
}

#[test]
fn centripetal_spline_preserves_tangents_at_a_high_contrast_knot() {
    let small = Vec2::new(1.0, 1.0e-18);
    let spline = Spline2d::try_catmull_rom(
        [small, Vec2::X, Vec2::ZERO],
        CatmullRomKind::Centripetal,
        false,
    )
    .unwrap();
    let before = spline.sample_tangent(0.5_f32.next_down());
    let at = spline.sample_tangent(0.5);
    assert!(before.dot(at) > 0.99999, "{before:?} and {at:?}");
    near(at.distance(Vec2::splat(-1.0).normalize()), 0.0, 1.0e-6);

    assert!(matches!(
        Spline2d::try_catmull_rom(
            [Vec2::ZERO, Vec2::X, small],
            CatmullRomKind::Centripetal,
            false,
        ),
        Err(SplineError::OutOfRange)
    ));
}

#[test]
fn arc_length_rejects_a_segment_too_short_to_advance_the_total() {
    for span in [1.0e17, 1.0e8] {
        let knots = [Vec2::new(-span, 0.0), Vec2::ZERO, Vec2::X].map(|position| BezierKnot2d {
            position,
            handle_in: position,
            handle_out: position,
        });
        assert!(matches!(
            Spline2d::try_bezier(knots, false),
            Err(SplineError::OutOfRange)
        ));
    }
}

#[test]
fn distance_frame_keeps_the_incoming_tangent_when_t_rounds_to_the_corner() {
    let corner = Vec2::new(3.0, 0.0);
    let end = corner + 3.0 * Vec2::Y;
    let spline = Spline2d::try_bezier(
        [
            BezierKnot2d {
                position: Vec2::ZERO,
                handle_in: Vec2::ZERO,
                handle_out: Vec2::ZERO,
            },
            BezierKnot2d {
                position: corner,
                handle_in: Vec2::ZERO,
                handle_out: corner + Vec2::Y,
            },
            BezierKnot2d {
                position: end,
                handle_in: end - Vec2::Y,
                handle_out: end,
            },
        ],
        false,
    )
    .unwrap();
    let distance = 3.0_f32.next_down();
    let frame = spline.sample_at_distance_frame(distance);
    assert_eq!(frame.t, 0.5);
    assert_eq!(frame.distance, distance);
    assert_eq!(frame.position, Vec2::new(distance, 0.0));
    assert_eq!(frame.tangent, Vec2::X);
    assert_eq!(frame.normal, Vec2::Y);
    assert_eq!(spline.sample_at_distance_frame(3.0).tangent, Vec2::Y);
}

#[test]
fn circle_approximation_matches_analytic_length_curvature_and_uniform_chords() {
    let radius = 3.0;
    let spline = circle(radius);
    assert!(spline.is_closed());
    assert_eq!(spline.segment_count(), 8);
    let length = spline.total_length();
    near(length, TAU * radius, 9.0e-4);
    assert_eq!(spline.sample_position(0.0), spline.sample_position(1.0));
    assert_eq!(
        spline.sample_at_distance(0.0),
        spline.sample_at_distance(length)
    );
    assert_eq!(spline.distance_to_t(length), 0.0);
    assert_eq!(spline.sample_tangent(0.0), spline.sample_tangent(1.0));
    assert!(
        spline
            .sample_tangent(0.99999)
            .dot(spline.sample_tangent(0.0))
            > 0.99999
    );
    near(
        spline
            .sample_at_distance(-length / 4.0)
            .distance(spline.sample_at_distance(length * 0.75)),
        0.0,
        1.0e-5,
    );

    let mut previous = -1.0;
    for i in 0..512 {
        let t = i as f32 / 512.0;
        let distance = spline.t_to_distance(t);
        assert!(distance > previous);
        previous = distance;
        near(spline.distance_to_t(distance), t, 1.0e-6);
        let position = spline.sample_position(t);
        let tangent = spline.sample_tangent(t);
        near(position.length(), radius, 2.0e-5);
        near(position.dot(tangent), 0.0, 1.0e-3);
        near(spline.sample_signed_curvature(t), radius.recip(), 8.0e-4);
    }

    let points = spline.sample_uniform_points(64);
    let chord = 2.0 * radius * (TAU / 128.0).sin();
    for i in 0..points.len() {
        near(
            points[i].distance(points[(i + 1) % points.len()]),
            chord,
            4.0e-6,
        );
        near(
            points[i].distance(spline.sample_at_distance(length * (i as f32 / 64.0))),
            0.0,
            1.0e-6,
        );
    }
    let polyline = spline.sample_adaptive_polyline(0.02, 8);
    assert_eq!(polyline.first(), polyline.last());
}

#[test]
fn analytical_bezier_derivatives_and_stationary_tangents_are_finite() {
    let spline = cubic_2d([Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::new(2.0, 1.0)]);
    assert_eq!(spline.sample_velocity(0.5), Vec2::splat(1.5));
    assert_eq!(spline.sample_acceleration(0.0), Vec2::new(-6.0, 6.0));
    assert_eq!(spline.sample_acceleration(0.5), Vec2::ZERO);
    near(spline.sample_signed_curvature(0.0), 2.0 / 3.0, 1.0e-6);

    let cusp = cubic_2d([Vec2::ZERO, Vec2::X * 4.0, Vec2::X * 4.0, Vec2::ZERO]);
    assert_eq!(cusp.sample_velocity(0.5), Vec2::ZERO);
    assert_eq!(cusp.sample_tangent(0.5), Vec2::NEG_X);
    assert_eq!(cusp.sample_signed_curvature(0.5), 0.0);
    assert_eq!(cusp.total_length(), 6.0);
    assert_eq!(cusp.distance_to_t(3.0), 0.5);
    assert_eq!(cusp.sample_at_distance(3.0), Vec2::X * 3.0);

    let a = 0.37_f32;
    let before = a * a;
    let after = (1.0 - a).powi(2);
    let off_grid = cubic_2d([
        Vec2::X * before,
        Vec2::X * (before - 2.0 * a / 3.0),
        Vec2::X * (after - 2.0 * (1.0 - a) / 3.0),
        Vec2::X * after,
    ]);
    near(off_grid.total_length(), before + after, 1.0e-7);
    near(off_grid.sample_at_distance(before).length(), 0.0, 1.0e-7);

    let tiny = cubic_2d([
        Vec2::ZERO,
        Vec2::ZERO,
        Vec2::ZERO,
        Vec2::X * f32::MIN_POSITIVE,
    ]);
    assert_eq!(tiny.sample_tangent(0.0), Vec2::X);
    assert_eq!(tiny.sample_signed_curvature(f32::from_bits(1)), 0.0);
}

fn assert_frame(frame: SplineFrame3d) {
    for direction in [frame.tangent, frame.normal, frame.binormal] {
        near(direction.length(), 1.0, 1.0e-6);
    }
    near(frame.tangent.dot(frame.normal), 0.0, 1.0e-6);
    near(
        frame.tangent.cross(frame.normal).distance(frame.binormal),
        0.0,
        1.0e-6,
    );
    near(
        (frame.rotation * Vec3::X).distance(frame.tangent),
        0.0,
        1.0e-6,
    );
    near(
        (frame.rotation * Vec3::Y).distance(frame.normal),
        0.0,
        1.0e-6,
    );
    near(
        (frame.rotation * Vec3::Z).distance(frame.binormal),
        0.0,
        1.0e-6,
    );
}

#[test]
fn parallel_transport_stays_smooth_across_an_inflection_and_up_hint_seeds_the_normal() {
    let spline = cubic_3d([
        Vec3::new(-2.0, -1.0, 0.0),
        Vec3::new(-1.0, 2.0, 0.0),
        Vec3::new(1.0, -2.0, 0.0),
        Vec3::new(2.0, 1.0, 0.0),
    ]);
    assert_eq!(spline.sample_acceleration(0.5), Vec3::ZERO);
    let seeded = spline.clone().try_with_up_hint(Vec3::Z).unwrap();
    assert_eq!(seeded.sample_frame(0.0).normal, Vec3::Z);
    let mut previous = spline.sample_frame(0.0);
    for i in 1..=1000 {
        let t = i as f32 / 1000.0;
        let frame = spline.sample_frame(t);
        assert_frame(frame);
        assert!(previous.normal.dot(frame.normal) > 0.95);
        assert!(seeded.sample_frame(t).normal.dot(Vec3::Z) > 0.99999);
        previous = frame;
    }
}

#[test]
fn parallel_transport_stays_continuous_across_a_nearly_returning_chord() {
    let eps = 1.0e-14;
    let spline = cubic_3d([
        Vec3::ZERO,
        Vec3::new(-1.0 / 16.0, 0.0, eps),
        Vec3::new(7.0 / 8.0, -1.0, 2.0 * eps),
        Vec3::new(45.0 / 16.0, 45.0, 3.0 * eps),
    ])
    .try_with_up_hint(Vec3::Z)
    .unwrap();
    let t = 1.0_f32 / 16.0;
    let before = spline.sample_frame(t.next_down());
    let at = spline.sample_frame(t);
    assert_frame(before);
    assert_frame(at);
    assert!(before.tangent.dot(at.tangent) > 0.99999);
    assert!(before.normal.dot(at.normal) > 0.95, "{before:?} and {at:?}");
}

#[test]
fn closed_nonplanar_frames_distribute_twist_and_match_at_the_seam() {
    let points = std::array::from_fn::<_, 19, _>(|i| {
        let t = TAU * i as f32 / 19.0;
        Vec3::new(
            t.cos(),
            t.sin() * 1.5,
            0.4 * t.sin() + 0.5 * (2.0 * t).sin() + 0.3 * (3.0 * t).cos(),
        )
    });
    let spline = Spline3d::try_catmull_rom(points, CatmullRomKind::Chordal, true).unwrap();
    let start = spline.sample_frame(0.0);
    assert_eq!(start, spline.sample_frame(1.0));
    assert_eq!(spline.sample_at_distance(spline.total_length()), points[0]);
    let mut previous = start;
    for i in 1..=1200 {
        let frame = spline.sample_frame(i as f32 / 1200.0);
        assert_frame(frame);
        assert!(previous.normal.dot(frame.normal) > 0.95, "frame {i}");
        assert!(spline.bounds().contains(frame.position));
        previous = frame;
    }
    let end = spline.sample_frame(1.0_f32.next_down());
    assert!(end.normal.dot(start.normal) > 0.99999);
    assert!(end.tangent.dot(start.tangent) > 0.99999);
    near(end.position.distance(start.position), 0.0, 2.0e-6);
}

#[test]
fn bezier_loop_distributes_its_residual_transport_twist_by_arc_length() {
    let step = TAU / 19.0;
    let knots = std::array::from_fn::<_, 19, _>(|i| {
        let t = step * i as f32;
        let position = Vec3::new(
            t.cos(),
            1.5 * t.sin(),
            0.4 * t.sin() + 0.5 * (2.0 * t).sin() + 0.3 * (3.0 * t).cos(),
        );
        let derivative = Vec3::new(
            -t.sin(),
            1.5 * t.cos(),
            0.4 * t.cos() + (2.0 * t).cos() - 0.9 * (3.0 * t).sin(),
        );
        let handle = derivative * (step / 3.0);
        BezierKnot3d {
            position,
            handle_in: position - handle,
            handle_out: position + handle,
        }
    });
    let closed = Spline3d::try_bezier(knots, true).unwrap();
    let unwrapped_knots: Vec<_> = knots.into_iter().chain([knots[0]]).collect();
    let open = Spline3d::try_bezier(unwrapped_knots, false).unwrap();
    let signed_angle =
        |from: Vec3, to: Vec3, axis: Vec3| axis.dot(from.cross(to)).atan2(from.dot(to));
    let end = open.sample_frame(1.0);
    let twist = signed_angle(end.normal, open.sample_frame(0.0).normal, end.tangent);
    assert!(twist.abs() > 0.01);
    for t in [0.13, 0.41, 0.72, 0.99] {
        let (free, corrected) = (open.sample_frame(t), closed.sample_frame(t));
        let expected = twist * open.t_to_distance(t) / open.total_length();
        near(
            signed_angle(free.normal, corrected.normal, free.tangent),
            expected,
            2.0e-6,
        );
    }
    assert_eq!(closed.sample_frame(0.0), closed.sample_frame(1.0));
}

#[test]
fn closest_points_match_or_improve_a_dense_scan_and_report_arc_length() {
    let points = [
        Vec2::new(-2.0, 0.0),
        Vec2::new(8.0, 12.0),
        Vec2::new(-8.0, 9.0),
        Vec2::new(2.0, 1.0),
    ];
    let curve = cubic_2d(points);
    let curve3d = cubic_3d(points.map(|point| point.extend(point.x * 0.3)));
    let min = curve.bounds().0;
    let max = curve.bounds().1;
    for query in [
        Vec2::new(0.0, 4.2),
        Vec2::new(5.0, 9.0),
        Vec2::new(-1.0, -2.0),
        curve.sample_position(0.371_731),
    ] {
        let nearest = curve.closest_point(query);
        let query3d = query.extend(2.5);
        let nearest3d = curve3d.closest_point(query3d);
        let (mut brute, mut brute3d) = (f32::INFINITY, f32::INFINITY);
        for i in 0..=16_384 {
            let t = i as f32 / 16_384.0;
            let point = curve.sample_position(t);
            assert!(min.cmple(point).all() && max.cmpge(point).all());
            brute = brute.min(query.distance_squared(point));
            brute3d = brute3d.min(query3d.distance_squared(curve3d.sample_position(t)));
        }
        assert!(nearest.distance_squared <= brute + 3.0e-6);
        assert!(nearest3d.distance_squared <= brute3d + 3.0e-6);
        assert_eq!(nearest.position, curve.sample_position(nearest.t));
        assert_eq!(nearest3d.position, curve3d.sample_position(nearest3d.t));
        near(
            curve
                .sample_at_distance(nearest.distance)
                .distance(nearest.position),
            0.0,
            2.0e-6,
        );
        near(
            curve3d
                .sample_at_distance(nearest3d.distance)
                .distance(nearest3d.position),
            0.0,
            2.0e-6,
        );
    }
}

#[test]
fn closest_points_resolve_small_offsets_from_distant_queries() {
    let planar =
        Spline2d::try_catmull_rom([Vec2::ZERO, Vec2::X], CatmullRomKind::default(), false).unwrap();
    let spatial =
        Spline3d::try_catmull_rom([Vec3::ZERO, Vec3::X], CatmullRomKind::default(), false).unwrap();
    for x in [1.0, 0.37] {
        let query = Vec2::new(x, 1.0e8);
        let nearest = planar.closest_point(query);
        let nearest3d = spatial.closest_point(query.extend(0.0));
        near(nearest.t, x, 1.0e-7);
        near(nearest3d.t, x, 1.0e-7);
        assert_eq!(nearest.distance_squared, 1.0e16);
        assert_eq!(nearest3d.distance_squared, 1.0e16);
    }
}

#[test]
fn adaptive_polyline_respects_chord_error_even_when_the_midpoint_is_on_the_chord() {
    let spline = cubic_2d([
        Vec2::ZERO,
        Vec2::new(1.0, 8.0),
        Vec2::new(2.0, -8.0),
        Vec2::new(3.0, 0.0),
    ]);
    let tolerance = 0.01;
    let polyline = spline.sample_adaptive_polyline(tolerance, 12);
    assert_eq!(polyline.first().copied(), Some(spline.sample_position(0.0)));
    assert_eq!(polyline.last().copied(), Some(spline.sample_position(1.0)));
    assert!(polyline.len() > 2);
    assert_eq!(spline.sample_adaptive_polyline(tolerance, 0).len(), 2);
    for i in 0..=1024 {
        let point = spline.sample_position(i as f32 / 1024.0);
        let nearest = polyline
            .windows(2)
            .map(|edge| {
                let chord = edge[1] - edge[0];
                let fraction =
                    ((point - edge[0]).dot(chord) / chord.length_squared()).clamp(0.0, 1.0);
                point.distance(edge[0] + chord * fraction)
            })
            .fold(f32::INFINITY, f32::min);
        assert!(nearest <= tolerance);
    }
}

#[test]
fn validates_points_handles_degenerate_segments_and_extreme_values() {
    assert!(matches!(
        Spline2d::try_catmull_rom([], CatmullRomKind::default(), false),
        Err(SplineError::InsufficientPoints { .. })
    ));
    assert!(matches!(
        Spline2d::try_catmull_rom(
            [Vec2::X, Vec2::Y, Vec2::X, Vec2::Y],
            CatmullRomKind::Uniform,
            true
        ),
        Err(SplineError::InsufficientDistinctPoints)
    ));
    for kind in [CatmullRomKind::Centripetal, CatmullRomKind::Chordal] {
        assert!(matches!(
            Spline2d::try_catmull_rom([Vec2::ZERO, Vec2::X, Vec2::X], kind, false),
            Err(SplineError::DuplicateConsecutivePoints {
                first: 1,
                second: 2
            })
        ));
        assert!(matches!(
            Spline2d::try_catmull_rom([Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO], kind, true),
            Err(SplineError::DuplicateConsecutivePoints {
                first: 3,
                second: 0
            })
        ));
    }
    assert!(matches!(
        Spline3d::try_catmull_rom(
            [Vec3::X, Vec3::splat(f32::INFINITY)],
            CatmullRomKind::default(),
            false
        ),
        Err(SplineError::NonFinitePoint { index: 1 })
    ));
    assert!(matches!(
        Spline2d::try_catmull_rom(
            [Vec2::splat(-f32::MAX), Vec2::splat(f32::MAX)],
            CatmullRomKind::default(),
            false
        ),
        Err(SplineError::OutOfRange)
    ));

    let knot = BezierKnot3d {
        position: Vec3::X,
        handle_in: Vec3::X,
        handle_out: Vec3::X,
    };
    assert!(matches!(
        Spline3d::try_bezier([knot], false),
        Err(SplineError::InsufficientPoints { .. })
    ));
    assert!(matches!(
        Spline3d::try_bezier([knot, knot], false),
        Err(SplineError::ZeroLengthSegment { segment: 0 })
    ));
    let bad = BezierKnot3d {
        handle_out: Vec3::NAN,
        ..knot
    };
    assert!(matches!(
        Spline3d::try_bezier([knot, bad], false),
        Err(SplineError::NonFinitePoint { index: 1 })
    ));
    let spline =
        Spline3d::try_catmull_rom([Vec3::ZERO, Vec3::X], CatmullRomKind::default(), false).unwrap();
    assert!(matches!(
        spline.try_with_up_hint(Vec3::NAN),
        Err(SplineError::NonFiniteUpHint)
    ));
}

#[test]
fn spline_error_display_and_error_trait_messages() {
    let cases = [
        (
            SplineError::InsufficientPoints {
                minimum: 2,
                actual: 1,
            },
            "spline needs at least 2 control points or knots, got 1",
        ),
        (
            SplineError::InsufficientDistinctPoints,
            "closed Catmull–Rom splines need at least three distinct control points",
        ),
        (
            SplineError::NonFinitePoint { index: 3 },
            "control point or handle at index 3 is nonfinite",
        ),
        (
            SplineError::NonFiniteUpHint,
            "the initial frame's up hint is nonfinite",
        ),
        (
            SplineError::DuplicateConsecutivePoints {
                first: 1,
                second: 2,
            },
            "Catmull–Rom control points 1 and 2 coincide",
        ),
        (
            SplineError::ZeroLengthSegment { segment: 0 },
            "spline segment 0 has zero arc length",
        ),
        (
            SplineError::OutOfRange,
            "the spline's geometry, derivatives, or arc length cannot be represented at f32 precision",
        ),
    ];
    for (error, expected) in cases {
        let dyn_error: &dyn std::error::Error = &error;
        assert_eq!(dyn_error.to_string(), expected);
        assert!(dyn_error.source().is_none());
    }
}

#[cfg(feature = "serde")]
#[test]
fn serde_round_trips_definitions_and_validates_during_deserialization() {
    use super::{SplineDef2d, SplineDef3d};

    let circle = circle(2.0);
    let encoded = ron::to_string(&circle).unwrap();
    let decoded: Spline2d = ron::from_str(&encoded).unwrap();
    assert_eq!(decoded.definition(), circle.definition());
    assert_eq!(decoded.total_length(), circle.total_length());
    assert_eq!(
        decoded.sample_at_distance_frame(2.0),
        circle.sample_at_distance_frame(2.0)
    );

    let line = Spline3d::try_catmull_rom([Vec3::ZERO, Vec3::X], CatmullRomKind::default(), false)
        .unwrap()
        .try_with_up_hint(Vec3::Z)
        .unwrap();
    let encoded = serde_json::to_string(&line).unwrap();
    let decoded: Spline3d = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.definition(), line.definition());
    assert_eq!(decoded.sample_frame(0.25), line.sample_frame(0.25));

    let default_kind: Spline2d = ron::from_str("CatmullRom(points:[(0.0,0.0),(1.0,0.0)])").unwrap();
    assert!(matches!(
        default_kind.definition(),
        SplineDef2d::CatmullRom {
            kind: CatmullRomKind::Centripetal,
            closed: false,
            ..
        }
    ));
    assert!(ron::from_str::<Spline2d>("CatmullRom(points:[])").is_err());
    let malformed = SplineDef3d::CatmullRom {
        points: vec![Vec3::X, Vec3::NAN],
        kind: CatmullRomKind::default(),
        closed: false,
        up_hint: None,
    };
    let encoded = ron::to_string(&malformed).unwrap();
    assert!(
        ron::from_str::<Spline3d>(&encoded)
            .unwrap_err()
            .to_string()
            .contains("nonfinite")
    );
}
