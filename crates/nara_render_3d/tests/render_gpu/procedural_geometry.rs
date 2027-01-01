use nara_core::{Vec2, Vec3};
use nara_scene::spline::{CatmullRomKind, Spline3d};

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_renders_all_procedural_meshes() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_core::Color;
    use nara_render_3d::geometry::{extrude, lathe, tube_along_spline};
    use nara_render_3d::{Camera, CameraProjection, Mesh3d, Render3dCorePlugin, StandardMaterial};
    use nara_render_core::{
        Extent2d, RenderFrameTarget, RenderPlugin, RenderTarget, gpu::post_process::HdrSettings,
    };
    use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
    use nara_scene::spatial::{SpatialPlugin, Transform};

    let gpu = crate::offscreen_gpu();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let extent = Extent2d::new(192, 72).unwrap();
    let config = OffscreenRunnerConfig {
        warmup_frames: 2,
        assert_zero_steady_allocations: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config).unwrap();
    let image = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        HdrSettings::linear(),
        Camera {
            target: RenderTarget::Image(image.image()),
            projection: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 2.0,
                near: 0.1,
                far: 10.0,
            },
            ..Camera::pbr_3d()
        },
        Transform::from_translation(4.0 * Vec3::Z),
    ));
    let spline = Spline3d::try_catmull_rom(
        [
            Vec3::new(-0.44, -0.32, 0.0),
            Vec3::new(0.0, 0.35, 0.1),
            Vec3::new(0.44, -0.32, 0.2),
        ],
        CatmullRomKind::Centripetal,
        false,
    )
    .unwrap();
    let [tube, turned, plate] = [
        tube_along_spline(&spline, 0.11, 24, 12, true).unwrap(),
        lathe(
            &[
                Vec2::new(0.0, -0.55),
                Vec2::new(0.44, -0.31),
                Vec2::new(0.28, 0.2),
                Vec2::new(0.4, 0.43),
                Vec2::new(0.0, 0.54),
            ],
            36,
        )
        .unwrap(),
        extrude(
            &[
                Vec2::new(-0.45, -0.47),
                Vec2::new(0.45, -0.47),
                Vec2::new(0.45, -0.14),
                Vec2::new(-0.08, -0.14),
                Vec2::new(-0.08, 0.47),
                Vec2::new(-0.45, 0.47),
            ],
            0.24,
        )
        .unwrap(),
    ];
    for (mesh, x, color) in [
        (tube, -1.65, Color::rgb(1.0, 0.10, 0.07)),
        (turned, 0.0, Color::rgb(0.06, 1.0, 0.10)),
        (plate, 1.65, Color::rgb(0.06, 0.10, 1.0)),
    ] {
        world.spawn((
            Mesh3d::from_mesh(mesh),
            StandardMaterial::unlit(color),
            Transform::from_translation(Vec3::X * x),
        ));
    }

    let mut runner = builder.start().unwrap();
    let output = runner.step_frames(4, Duration::from_millis(16)).unwrap();
    assert_eq!(
        output
            .report
            .world_instances(RenderFrameTarget::Image(image)),
        3
    );
    let rgba = runner.readback_primary(&output).unwrap();
    let mut covered = [0; 3];
    for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
        let region = (index % extent.width as usize) / 64;
        if pixel[region] > 210 && (0..3).all(|ch| ch == region || pixel[ch] < 120) {
            covered[region] += 1;
        }
    }
    assert!(
        covered.iter().all(|&area| area > 120),
        "missing visible geometry: {covered:?}"
    );
    if let Some(path) = std::env::var_os("NARA_PROCEDURAL_GEOMETRY_PNG") {
        runner.write_primary_png(&output, path).unwrap();
    }
    runner.finish().unwrap();
}
