use std::{ops::Range, path::Path, time::Duration};

use nara_app::VirtualTime;
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AtmosphericSky3d, Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d,
    ShadowConfig3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, readback_rgba8},
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_scene::{EnvironmentFrame3d, EnvironmentHistory3d, WorldWind3d};
use nara_world_3d::{VolumetricClouds3d, VolumetricGodrays3d, install_world_3d_features};

const VIEW_WIDTH: usize = 96;
const HEIGHT: usize = 80;
const PROJECTION: CameraProjection = CameraProjection::Perspective {
    fov_y: 0.8,
    near: 0.1,
    far: None,
};

struct Offscreen {
    gpu: GpuContext,
    renderer: Renderer,
    image: RenderImagePacket,
    views: ExtractedViews,
}

impl Offscreen {
    fn new(cameras: [Entity; 2], poses: [Transform; 2]) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .expect("native WGPU adapter");
        let info = gpu.adapter().get_info();
        eprintln!(
            "Volumetric probe adapter: {} ({:?})",
            info.name, info.backend
        );
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new((2 * VIEW_WIDTH) as u32, HEIGHT as u32).unwrap(),
        )
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
        let clear = Color::rgb(0.008, 0.012, 0.027);
        let mut views = ExtractedViews::default();
        for (index, (camera, pose)) in cameras.into_iter().zip(poses).enumerate() {
            let viewport = ViewportRect::new(
                (index * VIEW_WIDTH) as u32,
                0,
                VIEW_WIDTH as u32,
                HEIGHT as u32,
            )
            .unwrap();
            views.push(ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: camera,
                target: RenderTarget::Image(image.image()),
                order: index as i32,
                viewport,
                mapping: PROJECTION
                    .view_mapping(pose.affine().into(), viewport)
                    .unwrap()
                    .into(),
                load: if index == 0 {
                    ViewLoadOp::Clear(clear)
                } else {
                    ViewLoadOp::ClearViewport(clear)
                },
            });
        }
        Self {
            gpu,
            renderer,
            image,
            views,
        }
    }

    fn set_poses(&mut self, poses: [Transform; 2]) {
        let mut views = ExtractedViews::default();
        for (&view, pose) in self.views.as_slice().iter().zip(poses) {
            views.push(ExtractedView {
                mapping: PROJECTION
                    .view_mapping(pose.affine().into(), view.viewport)
                    .unwrap()
                    .into(),
                ..view
            });
        }
        self.views = views;
    }

    fn draw(&mut self, world: &World) -> Frame {
        // Each capture begins at the same raymarch jitter phase.
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        self.draw_at(world, generation, 0).0
    }

    fn draw_at(
        &mut self,
        world: &World,
        generation: RenderFrameSourceGeneration,
        index: u64,
    ) -> (Frame, WgpuNativeWorkStats) {
        let packet = build_image_render_frame_packet(generation, index, &self.views, self.image)
            .unwrap()
            .unwrap();
        let origin = world
            .get_resource::<nara_scene::WorldOriginOffset3d>()
            .map_or([0.0; 3], |origin| origin.accumulated_offset);
        let input = RenderInput::capture(world, packet.with_world_origin_offset(origin));
        let (output, report) = self.renderer.render_to_image(world, &input).unwrap();
        let rgba = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        drop(output);
        self.renderer.poll_gpu().unwrap();
        self.renderer.check_errors().unwrap();
        (Frame(rgba), report.work)
    }
}

struct Frame(Vec<u8>);

impl Frame {
    fn pixels(&self, view: usize, rows: Range<usize>) -> impl Iterator<Item = &[u8; 4]> {
        let columns = view * VIEW_WIDTH..(view + 1) * VIEW_WIDTH;
        self.0
            .as_chunks::<4>()
            .0
            .as_chunks::<{ 2 * VIEW_WIDTH }>()
            .0
            .iter()
            .skip(rows.start)
            .take(rows.len())
            .flat_map(move |row| &row[columns.clone()])
    }

    fn capture(&self, name: &str) {
        if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
            let path = Path::new(&directory).join(format!("{name}.png"));
            write_rgba8_png(path, (2 * VIEW_WIDTH) as u32, HEIGHT as u32, &self.0).unwrap();
        }
    }
}

fn sun(world: &mut World, toward_light: Vec3) -> Entity {
    let pose = Transform::from_translation(toward_light)
        .try_looking_at(Vec3::ZERO, Vec3::Z)
        .unwrap();
    let light = world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 4.0,
                shadows_enabled: true,
            },
            pose,
            GlobalTransform::from_transform(pose),
        ))
        .id();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 70.0,
        ..Default::default()
    });
    light
}

fn cuboid(world: &mut World, center: Vec3, size: Vec3) {
    let pose = Transform::from_translation(center);
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
        StandardMaterial::default(),
        pose,
        GlobalTransform::from_transform(pose),
    ));
}

fn mean_linear_luma_delta(before: &Frame, after: &Frame, view: usize) -> f32 {
    let luma = |&[r, g, b, a]: &[u8; 4]| {
        let color = Color::from_srgb_u8(r, g, b, a);
        0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b
    };
    before
        .pixels(view, 0..HEIGHT)
        .zip(after.pixels(view, 0..HEIGHT))
        .map(|(a, b)| (luma(a) - luma(b)).abs())
        .sum::<f32>()
        / (VIEW_WIDTH * HEIGHT) as f32
}

fn mean_rgb_delta(a: &Frame, a_view: usize, b: &Frame, b_view: usize, rows: Range<usize>) -> f32 {
    let pixels = VIEW_WIDTH * rows.len();
    a.pixels(a_view, rows.clone())
        .zip(b.pixels(b_view, rows))
        .map(|(a, b)| {
            (0..3)
                .map(|ch| u32::from(a[ch].abs_diff(b[ch])))
                .sum::<u32>()
        })
        .sum::<u32>() as f32
        / (3 * pixels) as f32
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn clouds_and_godrays_follow_each_views_atmosphere() {
    let mut world = World::new();
    let noon = AtmosphericSky3d::noon();
    let night = AtmosphericSky3d {
        moon_direction: noon.sun_direction,
        ..AtmosphericSky3d::midnight()
    };
    // Both views have the same scene light and the same CSM caster. Only the sky differs.
    sun(&mut world, noon.sun_direction);
    cuboid(
        &mut world,
        Vec3::new(-4.0, 4.0, -15.0),
        Vec3::new(2.0, 8.0, 1.5),
    );
    let cameras = [noon, night].map(|sky| world.spawn((Camera::pbr_3d(), sky)).id());
    let pose =
        Transform::from_looking_to(Vec3::Y * 2.0, Vec3::new(0.0, 0.5, -1.0), Vec3::Y).unwrap();
    let mut render = Offscreen::new(cameras, [pose; 2]);

    let clear = render.draw(&world);
    let clouds = world
        .spawn(VolumetricClouds3d {
            coverage: 0.82,
            shadow_strength: 0.0,
            temporal_blend: 0.0,
            ..Default::default()
        })
        .id();
    let cloudy = render.draw(&world);
    world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = false;
    world.spawn(VolumetricGodrays3d {
        intensity: 1.2,
        density: 0.045,
        anisotropy: 0.5,
        dust_strength: 0.0,
        max_distance: 40.0,
        temporal_blend: 0.0,
        ..Default::default()
    });
    let shafts = render.draw(&world);

    clear.capture("volumes-clear-noon-midnight");
    for (label, frame) in [("clouds", cloudy), ("godrays", shafts)] {
        frame.capture(&format!("{label}-noon-midnight"));
        let day_delta = mean_linear_luma_delta(&clear, &frame, 0);
        let night_delta = mean_linear_luma_delta(&clear, &frame, 1);
        eprintln!("{label} contribution: noon {day_delta:.4}, midnight {night_delta:.4}");
        assert!(
            day_delta > 0.02 && night_delta > 0.0002 && night_delta < day_delta * 0.25,
            "{label} contribution: noon {day_delta:.4}, midnight {night_delta:.4}"
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn integrated_environment_keeps_cloud_phase_across_rate_changes_in_two_views() {
    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_secs(10_000),
        ..Default::default()
    });
    let wind = WorldWind3d {
        direction: Vec2::X,
        speed: 2.0,
        gust_frequency: 0.25,
        ..Default::default()
    };
    let mut history = EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind,
        ..Default::default()
    });
    history.advance(10_000.0);
    world.insert_resource(history);
    let sky = AtmosphericSky3d::noon();
    let cameras = [(); 2].map(|_| world.spawn((Camera::pbr_3d(), sky)).id());
    let poses = [0.0, 25.0].map(|x| {
        Transform::from_looking_to(Vec3::new(x, 2.0, 0.0), Vec3::new(0.0, 0.5, -1.0), Vec3::Y)
            .unwrap()
    });
    world.spawn(VolumetricClouds3d {
        base_altitude: 60.0,
        layer_thickness: 40.0,
        density: 0.04,
        coverage: 0.80,
        wind_velocity: Vec2::ZERO,
        cloud_scale: 0.02,
        weather_scale: 0.01,
        temporal_blend: 0.0,
        shadow_strength: 0.0,
        ..Default::default()
    });

    let mut render = Offscreen::new(cameras, poses);
    let before = render.draw(&world);
    world.remove_resource::<EnvironmentHistory3d>();
    let active = world.spawn(wind).id();
    world.insert_resource(history.current().wind_phase);
    let standalone = render.draw(&world);
    for view in 0..2 {
        assert!(mean_rgb_delta(&before, view, &standalone, view, 0..HEIGHT) < 0.01);
    }
    world.despawn(active);
    world.insert_resource(history);
    let mut next = *history.current();
    next.wind.speed = 8.0;
    next.wind.gust_frequency = 0.75;
    world
        .resource_mut::<EnvironmentHistory3d>()
        .advance_with(next, 0.000_001);
    let changed = render.draw(&world);
    world.resource_mut::<EnvironmentHistory3d>().advance(3.0);
    let later = render.draw(&world);
    for view in 0..2 {
        let jump = mean_rgb_delta(&before, view, &changed, view, 0..HEIGHT);
        let motion = mean_rgb_delta(&changed, view, &later, view, 0..HEIGHT);
        assert!(
            jump < 0.25 && motion > 0.5,
            "view {view}: jump {jump:.3}, motion {motion:.3}"
        );
    }
    before.capture("environment-clouds-before-rate-change");
    changed.capture("environment-clouds-after-rate-change");
    later.capture("environment-clouds-after-three-seconds");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn spatial_wind_warps_clouds_cloud_shadows_and_dust_at_fixed_mean_flow() {
    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_secs(23),
        ..Default::default()
    });
    let mean = WorldWind3d {
        direction: Vec2::X,
        speed: 18.0,
        noise_scale: 96.0,
        gust_strength: 0.0,
        turbulence: 0.0,
        ..Default::default()
    };
    let wind_entity = world.spawn(mean).id();
    sun(&mut world, Vec3::new(0.2, 0.9, -0.8));
    cuboid(
        &mut world,
        Vec3::new(128.0, -0.5, -90.0),
        Vec3::new(900.0, 1.0, 800.0),
    );
    let cameras = [(); 2].map(|_| world.spawn(Camera::pbr_3d()).id());
    // A 256 m shift repeats both density fields but puts each view in a different wind tile phase.
    let poses = [0.0, 256.0].map(|x| {
        Transform::from_looking_to(Vec3::new(x, 5.0, 10.0), Vec3::new(0.0, 0.11, -1.0), Vec3::Y)
            .unwrap()
    });
    let mut render = Offscreen::new(cameras, poses);
    let clouds = world
        .spawn(VolumetricClouds3d {
            base_altitude: 90.0,
            layer_thickness: 80.0,
            coverage: 0.65,
            density: 0.032,
            wind_velocity: Vec2::ZERO,
            cloud_scale: 1.0 / 256.0,
            weather_scale: 1.0 / 256.0,
            shadow_strength: 1.0,
            shadow_extent: 512.0,
            temporal_blend: 0.0,
            ray_steps: 48,
            light_steps: 8,
            ..Default::default()
        })
        .id();
    let uniform = render.draw(&world);
    world
        .get_mut::<WorldWind3d>(wind_entity)
        .unwrap()
        .turbulence = 1.0;
    let spatial = render.draw(&world);
    uniform.capture("clouds-and-shadow-mean-wind");
    spatial.capture("clouds-and-shadow-spatial-wind");
    let uniform_split = mean_rgb_delta(&uniform, 0, &uniform, 1, 0..25);
    let spatial_split = mean_rgb_delta(&spatial, 0, &spatial, 1, 0..25);
    let shadow_delta = mean_rgb_delta(&uniform, 0, &spatial, 0, 65..HEIGHT);
    assert!(
        uniform_split < 0.25 && spatial_split > 0.75,
        "cloud split RGB delta: mean wind {uniform_split:.3}, spatial wind {spatial_split:.3}"
    );
    assert!(
        shadow_delta > 0.5,
        "ground shadow RGB delta {shadow_delta:.3}"
    );

    world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = false;
    world.spawn(VolumetricGodrays3d {
        intensity: 1.2,
        density: 0.04,
        anisotropy: 0.55,
        dust_strength: 1.0,
        dust_scale: 0.16,
        max_distance: 25.0,
        ray_steps: 48,
        temporal_blend: 0.0,
        ..Default::default()
    });
    let spatial_dust = render.draw(&world);
    *world.get_mut::<WorldWind3d>(wind_entity).unwrap() = mean;
    let uniform_dust = render.draw(&world);
    spatial_dust.capture("godrays-spatial-wind");
    uniform_dust.capture("godrays-mean-wind");
    let dust_delta = mean_rgb_delta(&uniform_dust, 0, &spatial_dust, 0, 0..30);
    eprintln!(
        "Cloud split RGB Δ {uniform_split:.3} -> {spatial_split:.3}, shadow Δ {shadow_delta:.3}, dust Δ {dust_delta:.3}"
    );
    assert!(dust_delta > 0.5, "dust RGB delta {dust_delta:.3}");

    world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = true;
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 0..6 {
        let (_, work) = render.draw_at(&world, generation, index);
        if index >= 3 {
            assert_eq!(
                (work.created_buffer_calls, work.created_texture_calls),
                (0, 0)
            );
        }
    }

    world
        .get_mut::<VolumetricClouds3d>(clouds)
        .unwrap()
        .use_world_wind = false;
    world
        .query::<&mut VolumetricGodrays3d>()
        .single_mut(&mut world)
        .unwrap()
        .enabled = false;
    let layer_drift = render.draw(&world);
    world
        .get_mut::<WorldWind3d>(wind_entity)
        .unwrap()
        .turbulence = 1.0;
    world.get_mut::<WorldWind3d>(wind_entity).unwrap().direction = Vec2::Y;
    let different_world_wind = render.draw(&world);
    assert!(
        layer_drift.0 == different_world_wind.0,
        "clouds and shadows must use the same wind opt-out"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn world_features_preserve_surface_and_volume_history_at_fifty_kilometres() {
    use std::sync::Arc;

    use nara_app::App;
    use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d, spatial::SpatialPlugin,
    };
    use nara_world_3d::{
        FogGridDimensions, FoliageField3d, Heightfield3dAsset, OceanSpectrumConfig, Terrain3d,
        VolumetricFog3d, Water3d, WaterWaveModel,
    };

    let base = Vec3::new(48_000.0, 14_000.0, 0.0);
    assert_eq!(base.length(), 50_000.0);
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.spawn((FloatingOrigin3d, Transform::from_translation(base)));
    world.spawn(WorldWind3d {
        direction: Vec2::new(0.6, 0.8),
        speed: 9.0,
        turbulence: 0.65,
        ..Default::default()
    });
    let toward_sun = Vec3::new(0.36, 0.9, -0.34).normalize();
    let day = AtmosphericSky3d {
        sun_direction: toward_sun,
        ..AtmosphericSky3d::noon()
    };
    let light = sun(world, toward_sun);
    let poses = [
        Transform::from_looking_to(
            base + Vec3::new(0.0, 4.0, 16.0),
            Vec3::new(0.0, 0.45, -1.0),
            Vec3::Y,
        )
        .unwrap(),
        Transform::from_looking_to(
            base + Vec3::new(0.0, 9.0, 16.0),
            Vec3::new(0.0, -0.42, -1.0),
            Vec3::Y,
        )
        .unwrap(),
    ];
    let cameras = poses.map(|pose| world.spawn((Camera::pbr_3d(), day, pose)).id());
    let mut render = Offscreen::new(cameras, poses);
    assert_eq!(
        render.gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let clear = render.draw(world);

    let ground = Arc::new(
        Heightfield3dAsset::from_fn(33, 33, Vec2::new(23.5, 64.0), 1.0, |x, z| {
            0.35 * (x * 0.4).cos() + 0.25 * (z * 0.25).sin()
        })
        .unwrap(),
    );
    let mut terrain = Terrain3d::new(Arc::clone(&ground));
    terrain.settings.layers[0].base_color = Color::rgb(0.28, 0.19, 0.09);
    let mut grass = FoliageField3d::new(ground);
    grass.settings.min_elevation = base.y + 0.3;
    grass.settings.spacing = 0.5;
    grass.settings.view_distance = 55.0;
    world.spawn((
        terrain,
        grass,
        Transform::from_translation(base + Vec3::new(-12.0, 1.0, -10.0)),
    ));
    world.spawn((
        Water3d {
            infinite_ocean: true,
            wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                resolution: 32,
                ..Default::default()
            }),
            ..Default::default()
        },
        Transform::from_translation(base),
    ));
    let clouds = world
        .spawn(VolumetricClouds3d {
            base_altitude: base.y + 200.0,
            layer_thickness: 120.0,
            coverage: 0.95,
            density: 0.09,
            shadow_strength: 1.0,
            shadow_extent: 512.0,
            cloud_scale: 1.0 / 640.0,
            weather_scale: 1.0 / 1800.0,
            ..Default::default()
        })
        .id();
    world.spawn(VolumetricFog3d {
        base_height: base.y + 2.0,
        max_distance: 100.0,
        grid_dimensions: FogGridDimensions([32, 24, 32]),
        ..Default::default()
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    let verify_sun = |world: &World| {
        let direction = world
            .get::<GlobalTransform>(light)
            .unwrap()
            .affine()
            .transform_vector3(Vec3::NEG_Z)
            .normalize();
        assert!(direction.abs_diff_eq(-toward_sun, 1e-5), "{direction:?}");
    };
    verify_sun(app.world());

    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 0..5 {
        render.draw_at(app.world(), generation, index);
    }
    let (control, control_work) = render.draw_at(app.world(), generation, 5);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 0..4 {
        render.draw_at(app.world(), generation, index);
    }
    let (before, _) = render.draw_at(app.world(), generation, 4);
    app.world_mut()
        .unwrap()
        .resource_mut::<FloatingOriginSettings3d>()
        .enabled = true;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let offset = world.resource::<WorldOriginOffset3d>();
    assert_eq!(offset.last_delta, base);
    assert_eq!(offset.generation, 1);
    verify_sun(world);
    render.set_poses(cameras.map(|camera| *world.get::<Transform>(camera).unwrap()));
    let (after, work) = render.draw_at(world, generation, 5);
    let deltas = [0, 1].map(|view| mean_rgb_delta(&control, view, &after, view, 0..HEIGHT));
    eprintln!(
        "50 km rebase mean sRGB channel error: sky {:.6}/255, surfaces {:.6}/255",
        deltas[0], deltas[1]
    );
    for (capture, frame) in [
        ("before", &before),
        ("control", &control),
        ("after", &after),
    ] {
        frame.capture(&format!("origin-50km-{capture}"));
    }
    app.world_mut()
        .unwrap()
        .get_mut::<VolumetricClouds3d>(clouds)
        .unwrap()
        .shadow_strength = 0.0;
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 0..5 {
        render.draw_at(app.world(), generation, index);
    }
    let (unshadowed, _) = render.draw_at(app.world(), generation, 5);
    unshadowed.capture("origin-50km-no-cloud-shadow");
    let brightened = after
        .pixels(1, 60..HEIGHT)
        .zip(unshadowed.pixels(1, 60..HEIGHT))
        .filter(|(shadowed, lit)| {
            (0..3)
                .map(|i| i16::from(lit[i]) - i16::from(shadowed[i]))
                .sum::<i16>()
                > 6
        })
        .count();
    assert!(
        brightened > 32,
        "surface pixels darkened by clouds: {brightened}"
    );
    assert_eq!(
        work.created_buffer_calls, control_work.created_buffer_calls,
        "{work:?} vs {control_work:?}"
    );
    assert_eq!(
        work.created_texture_calls, control_work.created_texture_calls,
        "{work:?} vs {control_work:?}"
    );
    assert!(mean_rgb_delta(&clear, 0, &control, 0, 0..HEIGHT) > 2.0);
    assert!(mean_rgb_delta(&clear, 1, &control, 1, 0..HEIGHT) > 8.0);
    assert!(deltas.into_iter().all(|delta| delta < 0.5), "{deltas:?}");
}
