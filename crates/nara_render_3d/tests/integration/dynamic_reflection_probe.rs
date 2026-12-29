use std::{
    future::Future,
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use nara_app::{App, FixedTime};
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, Assets, allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, ShadingModel3d,
        TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    Camera, CameraProjection, EnvironmentMap, LodGroup3d, LodLevel3d, Mesh3d, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, NotShadowCaster, ReflectionCapture3d,
    ReflectionCaptureMode, ReflectionProbe3d, Render3dCorePlugin, RenderLayers, SsrSettings,
    StandardMaterial, TaaSettings, geometry,
};
use nara_render_core::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget,
    gpu::{
        GpuContext, GpuDeviceErrors, GpuDeviceRequirements, RenderFrameOutput, ScreenFadeSettings,
        post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig, write_rgba8_png};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{ChildOf, OriginExempt, SpatialPlugin, Transform},
};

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
fn dynamic_probe_keeps_six_face_and_on_demand_captures_across_rebases() {
    check_dynamic_probe_rebases(false);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn origin_exempt_dynamic_probe_keeps_six_face_and_on_demand_captures_across_rebases() {
    check_dynamic_probe_rebases(true);
}

fn check_dynamic_probe_rebases(origin_exempt: bool) {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    let anchor_position = Vec3::X * 4096.0;
    let base = if origin_exempt {
        Vec3::ZERO
    } else {
        anchor_position
    };
    let mut scene = world.spawn_empty();
    if origin_exempt {
        scene.insert(OriginExempt);
    }
    let scene_root = scene.id();
    let anchor = world
        .spawn((
            FloatingOrigin3d,
            Transform::from_translation(anchor_position),
        ))
        .id();
    let secondary =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap();
    world.resource_mut::<RenderImageTargets>().insert(secondary);
    for image in [primary, secondary] {
        world.spawn((
            ChildOf(scene_root),
            HdrSettings::linear(),
            Camera {
                target: RenderTarget::Image(image.image()),
                projection: CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 4.0,
                    near: 0.1,
                    far: 12.0,
                },
                clear_color: Some(Color::rgba(0.015, 0.025, 0.045, 1.0)),
                ..Camera::pbr_3d()
            },
            Transform::from_translation(base + Vec3::Z * 5.0),
        ));
    }
    let chrome = StandardMaterial::metal(Color::WHITE, 0.055);
    world.spawn((
        ChildOf(scene_root),
        Mesh3d::from_mesh(geometry::quad(Vec2::new(3.8, 0.75)).unwrap()),
        Transform::from_translation(base),
        chrome.clone(),
    ));
    // The sphere center projects to (80.5, 25.5). Two pixels below it, the
    // front normal reflects toward the same emitter as the flat receiver.
    world.spawn((
        ChildOf(scene_root),
        Mesh3d::from_mesh(geometry::icosphere(0.55, 3).unwrap()),
        Transform::from_translation(base + Vec3::new(65.0 / 48.0, 0.9375, 0.35)),
        chrome,
    ));
    let mesh = geometry::cuboid(Vec3::new(0.7, 1.0, 0.35)).unwrap();
    let emitter = world
        .spawn((
            ChildOf(scene_root),
            Mesh3d::from_mesh(mesh.clone()),
            Transform::from_translation(base + Vec3::new(0.95, 0.0, 3.0)),
            CAPTURE_LAYER,
            emissive(Vec3::X),
        ))
        .id();
    // This occluder matches the reflected direction but belongs to a different layer.
    world.spawn((
        ChildOf(scene_root),
        Mesh3d::from_mesh(mesh),
        Transform::from_translation(base + Vec3::new(0.55, 0.0, 2.0)),
        RenderLayers::layer(6),
        emissive(Vec3::Y),
    ));
    let mut settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 });
    settings.resolution = 64;
    settings.far = 8.0;
    settings.capture_layers = CAPTURE_LAYER;
    let (dynamic, capture_settings) = ReflectionProbe3d::dynamic(Vec3::splat(3.0), settings);
    let probe = world
        .spawn((
            ChildOf(scene_root),
            dynamic,
            capture_settings,
            Transform::from_translation(base + Vec3::Z * 0.75),
            CAPTURE_LAYER.with(0),
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.8)).unwrap()),
            emissive(Vec3::Y).double_sided(true),
            // Capture radiance must bypass camera effects even if the probe carries them.
            ScreenFadeSettings {
                enabled: true,
                color: Color::BLACK,
                alpha: 1.0,
            },
            SsrSettings::default(),
            TaaSettings::default(),
        ))
        .id();
    let mut runner = builder.start().unwrap();

    for frame in 1..=12 {
        if frame == 4 {
            change(&mut runner, |world| {
                world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
            });
        }
        if frame == 7 {
            change(&mut runner, |world| {
                *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::Z)
            });
        }
        let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            runner
                .runtime()
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            u64::from(frame >= 4)
        );
        let passes = output.report.pass_ids(RenderFrameTarget::Image(primary));
        assert!(passes.contains(&PassId("3d.probe_capture")));
        assert!(!passes.contains(&PassId("nara.3d.ssr")));
        assert!(!passes.contains(&PassId("nara.3d.taa")));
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
        if [5, 6, 12].contains(&frame) {
            let name = if origin_exempt {
                "exempt-probe"
            } else {
                "probe"
            };
            capture(&format!("{name}-frame-{frame}"), &primary_pixels);
        }
        if frame >= 7 {
            let work = output.report.work;
            assert_eq!(work.created_buffer_calls, 0, "frame {frame}: {work:?}");
            assert_eq!(
                work.created_texture_calls,
                if frame == 7 { 2 } else { 0 },
                "only the first face of the next capture cycle rebuilds color and depth: frame {frame}: {work:?}"
            );
        }
    }

    change(&mut runner, |world| {
        world.get_mut::<ReflectionCapture3d>(probe).unwrap().mode = ReflectionCaptureMode::OnDemand;
        *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::Y);
        world.get_mut::<Transform>(anchor).unwrap().translation = -anchor_position;
    });
    let idle = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !idle
            .report
            .pass_ids(RenderFrameTarget::Image(primary))
            .contains(&PassId("3d.probe_capture"))
    );
    assert_eq!(
        runner
            .runtime()
            .world()
            .resource::<WorldOriginOffset3d>()
            .generation,
        2
    );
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
    change(&mut runner, |world| {
        let mut replacement = settings;
        replacement.mode = ReflectionCaptureMode::OnDemand;
        replacement.refresh();
        world
            .entity_mut(probe)
            .remove::<ReflectionCapture3d>()
            .insert(replacement);
        *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::X);
    });
    let replaced = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_color(
        pixel(&read(&runner, &replaced, primary), MIRROR_HIT, SPHERE_HIT),
        0,
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn moving_capture_publishes_across_eviction_and_retains_the_completed_origin() {
    // Exactly two atlas slots. The middle target occupies both, and the first and last
    // targets share a dynamic probe which must survive that eviction twice per frame.
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Some(GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_texture_array_layers: 12,
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .unwrap();
    assert_eq!(gpu.device().limits().max_texture_array_layers, 12);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let images = [
        primary,
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap(),
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap(),
    ];
    let cube = |color: Vec3| {
        EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![color.to_array()])).unwrap()
    };
    for (index, image) in images.into_iter().enumerate() {
        world.resource_mut::<RenderImageTargets>().insert(image);
        let mut camera = world.spawn((
            HdrSettings::linear(),
            Camera {
                target: RenderTarget::Image(image.image()),
                projection: CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 4.0,
                    near: 0.1,
                    far: 12.0,
                },
                clear_color: Some(Color::BLACK),
                ..Camera::pbr_3d()
            },
            Transform::from_translation(Vec3::new(if index == 1 { 20.0 } else { 0.0 }, 0.0, 5.0)),
        ));
        if index == 1 {
            camera.insert(cube(Vec3::Y));
        } else {
            camera.insert(cube(Vec3::ZERO));
        }
    }
    for x in [0.0, 20.0] {
        world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(3.8, 1.0)).unwrap()),
            Transform::from_translation(Vec3::X * x),
            StandardMaterial::metal(Color::WHITE, 0.045),
        ));
    }
    world.spawn((
        ReflectionProbe3d::new(cube(Vec3::Z), Vec3::splat(3.0)),
        Transform::from_translation(Vec3::new(20.0, 0.0, 0.75)),
    ));
    let mut settings =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 });
    settings.resolution = 64;
    settings.far = 8.0;
    settings.capture_layers = CAPTURE_LAYER;
    let probe = world
        .spawn((
            ReflectionProbe3d::new(cube(Vec3::ZERO), Vec3::splat(3.0)),
            settings,
            Transform::from_translation(Vec3::Z * 0.75),
        ))
        .id();
    let emitter = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.38, 1.0, 0.25)).unwrap()),
            Transform::from_translation(Vec3::new(0.95, 0.0, 3.0)),
            CAPTURE_LAYER,
            emissive(Vec3::X),
        ))
        .id();
    let mut runner = builder.start().unwrap();
    for frame in 1..=12 {
        change(&mut runner, |world| {
            // Hold the 6-face cycle at the first origin, yet the box continues to move.
            world.get_mut::<Transform>(probe).unwrap().translation.x = (frame - 1) as f32 * 0.045;
            if frame == 7 {
                *world.get_mut::<StandardMaterial>(emitter).unwrap() = emissive(Vec3::Z);
            }
        });
        let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            output
                .images
                .iter()
                .map(|(image, _)| *image)
                .collect::<Vec<_>>(),
            images
        );
        let a = read(&runner, &output, images[0]);
        assert_eq!(
            a,
            read(&runner, &output, images[2]),
            "same-submission eviction on frame {frame}"
        );
        let b = read(&runner, &output, images[1]);
        assert_color(pixel(&b, 48, 48), 2);
        let hit = pixel(&a, 72, EXTENT.height / 2);
        match frame {
            1..=5 => assert_eq!(hit, [0, 0, 0, 255], "frame {frame}"),
            6..=11 => assert_color(hit, 0),
            _ => assert_color(hit, 2),
        }
        if [6, 7, 12].contains(&frame) {
            capture(&format!("moving-probe-frame-{frame}"), &a);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn pso_capture_selects_probe_only_lod_and_batches_visible_multimeshes() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap();
    let image = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        HdrSettings::linear(),
        Camera {
            target: RenderTarget::Image(image.image()),
            projection: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 15.0,
            },
            clear_color: Some(Color::BLACK),
            ..Camera::pbr_3d()
        },
        Transform::from_translation(Vec3::Z * 5.0),
    ));
    let mirror = Mesh3d::from_mesh(geometry::quad(Vec2::splat(3.8)).unwrap());
    world.spawn((
        mirror,
        StandardMaterial::metal(Color::WHITE, 0.045),
        Transform::default(),
    ));
    let sky = EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.0; 3]])).unwrap();
    let mut probe = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    probe.resolution = 64;
    probe.capture_layers = CAPTURE_LAYER;
    probe.far = 6.0;
    world.spawn((
        ReflectionProbe3d::new(sky, Vec3::splat(4.0)),
        probe,
        Transform::from_translation(Vec3::Z * 0.75),
    ));

    let mesh: nara_asset::Handle<MeshAsset> = allocate_anonymous_handle().unwrap();
    let box_mesh = geometry::cuboid(Vec3::new(0.7, 0.85, 0.3)).unwrap();
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(mesh, (*box_mesh).clone());
    let lod_material = emissive(Vec3::X).0;
    world.spawn((
        LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(3.25),
                mesh: mesh.into(),
                material: Some(lod_material),
            }],
            ..Default::default()
        },
        CAPTURE_LAYER,
        NotShadowCaster,
        Transform::from_translation(Vec3::new(0.0, 0.0, 3.0)),
    ));
    let instances = MultiMesh3dInstances::new(
        (0..256)
            .map(|index| MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::Y * (index as f32 / 512.0 - 0.25)),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    world.spawn((
        MultiMesh3d::new(mesh, instances),
        CAPTURE_LAYER,
        Transform::from_translation(Vec3::new(1.2, 0.0, 3.0)),
        emissive(Vec3::Y),
    ));

    let mut runner = builder.start().unwrap();
    use nara_render_3d::Gpu3dPass;
    runner
        .renderer_mut()
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
    let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let renderer = runner.renderer_mut();
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let stats = pass.frame_pso_stats();
    assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
    assert_eq!(
        stats.stock_draw_misses + stats.custom_missing_keys + stats.unexpected_fallback_draws,
        0
    );
    assert!(pass.startup_prewarm_report().unwrap().resident > 0);
    assert!(stats.prewarm_creations_by_pass["probe"] > 0);
    let pixels = read(&runner, &output, image);
    assert_color(pixel(&pixels, 48, 48), 0);
    let green = pixel(&pixels, 78, 48);
    assert!(
        green[1] > 120 && u16::from(green[1]) > 4 * u16::from(green[0]),
        "{green:?}"
    );
    let calls = output.report.draw_calls(RenderFrameTarget::Image(image));
    assert!(
        calls < 20,
        "probe issued {calls} draws for 256 identical instances"
    );
    capture("probe-lod-and-multimesh", &pixels);
}

fn vulkan_without_bc() -> GpuContext {
    #[derive(Default)]
    struct Errors(Mutex<Option<String>>);

    impl GpuDeviceErrors for Errors {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            self.0.lock().unwrap().take()
        }

        fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
    }

    fn ready<T>(request: impl Future<Output = T>) -> T {
        let Poll::Ready(value) = pin!(request).poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("expected a synchronous native device request");
        };
        value
    }

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let instance = wgpu::Instance::new(descriptor);
    let adapter = ready(instance.request_adapter(&Default::default())).unwrap();
    let (device, queue) = ready(adapter.request_device(&Default::default())).unwrap();
    assert!(
        !device
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    );
    let errors = Arc::new(Errors::default());
    let handler = Arc::clone(&errors);
    device.on_uncaptured_error(Arc::new(move |error| {
        *handler.0.lock().unwrap() = Some(error.to_string());
    }));
    GpuContext::from_shared(instance, adapter, device, queue, errors)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn capture_sorts_blend_by_face_depth_and_skips_offscreen_bc_uploads() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder = OffscreenRunner::builder(
        vulkan_without_bc(),
        app,
        EXTENT,
        OffscreenRunnerConfig::default(),
    )
    .unwrap();
    let image = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        HdrSettings::linear(),
        Camera {
            target: RenderTarget::Image(image.image()),
            projection: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 15.0,
            },
            clear_color: Some(Color::BLACK),
            ..Camera::pbr_3d()
        },
        Transform::from_translation(Vec3::Z * 5.0),
    ));
    let quad = |size| Mesh3d::from_mesh(geometry::quad(size).unwrap());
    world.spawn((
        quad(Vec2::splat(3.8)),
        StandardMaterial::metal(Color::WHITE, 0.045),
        Transform::default(),
    ));
    let origin = Vec3::Z * 0.75;
    let sky = EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.0; 3]])).unwrap();
    let mut probe = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    probe.resolution = 64;
    probe.capture_layers = CAPTURE_LAYER;
    probe.far = 8.0;
    probe.refresh();
    world.spawn((
        ReflectionProbe3d::new(sky, Vec3::splat(8.0)),
        probe,
        Transform::from_translation(origin),
    ));

    let material = |descriptor| {
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(descriptor).unwrap()))
    };
    // Red is nearer along +Z but its off-axis center has a greater radial distance.
    for (position, center_color) in [
        (Vec3::new(3.0, 0.0, 4.0), Color::rgba(1.0, 0.0, 0.0, 0.5)),
        (Vec3::Z * 4.5, Color::rgba(0.0, 0.0, 1.0, 0.5)),
    ] {
        world.spawn((
            quad(Vec2::new(8.0, 4.0)),
            CAPTURE_LAYER,
            Transform::from_translation(origin + position),
            material(Material3dDescriptor {
                shading_model: ShadingModel3d::Unlit,
                base_color: center_color,
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                double_sided: true,
                ..Default::default()
            }),
        ));
    }
    let product = AssetProductRef::from_bytes([17; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    let image_asset = ImageAsset::new(
        ImageExtent::new(2048, 2048),
        ImageFormat::Bc7,
        ImageColorSpace::Linear,
        [0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].repeat(512 * 512),
    )
    .unwrap();
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(handle, image_asset);
    world.spawn((
        quad(Vec2::ONE),
        CAPTURE_LAYER,
        Transform::from_translation(Vec3::Z * 20.0),
        material(Material3dDescriptor {
            base_color_texture: Some(TextureBinding3d {
                texture: (product).into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            ..Default::default()
        }),
    ));

    let mut runner = builder.start().unwrap();
    let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        output
            .report
            .pass_ids(RenderFrameTarget::Image(image))
            .contains(&PassId("3d.probe_capture"))
    );
    let pixels = read(&runner, &output, image);
    let [r, g, b, _] = pixel(&pixels, 48, 48);
    assert!(
        r.saturating_sub(b) > 20 && b > 75 && g < 10,
        "{r}, {g}, {b}"
    );
    capture("probe-face-blend-depth", &pixels);
}
