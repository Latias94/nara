use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_render_3d::{
    DirectionalLight, NotShadowCaster, PointLight, Render3dCorePlugin, ShaderMaterial3d,
    ShadowConfig3d,
};
use nara_render_core::{
    RenderFrameTarget, RenderPlugin, gpu::GpuDeviceRequirements, shader::WeslSource,
};
use nara_render_host::OffscreenRunner;
use nara_scene::spatial::SpatialPlugin;

use super::*;

#[test]
#[ignore = "requires native Vulkan"]
fn custom_per_light_material_tints_csm_shadows_and_preserves_local_light() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Some(GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_sampled_textures_per_shader_stage: 14,
                max_samplers_per_shader_stage: 9,
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(
        adapter.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!(
        "Per-light material readback on {} ({:?})",
        adapter.name, adapter.backend
    );
    let extent = Extent2d::new(128, 128).unwrap();
    let readback = ImageReadback::new(&gpu, extent);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu.clone(), app, extent, Default::default()).unwrap();
    let image = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        ..Default::default()
    });
    world.spawn((
        Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    msaa: MsaaSamples::Off,
                    ..Default::default()
                },
            ),
            projection: ORTHOGRAPHIC,

            target: RenderTarget::Image(image.image()),
            ..Camera::pbr_3d()
        },
        HdrSettings::linear(),
    ));
    let sun = world
        .spawn((
            DirectionalLight {
                intensity: 1.2,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_x(-0.375_f32.atan()),
                ..Default::default()
            },
        ))
        .id();
    let point = world
        .spawn((
            PointLight {
                color: Color::rgb(1.0, 0.28, 0.045),
                intensity: 0.3,
                range: 0.95,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(0.55, -0.43, -4.35)),
        ))
        .id();
    spawn_quad(
        world,
        Vec2::splat(0.20),
        Vec3::new(-0.4, 0.32, -3.0),
        unlit(Color::rgb(0.08, 0.11, 0.14), AlphaMode::Opaque),
    );
    let receiver = spawn_quad(
        world,
        Vec2::splat(0.95),
        Vec3::NEG_Z * 5.0,
        StandardMaterial::default(),
    );
    world.entity_mut(receiver).insert(NotShadowCaster);
    let material = ShaderMaterial3d::from_wesl(
        WeslSource::new("stylized.3d.wesl", include_str!("stylized.3d.wesl")),
        |path, _| panic!("unexpected project import {path}"),
    )
    .unwrap();
    assert!(material.resource_layout().bindings().is_empty());

    let mut runner = builder.start().unwrap();
    let render = |runner: &mut OffscreenRunner, name, csm| {
        let frame = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            frame
                .report
                .pass_ids(RenderFrameTarget::Image(image))
                .contains(&PassId("3d.csm")),
            csm
        );
        let pixels = readback.read(&gpu, &frame.images[0].1);
        common::capture_pixels(name, MsaaSamples::Off, extent, &pixels);
        runner.renderer_mut().check_errors().unwrap();
        [
            raster_pixel(&pixels, extent, 38, 91), // Inside the projected CSM shadow.
            raster_pixel(&pixels, extent, 38, 70), // Sunlit, outside point-light range.
            raster_pixel(&pixels, extent, 99, 91), // Facing the local warm light.
        ]
    };
    let stock = render(&mut runner, "per-light-stock", true);
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.entity_mut(receiver).insert(material);
            })
        })
        .unwrap();
    let stylized = render(&mut runner, "per-light-stylized", true);
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<PointLight>(point).unwrap().intensity = 0.0;
            })
        })
        .unwrap();
    let sun_only = render(&mut runner, "per-light-sun-only", true);
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<DirectionalLight>(sun)
                    .unwrap()
                    .shadows_enabled = false;
            })
        })
        .unwrap();
    let unshadowed = render(&mut runner, "per-light-no-csm", false);

    let [shadow, lit, warm] = stylized;
    assert!(
        stock[1][0] > stock[0][0].saturating_add(45),
        "stock CSM: {stock:?}"
    );
    assert!(
        shadow[2] > shadow[0].saturating_add(20) && shadow[0] > shadow[1].saturating_add(20),
        "lavender CSM shadow: {shadow:?}"
    );
    assert!(
        shadow[2] > stock[0][2].saturating_add(40),
        "stylized shadow {shadow:?} vs stock {:?}",
        stock[0]
    );
    assert!(lit[0].abs_diff(lit[2]) <= 2, "neutral sunlight: {lit:?}");
    assert!(
        unshadowed[0][0].abs_diff(unshadowed[0][2]) <= 2,
        "CSM disabled: {:?}",
        unshadowed[0]
    );
    assert_eq!(shadow, sun_only[0]);
    assert!(
        warm[0] > sun_only[2][0].saturating_add(20) && warm[0] > warm[2].saturating_add(20),
        "point contribution: {warm:?} vs {:?}",
        sun_only[2]
    );
}
