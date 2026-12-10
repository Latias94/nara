#![cfg(not(target_arch = "wasm32"))]

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    Camera3d, EnvironmentMap, Mesh3d, Projection3d, ReflectionCapture3d, ReflectionCaptureMode,
    ReflectionProbe3d, Render3dPlugin, RenderLayers, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget,
    gpu::{
        OffscreenRunner, OffscreenRunnerConfig, RenderFrameOutput, post_process::HdrSettings,
        write_rgba8_png,
    },
    graph::PassId,
};
use nara_scene::spatial::{Spatial3dPlugin, SpatialPlugin, Transform3d};

const EXTENT: Extent2d = Extent2d {
    width: 96,
    height: 96,
};
const CAPTURE_LAYER: RenderLayers = RenderLayers::layer(5);
const MIRROR_HIT: u32 = 80;
const SPHERE_HIT: u32 = 27;

fn emissive(color: Vec3) -> StandardMaterial {
    StandardMaterial::from_color(Color::BLACK).emissive(color * 4.0)
}

fn change(runner: &mut OffscreenRunner, mutate: impl FnOnce(&mut World)) {
    let result = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(mutate))
        .unwrap();
    assert!(result.post_operation_fault.is_none());
}

fn read(runner: &OffscreenRunner, output: &RenderFrameOutput, image: RenderImagePacket) -> Vec<u8> {
    runner.readback_target(output, image.image()).unwrap()
}

fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
    let index = ((y * EXTENT.width + x) * 4) as usize;
    rgba[index..index + 4].try_into().unwrap()
}

fn assert_color(pixel: [u8; 4], channel: usize) {
    assert!(
        pixel[channel] > 160,
        "expected channel {channel} at {pixel:?}"
    );
    for (index, value) in pixel[..3].iter().enumerate() {
        if index != channel {
            assert!(*value < 24, "expected channel {channel} at {pixel:?}");
        }
    }
}

fn capture(name: &str, rgba: &[u8]) {
    if let Some(directory) = std::env::var_os("NARA_REFLECTION_CAPTURE_DIR") {
        let path = std::path::PathBuf::from(directory).join(format!("{name}.png"));
        write_rgba8_png(path, EXTENT.width, EXTENT.height, rgba).unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn dynamic_probe_publishes_six_faces_per_cube_across_targets_without_steady_allocations() {
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        RenderPlugin::default(),
        Render3dPlugin,
    ))
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(HdrSettings::default());
    let secondary =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap();
    world.resource_mut::<RenderImageTargets>().insert(secondary);
    for image in [primary, secondary] {
        world.spawn((
            Camera3d {
                target: RenderTarget::Image(image.image()),
                projection: Projection3d::Orthographic {
                    viewport_height: 4.0,
                    near: 0.1,
                    far: 12.0,
                },
                clear_color: Some(Color::rgba(0.015, 0.025, 0.045, 1.0)),
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::Z * 5.0),
        ));
    }
    let chrome = StandardMaterial::metal(Color::WHITE, 0.055);
    world.spawn((
        Mesh3d(geometry::quad(Vec2::new(3.8, 0.75)).unwrap()),
        Transform3d::default(),
        chrome.clone(),
    ));
    // The sphere center projects to (80.5, 25.5). Two pixels below it, the
    // front normal reflects toward the same emitter as the flat receiver.
    world.spawn((
        Mesh3d(geometry::icosphere(0.55, 3).unwrap()),
        Transform3d::from_translation(Vec3::new(65.0 / 48.0, 0.9375, 0.35)),
        chrome,
    ));
    let mesh = geometry::cuboid(Vec3::new(0.7, 1.0, 0.35)).unwrap();
    let emitter = world
        .spawn((
            Mesh3d(mesh.clone()),
            Transform3d::from_translation(Vec3::new(0.95, 0.0, 3.0)),
            CAPTURE_LAYER,
            emissive(Vec3::X),
        ))
        .id();
    // This occluder matches the reflected direction but belongs to a different layer.
    world.spawn((
        Mesh3d(mesh),
        Transform3d::from_translation(Vec3::new(0.55, 0.0, 2.0)),
        RenderLayers::layer(6),
        emissive(Vec3::Y),
    ));
    let authored = EnvironmentMap::cubemap(1, std::array::from_fn(|_| vec![[0.0; 3]])).unwrap();
    let mut settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 });
    settings.resolution = 64;
    settings.far = 8.0;
    settings.capture_layers = CAPTURE_LAYER;
    let probe = world
        .spawn((
            ReflectionProbe3d::new(authored, Vec3::splat(3.0)),
            settings,
            Transform3d::from_translation(Vec3::Z * 0.75),
            CAPTURE_LAYER,
            Mesh3d(geometry::cuboid(Vec3::splat(0.8)).unwrap()),
            emissive(Vec3::Y).double_sided(true),
        ))
        .id();
    let mut runner = builder.start().unwrap();

    for frame in 1..=12 {
        if frame == 7 {
            change(&mut runner, |world| {
                *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::Z)
            });
        }
        let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
        for image in [primary, secondary] {
            assert!(
                output
                    .report
                    .pass_ids(RenderFrameTarget::Image(image))
                    .contains(&PassId("3d.probe_capture"))
            );
        }
        let primary_pixels = read(&runner, &output, primary);
        assert_eq!(
            primary_pixels,
            read(&runner, &output, secondary),
            "frame {frame}"
        );
        for y in [EXTENT.height / 2, SPHERE_HIT] {
            let reflected = pixel(&primary_pixels, MIRROR_HIT, y);
            match frame {
                1..=5 => assert_eq!(reflected, [0, 0, 0, 255], "frame {frame}, row {y}"),
                6..=11 => assert_color(reflected, 0),
                _ => assert_color(reflected, 2),
            }
        }
        let outside = pixel(
            &primary_pixels,
            EXTENT.width - MIRROR_HIT,
            EXTENT.height / 2,
        );
        assert!(
            outside[..3].iter().all(|&channel| channel <= 3),
            "frame {frame}: {outside:?}"
        );
        match frame {
            5 => capture("probe-frame-5", &primary_pixels),
            6 => capture("probe-frame-6", &primary_pixels),
            12 => capture("probe-frame-12", &primary_pixels),
            _ => {}
        }
        if frame >= 7 {
            let work = output.report.work;
            assert_eq!(work.created_buffer_calls, 0, "frame {frame}: {work:?}");
            assert_eq!(work.created_texture_calls, 0, "frame {frame}: {work:?}");
        }
    }

    change(&mut runner, |world| {
        world.get_mut::<ReflectionCapture3d>(probe).unwrap().mode = ReflectionCaptureMode::OnDemand;
        *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::Y);
    });
    let idle = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_color(
        pixel(&read(&runner, &idle, primary), MIRROR_HIT, SPHERE_HIT),
        2,
    );
    change(&mut runner, |world| {
        world
            .get_mut::<ReflectionCapture3d>(probe)
            .unwrap()
            .refresh()
    });
    let refreshed = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_color(
        pixel(&read(&runner, &refreshed, primary), MIRROR_HIT, SPHERE_HIT),
        1,
    );
}
