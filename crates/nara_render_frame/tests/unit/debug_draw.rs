use nara_core::{Mat4, camera::rh::proj::directx};

use super::*;

#[test]
fn grids_are_centered_or_corner_anchored_and_bounded() {
    let mut flat = DebugDraw2d::default();
    flat.grid(Vec2::ONE, 2., 3, 2, Color::WHITE);
    assert_eq!(flat.lines().len(), 7);
    assert_eq!(
        flat.lines()[3].points,
        [Vec2::new(7., 1.), Vec2::new(7., 5.)]
    );
    let mut space = DebugDraw3d::with_max_lines(6);
    space.grid_xz(Vec3::Y, 2., 1, Color::WHITE);
    assert_eq!(space.lines().len(), 6);
    assert_eq!(
        space.lines()[2].points,
        [Vec3::Y - 2. * Vec3::Z, Vec3::Y + 2. * Vec3::Z]
    );
    space.clear();
    space.grid_xz(Vec3::ZERO, 1., u32::MAX, Color::TRANSPARENT);
    space.grid_xz(Vec3::ZERO, f32::NAN, 3, Color::WHITE);
    assert!(space.lines().is_empty());
    flat.clear();
    flat.set_max_lines(1);
    flat.grid(Vec2::ZERO, 1., u32::MAX, u32::MAX, Color::WHITE);
    assert_eq!(flat.lines().len(), 1);
}

#[test]
fn arrows_cross_axes_and_polylines_keep_valid_segments() {
    let mut flat = DebugDraw2d::default();
    flat.cross(Vec2::ZERO, 2., Color::WHITE);
    flat.arrow(Vec2::ZERO, Vec2::X, 2., Color::WHITE);
    flat.polyline([Vec2::X, Vec2::NAN, Vec2::ZERO, Vec2::Y], Color::WHITE);
    assert_eq!(flat.lines().len(), 6);
    assert_eq!(flat.lines()[0].points, [-Vec2::X, Vec2::X]);
    assert_eq!(flat.lines()[3].points, [0.5 * Vec2::Y, Vec2::X]);
    let mut space = DebugDraw3d::default();
    space.axes(Mat4::from_translation(Vec3::ONE), 2.);
    for (index, axis) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().enumerate() {
        assert_eq!(
            space.lines()[index].points,
            [Vec3::ONE, Vec3::ONE + axis * 2.]
        );
        assert_eq!(space.lines()[index].color, axis.extend(1.).to_array());
    }
    space.arrow(Vec3::ZERO, Vec3::Y, 0.25, Color::WHITE);
    space.arrow(Vec3::ZERO, Vec3::ZERO, 0.25, Color::WHITE);
    space.polyline([Vec3::X, Vec3::Y, Vec3::Z], Color::WHITE);
    assert_eq!(space.lines().len(), 10);
    assert!(
        space.lines()[4..8]
            .iter()
            .all(|line| line.points[1].y == 0.75)
    );
}

#[test]
fn wire_geometry_uses_the_existing_box_and_reverse_z_conventions() {
    let mut space = DebugDraw3d::default();
    space.wire_sphere(Vec3::ONE, 2., Color::WHITE);
    assert_eq!(space.lines().len(), 72);
    for point in space.lines().iter().flat_map(|line| line.points) {
        assert!((point.distance(Vec3::ONE) - 2.).abs() < 1e-5);
    }
    space.clear();
    space.wire_box(Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap(), Color::WHITE);
    assert_eq!(space.lines().len(), 12);
    space.clear();
    let mapping = ViewMapping3d::new(directx::orthographic(-1., 1., -2., 2., 6., 2.)).unwrap();
    space.frustum_from_inverse(mapping.clip_to_world_matrix(), Color::WHITE);
    let mut reference = DebugDraw3d::default();
    reference.frustum(mapping, 128., Color::WHITE);
    assert_eq!(space.lines(), reference.lines());
}

#[test]
fn outlines_and_rays_keep_edge_order_and_skip_invalid_inputs() {
    let mut two_d = DebugDraw2d::default();
    two_d.line(Vec2::ZERO, Vec2::X, Color::rgba(2.0, 0.5, -1.0, 0.5));
    two_d.ray(Vec2::X, Vec2::Y * 10.0, 3.0, Color::WHITE);
    two_d.aabb(Vec2::ZERO, Vec2::new(2.0, 3.0), Color::WHITE);
    two_d.aabb(Vec2::ONE, Vec2::ZERO, Color::WHITE);
    two_d.ray(Vec2::ZERO, Vec2::ZERO, 1.0, Color::WHITE);
    two_d.line(Vec2::ZERO, Vec2::splat(f32::NAN), Color::WHITE);
    two_d.line(Vec2::ZERO, Vec2::X, Color::TRANSPARENT);
    assert_eq!(two_d.lines.len(), 6);
    assert_eq!(two_d.lines[0].color, [0.5, 0.25, 0.0, 0.5]);
    assert_eq!(two_d.lines[1].points, [Vec2::X, Vec2::new(1.0, 3.0)]);
    assert_eq!(
        two_d.lines[2..]
            .iter()
            .map(|line| line.points)
            .collect::<Vec<_>>(),
        [
            [Vec2::ZERO, Vec2::new(2.0, 0.0)],
            [Vec2::new(2.0, 0.0), Vec2::new(2.0, 3.0)],
            [Vec2::new(2.0, 3.0), Vec2::new(0.0, 3.0)],
            [Vec2::new(0.0, 3.0), Vec2::ZERO],
        ],
    );

    let mut three_d = DebugDraw3d::default();
    three_d.aabb(Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap(), Color::WHITE);
    three_d.ray(
        Ray3d::new(Vec3::X, Vec3::Z * 10.0).unwrap(),
        2.0,
        Color::WHITE,
    );
    assert_eq!(three_d.lines.len(), 13);
    assert_eq!(three_d.lines[0].points, [Vec3::ZERO, Vec3::X]);
    assert_eq!(three_d.lines[4].points, [Vec3::Z, Vec3::X + Vec3::Z]);
    assert_eq!(three_d.lines[8].points, [Vec3::ZERO, Vec3::Z]);
    assert_eq!(three_d.lines[12].points, [Vec3::X, Vec3::X + Vec3::Z * 2.0]);
    two_d.clear();
    three_d.clear();
    assert!(two_d.lines.is_empty() && three_d.lines.is_empty());
}

#[test]
fn line_limits_keep_earliest_valid_segments_and_survive_clear() {
    let mut two_d = DebugDraw2d::with_max_lines(2);
    two_d.box_outline([Vec2::ZERO, Vec2::ZERO, Vec2::X, Vec2::ONE], Color::WHITE);
    two_d.line(Vec2::ZERO, Vec2::Y, Color::WHITE);
    assert_eq!(two_d.lines.len(), 2);
    assert_eq!(two_d.lines[0].points, [Vec2::ZERO, Vec2::X]);
    assert_eq!(two_d.lines[1].points, [Vec2::X, Vec2::ONE]);

    two_d.set_max_lines(1);
    assert_eq!(two_d.lines.len(), 1);
    assert_eq!(two_d.lines[0].points, [Vec2::ZERO, Vec2::X]);
    two_d.clear();
    two_d.aabb(Vec2::ZERO, Vec2::ONE, Color::WHITE);
    assert_eq!(two_d.lines.len(), 1);

    let mut three_d = DebugDraw3d::with_max_lines(0);
    let bounds = Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap();
    three_d.aabb(bounds, Color::WHITE);
    assert!(three_d.lines.is_empty());

    three_d.set_max_lines(2);
    three_d.line(Vec3::ZERO, Vec3::Z, Color::WHITE);
    three_d.aabb(bounds, Color::WHITE);
    assert_eq!(three_d.lines.len(), 2);
    assert_eq!(three_d.lines[0].points, [Vec3::ZERO, Vec3::Z]);
    assert_eq!(three_d.lines[1].points, [Vec3::ZERO, Vec3::X]);
}

#[test]
fn frustum_uses_reverse_z_corners_and_bounds_infinite_rays() {
    let mut draw = DebugDraw3d::default();
    let ortho = directx::orthographic(-1.0, 1.0, -2.0, 2.0, 6.0, 2.0);
    draw.frustum(ViewMapping3d::new(ortho).unwrap(), 0.0, Color::WHITE);
    assert_eq!(draw.lines.len(), 12);
    assert_eq!(
        draw.lines[8].points,
        [Vec3::new(-1.0, -2.0, -2.0), Vec3::new(-1.0, -2.0, -6.0)]
    );

    draw.clear();
    let perspective = directx::perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1.0, 1.0);
    let mapping = ViewMapping3d::new(perspective * Mat4::from_translation(-Vec3::X)).unwrap();
    draw.frustum(mapping, 0.0, Color::WHITE);
    assert!(draw.lines.is_empty());
    draw.frustum(mapping, 3.0, Color::WHITE);
    assert_eq!(draw.lines.len(), 12);
    let corners = [
        Vec2::NEG_ONE,
        Vec2::new(1.0, -1.0),
        Vec2::ONE,
        Vec2::new(-1.0, 1.0),
    ];
    for (line, corner) in draw.lines[8..].iter().zip(corners) {
        let [near, far] = line.points;
        let ray = mapping.ray(corner).unwrap();
        assert!(near.abs_diff_eq(ray.origin(), 1e-5));
        assert!(far.abs_diff_eq(ray.point_at(3.0), 1e-5));
        assert!(
            mapping
                .project(near)
                .unwrap()
                .abs_diff_eq(corner.extend(1.0), 1e-5)
        );
    }
}

#[test]
fn singular_inverse_frustum_is_empty() {
    let mut draw = DebugDraw3d::default();
    draw.frustum_from_inverse(Mat4::from_scale(Vec3::new(1., 1., 0.)), Color::WHITE);
    assert!(draw.lines().is_empty());
}

#[test]
fn arrows_keep_extreme_finite_shafts_and_proportional_heads() {
    for length in [1e20_f32, 1e-30] {
        let mut flat = DebugDraw2d::default();
        flat.arrow(Vec2::ZERO, Vec2::X * length, length * 0.5, Color::WHITE);
        assert_eq!(flat.lines().len(), 3);
        assert_eq!(flat.lines()[0].points, [Vec2::ZERO, Vec2::X * length]);
        assert_eq!(
            flat.lines()[1].points[0],
            Vec2::new(length * 0.5, length * 0.25)
        );
        let mut space = DebugDraw3d::default();
        space.arrow(Vec3::ZERO, Vec3::Y * length, length * 0.5, Color::WHITE);
        assert_eq!(space.lines().len(), 5);
        assert_eq!(space.lines()[0].points, [Vec3::ZERO, Vec3::Y * length]);
        for head in &space.lines()[1..] {
            let tip = head.points[1] / length;
            assert_eq!(tip.y, 0.5);
            assert_eq!(tip.x.hypot(tip.z), 0.25);
        }
    }
}
