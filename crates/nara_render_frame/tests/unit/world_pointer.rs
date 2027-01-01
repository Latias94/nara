use nara_app::{App, RuntimeInstance};
use nara_ecs::bevy_ecs::system::{RunSystemOnce, SystemState};
use nara_window::WindowResolution;

use super::invalidate_window_presentation;
use crate::{
    Color, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, ViewMapping3d,
    ViewportRect, WorldCanvas, WorldInputMapping2d, WorldPointer,
    build_render_frame_packet_with_world_canvas,
    runtime_integration::{
        build_window_overlay_frame_packet, clear_presented_world_frame,
        publish_presented_world_frame,
    },
};
use nara_core::{Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_window::{Window, WindowEvent, WindowEvents, push_window_event};

struct PointerFixture {
    world: World,
    window: Window,
    camera: Entity,
    id: RenderViewId,
    frame: RenderFramePacket,
    pointer: SystemState<WorldPointer<'static, 'static>>,
}

impl PointerFixture {
    fn new(canvas: Option<WorldCanvas>, viewports: &[ViewportRect]) -> Self {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        let mut world = World::new();
        let window = Window {
            resolution: WindowResolution::new(1000, 650).with_scale_factor(2.0),
            ..Window::default()
        };
        world.spawn(window.clone());
        if let Some(canvas) = canvas {
            world.insert_resource(canvas);
        }
        let camera = world.spawn_empty().id();
        let id = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        for (index, &viewport) in viewports.iter().enumerate() {
            views.push(ExtractedView {
                view_layers: crate::RenderLayerMask::from_layers(&[3, 9]),
                id: id.subview(index as u32),
                camera_entity: camera,
                target: RenderTarget::PrimaryWindow,
                viewport,
                mapping: ViewMapping2d::orthographic(
                    Mat3::from_translation(Vec2::new(30.0, -5.0)),
                    viewport.physical_height as f32,
                    viewport,
                )
                .unwrap()
                .into(),
                order: index as i32,
                load: if index == 0 {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            });
        }
        let frame = build_render_frame_packet_with_world_canvas(
            generation,
            1,
            Some(window.id),
            [&window],
            &views,
            canvas,
        )
        .unwrap()
        .unwrap();
        let pointer = SystemState::new(&mut world);
        Self {
            world,
            window,
            camera,
            id,
            frame,
            pointer,
        }
    }

    fn present(&mut self, mapping: Option<WorldInputMapping2d>) {
        publish_presented_world_frame(&mut self.world, &self.frame, mapping);
    }

    fn pick(&mut self, point: Vec2) -> Option<Vec2> {
        self.pointer
            .get(&self.world)
            .unwrap()
            .window_to_world(self.camera, point)
    }
}

#[test]
fn newest_presented_views_control_picking_and_unmapped_output_clears_it() {
    let viewport = ViewportRect::new(0, 0, 1000, 650).unwrap();
    let mut fixture = PointerFixture::new(None, &[viewport]);
    let center = Vec2::new(250.0, 162.5);
    assert_eq!(fixture.pick(center), None);
    fixture.present(Some(WorldInputMapping2d::identity()));
    assert_eq!(fixture.pick(center), Some(Vec2::new(30.0, -5.0)));
    let point = fixture
        .pointer
        .get(&fixture.world)
        .unwrap()
        .point_2d(fixture.window.id, center)
        .unwrap();
    assert_eq!(
        point.view_layers,
        crate::RenderLayerMask::from_layers(&[3, 9])
    );
    assert_eq!(fixture.pick(Vec2::new(500.0, 162.5)), None);

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        fixture.frame.target().extent(),
    )
    .unwrap();
    let offscreen = fixture.frame.with_image_target(image).unwrap();
    publish_presented_world_frame(&mut fixture.world, &offscreen, None);
    assert_eq!(fixture.pick(center), Some(Vec2::new(30.0, -5.0)));

    let generation = fixture
        .frame
        .source_generation()
        .runtime_generation()
        .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        mapping: ViewMapping2d::orthographic(
            Mat3::from_translation(Vec2::new(12.0, 25.0)),
            650.0,
            viewport,
        )
        .unwrap()
        .into(),
        ..fixture.frame.views()[0]
    });
    let next = build_render_frame_packet_with_world_canvas(
        generation,
        2,
        None,
        [&fixture.window],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(fixture.pick(center), Some(Vec2::new(30.0, -5.0)));
    publish_presented_world_frame(
        &mut fixture.world,
        &next,
        Some(WorldInputMapping2d::identity()),
    );
    assert!(
        fixture
            .pick(center)
            .unwrap()
            .abs_diff_eq(Vec2::new(12.0, 25.0), 1e-4)
    );

    fixture.present(None);
    assert_eq!(fixture.pick(center), None);
    fixture.present(Some(WorldInputMapping2d::identity()));
    let RenderFrameTarget::Window(window) = fixture.frame.target() else {
        unreachable!()
    };
    let overlay = build_window_overlay_frame_packet(generation, 3, window, None).unwrap();
    publish_presented_world_frame(
        &mut fixture.world,
        &overlay,
        Some(WorldInputMapping2d::identity()),
    );
    assert_eq!(fixture.pick(center), None);
    fixture.present(Some(WorldInputMapping2d::identity()));
    clear_presented_world_frame(&mut fixture.world);
    assert_eq!(fixture.pick(center), None);
}

#[test]
fn hidpi_canvas_picking_applies_policy_then_canvas_fit_and_viewport() {
    let canvas = WorldCanvas::new(320, 180).unwrap();
    let viewport = ViewportRect::new(40, 20, 160, 120).unwrap();
    let mut fixture = PointerFixture::new(Some(canvas), &[viewport]);
    let mapping =
        WorldInputMapping2d::affine(Mat3::from_translation(Vec2::new(80.0, 0.0))).unwrap();
    fixture.present(Some(mapping));

    let center = Vec2::new(150.0, 147.5);
    assert!(
        fixture
            .pick(center)
            .unwrap()
            .abs_diff_eq(Vec2::new(30.0, -5.0), 1e-4)
    );
    assert_eq!(fixture.pick(Vec2::new(150.0, 15.0)), None);
    assert_eq!(fixture.pick(Vec2::new(15.0, 147.5)), None);
    assert_eq!(fixture.pick(Vec2::new(-1.0, 147.5)), None);
    assert_eq!(fixture.pick(Vec2::new(479.0, 147.5)), None);
    assert_eq!(fixture.pick(Vec2::new(f32::NAN, 147.5)), None);
}

#[test]
fn letterboxed_canvas_downscales_to_keep_the_whole_raster_visible() {
    let canvas = WorldCanvas::new(1600, 900).unwrap();
    let viewport = ViewportRect::from_extent(canvas.extent()).unwrap();
    let mut fixture = PointerFixture::new(Some(canvas), &[viewport]);
    fixture.present(Some(WorldInputMapping2d::identity()));
    let displayed = fixture
        .frame
        .world_canvas()
        .unwrap()
        .mapping()
        .content_rect();
    assert_eq!(displayed.min, [0.0, 21.875]);
    assert_eq!(displayed.max, [500.0, 303.125]);
    assert!(fixture.pick(Vec2::new(499.0, 302.0)).is_some());
    assert_eq!(fixture.pick(Vec2::new(250.0, displayed.max[1])), None);
}

#[test]
fn picking_resolves_subviews_and_excludes_shared_maximum_edges() {
    let left = ViewportRect::new(0, 0, 500, 650).unwrap();
    let right = ViewportRect::new(500, 0, 500, 650).unwrap();
    for viewports in [[left, right], [right, left]] {
        let mut fixture = PointerFixture::new(None, &viewports);
        fixture.present(Some(WorldInputMapping2d::identity()));
        let right_center = Vec2::new(375.0, 162.5);
        let seam = Vec2::new(250.0, 162.5);
        assert_eq!(fixture.pick(right_center), Some(Vec2::new(30.0, -5.0)));
        let pointer = fixture.pointer.get(&fixture.world).unwrap();
        let left_index = u32::from(viewports[0] == right);
        let left_id = fixture.id.subview(left_index);
        let right_id = fixture.id.subview(1 - left_index);
        assert_eq!(pointer.window_to_world_in_view(left_id, seam), None);
        assert!(pointer.window_to_world_in_view(right_id, seam).is_some());
    }
}

#[test]
fn presented_3d_rays_stay_window_scoped_and_choose_the_topmost_view() {
    let viewport = ViewportRect::new(0, 0, 1000, 650).unwrap();
    let mut fixture = PointerFixture::new(None, &[viewport]);
    let secondary = Window {
        id: nara_window::WindowId::new(12),
        ..fixture.window.clone()
    };
    fixture.world.spawn(secondary.clone());
    let overlay = fixture.world.spawn_empty().id();
    let generation = fixture
        .frame
        .source_generation()
        .runtime_generation()
        .unwrap();
    let base = ExtractedView {
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        ..fixture.frame.views()[0]
    };
    let top = ExtractedView {
        id: fixture.id.subview(1),
        camera_entity: overlay,
        viewport: ViewportRect::new(300, 100, 400, 400).unwrap(),
        order: 2,
        load: ViewLoadOp::Load,
        mapping: ViewMapping3d::new(Mat4::from_translation(Vec3::NEG_X * 3.0))
            .unwrap()
            .into(),
        ..base
    };
    let mut views = ExtractedViews::default();
    views.push(base);
    views.push(top);
    let mut secondary_views = ExtractedViews::default();
    secondary_views.push(ExtractedView {
        id: fixture.id.subview(2),
        target: RenderTarget::Window(secondary.id),
        ..base
    });
    let frame = |window: &Window, index, views: &ExtractedViews| {
        build_render_frame_packet_with_world_canvas(
            generation,
            index,
            Some(window.id),
            [window],
            views,
            None,
        )
        .unwrap()
        .unwrap()
    };
    let primary_frame = frame(&fixture.window, 17, &views);
    let second_frame = frame(&secondary, 18, &secondary_views);
    publish_presented_world_frame(
        &mut fixture.world,
        &primary_frame,
        Some(WorldInputMapping2d::identity()),
    );
    publish_presented_world_frame(
        &mut fixture.world,
        &second_frame,
        Some(WorldInputMapping2d::identity()),
    );
    let pointer = fixture.pointer.get(&fixture.world).unwrap();
    let center = Vec2::new(250.0, 150.0);
    let ray = pointer.ray_3d(fixture.window.id, center).unwrap();
    assert_eq!(
        (ray.frame_index, ray.view, ray.camera),
        (17, top.id, overlay)
    );
    assert_eq!(
        ray.view_layers,
        crate::RenderLayerMask::from_layers(&[3, 9])
    );
    assert_eq!(ray.ray.origin(), Vec3::new(3.0, 0.0, 1.0));
    assert_eq!(ray.ray.direction(), Vec3::NEG_Z);
    assert_eq!(ray.far_distance, Some(1.0));
    let fallback = Vec2::new(50.0, 50.0);
    assert_eq!(
        pointer.ray_3d(fixture.window.id, fallback).unwrap().view,
        base.id
    );
    assert_eq!(
        pointer
            .captured_ray_3d(fixture.window.id, top.id, fallback)
            .unwrap()
            .view,
        top.id
    );
    assert_eq!(
        pointer.ray_3d(secondary.id, center).unwrap().frame_index,
        18
    );

    publish_presented_world_frame(&mut fixture.world, &primary_frame, None);
    let pointer = fixture.pointer.get(&fixture.world).unwrap();
    assert!(pointer.ray_3d(fixture.window.id, center).is_none());
    assert!(pointer.ray_3d(secondary.id, center).is_some());
}

#[test]
fn window_event_round_trip_retires_the_mapping_until_a_new_present() {
    let viewport = ViewportRect::new(0, 0, 1000, 650).unwrap();
    let mut fixture = PointerFixture::new(None, &[viewport]);
    let center = Vec2::new(250.0, 162.5);
    fixture.present(Some(WorldInputMapping2d::identity()));
    assert!(fixture.pick(center).is_some());

    for resolution in [WindowResolution::new(0, 0), fixture.window.resolution] {
        push_window_event(
            &mut fixture.world,
            WindowEvent::Resized {
                window_id: fixture.window.id,
                resolution,
            },
        );
    }
    fixture
        .world
        .run_system_once(invalidate_window_presentation)
        .unwrap();
    fixture.world.remove_resource::<WindowEvents>();
    assert_eq!(fixture.pick(center), None);
    fixture.present(Some(WorldInputMapping2d::identity()));
    assert!(fixture.pick(center).is_some());

    fixture
        .world
        .insert_resource(WorldCanvas::new(320, 180).unwrap());
    assert_eq!(fixture.pick(center), None);
    fixture
        .world
        .run_system_once(invalidate_window_presentation)
        .unwrap();
    fixture.world.remove_resource::<WorldCanvas>();
    assert_eq!(fixture.pick(center), None);
}

#[test]
fn affine_input_mapping_rejects_invalid_inverses() {
    let singular = Mat3::from_scale(Vec2::new(0.0, 1.0));
    let perspective = Mat3::from_cols_array(&[1.0, 0.0, 0.2, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    let overflow = Mat3::from_scale(Vec2::splat(f32::MAX));
    let nonfinite = Mat3::from_translation(Vec2::new(f32::NAN, 0.0));
    for matrix in [singular, perspective, overflow, nonfinite] {
        assert!(WorldInputMapping2d::affine(matrix).is_none());
    }
    let small = Mat3::from_scale(Vec2::splat(1e-8));
    assert_eq!(
        WorldInputMapping2d::affine(small)
            .unwrap()
            .final_to_source_physical(),
        small
    );
}

#[test]
fn overlapping_dimensions_share_order_stamp_and_capture() {
    let viewport = ViewportRect::new(0, 0, 1000, 650).unwrap();
    let mut f = PointerFixture::new(None, &[viewport, viewport]);
    let [back, front] = [f.frame.views()[0], f.frame.views()[1]];
    for depth_on_top in [true, false] {
        let mut views = ExtractedViews::default();
        for mut view in [back, front] {
            if (view.id == front.id) == depth_on_top {
                view.mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap().into();
            }
            views.push(view);
        }
        f.frame = build_render_frame_packet_with_world_canvas(
            f.frame.source_generation().runtime_generation().unwrap(),
            5,
            Some(f.window.id),
            [&f.window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        f.present(Some(WorldInputMapping2d::identity()));
        let pointer = f.pointer.get(&f.world).unwrap();
        let (stamp, hits) = pointer.arbitrate(f.window.id, Vec2::ONE, None).unwrap();
        assert_eq!(stamp, f.frame.presentation_stamp());
        assert_eq!(hits.map(|v| v.id).collect::<Vec<_>>(), [front.id, back.id]);
        assert_eq!(pointer.view_at(f.window.id, Vec2::ONE), Some(front.id));
        assert_eq!(
            pointer
                .arbitrate(f.window.id, -Vec2::ONE, Some(back.id))
                .unwrap()
                .1
                .next()
                .unwrap()
                .id,
            back.id
        );
        assert!(
            pointer
                .arbitrate(nara_window::WindowId::new(99), Vec2::ONE, None)
                .is_none()
        );
    }
}

#[test]
fn fractional_dpi_pointer_preserves_last_interior_point() {
    for dpi in [1.25, 1.5] {
        let resolution = WindowResolution::new(800, 450).with_scale_factor(dpi);
        let canvas = WorldCanvas::from_pixel_art(
            crate::PixelArtPreset2d::default().with_integer_scaling(false),
        )
        .unwrap();
        let frame = super::PresentedWorldFrame {
            window: crate::RenderWindowPacket {
                id: Default::default(),
                resolution,
                present_mode: Default::default(),
            },
            presentation: PointerFixture::new(None, &[ViewportRect::new(0, 0, 1000, 650).unwrap()])
                .frame
                .presentation_stamp(),
            canvas: Some(crate::WorldCanvasFrame::new(canvas, resolution).unwrap()),
            input_mapping: WorldInputMapping2d::identity(),
            views: Default::default(),
            world_origin_offset: [0.; 3],
            authority: None,
        };
        let max = frame.canvas.unwrap().mapping().content_rect().max[0];
        assert!(
            frame
                .raster_point(Vec2::new(max.next_down(), 50.))
                .unwrap()
                .x
                < 320.
        );
        assert!(frame.raster_point(Vec2::new(max, 50.)).is_none());
        assert!(frame.raster_point(Vec2::new(max.next_up(), 50.)).is_none());
    }
}

#[test]
fn automatic_canvas_failure_keeps_presented_pointer_until_next_success() {
    use crate::{CanvasCandidate, PixelArtPreset2d, view_values::CameraCanvasInputs};
    let mut app = App::new();
    app.add_plugins(crate::plugin(None)).unwrap();
    let decl = |preset| CameraCanvasInputs {
        declarations: vec![(Entity::PLACEHOLDER, RenderTarget::PrimaryWindow, preset)],
        failed: false,
    };
    let mut preset = PixelArtPreset2d::default();
    app.insert_resource(decl(preset)).unwrap();
    app.update().unwrap();
    let canvas = app.world().resource::<CanvasCandidate>().canvas().unwrap();
    let mut fixture =
        PointerFixture::new(Some(canvas), &[ViewportRect::new(0, 0, 320, 180).unwrap()]);
    fixture.world.remove_resource::<WorldCanvas>();
    fixture.present(Some(WorldInputMapping2d::identity()));
    let center = Vec2::new(250., 162.5);
    let hit = fixture.pick(center).unwrap();
    let app_world = app.world_mut().unwrap();
    app_world.insert_resource(canvas);
    preset.virtual_resolution *= 2;
    app_world.insert_resource(decl(preset));
    app.update().unwrap();
    let candidate = app.world().resource::<CanvasCandidate>().canvas().unwrap();
    assert_ne!(candidate, canvas);
    assert_eq!(app.world().get_resource::<WorldCanvas>(), Some(&canvas));
    let next = PointerFixture::new(
        Some(candidate),
        &[ViewportRect::new(0, 0, 640, 360).unwrap()],
    );
    next.frame.finish_submission(&mut fixture.world, false);
    assert_eq!(fixture.world.get_resource::<WorldCanvas>(), Some(&canvas));
    assert_eq!(fixture.pick(center), Some(hit));
    fixture
        .world
        .insert_resource(WorldCanvas::new(200, 100).unwrap());
    assert_eq!(fixture.pick(center), None);
}

#[test]
fn cleared_camera_is_ineligible_for_camera_and_view_picking() {
    let mut fixture = PointerFixture::new(None, &[ViewportRect::new(0, 0, 1000, 650).unwrap()]);
    let base = fixture.frame.views()[0];
    let top = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: fixture.world.spawn_empty().id(),
        order: 1,
        load: ViewLoadOp::Clear(Color::BLACK),
        ..base
    };
    let mut views = ExtractedViews::default();
    views.push(base);
    views.push(top);
    fixture.frame = build_render_frame_packet_with_world_canvas(
        fixture
            .frame
            .source_generation()
            .runtime_generation()
            .unwrap(),
        2,
        Some(fixture.window.id),
        [&fixture.window],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    fixture.present(Some(WorldInputMapping2d::identity()));
    let pointer = fixture.pointer.get(&fixture.world).unwrap();
    let point = Vec2::splat(100.);
    assert!(pointer.window_to_world(top.camera_entity, point).is_some());
    assert_eq!(pointer.window_to_world(base.camera_entity, point), None);
    assert_eq!(pointer.window_to_world_in_view(base.id, point), None);
}

#[test]
fn camera_picking_prefers_the_topmost_overlapping_subview() {
    let mut fixture = PointerFixture::new(
        None,
        &[
            ViewportRect::new(0, 0, 1000, 650).unwrap(),
            ViewportRect::new(100, 0, 500, 650).unwrap(),
        ],
    );
    fixture.present(Some(WorldInputMapping2d::identity()));
    let pointer = fixture.pointer.get(&fixture.world).unwrap();
    let point = Vec2::splat(100.);
    let top = pointer
        .window_to_world_in_view(fixture.id.subview(1), point)
        .unwrap();
    assert_ne!(
        pointer.window_to_world_in_view(fixture.id.subview(0), point),
        Some(top)
    );
    assert_eq!(pointer.window_to_world(fixture.camera, point), Some(top));
}

#[test]
fn latest_world_frame_falls_back_after_overlay_clear_and_invalidation() {
    let mut fixture = PointerFixture::new(None, &[ViewportRect::new(0, 0, 1000, 650).unwrap()]);
    let mapping = Some(WorldInputMapping2d::identity());
    fixture.present(mapping);
    let secondary = Window {
        id: nara_window::WindowId::new(12),
        ..fixture.window.clone()
    };
    let entity = fixture.world.spawn(secondary.clone()).id();
    let generation = fixture
        .frame
        .source_generation()
        .runtime_generation()
        .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        camera_entity: fixture.world.spawn_empty().id(),
        id: RenderViewId::try_acquire().unwrap(),
        target: RenderTarget::Window(secondary.id),
        ..fixture.frame.views()[0]
    });
    let packet = build_render_frame_packet_with_world_canvas(
        generation,
        2,
        Some(secondary.id),
        [&secondary],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    let window = packet.presentation_window().unwrap();
    let overlay = build_window_overlay_frame_packet(generation, 3, window, None).unwrap();
    let point = Vec2::splat(100.);
    for action in 0..3 {
        publish_presented_world_frame(&mut fixture.world, &packet, mapping);
        assert_eq!(fixture.pick(point), None);
        match action {
            0 => publish_presented_world_frame(&mut fixture.world, &overlay, mapping),
            1 => super::clear_presented_window_frame(&mut fixture.world, secondary.id),
            _ => {
                fixture.world.despawn(entity);
                fixture
                    .world
                    .run_system_once(invalidate_window_presentation)
                    .unwrap();
            }
        }
        assert!(fixture.pick(point).is_some());
    }
}
