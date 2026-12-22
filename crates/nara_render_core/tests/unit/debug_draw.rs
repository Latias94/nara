use nara_core::{Affine2, Color, Mat3, Mat4, Vec2, Vec3, Vec4, camera::rh::proj::directx};
use nara_ecs::{Entity, World};
use nara_window::WindowResolution;

use crate::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping,
    ViewMapping2d, ViewMapping3d, ViewportRect, WorldCanvas, WorldCanvasFrame,
    build_image_render_frame_packet,
    gpu::{RenderPass, RenderPassRegistry},
    runtime_integration::ViewEntityTransform2d,
    viewport_clip_to_physical,
};

use super::{
    DebugDraw2d, DebugDraw3d, DebugDrawPass,
    pass::ViewDraw,
    projection::{OverlayViewport, clip_line},
};

#[test]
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
    let frozen = super::DebugDrawSnapshot::extract(&world, &frame, 9);
    world.despawn(entity);
    pass.prepare_frozen(frozen);
    assert_eq!(
        pass.vertices
            .iter()
            .map(|vertex| vertex.position)
            .collect::<Vec<_>>(),
        pixels
    );
    pass.prepare(&world, &frame);
    assert!(pass.vertices.is_empty());
}

fn image_frame(
    views: impl IntoIterator<Item = (ViewportRect, ViewMapping, ViewLoadOp)>,
) -> RenderFramePacket {
    let handle = RenderImage2d::allocate_handle().unwrap();
    let mut extracted = ExtractedViews::default();
    for (order, (viewport, mapping, load)) in views.into_iter().enumerate() {
        extracted.push(ExtractedView {
            view_layers: Default::default(),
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
