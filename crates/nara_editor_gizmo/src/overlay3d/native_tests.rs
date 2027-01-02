use std::{cell::RefCell, f32::consts::FRAC_PI_4, rc::Rc, sync::mpsc, time::Duration};

use nara_core::{
    Affine3A, Quat, Vec2,
    camera::rh::{proj::directx, view::look_at_mat4},
};
use nara_dev_protocol::gizmo::{
    GizmoHandle3d, GizmoHandleGeometry3d, GizmoHandleState3d, GizmoShape3d,
};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, ViewLoadOp, ViewMapping3d,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, PooledTextureDescriptor, RenderInput, RenderViewPass, Renderer, ViewGraph,
        post_process::HdrSettings,
    },
    shader::builtin::MSAA_DEPTH,
    viewport_physical_to_clip,
};

use super::*;

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const WAIT: Duration = Duration::from_secs(10);
const BLACK: [u8; 4] = [0, 0, 0, 255];
const RED: Color = Color::rgb(1.0, 0.0, 0.0);
const GREEN: Color = Color::rgb(0.0, 1.0, 0.0);
const BLUE: Color = Color::rgb(0.0, 0.0, 1.0);

#[test]
#[ignore = "requires a native WGPU adapter"]
fn grid_depth_tests_and_clips_to_the_active_3d_view() {
    let gpu = gpu();
    let world = World::new();
    let (view, extent, input) = scene(&world);
    for samples in [1, 4] {
        let (mut renderer, state) = renderer(&gpu, samples);
        state.update(OverlayFrame3d {
            view: Some(view.id),
            grid: Some(OverlayGrid3d {
                minor_spacing: 1.0,
                major_spacing: 2.0,
                fade_start: 4.0,
                fade_end: 4.4,
                minor: OverlayStroke::new(GREEN, 3.0),
                major: OverlayStroke::new(Color::WHITE, 3.0),
                x_axis: OverlayStroke::new(RED, 3.0),
                z_axis: OverlayStroke::new(BLUE, 3.0),
            }),
            primitives: Vec::new(),
        });
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = read(&gpu, output.native_texture().unwrap());
        let at = |x, y| pixels[(y * extent.width + x) as usize];
        assert_eq!(at(40, 56), [255, 0, 0, 255], "{samples} samples");
        assert_eq!(at(104, 56), BLACK, "{samples} samples behind wall");
        assert_eq!(at(71, 40), [0, 0, 255, 255], "{samples} samples");
        assert_eq!(at(72, 40), BLACK, "{samples} samples behind wall");
        assert_eq!(at(8, 56), [255, 0, 0, 255], "{samples} samples");
        assert_eq!(at(7, 56), BLACK, "{samples} samples outside viewport");
        assert_eq!(at(40, 45), [255; 4], "{samples} samples major grid line");
        assert_eq!(
            at(56, 50),
            [0, 255, 0, 255],
            "{samples} samples minor grid line"
        );
        assert_eq!(at(47, 50), BLACK, "{samples} samples between grid lines");
        assert!(
            (1..100).contains(&at(8, 36)[0]),
            "{samples} samples fading grid line"
        );
        assert_eq!(at(8, 28), BLACK, "{samples} samples beyond grid fade");
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gizmos_dim_against_off_and_x4_depth_and_reuse_gpu_storage() {
    let gpu = gpu();
    let world = World::new();
    let (view, extent, input) = scene(&world);
    for samples in [1, 4] {
        let (mut renderer, state) = renderer(&gpu, samples);
        state.update(gizmos(view, 0.0));
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = read(&gpu, output.native_texture().unwrap());
        let at = |x, y| pixels[(y * extent.width + x) as usize];
        for (handle, channel, front, behind) in [
            ("translate shaft", 0, at(54, 28), at(78, 28)),
            ("translate cone", 0, at(71, 28), at(80, 28)),
            ("rotate ring", 1, at(60, 51), at(83, 51)),
            ("scale cube", 2, at(67, 80), at(77, 80)),
        ] {
            assert!(
                front[channel] >= 235,
                "{samples} samples {handle} front: {front:?}"
            );
            assert!(
                (105..185).contains(&behind[channel]),
                "{samples} samples {handle} behind wall: {behind:?}"
            );
            for other in (0..3).filter(|&other| other != channel) {
                assert_eq!((front[other], behind[other]), (0, 0));
            }
            assert_eq!((front[3], behind[3]), (255, 255));
        }
        assert_eq!(at(80, 95), [255, 0, 255, 255]);
        assert_eq!(at(8, 95), [255, 0, 255, 255]);
        assert_eq!(at(7, 95), BLACK);
        drop(output);

        // Warm both ring uploads with the same tessellation used in the moving frames.
        for index in 0..=8 {
            let mut frame = gizmos(view, index as f32 * 0.25);
            frame.grid = Some(OverlayGrid3d::default());
            state.update(frame);
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            assert_eq!(report.work.issued_buffer_write_calls, 2);
            if index != 0 {
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples} samples frame {index}"
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples} samples frame {index}"
                );
            }
            drop(output);
            wait(&gpu, report.submission);
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn spatial_diff_packets_use_reverse_z_and_stay_in_their_own_views() {
    let gpu = gpu();
    let world = World::new();
    let extent = Extent2d::new(272, 112).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let root = RenderViewId::try_acquire().unwrap();
    let first = ExtractedView {
        id: root.subview(0),
        camera_entity: Entity::PLACEHOLDER,
        view_layers: Default::default(),
        target: RenderTarget::Image(image.image()),
        viewport: ViewportRect::new(8, 8, 128, 96).unwrap(),
        mapping: wall_mapping().into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let second = ExtractedView {
        id: root.subview(1),
        viewport: ViewportRect::new(136, 8, 128, 96).unwrap(),
        order: 1,
        load: ViewLoadOp::Load,
        ..first
    };
    let input = image_input(&world, image, [first, second]);
    let (mut renderer, state) = renderer(&gpu, 1);
    let segment = |row, color| {
        (
            world_at_pixel(first, 24.5, row, 0.5),
            world_at_pixel(first, 120.5, row, 0.5),
            color,
        )
    };
    state.update_spatial_diffs([
        (first.id, vec![segment(32.5, RED)]),
        (second.id, vec![segment(32.5, GREEN)]),
    ]);
    let (from, to, color) = segment(64.5, BLUE);
    state.update(OverlayFrame3d {
        view: Some(second.id),
        grid: None,
        primitives: vec![OverlayPrimitive3d::Line {
            from,
            to,
            stroke: OverlayStroke::new(color, 2.0),
            depth: DepthMode3d::AlwaysOnTop,
        }],
    });

    let (output, _) = renderer.render_to_image(&world, &input).unwrap();
    let pixels = read(&gpu, output.native_texture().unwrap());
    let at = |x, y| pixels[(y * extent.width + x) as usize];
    for (front, behind, channel) in [(40, 104, 0), (168, 232, 1)] {
        let mut expected = BLACK;
        expected[channel] = 255;
        assert_eq!(at(front, 32), expected);
        let dimmed = at(behind, 32);
        assert!((130..145).contains(&dimmed[channel]), "{dimmed:?}");
        expected[channel] = dimmed[channel];
        assert_eq!(dimmed, expected);
    }
    assert_eq!(at(40, 64), BLACK);
    assert_eq!(at(168, 64), [0, 0, 255, 255]);
    renderer.check_errors().unwrap();

    if let Some(path) = std::env::var_os("NARA_SPATIAL_DIFF_READBACK_PPM") {
        let mut ppm = format!("P6\n{} {}\n255\n", extent.width, extent.height).into_bytes();
        for pixel in &pixels {
            ppm.extend_from_slice(&pixel[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn large_static_spatial_diff_upload_is_retained_after_warmup() {
    let gpu = gpu();
    let world = World::new();
    let (view, _, input) = scene(&world);
    let (mut renderer, state) = renderer(&gpu, 1);
    let segment = (Vec3::new(-0.2, 0.0, 0.5), Vec3::new(0.2, 0.0, 0.5), RED);
    let count = crate::MAX_POOLED_UPLOAD / (size_of::<Vertex>() * 6) + 1;
    state.update_spatial_diffs([(view.id, vec![segment; count])]);
    let (output, warm) = renderer.render_to_image(&world, &input).unwrap();
    drop(output);
    assert!(warm.work.created_buffer_calls > 0);
    assert!(warm.work.issued_buffer_write_calls > 0);
    wait(&gpu, warm.submission);
    let unrelated = RenderViewId::try_acquire().unwrap();
    for step in 0..3 {
        state.update_spatial_diffs([
            (view.id, vec![segment; count]),
            (unrelated, vec![(Vec3::ZERO, Vec3::X * step as f32, BLUE)]),
        ]);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        drop(output);
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.issued_buffer_write_calls, 0);
        wait(&gpu, report.submission);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn scene_debug_overlays_draw_against_off_and_x4_depth_and_reuse_gpu_storage() {
    let gpu = gpu();
    let world = World::new();
    let (view, extent, input) = scene(&world);
    let point = |x, y| world_at_pixel(view, x, y, 0.5);
    let depth = DepthMode3d::DepthTested;
    let mut primitives = collider_3d_primitives(
        Affine3A::from_translation(point(72.0, 28.0)),
        ColliderOverlay3d::Box {
            half_extents: Vec3::new(1.5, 0.3, 0.3),
        },
        OverlayStroke::new(RED, 2.0),
        depth,
    );
    primitives.extend(skeleton_3d_primitives(
        &[BoneOverlay3d {
            parent: point(23.0, 48.0),
            child: point(59.0, 48.0),
            selected: true,
        }],
        depth,
    ));
    let vertices = [
        point(29.5, 60.5),
        point(53.5, 60.5),
        point(53.5, 74.5),
        point(29.5, 74.5),
        point(116.5, 60.5),
        point(116.5, 74.5),
    ];
    primitives.extend(navmesh_3d_primitives(
        &vertices,
        &[&[0, 1, 2, 3], &[1, 4, 5, 2]],
        Color::rgba(0.0, 1.0, 0.0, 0.5),
        OverlayStroke::new(BLUE, 2.0),
        OverlayStroke::new(Color::WHITE, 2.0),
        0.025,
        depth,
    ));
    primitives.extend(light_3d_primitives(
        LightOverlay3d::Point {
            position: point(44.5, 91.5),
            range: 0.5,
            color: Color::rgb(0.0, 1.0, 1.0),
        },
        depth,
    ));
    let frustum_eye = point(56.0, 91.5);
    let frustum_target = point(110.0, 91.5);
    let frustum_up = (point(56.0, 81.5) - frustum_eye).normalize();
    let frustum_clip_to_world = (directx::perspective_infinite_reverse(0.8, 0.05, 0.2)
        * look_at_mat4(frustum_eye, frustum_target, frustum_up))
    .inverse();
    primitives.extend(camera_frustum_3d_primitives(
        frustum_clip_to_world,
        OverlayStroke::new(Color::rgb(1.0, 0.0, 1.0), 2.0),
        depth,
    ));
    let frame = OverlayFrame3d {
        view: Some(view.id),
        grid: None,
        primitives,
    };

    for samples in [1, 4] {
        let (mut renderer, state) = renderer(&gpu, samples);
        state.update(frame.clone());
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = read(&gpu, output.native_texture().unwrap());
        let at = |x, y| pixels[(y * extent.width + x) as usize];
        for (overlay, rows, expected) in [
            ("collider", 20..37, [255, 0, 0, 255]),
            ("selected bone", 44..53, [255, 211, 108, 255]),
            ("navmesh fill", 61..74, [0, 188, 0, 255]),
            ("point light", 82..102, [0, 255, 255, 255]),
            ("camera frustum", 82..102, [255, 0, 255, 255]),
        ] {
            let coverage = rows
                .flat_map(|y| (8..72).map(move |x| at(x, y)))
                .filter(|pixel| {
                    pixel
                        .iter()
                        .zip(expected)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 3)
                })
                .count();
            assert!(
                coverage >= 10,
                "{samples} samples {overlay}: {coverage} pixels"
            );
        }
        assert_eq!(at(53, 67), [0, 0, 255, 255], "navmesh shared edge");
        assert_eq!(at(29, 67), [255; 4], "navmesh boundary edge");
        assert!(
            (8..104).all(|y| (72..136).all(|x| at(x, y) == BLACK)),
            "{samples} samples: collider and navmesh behind the wall"
        );
        drop(output);

        for index in 1..=8 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            assert_eq!(report.work.created_buffer_calls, u64::from(index == 1));
            assert_eq!(report.work.issued_buffer_write_calls, u64::from(index == 1));
            assert_eq!(
                report.work.created_texture_calls, 0,
                "{samples} samples frame {index}"
            );
            drop(output);
            wait(&gpu, report.submission);
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hdr_grid_has_no_false_horizon_bands_or_nonfinite_pixels() {
    let gpu = gpu();
    let mut world = World::new();
    let camera = world.spawn(HdrSettings::linear()).id();
    let extent = Extent2d::new(144, 112).unwrap();
    let viewport = ViewportRect::new(8, 8, 128, 96).unwrap();
    // The red X axis is behind the camera. The blue Z axis remains visible in the foreground.
    let eye = Vec3::new(0.15, 0.08, -4.0);
    let projection = directx::perspective_infinite_reverse(FRAC_PI_4, 128.0 / 96.0, 0.1);
    let mapping =
        ViewMapping3d::new(projection * look_at_mat4(eye, eye - Vec3::Z, Vec3::Y)).unwrap();
    let clear = Color::rgb(2.0, 0.25, 0.125);
    let (view, input) = scene_input(
        &world,
        camera,
        extent,
        viewport,
        mapping,
        clear,
        PostProcessMode::Inherit,
    );
    let mut renderer = Renderer::new(gpu.clone());
    let (pass, state) = EditorOverlay3dPass::new();
    pass.register(renderer.passes_mut()).unwrap();
    let descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    let capture = TextureReadback::<8>::new(&gpu, descriptor.size);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            PassId("test.overlay3d.capture_hdr"),
            CaptureHdr(capture.clone()),
        )
        .unwrap();

    let at = |x, y, depth| world_at_pixel(view, x, y, depth);
    let origin = at(82.5, 38.5, 2.0);
    let arrow_axis = at(122.5, 38.5, 0.25) - origin;
    state.update(OverlayFrame3d {
        grid: Some(OverlayGrid3d {
            fade_end: 96.0,
            x_axis: OverlayStroke::new(RED, 3.0),
            z_axis: OverlayStroke::new(BLUE, 3.0),
            ..Default::default()
        }),
        primitives: vec![
            OverlayPrimitive3d::Line {
                from: at(24.5, 30.5, 2.0),
                to: at(56.5, 30.5, 0.5),
                stroke: OverlayStroke::new(Color::rgba(0.0, 1.0, 0.0, 0.5), 2.0),
                depth: DepthMode3d::AlwaysOnTop,
            },
            OverlayPrimitive3d::Arrow {
                origin,
                direction: arrow_axis,
                length: arrow_axis.length(),
                head_length: arrow_axis.length() * 0.25,
                head_radius: 0.014,
                shaft_width_px: 2.0,
                color: Color::rgb(0.0, 1.0, 1.0),
                depth: DepthMode3d::AlwaysOnTop,
            },
        ],
        ..Default::default()
    });
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    let raw: Vec<_> = capture
        .pixels(&gpu, report.submission)
        .into_iter()
        .map(rgba16)
        .collect();
    assert!(raw.iter().flatten().all(|channel| channel.is_finite()));
    let at = |x, y| raw[(y * extent.width + x) as usize];
    let background = [2.0, 0.25, 0.125, 1.0];
    // Both primitives cross the near plane. The clipped portions preserve the HDR background.
    assert_eq!(at(33, 30), background);
    assert_eq!(at(51, 30), [1.0, 0.625, 0.0625, 1.0]);
    assert_eq!(at(92, 38), background);
    assert_eq!(at(113, 38), [0.0, 1.0, 1.0, 1.0]);

    let horizon = viewport.physical_y + viewport.physical_height / 2;
    let xs = viewport.physical_x..viewport.physical_x + viewport.physical_width;
    for x in xs.clone() {
        assert_eq!(at(x, horizon), background, "grazing horizon at x={x}");
        let below = at(x, horizon + 1);
        assert!(
            below
                .into_iter()
                .zip(background)
                .all(|(actual, base)| (actual - base).abs() < 0.065),
            "horizon band at x={x}: {below:?}"
        );
    }
    assert!(
        xs.into_iter().any(|x| at(x, horizon + 14)[2] > 0.6),
        "foreground Z axis"
    );

    let display = read(&gpu, output.native_texture().unwrap());
    let [red, green, blue, alpha] = display[(30 * extent.width + 51) as usize];
    assert_eq!((red, alpha), (255, 255));
    assert!((206..=208).contains(&green) && (70..=72).contains(&blue));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn depthless_view_draws_the_dimmed_batch_once() {
    let gpu = gpu();
    let world = World::new();
    let (view, extent, input) = scene(&world);
    let mut renderer = Renderer::new(gpu.clone());
    let (pass, state) = EditorOverlay3dPass::new();
    pass.register(renderer.passes_mut()).unwrap();
    state.update(OverlayFrame3d {
        primitives: vec![OverlayPrimitive3d::Line {
            from: world_at_pixel(view, 24.5, 32.5, 0.5),
            to: world_at_pixel(view, 96.5, 32.5, 0.5),
            stroke: OverlayStroke::new(Color::rgba(1.0, 0.0, 0.0, 0.5), 2.0),
            depth: DepthMode3d::DepthDimmed {
                occluded_alpha_scale: 0.25,
            },
        }],
        ..Default::default()
    });
    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(report.draw_calls(input.packet().target()), 1);
    let pixels = read(&gpu, output.native_texture().unwrap());
    let [red, green, blue, alpha] = pixels[(32 * extent.width + 56) as usize];
    assert!((187..=188).contains(&red));
    assert_eq!((green, blue, alpha), (0, 0, 255));
    drop(output);
    drop(renderer.render_to_image(&world, &input).unwrap());
    let (stable, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(report.draw_calls(input.packet().target()), 1);
    assert_eq!(report.work.issued_buffer_write_calls, 0);
    drop(stable);
    state.update(OverlayFrame3d::default());
    let (_, empty) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(empty.draw_calls(input.packet().target()), 0);
    assert_eq!(empty.work.issued_buffer_write_calls, 0);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn quad_and_box_wire_hide_behind_off_and_x4_depth() {
    let gpu = gpu();
    let world = World::new();
    let (view, extent, input) = scene(&world);
    let point = |x, y, depth| world_at_pixel(view, x, y, depth);
    let origin = point(48.5, 82.5, 0.53);
    let transform = Mat4::from_cols(
        (point(96.5, 82.5, 0.53) - origin).extend(0.0),
        (point(48.5, 63.5, 0.53) - origin).extend(0.0),
        (point(54.5, 87.5, 0.40) - origin).extend(0.0),
        origin.extend(1.0),
    );
    let frame = OverlayFrame3d {
        primitives: vec![
            OverlayPrimitive3d::Quad {
                corners: [
                    point(48.0, 24.0, 0.5),
                    point(96.0, 24.0, 0.5),
                    point(96.0, 46.0, 0.5),
                    point(48.0, 46.0, 0.5),
                ],
                color: Color::rgba(0.0, 1.0, 0.0, 0.5),
                depth: DepthMode3d::DepthTested,
            },
            OverlayPrimitive3d::BoxWire {
                min: Vec3::ZERO,
                max: Vec3::ONE,
                transform,
                stroke: OverlayStroke::new(BLUE, 2.0),
                depth: DepthMode3d::DepthTested,
            },
        ],
        ..Default::default()
    };
    for samples in [1, 4] {
        let (mut renderer, state) = renderer(&gpu, samples);
        state.update(frame.clone());
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = read(&gpu, output.native_texture().unwrap());
        let at = |x, y| pixels[(y * extent.width + x) as usize];
        let [red, green, blue, alpha] = at(60, 34);
        assert!(
            (187..=188).contains(&green),
            "{samples} samples visible quad"
        );
        assert_eq!((red, blue, alpha), (0, 0, 255));
        assert_eq!(at(84, 34), BLACK, "{samples} samples quad behind wall");
        assert_eq!(
            at(60, 63),
            [0, 0, 255, 255],
            "{samples} samples visible wire"
        );
        assert_eq!(at(84, 63), BLACK, "{samples} samples wire behind wall");
        assert_eq!(
            at(60, 75),
            BLACK,
            "{samples} samples unfilled wire interior"
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn overlay_clears_pipelines_after_device_loss_and_recovers_on_a_fresh_renderer() {
    let initial_gpu = gpu();
    let world = World::new();
    let (view, _, input) = scene(&world);
    let (pass, state) = EditorOverlay3dPass::new();
    let pass = Rc::new(RefCell::new(pass));
    let install = |gpu: &GpuContext| {
        let mut renderer = renderer_with_wall(gpu, 1);
        renderer
            .passes_mut()
            .register_view_overlay(
                ViewDimension::ThreeD,
                EditorOverlay3dPass::ID,
                OverlayProbe(Rc::clone(&pass)),
            )
            .unwrap();
        renderer
    };
    let mut frame = gizmos(view, 0.0);
    frame.grid = Some(OverlayGrid3d::default());
    state.update(frame);
    let mut initial = install(&initial_gpu);
    let (output, _) = initial.render_to_image(&world, &input).unwrap();
    let expected = read(&initial_gpu, output.native_texture().unwrap());
    assert!(expected.iter().any(|pixel| *pixel != BLACK));
    assert_eq!(
        &pass.borrow().pipelines.as_ref().unwrap().device,
        initial_gpu.device()
    );

    initial_gpu.device().destroy();
    assert!(matches!(
        initial.check_errors(),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert!(pass.borrow().pipelines.is_none());
    assert!(pass.borrow().geometry.is_none());
    assert!(output.native_texture().is_none());
    drop((output, initial, initial_gpu));

    let recovered_gpu = gpu();
    let mut recovered = install(&recovered_gpu);
    let (output, _) = recovered.render_to_image(&world, &input).unwrap();
    assert_eq!(
        &pass.borrow().pipelines.as_ref().unwrap().device,
        recovered_gpu.device()
    );
    assert_eq!(
        read(&recovered_gpu, output.native_texture().unwrap()),
        expected
    );
    recovered.check_errors().unwrap();
}

struct OverlayProbe(Rc<RefCell<EditorOverlay3dPass>>);

impl RenderPass for OverlayProbe {
    fn begin_frame(&mut self) {
        self.0.borrow_mut().begin_frame();
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        self.0.borrow_mut().execute(context)
    }

    fn clear_caches(&mut self) {
        self.0.borrow_mut().clear_caches();
    }
}

struct CaptureHdr(TextureReadback<8>);

impl RenderPass for CaptureHdr {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        // Capture the scene attachment before the HDR composite can sanitize these values.
        assert_eq!(context.target.format, wgpu::TextureFormat::Rgba16Float);
        self.0.copy(context.encoder, context.target.view.texture());
        Ok(())
    }
}

fn gpu() -> GpuContext {
    let context = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    eprintln!(
        "3D editor overlay readback on {:?}",
        context.adapter().get_info().backend
    );
    context
}

fn renderer(gpu: &GpuContext, samples: u32) -> (Renderer, OverlayState3d) {
    let mut renderer = renderer_with_wall(gpu, samples);
    let (pass, state) = EditorOverlay3dPass::new();
    pass.register(renderer.passes_mut()).unwrap();
    (renderer, state)
}

fn renderer_with_wall(gpu: &GpuContext, samples: u32) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            WallPass {
                samples,
                wall: None,
                resolve: None,
            },
        )
        .unwrap();
    renderer
}

fn scene(world: &World) -> (ExtractedView, Extent2d, RenderInput) {
    let extent = Extent2d::new(144, 112).unwrap();
    let viewport = ViewportRect::new(8, 8, 128, 96).unwrap();
    let (view, input) = scene_input(
        world,
        Entity::PLACEHOLDER,
        extent,
        viewport,
        wall_mapping(),
        Color::BLACK,
        PostProcessMode::Disabled,
    );
    (view, extent, input)
}

fn wall_mapping() -> ViewMapping3d {
    let projection = directx::orthographic(-4.0, 4.0, -3.0, 3.0, 10.0, 0.1);
    let camera = look_at_mat4(Vec3::new(0.0, 4.0, 4.0), Vec3::ZERO, Vec3::Y);
    ViewMapping3d::new(projection * camera).unwrap()
}

fn scene_input(
    world: &World,
    camera_entity: Entity,
    extent: Extent2d,
    viewport: ViewportRect,
    mapping: ViewMapping3d,
    clear: Color,
    post_process: PostProcessMode,
) -> (ExtractedView, RenderInput) {
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(post_process);
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        view_layers: Default::default(),
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: mapping.into(),
        order: 0,
        load: ViewLoadOp::Clear(clear),
    };
    (view, image_input(world, image, [view]))
}

fn image_input(
    world: &World,
    image: RenderImagePacket,
    extracted: impl IntoIterator<Item = ExtractedView>,
) -> RenderInput {
    let mut views = ExtractedViews::default();
    for view in extracted {
        views.push(view);
    }
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    RenderInput::capture(world, packet)
}

fn world_at_pixel(view: ExtractedView, x: f32, y: f32, depth: f32) -> Vec3 {
    let clip = viewport_physical_to_clip(view.viewport, Vec2::new(x, y)).unwrap();
    view.mapping_3d()
        .unwrap()
        .clip_to_world_matrix()
        .project_point3(clip.extend(depth))
}

fn gizmos(view: ExtractedView, offset: f32) -> OverlayFrame3d {
    let mapping = view.mapping_3d().unwrap();
    let at = |x, y, depth| world_at_pixel(view, x, y + offset, depth);
    let origin = at(45.5, 28.5, 0.5);
    let axis = at(92.5, 28.5, 0.5) - origin;
    let visual = |handle, shape, color| GizmoVisual3d {
        geometry: GizmoHandleGeometry3d {
            handle,
            state: GizmoHandleState3d::Idle,
            shape,
        },
        color,
    };
    let mut primitives = gizmo_3d_primitives(
        [
            visual(
                GizmoHandle3d::TranslateX,
                GizmoShape3d::Arrow {
                    origin,
                    direction: axis,
                    length: axis.length(),
                    head_length: 1.5,
                    head_radius: 0.38,
                },
                RED,
            ),
            visual(
                GizmoHandle3d::RotateView,
                GizmoShape3d::Ring {
                    center: at(72.0, 51.5, 0.5),
                    normal: -mapping.ray(Vec2::ZERO).unwrap().direction(),
                    radius: 0.75,
                },
                GREEN,
            ),
            visual(
                GizmoHandle3d::ScaleUniform,
                GizmoShape3d::Cube {
                    center: at(72.0, 80.5, 0.5),
                    half_extent: 0.5,
                    rotation: Quat::from_rotation_x(-FRAC_PI_4),
                    shaft_origin: None,
                },
                BLUE,
            ),
        ],
        0.25,
    );
    primitives.push(OverlayPrimitive3d::Line {
        from: at(-16.5, 95.5, 0.05),
        to: at(160.5, 95.5, 0.05),
        stroke: OverlayStroke::new(Color::rgb(1.0, 0.0, 1.0), 2.0),
        depth: DepthMode3d::AlwaysOnTop,
    });
    OverlayFrame3d {
        primitives,
        ..Default::default()
    }
}

/// A 3D view with known reverse-Z depths. The X4 path uses a real multisampled attachment and
/// the stock closest-sample resolve. Only the fourth sample is covered in that path.
struct WallPass {
    samples: u32,
    wall: Option<wgpu::RenderPipeline>,
    resolve: Option<wgpu::RenderPipeline>,
}

impl RenderViewPass for WallPass {
    fn plan(
        &self,
        graph: &mut ViewGraph<'_>,
        _view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        let color = graph.next_version(graph.scene_color());
        let depth_descriptor = PooledTextureDescriptor::target(graph.extent(), DEPTH_FORMAT);
        let depth = graph.transient(
            nara_render_core::gpu::GraphResourceKey::new("test.wall", "depth"),
            PooledTextureDescriptor {
                sample_count: self.samples,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..depth_descriptor
            },
        );
        let draw = PassId("test.wall.draw");
        let view_depth = if self.samples == 4 {
            let msaa = graph.transient(
                nara_render_core::gpu::GraphResourceKey::new("test.wall", "msaa_color"),
                PooledTextureDescriptor {
                    sample_count: 4,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    ..PooledTextureDescriptor::target(graph.extent(), graph.format())
                },
            );
            let resolved = graph.transient(
                nara_render_core::gpu::GraphResourceKey::new("test.wall", "resolved_depth"),
                depth_descriptor,
            );
            graph.add_pass(
                draw,
                nara_render_core::gpu::ViewStepId::new("draw"),
                &[],
                &[color, depth, msaa],
            );
            graph.add_pass(
                PassId("test.wall.resolve"),
                nara_render_core::gpu::ViewStepId::new("resolve"),
                &[depth],
                &[resolved],
            );
            resolved
        } else {
            graph.add_pass(
                draw,
                nara_render_core::gpu::ViewStepId::new("draw"),
                &[],
                &[color, depth],
            );
            depth
        };
        graph.set_view_depth(view_depth);
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: nara_render_core::gpu::ViewStepId,
        bindings: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if step == nara_render_core::gpu::ViewStepId::new("resolve") {
            let source = bindings
                .read(nara_render_core::gpu::GraphResourceKey::new(
                    "test.wall",
                    "depth",
                ))?
                .target;
            let output = bindings
                .write(nara_render_core::gpu::GraphResourceKey::new(
                    "test.wall",
                    "resolved_depth",
                ))?
                .target;
            let pipeline = self
                .resolve
                .get_or_insert_with(|| depth_resolve(context.device));
            let binding = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(source.view),
                    }],
                });
            let mut pass = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    depth_stencil_attachment: Some(depth_attachment(
                        output.view,
                        wgpu::StoreOp::Store,
                    )),
                    ..Default::default()
                });
            set_viewport(&mut pass, view.viewport);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &binding, &[]);
            pass.draw(0..3, 0..1);
            return Ok(());
        }

        let color = bindings
            .write(nara_render_core::gpu::GraphResourceKey::SCENE_COLOR)?
            .target;
        let depth = bindings
            .write(nara_render_core::gpu::GraphResourceKey::new(
                "test.wall",
                "depth",
            ))?
            .target;
        let msaa = self.samples == 4;
        let raster = if msaa {
            bindings
                .write(nara_render_core::gpu::GraphResourceKey::new(
                    "test.wall",
                    "msaa_color",
                ))?
                .target
        } else {
            color
        };
        let pipeline = self
            .wall
            .get_or_insert_with(|| wall_pipeline(context.device, color.format, self.samples));
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: raster.view,
                    depth_slice: None,
                    resolve_target: msaa.then_some(color.view),
                    ops: wgpu::Operations {
                        load: if msaa || matches!(view.load, ViewLoadOp::Clear(_)) {
                            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: if msaa {
                            wgpu::StoreOp::Discard
                        } else {
                            wgpu::StoreOp::Store
                        },
                    },
                })],
                depth_stencil_attachment: Some(depth_attachment(depth.view, wgpu::StoreOp::Store)),
                ..Default::default()
            });
        let viewport = view.viewport;
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.draw(0..3, 0..1);
        let left = viewport.physical_width / 2;
        pass.set_scissor_rect(
            viewport.physical_x + left,
            viewport.physical_y,
            viewport.physical_width - left,
            viewport.physical_height,
        );
        pass.draw(0..3, 1..2);
        Ok(())
    }
}

fn depth_attachment(
    view: &wgpu::TextureView,
    store: wgpu::StoreOp,
) -> wgpu::RenderPassDepthStencilAttachment<'_> {
    wgpu::RenderPassDepthStencilAttachment {
        view,
        depth_ops: Some(wgpu::Operations {
            load: wgpu::LoadOp::Clear(0.0),
            store,
        }),
        stencil_ops: None,
    }
}

fn write_depth() -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format: DEPTH_FORMAT,
        depth_write_enabled: Some(true),
        depth_compare: Some(wgpu::CompareFunction::Always),
        stencil: Default::default(),
        bias: Default::default(),
    }
}

fn wall_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    samples: u32,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            r#"
@vertex
fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) side: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4f(uv * 2.0 - 1.0, select(0.25, 0.75, side != 0u), 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4f {
    return vec4f(0.0, 0.0, 0.0, 1.0);
}
"#.into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: Some(write_depth()),
        multisample: wgpu::MultisampleState {
            count: samples,
            mask: if samples == 4 { 0b1000 } else { !0 },
            alpha_to_coverage_enabled: false,
        },
        multiview_mask: None,
        cache: None,
    })
}

fn depth_resolve(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_fullscreen"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_depth"),
            compilation_options: Default::default(),
            targets: &[],
        }),
        primitive: Default::default(),
        depth_stencil: Some(write_depth()),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn wait(gpu: &GpuContext, submission: Option<wgpu::SubmissionIndex>) {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(WAIT),
        })
        .unwrap();
}

fn read(gpu: &GpuContext, texture: &wgpu::Texture) -> Vec<[u8; 4]> {
    let readback = TextureReadback::new(gpu, texture.size());
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    readback.copy(&mut encoder, texture);
    let submission = gpu.queue().submit([encoder.finish()]);
    readback.pixels(gpu, submission)
}

#[derive(Clone)]
struct TextureReadback<const BYTES: usize> {
    buffer: wgpu::Buffer,
    size: wgpu::Extent3d,
    row: u32,
}

impl<const BYTES: usize> TextureReadback<BYTES> {
    fn new(gpu: &GpuContext, size: wgpu::Extent3d) -> Self {
        let row = (size.width * BYTES as u32).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row) * u64::from(size.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self { buffer, size, row }
    }

    fn copy(&self, encoder: &mut wgpu::CommandEncoder, texture: &wgpu::Texture) {
        assert_eq!(texture.size(), self.size);
        assert!(texture.usage().contains(wgpu::TextureUsages::COPY_SRC));
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(self.row),
                    ..Default::default()
                },
            },
            self.size,
        );
    }

    fn pixels(
        &self,
        gpu: &GpuContext,
        submission: Option<wgpu::SubmissionIndex>,
    ) -> Vec<[u8; BYTES]> {
        let (mapped, received) = mpsc::channel();
        let slice = self.buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
        wait(gpu, submission);
        received.recv_timeout(WAIT).unwrap().unwrap();
        let width = self.size.width as usize * BYTES;
        let pixels = slice
            .get_mapped_range()
            .unwrap()
            .chunks_exact(self.row as usize)
            .flat_map(|row| row[..width].as_chunks::<BYTES>().0.iter())
            .copied()
            .collect();
        self.buffer.unmap();
        pixels
    }
}

fn rgba16(pixel: [u8; 8]) -> [f32; 4] {
    std::array::from_fn(|channel| {
        let bits = u32::from(u16::from_le_bytes([
            pixel[channel * 2],
            pixel[channel * 2 + 1],
        ]));
        let sign = (bits & 0x8000) << 16;
        let exponent = (bits >> 10) & 0x1f;
        let fraction = bits & 0x03ff;
        match exponent {
            // Subnormal binary16 values are multiples of 2^-24.
            0 => f32::from_bits(sign | 0x33800000) * fraction as f32,
            31 => f32::from_bits(sign | 0x7f800000 | (fraction << 13)),
            _ => f32::from_bits(sign | ((exponent + 112) << 23) | (fraction << 13)),
        }
    })
}
