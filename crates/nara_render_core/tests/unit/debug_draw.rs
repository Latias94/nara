#[cfg(feature = "wgpu")]
use nara_core::{Affine2, Mat3, Vec4};
use nara_core::{Mat4, camera::rh::proj::directx};
#[cfg(feature = "wgpu")]
use nara_ecs::{Entity, World};
#[cfg(feature = "wgpu")]
use nara_window::WindowResolution;

#[cfg(feature = "wgpu")]
use crate::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping,
    ViewMapping2d, ViewportRect, WorldCanvas, WorldCanvasFrame, build_image_render_frame_packet,
    gpu::{RenderPass, RenderPassRegistry},
    runtime_integration::ViewEntityTransform2d,
    viewport_clip_to_physical,
};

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
#[cfg(feature = "wgpu")]
use super::{
    pass::ViewDraw,
    projection::{OverlayViewport, clip_line},
};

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
#[cfg(feature = "wgpu")]
fn clipping_keeps_crossing_segments_and_rejects_disjoint_ones() {
    let clip = |x, y| Vec4::new(x, y, 0.0, 1.0);
    let across = [clip(-2.0, 0.25), clip(2.0, 0.25)];
    let expected = [Vec2::new(-1.0, 0.25), Vec2::new(1.0, 0.25)];
    assert_eq!(clip_line(across), Some(expected));
    assert_eq!(
        clip_line([across[1], across[0]]),
        Some([expected[1], expected[0]])
    );
    assert_eq!(clip_line([clip(-2.0, 1.1), clip(2.0, 2.0)]), None);
    assert_eq!(clip_line([clip(-1.0, 1.0), clip(-2.0, 2.0)]), None);
    assert_eq!(clip_line([clip(0.0, 0.0), clip(f32::NAN, 0.0)]), None);
    assert_eq!(
        clip_line([clip(-f32::MAX, -f32::MAX), clip(f32::MAX, f32::MAX)]),
        Some([Vec2::NEG_ONE, Vec2::ONE]),
    );
}

#[test]
#[cfg(feature = "wgpu")]
fn clipping_crosses_reverse_z_depth_planes_before_perspective_division() {
    let mut perspective =
        directx::perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1.0, 1.0);
    perspective.z_axis.z = 0.25;
    perspective.w_axis.z = 1.25; // Finite far plane at z = -5.
    let point = |x, z| perspective * Vec4::new(x, 0.0, z, 1.0);
    assert_eq!(clip_line([point(0.0, 1.0), point(0.0, 2.0)]), None);
    assert_eq!(clip_line([point(0.0, -0.25), point(0.1, -0.75)]), None);
    assert_eq!(clip_line([point(0.0, -6.0), point(0.1, -7.0)]), None);

    let [near, inside] = clip_line([point(0.5, 0.5), point(0.0, -2.0)]).unwrap();
    assert!(near.abs_diff_eq(Vec2::new(0.2, 0.0), 1e-5));
    assert_eq!(inside, Vec2::ZERO);
    let [inside, far] = clip_line([point(0.0, -3.0), point(2.0, -7.0)]).unwrap();
    assert_eq!(inside, Vec2::ZERO);
    assert!(far.abs_diff_eq(Vec2::new(0.2, 0.0), 1e-5));
}

#[test]
#[cfg(feature = "wgpu")]
fn fractional_canvas_projects_and_clips_to_the_covered_pixel_centers() {
    let extent = Extent2d::new(57, 35).unwrap();
    let canvas = WorldCanvasFrame::new(
        WorldCanvas::new(100, 50).unwrap(),
        WindowResolution::new(extent.width, extent.height),
    )
    .unwrap();
    let viewport = OverlayViewport::new(
        ViewportRect::new(25, 10, 50, 30).unwrap(),
        Some(canvas),
        extent,
    )
    .unwrap();
    assert_eq!(viewport.scissor, ViewportRect::new(14, 9, 29, 17).unwrap());
    let pixel = |point| {
        viewport_clip_to_physical(
            ViewportRect::from_extent(extent).unwrap(),
            viewport.to_target_clip(point),
        )
    };
    assert!(pixel(Vec2::new(-1.0, 1.0)).abs_diff_eq(Vec2::new(14.25, 8.95), 1e-5));
    assert!(pixel(Vec2::new(1.0, -1.0)).abs_diff_eq(Vec2::new(42.75, 26.05), 1e-5));
}

#[test]
#[cfg(feature = "wgpu")]
fn prepare_keeps_view_and_primitive_order_across_destinations() {
    let mut registry = RenderPassRegistry::default();
    DebugDrawPass::default().register(&mut registry).unwrap();
    assert!(DebugDrawPass::default().register(&mut registry).is_err());

    let mut world = World::new();
    let mut two_d = DebugDraw2d::default();
    two_d.line(-Vec2::X * 2.0, Vec2::X * 2.0, Color::WHITE);
    two_d.line(Vec2::ZERO, Vec2::Y, Color::BLACK);
    world.insert_resource(two_d);
    let mut three_d = DebugDraw3d::default();
    three_d.line(
        Vec3::new(0.0, -0.5, 0.5),
        Vec3::new(0.0, 0.5, 0.5),
        Color::WHITE,
    );
    world.insert_resource(three_d);

    let left = ViewportRect::new(0, 0, 64, 64).unwrap();
    let right = ViewportRect::new(64, 0, 64, 64).unwrap();
    let first = ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, left)
        .unwrap()
        .into();
    let second = ViewMapping3d::new(Mat4::IDENTITY).unwrap().into();
    let mut pass = DebugDrawPass::default();
    for _ in 0..2 {
        let frame = image_frame([
            (left, first, ViewLoadOp::Clear(Color::BLACK)),
            (right, second, ViewLoadOp::Load),
        ]);
        pass.prepare(&world, &frame);
        pass.begin_frame();
        assert_eq!(
            pass.draws,
            [
                ViewDraw {
                    scissor: left,
                    vertices: 0..4
                },
                ViewDraw {
                    scissor: right,
                    vertices: 4..6
                }
            ]
        );
        assert_eq!(
            pass.vertices
                .iter()
                .map(|vertex| vertex.position)
                .collect::<Vec<_>>(),
            [
                [-1.0, 0.0],
                [0.0, 0.0],
                [-0.5, 0.0],
                [-0.5, 1.0],
                [0.5, -0.5],
                [0.5, 0.5],
            ]
        );
        assert_eq!(pass.vertices[2].color, [0.0, 0.0, 0.0, 1.0]);
    }

    let frame = image_frame([
        (left, first, ViewLoadOp::Clear(Color::BLACK)),
        (right, second, ViewLoadOp::Clear(Color::BLACK)),
    ]);
    pass.prepare(&world, &frame);
    assert_eq!(
        pass.draws,
        [ViewDraw {
            scissor: right,
            vertices: 0..2
        }]
    );
    pass.prepare(&World::new(), &frame);
    assert!(pass.vertices.is_empty() && pass.draws.is_empty());
}

#[test]
#[cfg(feature = "wgpu")]
fn attached_lines_use_each_views_entity_transform() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let mut draw = DebugDraw2d::default();
    draw.line_attached(entity, Vec2::ZERO, Vec2::Y, Color::WHITE);
    world.insert_resource(draw);
    world.insert_resource(ViewEntityTransform2d(|world, entity, view| {
        world.get_entity(entity).ok()?;
        let x = if view.order == 0 { -0.5 } else { 0.5 };
        Some(Affine2::from_scale_angle_translation(
            Vec2::splat(0.5),
            0.0,
            Vec2::X * x,
        ))
    }));

    let left = ViewportRect::new(0, 0, 64, 64).unwrap();
    let right = ViewportRect::new(64, 0, 64, 64).unwrap();
    let mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, left)
        .unwrap()
        .into();
    let frame = image_frame([
        (left, mapping, ViewLoadOp::Clear(Color::BLACK)),
        (right, mapping, ViewLoadOp::Load),
    ]);
    let mut pass = DebugDrawPass::default();
    pass.prepare(&world, &frame);
    let pixels: Vec<_> = pass.vertices.iter().map(|vertex| vertex.position).collect();
    assert_eq!(
        pixels,
        [[-0.75, 0.0], [-0.75, 0.5], [0.75, 0.0], [0.75, 0.5]]
    );
    world.despawn(entity);
    pass.prepare(&world, &frame);
    assert!(pass.vertices.is_empty());
}

#[cfg(feature = "wgpu")]
fn image_frame(
    views: impl IntoIterator<Item = (ViewportRect, ViewMapping, ViewLoadOp)>,
) -> RenderFramePacket {
    let handle = RenderImage2d::allocate_handle().unwrap();
    let mut extracted = ExtractedViews::default();
    for (order, (viewport, mapping, load)) in views.into_iter().enumerate() {
        extracted.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(handle),
            viewport,
            mapping,
            order: order as i32,
            load,
        });
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
        RenderImagePacket::new(handle, Extent2d::new(128, 64).unwrap()).unwrap(),
    )
    .unwrap()
    .unwrap()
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
