//! Offscreen integration test registered under the native mesh GPU group.
use crate::{
    mesh2d::{DynamicBlend2d, DynamicDraw2d, DynamicMesh2d, DynamicVertex2d},
    prelude::*,
};
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{
    Color, Vec2, Vec4,
    geom2d::{LineCap2d, LineJoin2d, Path2d, StrokeStyle2d},
    spline::BezierKnot2d,
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_data::CameraProjection;
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig, RenderThreadingMode};
use nara_scene::{
    Spline2d,
    spatial::{ChildOf, SpatialPlugin, Transform},
};
use std::time::Duration;

fn vector() -> VectorShape2d {
    let mut path = Path2d::from_polygon(
        &[
            (0., 0.),
            (240., 0.),
            (240., 80.),
            (180., 80.),
            (180., 150.),
            (0., 150.),
        ]
        .map(Vec2::from),
        true,
    )
    .unwrap();
    path.move_to(Vec2::new(48., 45.)).unwrap();
    path.line_to(Vec2::new(48., 105.)).unwrap();
    path.line_to(Vec2::new(106., 105.)).unwrap();
    path.cubic_to(
        Vec2::new(150., 105.),
        Vec2::new(150., 45.),
        Vec2::new(106., 45.),
    )
    .unwrap();
    path.close().unwrap();
    let stroke = StrokeStyle2d {
        width: 5.,
        join: LineJoin2d::Round,
        cap: LineCap2d::Round,
        dash_pattern: vec![14., 10.],
        ..Default::default()
    };
    VectorShape2d::new(
        path,
        PathStyle2d {
            fill: Some([0.035, 0.55, 0.62, 1.]),
            stroke: Some((stroke, [0.58, 1., 0.87, 1.])),
            ..Default::default()
        },
    )
}

fn spline(points: &[(f32, f32)], closed: bool) -> Spline2d {
    let knots: Vec<_> = points
        .iter()
        .map(|&p| {
            let position = Vec2::from(p);
            BezierKnot2d {
                position,
                handle_in: position,
                handle_out: position,
            }
        })
        .collect();
    Spline2d::try_bezier(knots, closed).unwrap()
}
fn island() -> Spline2d {
    spline(
        &[
            (-140., 0.),
            (-108., -54.),
            (-50., -76.),
            (65., -66.),
            (133., -22.),
            (150., 37.),
            (70., 66.),
            (8., 37.),
            (-82., 78.),
        ],
        true,
    )
}
fn terrain() -> SplineTerrain2d {
    SplineTerrain2d {
        profile: TerrainProfile2d {
            fill_tint: Color::rgb(0.24, 0.115, 0.36),
            edges: vec![TerrainEdgeRange2d {
                min_angle_deg: 40.,
                max_angle_deg: 145.,
                thickness: 13.,
                offset: 0.,
                uv_scale: 0.01,
                sprite_region: None,
                priority: 1,
            }],
            ..Default::default()
        },
        generate_collider: true,
        generate_occluder: true,
        ..Default::default()
    }
}

const W: u32 = 800;
const H: u32 = 520;

fn ribbons(world: &mut nara_ecs::World) {
    let texture = add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![128, 128, 128, 255],
        )
        .unwrap(),
    )
    .unwrap();
    let mut mesh = DynamicMesh2d::default();
    mesh.begin_write();
    for band in 0..2 {
        for i in 0..=64 {
            let u = i as f32 / 64.;
            let t = u * 2. - 1.;
            let y = (t * std::f32::consts::PI).sin() * 51. * if band == 0 { 1. } else { -1. };
            let width = 29. * (1. - t * t) + 1.;
            let (color, dark) = if band == 0 {
                ([1., 0.12, 0.36, 0.9], [0.32, 0.03, 0.38, 0.])
            } else {
                ([0.03, 0.53, 1., 0.9], [0.08, 0.49, 0.61, 0.])
            };
            let rail = |v: f32| DynamicVertex2d {
                position: [-200. + t * 158., y - 130. + (v * 2. - 1.) * width],
                uv: [u, v],
                color,
                dark_color: dark,
            };
            mesh.extend_vertices(&[rail(0.), rail(1.)]);
            if i > 0 {
                let base = band * 130 + 2 * (i - 1);
                mesh.extend_indices(&[0, 2, 1, 1, 2, 3].map(|v| base + v));
            }
        }
        let mut draw = DynamicDraw2d::new(texture, band * 384, 384);
        draw.two_color = true;
        draw.blend = DynamicBlend2d::Additive;
        mesh.push_draw(draw);
    }
    mesh.finish_write().unwrap();
    world.spawn(mesh);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn forcing_scenario_2() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
        Mesh2dPlugin,
        SplineTerrain2dPlugin,
    ))
    .unwrap();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(W, H).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(target.image()))
            .try_with_projection(CameraProjection::Orthographic {
                height: H as f32,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            })
            .unwrap()
            .with_clear_color(Color::rgb(0.006, 0.012, 0.035)),
    );
    world.spawn((island(), terrain(), Transform::from_xy(-200., 130.)));
    world.spawn((vector(), Transform::from_xy(80., 55.)));
    ribbons(world);
    let group = world
        .spawn(CanvasGroup2d::default().with_opacity(0.88))
        .id();
    for (x, primitive, color) in [
        (
            102.,
            SdfPrimitive2d::RoundedRect {
                size: Vec2::new(132., 112.),
                radii: Vec4::new(38., 12., 38., 12.),
            },
            Color::rgb(0.13, 0.23, 0.95),
        ),
        (
            292.,
            SdfPrimitive2d::Star {
                outer_radius: 74.,
                inner_radius: 38.,
                points: 5,
            },
            Color::rgb(1., 0.37, 0.04),
        ),
    ] {
        let quad_size = Vec2::splat(202.);
        let material = sdf_shape(SdfShapeParams {
            shape: SdfShape2d {
                primitive,
                fill_color: color,
                stroke_width: 4.,
                stroke_color: Color::rgb(1., 0.92, 0.76),
                ..Default::default()
            },
            quad_size,
            glow_radius: 20.,
            glow_color: Color { a: 0.48, ..color },
        })
        .unwrap();
        world.spawn((
            ChildOf(group),
            Transform::from_xy(x, -130.),
            Sprite::from_color(quad_size, Color::WHITE),
            material,
        ));
    }
    let backend = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else if cfg!(windows) {
        wgpu::Backends::DX12
    } else {
        wgpu::Backends::VULKAN
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!("{:?} {}", info.backend, info.name);
    let mut runner =
        OffscreenRunner::new(gpu, app, Some(target), OffscreenRunnerConfig::default()).unwrap();
    runner
        .set_threading_mode(RenderThreadingMode::Pipelined)
        .unwrap();
    for _ in 0..3 {
        runner.step_pipelined(Duration::from_millis(16)).unwrap();
        assert_eq!(
            runner.threading_status().effective,
            RenderThreadingMode::Pipelined
        );
    }
    let frame = runner.flush_and_sync().unwrap().unwrap();
    assert_eq!(
        frame.report.threading_status.effective,
        RenderThreadingMode::Pipelined
    );
    assert_ne!(
        runner.worker_thread_id().unwrap(),
        std::thread::current().id()
    );
    let pixels = runner.readback_primary(&frame).unwrap();
    if let Some(dir) = std::env::var_os("NARA_SHAPES_ARTIFACT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        runner
            .write_primary_png(
                &frame,
                std::path::PathBuf::from(dir).join("forcing_scenario_2.png"),
            )
            .unwrap();
    }
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let offset = (y * W as usize + x) * 4;
        pixels[offset..offset + 4].try_into().unwrap()
    };
    let check = |x, y, expected: [u8; 3], tolerance: u8| {
        let actual = pixel(x, y);
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, e)| a.abs_diff(e) <= tolerance),
            "({x},{y}) actual {actual:?} expected {expected:?}"
        );
    };
    check(200, 130, [134, 95, 162], 3);
    check(118, 52, [255; 3], 3);
    check(520, 130, [53, 196, 206], 3);
    assert_eq!(pixel(563, 130), pixel(1, 1)); // hole
    assert_eq!(pixel(693, 98), pixel(1, 1)); // notch
    check(487, 204, [200, 255, 240], 4); // round dash
    check(499, 204, [53, 196, 206], 4); // gap
    check(200, 390, [211, 194, 255], 5); // additive overlap with both dark tints
    check(502, 390, [95, 125, 236], 4);
    check(570, 390, [241, 233, 214], 6);
    let glow = pixel(580, 390);
    assert!(glow[2] > 90 && glow[2] < 170, "glow {glow:?}");
    check(692, 390, [241, 155, 56], 5);
    assert_eq!(pixel(755, 333), pixel(1, 1));
    drop(frame);
    runner.finish().unwrap();
}
