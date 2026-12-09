#![cfg(not(target_family = "wasm"))]

use std::{f32::consts::TAU, path::Path, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Material3dAsset, Material3dDescriptor, ShadingModel3d},
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, AtmosphericSky3d, Camera3d, DayNightCycle3d, DayNightMoonLight, DayNightSunLight,
    DirectionalLight, Gpu3dPass, Mesh3d, PointLight, Projection3d, Render3dPlugin, SpotLight,
    StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderPlugin, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
    ViewportRect, build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, readback_rgba8},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, Spatial3dPlugin, Transform3d};
use nara_world_3d::{
    Heightfield3dAsset, InteractorShape3d, Terrain3d, TerrainLayer3d, Water3d, World3dPlugin,
    WorldInteractor3d, WorldInteractorState3d, install_world_3d_features,
};

struct Offscreen {
    gpu: GpuContext,
    renderer: Renderer,
    generation: RenderFrameSourceGeneration,
    views: [RenderViewId; 2],
    image: RenderImagePacket,
    index: u64,
}

impl Offscreen {
    fn new(width: u32, height: u32) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .expect("native WGPU adapter");
        let info = gpu.adapter().get_info();
        eprintln!("Water probe adapter: {} ({:?})", info.name, info.backend);
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, pass)
            .unwrap();
        Self {
            gpu,
            renderer,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            views: std::array::from_fn(|_| RenderViewId::try_acquire().unwrap()),
            image: RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(width, height).unwrap(),
            )
            .unwrap(),
            index: 0,
        }
    }

    fn render(
        &mut self,
        world: &World,
        camera: Entity,
        pose: Transform3d,
        projection: Projection3d,
    ) -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
        self.render_views(world, [(camera, pose)], projection)
    }

    fn render_views<const N: usize>(
        &mut self,
        world: &World,
        cameras: [(Entity, Transform3d); N],
        projection: Projection3d,
    ) -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
        let extent = self.image.extent();
        let width = extent.width / N as u32;
        let mut views = ExtractedViews::default();
        for (index, (camera, pose)) in cameras.into_iter().enumerate() {
            let viewport =
                ViewportRect::new(index as u32 * width, 0, width, extent.height).unwrap();
            views.push(ExtractedView {
                id: self.views[index],
                camera_entity: camera,
                target: RenderTarget::Image(self.image.image()),
                order: index as i32,
                viewport,
                mapping: projection
                    .view_mapping(pose.affine().into(), viewport)
                    .unwrap()
                    .into(),
                load: if index == 0 {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::ClearViewport(Color::BLACK)
                },
            });
        }
        let packet =
            build_image_render_frame_packet(self.generation, self.index, &views, self.image)
                .unwrap()
                .unwrap();
        self.index += 1;
        let input = RenderInput::capture(world, packet);
        let (output, report) = self.renderer.render_to_image(world, &input).unwrap();
        let bytes = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        self.renderer.check_errors().unwrap();
        (
            bytes
                .chunks_exact(4)
                .map(|rgba| rgba.try_into().unwrap())
                .collect(),
            report.work,
        )
    }

    fn capture(&self, name: &str, pixels: &[[u8; 4]]) {
        if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
            let extent = self.image.extent();
            let path = Path::new(&directory).join(format!("{name}.png"));
            nara_render_core::gpu::write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(pixels),
            )
            .unwrap();
        }
    }
}

fn world_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        Spatial3dPlugin,
        RenderPlugin::default(),
        Render3dPlugin,
        World3dPlugin,
    ))
    .unwrap();
    app
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn water_body_reflectance_follows_day_night_cycle() {
    let mut app = world_app();
    let world = app.world_mut().unwrap();
    world.spawn((DayNightSunLight, DirectionalLight::default()));
    world.spawn((DayNightMoonLight, DirectionalLight::default()));
    world.spawn(AmbientLight::default());
    let pose = Transform3d::looking_at(Vec3::new(0.0, 6.0, 8.0), Vec3::ZERO, Vec3::Y).unwrap();
    let camera = world
        .spawn((
            Camera3d::default(),
            pose,
            AtmosphericSky3d::noon(),
            DayNightCycle3d {
                time_of_day_hours: 12.0,
                ..Default::default()
            },
        ))
        .id();
    let water = Water3d {
        size: Vec2::splat(50.0),
        wave_amplitude: 0.0,
        fresnel_f0: 0.0,
        ..Default::default()
    };
    let entity = world.spawn(water).id();
    let mut render = Offscreen::new(112, 80);
    let [noon, midnight] = [12.0, 0.0].map(|hour| {
        app.world_mut()
            .unwrap()
            .get_mut::<DayNightCycle3d>(camera)
            .unwrap()
            .time_of_day_hours = hour;
        app.update_with_delta(Duration::ZERO).unwrap();
        let (pixels, _) = render.render(app.world(), camera, pose, Projection3d::default());
        pixels[40 * 112 + 56]
    });
    assert_eq!(app.world().get::<Water3d>(entity), Some(&water));
    eprintln!("Deep water at noon {noon:?} and midnight {midnight:?}");
    assert!(noon[2] > noon[0] + 30 && noon[1] > noon[0] + 20, "{noon:?}");
    assert!(
        u16::from(noon[2]) > u16::from(midnight[2]) * 2,
        "noon {noon:?}, midnight {midnight:?}"
    );
}

fn unlit_box(world: &mut World, center: Vec3, size: Vec3, color: Color) -> Entity {
    let pose = Transform3d::from_translation(center);
    world
        .spawn((
            Mesh3d(geometry::cuboid(size).unwrap()),
            pose,
            GlobalTransform3d::from_transform(pose),
            StandardMaterial(std::sync::Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    shading_model: ShadingModel3d::Unlit,
                    base_color: color,
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id()
}

fn brightest_increase(before: &[[u8; 4]], after: &[[u8; 4]], channel: usize) -> u8 {
    before
        .iter()
        .zip(after)
        .map(|(before, after)| after[channel].saturating_sub(before[channel]))
        .max()
        .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn local_light_highlights_and_ssr_use_opaque_geometry_without_steady_allocations() {
    let mut world = World::new();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.10,
    });
    let camera = world.spawn(Camera3d::default()).id();
    let pose =
        Transform3d::looking_at(Vec3::new(0.0, 4.0, 8.0), Vec3::new(0.0, 0.5, -2.0), Vec3::Y)
            .unwrap();
    let projection = Projection3d::Perspective {
        fov_y: 0.92,
        near: 0.1,
        far: Some(120.0),
    };
    let water = world
        .spawn((
            Water3d {
                size: Vec2::splat(50.0),
                wave_amplitude: 0.0,
                foam_depth: 0.0,
                fresnel_f0: 0.08,
                roughness: 0.24,
                ssr_strength: 0.0,
                ..Default::default()
            },
            GlobalTransform3d::IDENTITY,
        ))
        .id();

    // Saturate the selection budget with weak lights. Relevance must win over spawn order.
    let weak = (0..80)
        .map(|x| {
            world
                .spawn((
                    PointLight {
                        intensity: 0.001,
                        range: 7.0,
                        ..Default::default()
                    },
                    GlobalTransform3d::from_transform(Transform3d::from_xyz(
                        x as f32 * 0.2 - 8.0,
                        2.0,
                        -3.0,
                    )),
                ))
                .id()
        })
        .collect::<Vec<_>>();
    let mut render = Offscreen::new(192, 144);
    let (baseline, _) = render.render(&world, camera, pose, projection);
    let point = PointLight {
        color: Color::rgb(1.0, 0.12, 0.04),
        intensity: 24.0,
        range: 14.0,
        ..Default::default()
    };
    let point_pose = GlobalTransform3d::from_transform(Transform3d::from_xyz(-3.5, 3.0, -3.5));
    let point = world
        .spawn((
            point,
            point_pose,
            InheritedVisibility::HIDDEN,
            RenderLayers::layer(7),
        ))
        .id();
    let (hidden, _) = render.render(&world, camera, pose, projection);
    assert!(
        hidden == baseline,
        "hidden local lights must contribute no radiance"
    );
    world.entity_mut(point).insert(InheritedVisibility::VISIBLE);
    let (masked, _) = render.render(&world, camera, pose, projection);
    assert!(
        masked == baseline,
        "local lights honor the active camera's layer mask"
    );
    world.entity_mut(point).remove::<RenderLayers>();
    let (point_pixels, _) = render.render(&world, camera, pose, projection);
    let point_delta = brightest_increase(&baseline, &point_pixels, 0);
    assert!(point_delta > 40, "point reflection red delta {point_delta}");
    world.despawn(point);
    for light in weak {
        world.despawn(light);
    }
    let (baseline, _) = render.render(&world, camera, pose, projection);

    let spot_pose =
        Transform3d::looking_at(Vec3::new(3.5, 3.0, -3.5), Vec3::new(2.0, 0.0, 1.4), Vec3::Y)
            .unwrap();
    let spot = world
        .spawn((
            SpotLight {
                color: Color::rgb(0.08, 0.25, 1.0),
                intensity: 30.0,
                range: 14.0,
                inner_angle: 0.22,
                outer_angle: 0.42,
                ..Default::default()
            },
            GlobalTransform3d::from_transform(spot_pose),
        ))
        .id();
    let (spot_pixels, _) = render.render(&world, camera, pose, projection);
    let spot_delta = brightest_increase(&baseline, &spot_pixels, 2);
    assert!(spot_delta > 40, "spot reflection blue delta {spot_delta}");
    world
        .entity_mut(spot)
        .insert(GlobalTransform3d::from_transform(
            Transform3d::looking_to(spot_pose.translation, Vec3::Y, Vec3::Z).unwrap(),
        ));
    let (away, _) = render.render(&world, camera, pose, projection);
    assert!(
        away == baseline,
        "spotlights must fall off beyond their outer cones"
    );
    world.despawn(spot);

    unlit_box(
        &mut world,
        Vec3::new(0.0, 2.0, -4.0),
        Vec3::new(2.5, 2.4, 1.3),
        Color::rgb(1.0, 0.02, 0.09),
    );
    let (without_ssr, _) = render.render(&world, camera, pose, projection);
    world.get_mut::<Water3d>(water).unwrap().ssr_strength = 1.0;
    let (with_ssr, _) = render.render(&world, camera, pose, projection);
    let reflected_opaque = brightest_increase(&without_ssr, &with_ssr, 0);
    eprintln!("Point red Δ{point_delta}, spot blue Δ{spot_delta}, SSR red Δ{reflected_opaque}");
    assert!(
        reflected_opaque > 35,
        "SSR must reflect the red box, red delta {reflected_opaque}"
    );
    render.capture("water-ssr-probe", &with_ssr);

    // Reuse the same view, frame target and snapshot layouts after the history warms up.
    let _ = render.render(&world, camera, pose, projection);
    let (_, work) = render.render(&world, camera, pose, projection);
    eprintln!(
        "Steady water buffer/texture allocations: {}/{}",
        work.created_buffer_calls, work.created_texture_calls
    );
    assert_eq!(
        (work.created_buffer_calls, work.created_texture_calls),
        (0, 0)
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_wakes_keep_their_view_budget() {
    const WIDTH: usize = 192;
    const HEIGHT: usize = 144;
    const SEPARATION: f32 = 42.0;
    let mut app = world_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        AmbientLight {
            color: Color::WHITE,
            intensity: 0.55,
        },
        RenderLayers::ALL,
    ));
    let cameras = [0.0, SEPARATION].map(|x| {
        let layer = RenderLayers::layer(u8::from(x > 0.0));
        let pose =
            Transform3d::looking_at(Vec3::new(x, 8.0, 15.0), Vec3::new(x, 0.0, -3.0), Vec3::Y)
                .unwrap();
        world.spawn((
            Water3d {
                size: Vec2::splat(40.0),
                subdivisions: 96,
                wave_amplitude: 0.0,
                foam_depth: 0.0,
                ssr_strength: 0.0,
                render_layers: layer,
                ..Default::default()
            },
            Transform3d::from_xyz(x, 0.0, 0.0),
        ));
        (world.spawn((Camera3d::default(), pose, layer)).id(), pose)
    });
    let mut render = Offscreen::new((WIDTH * 2) as u32, HEIGHT as u32);
    let projection = Projection3d::Perspective {
        fov_y: 0.8,
        near: 0.1,
        far: Some(80.0),
    };
    let boat = WorldInteractor3d {
        shape: InteractorShape3d::Capsule {
            half_height: 0.85,
            radius: 0.60,
            axis: Vec3::Z,
        },
        velocity_override: Some(Vec3::NEG_Z * 8.0),
        wake_strength: 1.4,
        ..Default::default()
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    let (still, _) = render.render_views(app.world(), cameras, projection);
    app.world_mut()
        .unwrap()
        .spawn((boat, Transform3d::from_xyz(SEPARATION, 0.1, -6.0)));
    app.update_with_delta(Duration::ZERO).unwrap();
    let (one_boat, _) = render.render_views(app.world(), cameras, projection);

    // The left boats are all closer to their camera than the right boat is to its own camera.
    let world = app.world_mut().unwrap();
    for i in 0..72 {
        world.spawn((
            WorldInteractor3d {
                wake_strength: 0.15,
                ..boat
            },
            Transform3d::from_xyz(
                (i % 12) as f32 * 0.55 - 3.0,
                0.1,
                2.5 + (i / 12) as f32 * 0.7,
            ),
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldInteractorState3d>()
            .samples()
            .len(),
        73
    );
    let (crowded, _) = render.render_views(app.world(), cameras, projection);
    let changes = |before: &[[u8; 4]], after: &[[u8; 4]], view: usize, threshold: u8| {
        before
            .iter()
            .zip(after)
            .enumerate()
            .filter(|(index, (a, b))| {
                index % (WIDTH * 2) / WIDTH == view
                    && (0..3).any(|channel| a[channel].abs_diff(b[channel]) > threshold)
            })
            .count()
    };
    let right_wake = changes(&still, &one_boat, 1, 12);
    let left_wakes = changes(&one_boat, &crowded, 0, 12);
    let right_delta = changes(&one_boat, &crowded, 1, 0);
    eprintln!(
        "Split wakes: right boat {right_wake} pixels, left fleet {left_wakes} pixels, right fleet delta {right_delta} pixels"
    );
    assert!(right_wake > 100 && left_wakes > 100 && right_delta == 0);
    let _ = render.render_views(app.world(), cameras, projection);
    let (_, work) = render.render_views(app.world(), cameras, projection);
    assert_eq!(
        (work.created_buffer_calls, work.created_texture_calls),
        (0, 0)
    );
    render.capture("split-screen-boat-wakes", &crowded);
}

fn rock_relief(u: f32, v: f32) -> f32 {
    let fold = 0.48 * (u - 2.0 * v).sin() + 0.16 * (5.0 * u + 3.0 * v).sin();
    let seam = (3.0 * v + fold).sin().abs().powi(3);
    let fractures = (4.0 * u + 3.0 * v + 0.9 * (u + 2.0 * v).sin()).cos();
    let chips = (7.0 * u - 11.0 * v + 2.2 * (2.0 * u - v).sin()).sin();
    let grain = (23.0 * u + 17.0 * v).sin() * (31.0 * u - 19.0 * v).cos();
    0.54 - 0.26 * seam + 0.11 * fractures + 0.08 * chips + 0.036 * grain
}

fn cliff_texture(world: &mut World, slot: u8, space: ImageColorSpace) -> AssetProductRef {
    let reference = AssetProductRef::from_bytes([slot; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(reference)
        .unwrap();
    let edge = 256;
    let axis = TAU / edge as f32;
    let texels = (0..edge * edge)
        .flat_map(|index| {
            let u = (index % edge) as f32 * axis;
            let v = (index / edge) as f32 * axis;
            let relief = rock_relief(u, v);
            match slot {
                1 => [
                    (112.0 + 117.0 * relief) as u8,
                    (85.0 + 122.0 * relief) as u8,
                    (65.0 + 133.0 * relief) as u8,
                    255,
                ],
                2 => {
                    let dx = rock_relief(u + axis, v) - rock_relief(u - axis, v);
                    let dy = rock_relief(u, v + axis) - rock_relief(u, v - axis);
                    let n = Vec3::new(-3.5 * dx, -3.5 * dy, 1.0).normalize();
                    [
                        (128.0 + 127.0 * n.x) as u8,
                        (128.0 + 127.0 * n.y) as u8,
                        (128.0 + 127.0 * n.z) as u8,
                        255,
                    ]
                }
                _ => [
                    (155.0 + 100.0 * relief) as u8,
                    (143.0 + 110.0 * relief) as u8,
                    0,
                    255,
                ],
            }
        })
        .collect::<Vec<_>>();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(edge, edge),
            ImageFormat::Rgba8,
            space,
            texels,
        )
        .unwrap(),
    );
    reference
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn textured_cliff_reflects_in_physically_lit_water() {
    const WIDTH: u32 = 960;
    const HEIGHT: u32 = 600;
    let mut world = World::new();
    let sun = Vec3::new(-0.45, 0.80, 0.41).normalize();
    let camera = world
        .spawn((
            Camera3d::default(),
            AtmosphericSky3d {
                sun_direction: sun,
                ..AtmosphericSky3d::noon()
            },
        ))
        .id();
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.93, 0.82),
            intensity: 2.2,
            shadows_enabled: false,
        },
        GlobalTransform3d::from_transform(
            Transform3d::looking_to(Vec3::ZERO, -sun, Vec3::Y).unwrap(),
        ),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.53, 0.69, 0.90),
        intensity: 0.18,
    });
    let mut terrain = Terrain3d::new(
        Heightfield3dAsset::from_fn(257, 257, Vec2::splat(72.0), 1.0, |x, z| {
            let shore = z + 6.5 + 1.35 * (x * 0.23).sin() + x * 0.09;
            let shelf = (0.22 - shore * 0.32).clamp(-4.6, 1.25);
            let face = ((-shore - 3.1) / (3.3 + 0.55 * (x * 0.58).cos())).clamp(0.0, 1.0);
            let summit = 7.6 + 1.4 * (x * 0.22).sin() + 0.72 * (x * 0.56).cos();
            let fissures = 0.32 * (x * 0.67 + z * 0.93).sin() + 0.15 * (x * 1.29 + z * 1.18).cos();
            shelf + face * (summit + fissures)
        })
        .unwrap(),
    );
    terrain.layers[0].base_color = Color::rgb(0.42, 0.29, 0.16);
    terrain.layers[1] = TerrainLayer3d {
        base_color: Color::WHITE,
        base_color_texture: Some(cliff_texture(&mut world, 1, ImageColorSpace::Srgb)),
        normal_texture: Some(cliff_texture(&mut world, 2, ImageColorSpace::Linear)),
        roughness_ao_texture: Some(cliff_texture(&mut world, 3, ImageColorSpace::Linear)),
        uv_scale: 0.23,
        ..Default::default()
    };
    terrain.slope_layer = Some(1);
    terrain.slope_start = 0.12;
    terrain.slope_end = 0.36;
    terrain.ring_grid_resolution = 128;
    world.spawn((terrain, GlobalTransform3d::IDENTITY));
    let water = world
        .spawn((
            Water3d {
                size: Vec2::splat(72.0),
                subdivisions: 160,
                wave_amplitude: 0.034,
                wave_frequency: 0.92,
                foam_depth: 0.22,
                roughness: 0.15,
                ssr_strength: 0.0,
                ..Default::default()
            },
            GlobalTransform3d::IDENTITY,
        ))
        .id();
    let pose = Transform3d::looking_at(
        Vec3::new(4.0, 4.8, 14.0),
        Vec3::new(0.0, 1.7, -9.0),
        Vec3::Y,
    )
    .unwrap();
    let projection = Projection3d::Perspective {
        fov_y: 0.77,
        near: 0.1,
        far: Some(180.0),
    };
    let mut render = Offscreen::new(WIDTH, HEIGHT);
    let (sky_reflection, _) = render.render(&world, camera, pose, projection);
    world.get_mut::<Water3d>(water).unwrap().ssr_strength = 0.85;
    let (cliff_reflection, _) = render.render(&world, camera, pose, projection);
    world.spawn((
        PointLight {
            color: Color::rgb(1.0, 0.38, 0.10),
            intensity: 7.0,
            range: 10.0,
            ..Default::default()
        },
        GlobalTransform3d::from_transform(Transform3d::from_xyz(-4.3, 2.3, -3.5)),
    ));
    let (lit, _) = render.render(&world, camera, pose, projection);
    let bottom = (WIDTH * HEIGHT / 2) as usize;
    let cliff_delta = brightest_increase(&sky_reflection[bottom..], &cliff_reflection[bottom..], 0);
    let light_delta = brightest_increase(&cliff_reflection[bottom..], &lit[bottom..], 0);
    eprintln!("Cliff and water capture: SSR red Δ{cliff_delta}, point red Δ{light_delta}");
    render.capture("textured-cliff-water", &lit);
    assert!(cliff_delta > 8 && light_delta > 16);
}
