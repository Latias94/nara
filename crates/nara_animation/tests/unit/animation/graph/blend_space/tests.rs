use super::{BlendSpace2d, PADDING, weights_1d};
use nara_core::Vec2;

fn build_space(points: &[Vec2]) -> Option<BlendSpace2d> {
    BlendSpace2d::new(points.to_vec())
}

fn assert_weights<const N: usize>(actual: [(usize, f64); N], expected: &[(usize, f64)]) {
    for ((index, weight), (expected_index, expected_weight)) in actual.iter().zip(expected) {
        assert_eq!(index, expected_index);
        assert!((weight - expected_weight).abs() <= 4.0 * f64::EPSILON);
    }
    assert!(actual[expected.len()..].iter().all(|&slot| slot == PADDING));
    assert_normalized(actual);
}

fn assert_normalized<const N: usize>(weights: [(usize, f64); N]) {
    assert!(
        weights
            .iter()
            .all(|&(_, weight)| (0.0..=1.0).contains(&weight))
    );
    let total = weights.iter().map(|&(_, weight)| weight).sum::<f64>();
    assert!((total - 1.0).abs() <= 4.0 * f64::EPSILON);
}

#[test]
fn one_dimensional_weights_clamp_and_use_only_adjacent_samples() {
    let samples = [-2.0, 0.0, 4.0, 5.0];
    for (index, sample) in samples.into_iter().enumerate() {
        assert_eq!(weights_1d(&samples, sample), [(index, 1.0), PADDING]);
    }
    assert_eq!(weights_1d(&samples, -3.0), [(0, 1.0), PADDING]);
    assert_eq!(weights_1d(&samples, 8.0), [(3, 1.0), PADDING]);
    assert_eq!(weights_1d(&[1.0], 8.0), [(0, 1.0), PADDING]);
    assert_weights(weights_1d(&samples, 3.0), &[(1, 0.25), (2, 0.75)]);
    assert_weights(
        weights_1d(&[-f32::MAX, f32::MAX], 0.0),
        &[(0, 0.5), (1, 0.5)],
    );
}

#[test]
fn two_dimensional_space_rejects_invalid_vertices() {
    assert!(build_space(&[]).is_none());
    assert!(build_space(&[Vec2::new(1.0, f32::NAN)]).is_none());
    assert!(build_space(&[Vec2::new(f32::INFINITY, 1.0)]).is_none());
    assert!(build_space(&[Vec2::X, Vec2::ZERO, Vec2::X]).is_none());
    assert!(build_space(&[Vec2::ZERO, Vec2::new(-0.0, 0.0)]).is_none());
}

#[test]
fn triangle_interpolates_vertices_edges_and_interior_in_authored_index_order() {
    let points = [Vec2::new(0.0, 3.0), Vec2::ZERO, Vec2::new(3.0, 0.0)];
    let space = build_space(&points).unwrap();
    for (index, point) in points.into_iter().enumerate() {
        assert_eq!(space.weights(point), [(index, 1.0), PADDING, PADDING]);
    }
    assert_weights(space.weights(Vec2::new(1.5, 0.0)), &[(1, 0.5), (2, 0.5)]);
    assert_weights(
        space.weights(Vec2::ONE),
        &[(0, 1.0 / 3.0), (1, 1.0 / 3.0), (2, 1.0 / 3.0)],
    );
    assert_weights(
        space.weights(Vec2::new(1.5, 0.75)),
        &[(0, 0.25), (1, 0.25), (2, 0.5)],
    );
}

#[test]
fn exterior_queries_project_to_the_closest_hull_edge_or_corner() {
    let space = build_space(&[Vec2::ZERO, Vec2::new(4.0, 0.0), Vec2::new(0.0, 4.0)]).unwrap();
    assert_weights(
        space.weights(Vec2::new(4.0, 5.0)),
        &[(1, 0.375), (2, 0.625)],
    );
    assert_weights(
        space.weights(Vec2::new(1.0, -f32::MAX)),
        &[(0, 0.75), (1, 0.25)],
    );
    assert_eq!(
        space.weights(Vec2::new(6.0, 1.0)),
        [(1, 1.0), PADDING, PADDING]
    );
    assert_eq!(
        space.weights(Vec2::new(-2.0, -3.0)),
        [(0, 1.0), PADDING, PADDING]
    );
}

#[test]
fn collinear_hull_vertex_only_projects_from_its_outward_side() {
    let space =
        build_space(&[Vec2::ZERO, Vec2::new(0.5, 0.0), Vec2::X, Vec2::ONE, Vec2::Y]).unwrap();
    assert_weights(space.weights(Vec2::new(0.5, 2.0)), &[(3, 0.5), (4, 0.5)]);
    assert_eq!(
        space.weights(Vec2::new(0.5, -2.0)),
        [(1, 1.0), PADDING, PADDING]
    );
}

#[test]
fn one_two_and_collinear_samples_support_off_axis_queries() {
    let single = build_space(&[Vec2::X]).unwrap();
    assert_eq!(single.weights(Vec2::ZERO), [(0, 1.0), PADDING, PADDING]);

    let pair = build_space(&[Vec2::X, Vec2::NEG_X]).unwrap();
    assert_weights(pair.weights(Vec2::new(0.5, 2.0)), &[(0, 0.75), (1, 0.25)]);
    assert_eq!(
        pair.weights(Vec2::new(-2.0, 1.0)),
        [(1, 1.0), PADDING, PADDING]
    );

    let line = build_space(&[Vec2::splat(3.0), Vec2::splat(-1.0), Vec2::ONE]).unwrap();
    assert_weights(line.weights(Vec2::new(3.0, 1.0)), &[(0, 0.5), (2, 0.5)]);
    assert_weights(
        line.weights(Vec2::new(f32::MAX, -f32::MAX)),
        &[(1, 0.5), (2, 0.5)],
    );
    assert_eq!(
        line.weights(Vec2::new(0.0, 2.0)),
        [(2, 1.0), PADDING, PADDING]
    );
    assert_eq!(
        line.weights(Vec2::new(3.0, 8.0)),
        [(0, 1.0), PADDING, PADDING]
    );
}

#[test]
fn finite_subnormal_and_thin_triangles_keep_their_weights() {
    let tiny = f32::from_bits(1);
    let space = build_space(&[
        Vec2::ZERO,
        Vec2::new(4.0 * tiny, 0.0),
        Vec2::new(0.0, 4.0 * tiny),
    ])
    .unwrap();
    assert_weights(
        space.weights(Vec2::splat(tiny)),
        &[(0, 0.5), (1, 0.25), (2, 0.25)],
    );

    let large = 1.0e30;
    let small = 1.0e-30;
    let space = build_space(&[Vec2::ZERO, Vec2::splat(large), Vec2::new(small, 0.0)]).unwrap();
    let weights = space.weights(Vec2::new(small / 2.0, small / 4.0));
    let thin_weight = f64::from(small) / (4.0 * f64::from(large));
    assert_weights(weights, &[(0, 0.75), (1, thin_weight), (2, 0.25)]);
    assert!((weights[1].1 / thin_weight - 1.0).abs() <= 4.0 * f64::EPSILON);
}

#[test]
fn weights_conserve_one_across_a_repeatable_triangulation() {
    let points = [Vec2::ONE, Vec2::Y, Vec2::ZERO, Vec2::X];
    let space = build_space(&points).unwrap();
    let rebuilt = build_space(&points).unwrap();
    for y in -4..=20 {
        for x in -4..=20 {
            let value = Vec2::new(x as f32 / 16.0, y as f32 / 16.0);
            let weights = space.weights(value);
            assert_normalized(weights);
            rebuilt.weights(Vec2::ONE - value);
            assert_eq!(weights, rebuilt.weights(value));
        }
    }
}

#[cfg(feature = "cook")]
#[test]
fn spade_and_pure_rust_baking_agree_on_hull_triangles_and_weights() {
    use super::{bake, sorted_points};

    let square_with_edge_samples = vec![
        Vec2::ONE,
        Vec2::Y,
        Vec2::ZERO,
        Vec2::X,
        Vec2::new(0.0, 0.5),
        Vec2::new(1.0, 0.5),
    ];
    let irregular = (0..41)
        .map(|i| Vec2::new((i * 17 % 53) as f32 / 53.0, (i * i * 11 % 47) as f32 / 47.0))
        .collect();
    let tiny = f32::from_bits(1);
    let mixed_range = vec![
        Vec2::splat(f32::MAX),
        Vec2::ZERO,
        Vec2::new(tiny, 0.0),
        Vec2::new(0.0, tiny),
    ];
    for points in [square_with_edge_samples, irregular, mixed_range] {
        let spade = build_space(&points).unwrap();
        let topology = bake::triangulate_runtime(&points, &sorted_points(&points).unwrap());
        let runtime = BlendSpace2d::from_tables(points.clone(), topology).unwrap();
        assert_eq!(spade.topology, runtime.topology);
        for value in points.into_iter().chain(
            (-4..=20)
                .flat_map(|y| (-4..=20).map(move |x| Vec2::new(x as f32 / 16.0, y as f32 / 16.0))),
        ) {
            assert_eq!(spade.weights(value), runtime.weights(value));
        }
    }
}

#[test]
fn invalid_queries_and_face_cracks_have_deterministic_fallbacks() {
    let mut space = build_space(&[Vec2::ZERO, Vec2::X, Vec2::Y]).unwrap();
    for bad in [f32::NAN, f32::INFINITY] {
        assert_weights(space.weights(Vec2::splat(bad)), &[(0, 1.)]);
    }
    // Force a missed interior face while keeping a valid convex boundary.
    if let super::Topology::Triangulated { triangles, .. } = &mut space.topology {
        triangles.clear();
    }
    assert_weights(
        space.weights(Vec2::new(0.25, 0.125)),
        &[(0, 0.75), (1, 0.25)],
    );
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(
            super::weights_1d(&[0.0, 1.0, 2.0], bad),
            [(0, 1.0), (0, 0.0)]
        );
    }
}
