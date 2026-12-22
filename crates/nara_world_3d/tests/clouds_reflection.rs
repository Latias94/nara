#![cfg(all(feature = "render", not(target_family = "wasm")))]

use std::sync::Arc;

use nara_asset::{
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Material3dDescriptor, ShadingModel3d},
};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{AmbientLight, AtmosphericSky3d, Camera, CameraProjection, Mesh3d, geometry};
use nara_render_core::{
    Extent2d, ExtractedViews, PostProcessMode, RenderFrameBuilder, RenderFrameTarget, RenderViewId,
    ViewLoadOp, graph::PassId,
};
use nara_render_data::{HdrSettings, RenderLayers};
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{
    CloudIblSummary3d, CloudWeatherMap3d, Heightfield3dAsset, HeroCloudVolume3d,
    PlanarReflectionError, PlanarReflectionGuard, Terrain3d, VolumetricClouds3d, Water3d,
    WaterPlanarReflectionRig3d, plan_planar_reflection_view,
};

#[path = "clouds_reflection/support.rs"]
mod support;
#[path = "clouds_reflection/temporal.rs"]
mod temporal;

use support::*;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn sparse_cloud_phases_keep_a_one_pixel_hero_stationary_in_deck_wind() {
    use nara_app::VirtualTime;
    let mut scene = Scene::new(true);
    scene.destination = image(Extent2d::new(65, 33).unwrap())
        .with_hdr()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    world.insert_resource(VirtualTime::default());
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });
    world.spawn(VolumetricClouds3d {
        density: 0.0,
        wind_velocity: Vec2::new(20.0, 0.0),
        use_world_wind: false,
        resolution_scale: 1.0,
        temporal_blend: 0.8,
        shadow_strength: 0.0,
        ..Default::default()
    });
    // One metre per pixel. Neither adjacent column can hit these envelopes.
    for x in [0., 31.] {
        world.spawn((
            HeroCloudVolume3d {
                radii: Vec3::new(0.45, 0.45, 18.0),
                density: 4.0,
                billow_strength: 0.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(x, 96., -80.)),
        ));
    }
    let eye = Vec3::Y * 96.;
    let mut main = view(
        world.spawn(Camera::pbr_3d()).id(),
        scene.destination,
        pose(eye, eye - Vec3::Z),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 33.,
            near: 0.1,
            far: 200.,
        },
    );
    main.load = ViewLoadOp::Clear(Color::TRANSPARENT);
    let mut interpolated = false;
    for frame in 0..=8 {
        world.resource_mut::<VirtualTime>().elapsed = std::time::Duration::from_millis(frame * 100);
        let (output, report) = scene.render(&world, main);
        let pixels = scene.hdr_pixels(&output);
        let alpha = |x: usize| pixels[16 * 65 + x][3];
        assert!(alpha(32) >= 0x3800, "hero dropped out on frame {frame}");
        assert!(pixels[16 * 65 + 32][0] > 0x2400);
        interpolated |= alpha(33) > 0x3000;
        // The odd last column is sampled in both horizontal phases. Its exact
        // miss must not inherit the bright penultimate column on odd phases.
        // Allow only FP16 subnormals from the final bilinear composite.
        assert!(alpha(64) < 0x0400, "contaminated odd edge on frame {frame}");
        if frame >= 4 {
            assert_no_allocations(&report);
        }
    }
    assert!(
        interpolated,
        "expected sparse reconstruction between fresh samples"
    );
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(2.0)).unwrap()),
        Vec3::new(0., 96., -10.),
        Material3dDescriptor {
            base_color: Color::BLACK,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        },
    );
    let (output, _) = scene.render(&world, main);
    let center = scene.hdr_pixels(&output)[16 * 65 + 32];
    assert_eq!(center, [0, 0, 0, 0x3c00], "cloud leaked onto foreground");
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn planar_reflection_and_clouds_share_sixteen_consecutive_submissions() {
    temporal::run("planar_reflection_hdr_clouds.png", |_| {});
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hero_clouds_keep_the_same_density_on_coincident_world_rays() {
    let mut scene = Scene::new(true);
    let mut world = World::new();
    world.spawn(VolumetricClouds3d {
        density: 0.0,
        cloud_scale: 0.013,
        resolution_scale: 1.0,
        ray_steps: 48,
        shadow_strength: 0.0,
        use_world_wind: false,
        ..Default::default()
    });
    world.spawn((
        HeroCloudVolume3d {
            radii: Vec3::new(58.0, 72.0, 55.0),
            density: 0.8,
            billow_strength: 1.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(0.0, 96.0, -80.0))),
    ));
    let mut views = ExtractedViews::default();
    let targets = [15.0, -20.0].map(|z| {
        let eye = Vec3::new(0.0, 96.0, z);
        let target = image(scene.destination.extent())
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled);
        let camera = world.spawn(Camera::pbr_3d()).id();
        let sample = view(
            camera,
            target,
            pose(eye, eye - Vec3::Z),
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 170.0,
                near: 0.1,
                far: 250.0,
            },
        );
        views.push(nara_render_core::ExtractedView {
            load: ViewLoadOp::Clear(Color::TRANSPARENT),
            ..sample
        });
        target
    });
    let mut builder = RenderFrameBuilder::new(scene.generation, 1, &views);
    for target in targets {
        builder.add_image(target);
    }
    let output = scene
        .renderer
        .render_frame(&world, &builder.build().unwrap(), &[])
        .unwrap();
    let a = scene.hdr_pixels(&output.images[0].1);
    let b = scene.hdr_pixels(&output.images[1].1);
    let visible = a.iter().filter(|pixel| pixel[3] >= 0x3000).count();
    let different = a
        .iter()
        .zip(b)
        .filter(|(a, b)| a[3].abs_diff(b[3]) > 4)
        .count();
    assert!(
        visible > 100 && different <= 4,
        "{visible} visible texels, {different} different alpha texels"
    );
}

#[test]
fn planar_reflection_inherits_camera_environment_and_respects_overrides() {
    use nara_render_3d::{EnvironmentMap, EnvironmentSettings3d, Fog3d, Skybox};
    use nara_render_core::RenderFrameSourceGeneration;
    use nara_world_3d::PlanarReflectionEnvironmentOverrides;

    let mut world = World::new();
    let sky = AtmosphericSky3d::noon();
    let fog = Fog3d::default();
    let settings = EnvironmentSettings3d::default();
    let environment = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            sky,
            Skybox::default(),
            environment,
            settings,
            fog,
        ))
        .id();
    let producer = world.spawn_empty().id();
    let extent = Extent2d::new(64, 64).unwrap();
    let rig = WaterPlanarReflectionRig3d {
        plane_origin: Vec3::ZERO,
        plane_normal: Vec3::Y,
        reflection_layer_exclude: RenderLayers::NONE,
        target: image(extent),
        camera_entity: producer,
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let main = view(
        camera,
        image(extent),
        pose(Vec3::new(0.0, 3.0, 6.0), Vec3::ZERO),
        perspective(0.7),
    );
    rig.prepare_reflection_view(&mut world, &main, generation, 1)
        .unwrap();
    assert_eq!(world.get::<AtmosphericSky3d>(producer), Some(&sky));
    assert_eq!(world.get::<Fog3d>(producer), Some(&fog));
    assert_eq!(
        world.get::<EnvironmentSettings3d>(producer),
        Some(&settings)
    );
    assert_eq!(
        world.get::<EnvironmentMap>(producer).unwrap().extent(),
        Some(ImageExtent::new(2, 1))
    );
    assert!(world.get::<Skybox>(producer).is_some());

    let override_fog = Fog3d {
        color: Color::BLACK,
        ..fog
    };
    world.entity_mut(producer).insert((
        override_fog,
        PlanarReflectionEnvironmentOverrides {
            fog: true,
            ..Default::default()
        },
    ));
    world.entity_mut(camera).remove::<(
        AtmosphericSky3d,
        Skybox,
        EnvironmentMap,
        EnvironmentSettings3d,
        Fog3d,
    )>();
    let plan = rig
        .prepare_reflection_view(&mut world, &main, generation, 2)
        .unwrap();
    assert_eq!(plan.view.load, ViewLoadOp::Clear(Color::TRANSPARENT));
    assert_eq!(world.get::<Fog3d>(producer), Some(&override_fog));
    assert!(world.get::<AtmosphericSky3d>(producer).is_none());
    assert!(world.get::<Skybox>(producer).is_none());
    assert!(world.get::<EnvironmentMap>(producer).is_none());
    assert!(world.get::<EnvironmentSettings3d>(producer).is_none());
}

#[test]
fn planar_reflection_infinite_finite_and_orthographic_reverse_z() {
    let mut world = World::new();
    let camera = world
        .spawn(
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        exposure: 1.5,
                        ..Default::default()
                    },
                ),
                ..Camera::pbr_3d()
            }
            .with_render_layers(RenderLayers::ALL),
        )
        .id();
    let producer = world.spawn_empty().id();
    let extent = Extent2d::new(400, 240).unwrap();
    let mut rig = WaterPlanarReflectionRig3d {
        plane_origin: Vec3::new(0.0, 1.0, 0.0),
        plane_normal: Vec3::new(0.0, 1.0, 0.20),
        reflection_layer_exclude: RenderLayers::NONE,
        target: image(extent),
        camera_entity: producer,
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let mut surface = Water3d {
        render_layers: RenderLayers::layer(5),
        ..Default::default()
    };
    assert_eq!(rig.bind_water(&mut surface).0, rig.target.image());
    let eye = Vec3::new(2.0, 4.0, 7.0);
    let normal = rig.plane_normal.normalize();
    let main_pose = pose(eye, rig.plane_origin);
    let destination = image(extent);
    for projection in [
        perspective(0.9),
        CameraProjection::Perspective {
            fov_y: 0.9,
            near: 0.1,
            far: Some(120.0),
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 14.0,
            near: 0.1,
            far: 90.0,
        },
    ] {
        let mut main = view(camera, destination, main_pose, projection);
        main.view_layers = world.get::<Camera>(camera).unwrap().render_layers.mask();
        let plan = plan_planar_reflection_view(&world, &main, &rig).unwrap();
        let reflected = plan.view.mapping_3d().unwrap();
        let distance = (eye - rig.plane_origin).dot(normal);
        assert!(
            reflected
                .camera_world_position()
                .unwrap()
                .abs_diff_eq(eye - 2.0 * distance * normal, 1e-5)
        );
        assert!(plan.world_from_camera.determinant() > 0.0);
        assert!((reflected.project(rig.plane_origin).unwrap().z - 1.0).abs() < 1e-5);
        assert!((0.0..1.0).contains(&reflected.project(rig.plane_origin + normal).unwrap().z));
        assert!(reflected.project(rig.plane_origin - normal).unwrap().z > 1.0);
        let plane_point = rig.plane_origin + Vec3::X;
        let primary_ndc = main.mapping_3d().unwrap().project(plane_point).unwrap();
        let reflected_ndc = reflected.project(plane_point).unwrap();
        assert!((primary_ndc.x + reflected_ndc.x).abs() < 1e-5);
        assert!((primary_ndc.y - reflected_ndc.y).abs() < 1e-5);
        assert!(plan.layers.intersects(surface.render_layers));
        assert_eq!(plan.exposure_ev, 1.5);
    }
    world.entity_mut(camera).insert(PlanarReflectionGuard);
    assert!(matches!(
        plan_planar_reflection_view(
            &world,
            &view(camera, destination, main_pose, perspective(0.9)),
            &rig
        ),
        Err(PlanarReflectionError::Recursion)
    ));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hero_cloud_towers_and_ground_shadow() {
    let mut scene = Scene::new(true);
    let mut world = World::new();
    let sun = Vec3::new(-0.35, 0.54, -0.76).normalize();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            AtmosphericSky3d {
                sun_direction: sun,
                cirrus_coverage: 0.0,
                ..AtmosphericSky3d::noon()
            },
        ))
        .id();
    light(&mut world, sun, 2.8);
    world.spawn(AmbientLight {
        color: Color::rgb(0.47, 0.61, 0.76),
        intensity: 0.45,
    });
    let terrain = Heightfield3dAsset::from_fn(129, 129, Vec2::new(3300.0, 3500.0), 1.0, |x, z| {
        let hills = 37.0 * (x * 0.008 + z * 0.007).sin() + 29.0 * (x * 0.012 - z * 0.004).cos();
        let ridge = 235.0 * (-((x - 780.0) / 560.0).powi(2) - ((z + 1140.0) / 470.0).powi(2)).exp();
        55.0 + hills + ridge
    })
    .unwrap();
    let mut terrain = Terrain3d::new(Arc::new(terrain));
    terrain.settings.layers[0].base_color = Color::rgb(0.16, 0.32, 0.055);
    world.spawn((terrain, GlobalTransform::IDENTITY));
    world.spawn(VolumetricClouds3d {
        coverage: 0.0,
        density: 0.0,
        ray_steps: 56,
        light_steps: 8,
        temporal_blend: 0.76,
        shadow_extent: 3600.0,
        shadow_strength: 0.96,
        forward_scattering: 0.56,
        ambient_tint: Color::rgb(0.66, 0.74, 0.84),
        ..Default::default()
    });
    let main = view(
        camera,
        scene.destination,
        pose(
            Vec3::new(0.0, 132.0, 510.0),
            Vec3::new(-80.0, 365.0, -1000.0),
        ),
        perspective(0.91),
    );
    let (clear_output, _) = scene.render(&world, main);
    let clear = scene.pixels(&clear_output);
    drop(clear_output);
    for (center, radii) in [
        (
            Vec3::new(-300.0, 540.0, -1130.0),
            Vec3::new(510.0, 500.0, 395.0),
        ),
        (
            Vec3::new(165.0, 525.0, -1440.0),
            Vec3::new(405.0, 340.0, 360.0),
        ),
        (
            Vec3::new(-655.0, 340.0, -1470.0),
            Vec3::new(315.0, 230.0, 300.0),
        ),
    ] {
        world.spawn((
            HeroCloudVolume3d {
                radii,
                billow_strength: 0.94,
                anvil_flatten: 0.36,
                silver_lining_boost: 1.8,
                density: 0.58,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_translation(center)),
        ));
    }
    for _ in 0..7 {
        scene.render(&world, main);
    }
    let (cloudy, _) = scene.render(&world, main);
    let cloudy = scene.capture(&cloudy, "hero_clouds_summer.png");
    let changed = clear
        .as_chunks::<4>()
        .0
        .iter()
        .zip(cloudy.as_chunks::<4>().0);
    let dark_ground = changed
        .clone()
        .filter(|&(a, b)| a[1] > a[2] && sum_rgb(a) - sum_rgb(b) > 50)
        .count();
    let bright_sky = changed
        .filter(|&(a, b)| a[2] > a[1] && sum_rgb(b) - sum_rgb(a) > 28)
        .count();
    assert!(
        dark_ground > 100 && bright_sky > 150,
        "shadow texels {dark_ground}, bright cloud texels {bright_sky}"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cloud_weather_map_replaces_and_tracks_the_resident_asset() {
    let mut scene = Scene::new(true);
    let mut world = World::new();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    light(&mut world, Vec3::new(0.2, 0.8, -0.4).normalize(), 1.0);
    world.spawn(VolumetricClouds3d {
        coverage: 0.0,
        density: 0.10,
        temporal_blend: 0.0,
        ..Default::default()
    });
    let main = view(
        camera,
        scene.destination,
        pose(Vec3::ZERO, Vec3::new(0.0, 1.0, -1.0)),
        perspective(0.7),
    );
    let inline = |rgba| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            Vec::from(rgba),
        )
        .unwrap()
        .into()
    };
    let map = world
        .spawn(CloudWeatherMap3d {
            image: Some(inline([0u8, 255, 255, 0])),
            ..Default::default()
        })
        .id();
    let (clear, _) = scene.render(&world, main);
    let clear = scene.pixels(&clear);
    world.get_mut::<CloudWeatherMap3d>(map).unwrap().image = Some(inline([255, 255, 255, 0]));
    let (covered, _) = scene.render(&world, main);
    let covered = scene.pixels(&covered);
    world.get_mut::<CloudWeatherMap3d>(map).unwrap().blend = 0.95;
    let (mixed, _) = scene.render(&world, main);
    let mixed = scene.capture(&mixed, "weather_blend_095.png");
    assert_ne!(mixed, covered);
    assert_ne!(mixed, clear);
    world.get_mut::<CloudWeatherMap3d>(map).unwrap().blend = 1.0;
    world.get_mut::<CloudWeatherMap3d>(map).unwrap().image = Some(inline([255, 255, 255, 255]));
    let (rain, _) = scene.render(&world, main);
    let rain = scene.pixels(&rain);
    let mid = (scene.destination.extent().width * (scene.destination.extent().height / 2)
        + scene.destination.extent().width / 2) as usize
        * 4;
    assert!((sum_rgb(&clear[mid..]) - sum_rgb(&covered[mid..])).abs() > 30);
    assert!(sum_rgb(&covered[mid..]) - sum_rgb(&rain[mid..]) > 35);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn planar_reflection_auto_renders_landmark_and_clips_submerged_object() {
    let mut scene = Scene::new(true);
    let mut world = World::new();
    let camera = world
        .spawn(Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    exposure: 0.35,
                    ..Default::default()
                },
            ),
            ..Camera::pbr_3d()
        })
        .id();
    let producer = world.spawn_empty().id();
    let main = view(
        camera,
        scene.destination,
        pose(Vec3::new(8.8, 6.3, 15.5), Vec3::new(0.0, 0.55, -5.0)),
        perspective(0.66),
    );
    let mut rig = WaterPlanarReflectionRig3d {
        plane_origin: Vec3::ZERO,
        plane_normal: Vec3::Y,
        reflection_layer_exclude: RenderLayers::NONE,
        target: image(scene.destination.extent()),
        camera_entity: producer,
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let mut water = Water3d {
        size: Vec2::splat(110.0),
        wave_amplitude: 0.006,
        fresnel_f0: 0.44,
        ssr_strength: 0.0,
        roughness: 0.09,
        deep_color: Color::rgb(0.016, 0.17, 0.24),
        shallow_color: Color::rgb(0.035, 0.34, 0.39),
        ..Default::default()
    };
    let reflection = rig.bind_water(&mut water);
    world.spawn((water, reflection, GlobalTransform::IDENTITY));
    world.spawn((
        Water3d {
            size: Vec2::ZERO,
            ..Default::default()
        },
        reflection,
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(1.4)).unwrap()),
        material(Material3dDescriptor {
            base_color: Color::GREEN,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        }),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(2.2, 1.0, -5.0))),
    ));
    light(&mut world, Vec3::new(0.5, 0.65, 0.4).normalize(), 3.0);
    world.spawn(AmbientLight {
        color: Color::rgb(0.60, 0.74, 1.0),
        intensity: 0.52,
    });
    let white = Color::rgb(0.88, 0.77, 0.55);
    let red = Color::rgb(0.94, 0.10, 0.04);
    box_at(
        &mut world,
        Vec3::new(0.0, 0.20, -5.5),
        Vec3::new(6.0, 0.52, 3.5),
        Color::rgb(0.25, 0.23, 0.18),
    );
    for i in 0..5 {
        let width = 2.65 - i as f32 * 0.21;
        box_at(
            &mut world,
            Vec3::new(-0.6, 0.85 + i as f32 * 0.73, -5.5),
            Vec3::new(width, 0.73, width),
            if i % 2 == 0 { red } else { white },
        );
    }
    box_at(
        &mut world,
        Vec3::new(-0.6, 4.34, -5.5),
        Vec3::new(1.6, 0.60, 1.6),
        Color::rgb(0.11, 0.42, 0.55),
    );
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::cone(1.27, 1.08, 12).unwrap()),
        Vec3::new(-0.6, 4.70, -5.5),
        Material3dDescriptor {
            base_color: red,
            ..Default::default()
        },
    );
    for x in [-3.0, 2.1, 3.4] {
        box_at(
            &mut world,
            Vec3::new(x, 0.74, -5.5),
            Vec3::new(0.20, 1.02, 0.20),
            white,
        );
    }
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(1.15)).unwrap()),
        Vec3::new(1.85, -1.1, -5.0),
        Material3dDescriptor {
            base_color: Color::rgb(0.0, 1.0, 0.0),
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        },
    );
    for _ in 0..6 {
        batch_with_reflection(&mut scene, &mut world, main, &rig);
    }
    let result = batch_with_reflection(&mut scene, &mut world, main, &rig);
    assert_no_allocations(&result.report);
    let mirror = result
        .images
        .iter()
        .find(|(packet, _)| packet.image() == rig.target.image())
        .unwrap();
    let pixels = scene.hdr_pixels(&mirror.1);
    assert!(
        pixels
            .iter()
            .filter(|p| p[0] > 0x3480 && p[0] > p[1].saturating_add(0x0400))
            .count()
            > 40
    );
    assert!(
        !pixels
            .iter()
            .any(|p| p[1] > 0x3600 && p[0] < 0x2400 && p[2] < 0x2400)
    );
    let main_output = result
        .images
        .iter()
        .find(|(packet, _)| packet.image() == scene.destination.image())
        .unwrap();
    let reflected = scene.capture(&main_output.1, "planar_reflection_auto.png");
    drop(result);
    let (fallback, _) = scene.render(&world, main);
    let fallback = scene.pixels(&fallback);
    let changed = reflected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(fallback.as_chunks::<4>().0)
        .filter(|(reflected, fallback)| reflected[0] > fallback[0].saturating_add(24))
        .count();
    assert!(
        changed > 40,
        "{changed} pixels received red radiance from the producer"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn ibl_cloud_reflection_and_diffuse_bounce() {
    let mut scene = Scene::new(false);
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            AtmosphericSky3d {
                cirrus_coverage: 0.0,
                ibl_update_interval_frames: 4,
                ..AtmosphericSky3d::noon()
            },
        ))
        .id();
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::sphere(1.0, 88, 48).unwrap()),
        Vec3::new(0.0, 1.02, 0.0),
        Material3dDescriptor {
            base_color: Color::rgb(0.90, 0.92, 0.96),
            metallic: 1.0,
            roughness: 0.10,
            ..Default::default()
        },
    );
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(24.0)).unwrap()),
        Vec3::ZERO,
        Material3dDescriptor {
            base_color: Color::rgb(0.47, 0.41, 0.32),
            roughness: 0.88,
            ..Default::default()
        },
    );
    let main = view(
        camera,
        scene.destination,
        pose(Vec3::new(2.6, 1.63, 4.4), Vec3::new(0.0, 1.05, 0.0)),
        perspective(0.57),
    );
    let target = RenderFrameTarget::Image(scene.destination);
    let bake = PassId("3d.ibl_bake");
    let (clear_output, report) = scene.render(&world, main);
    assert!(report.pass_ids(target).contains(&bake));
    let clear = scene.capture(&clear_output, "ibl_cloud_reflection_clear.png");
    drop(clear_output);
    let hero = HeroCloudVolume3d {
        radii: Vec3::new(650.0, 380.0, 540.0),
        ..Default::default()
    };
    let mut clouds = CloudIblSummary3d {
        altitude_ratio: 0.25,
        sunlit_tint: LinearRgb::new(1.0, 0.91, 0.76),
        shadow_tint: LinearRgb::new(0.55, 0.65, 0.80),
        intensity: 2.0,
        ..CloudIblSummary3d::from_clouds(VolumetricClouds3d {
            coverage: 0.80,
            ..Default::default()
        })
    };
    clouds.hero_lobes[0] = hero.ibl_lobe(Vec3::new(720.0, 520.0, 990.0));
    world.get_mut::<AtmosphericSky3d>(camera).unwrap().cloud_ibl = clouds;
    for _ in 0..3 {
        assert!(
            !scene
                .render(&world, main)
                .1
                .pass_ids(target)
                .contains(&bake)
        );
    }
    let (cloudy_output, report) = scene.render(&world, main);
    assert!(report.pass_ids(target).contains(&bake));
    let cloudy = scene.capture(&cloudy_output, "ibl_cloud_reflection_cloudy.png");
    drop(cloudy_output);
    assert_no_allocations(&report);
    let extent = scene.destination.extent();
    let center = (extent.width * (extent.height / 2) + extent.width / 2) as usize * 4;
    let ground = (extent.width * (extent.height - 12) + extent.width / 2) as usize * 4;
    assert!(sum_rgb(&cloudy[center..]) - sum_rgb(&clear[center..]) > 37);
    assert!(sum_rgb(&cloudy[ground..]) - sum_rgb(&clear[ground..]) > 15);
    world
        .get_mut::<AtmosphericSky3d>(camera)
        .unwrap()
        .cloud_ibl
        .coverage += 0.004;
    for _ in 0..7 {
        let (output, report) = scene.render(&world, main);
        assert!(!report.pass_ids(target).contains(&bake));
        assert_no_allocations(&report);
        scene.pixels(&output);
    }
}

#[test]
fn orthographic_reflection_rejects_center_rays_behind_parallel_or_beyond_far() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let extent = Extent2d::new(400, 240).unwrap();
    let rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent).unwrap();
    for pitch in [5.0_f32, 0., -5., -30.] {
        let eye = Vec3::Y;
        let main = view(
            camera,
            image(extent),
            pose(eye, eye - Vec3::Z + Vec3::Y * pitch.to_radians().tan()),
            CameraProjection::Orthographic {
                zoom: 1.,
                height: 10.,
                near: 0.1,
                far: 10.,
            },
        );
        let result = plan_planar_reflection_view(&world, &main, &rig);
        if pitch == -30. {
            assert!(result.is_ok());
        } else {
            assert!(
                matches!(result, Err(PlanarReflectionError::InvalidPlane)),
                "pitch {pitch}"
            );
        }
    }
}
