use std::{
    f32::consts::{FRAC_PI_4, TAU},
    path::Path,
    time::Duration,
};

use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Material3dAsset, Material3dDescriptor, ShadingModel3d},
};
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, AtmosphericSky3d, Camera, CameraProjection, DayNightCycle3d, DayNightMoonLight,
    DayNightSunLight, DirectionalLight, EnvironmentMap, Fog3d, FogMode3d, Gpu3dPass, LightCookie3d,
    Mesh3d, NotShadowCaster, PointLight, ReflectionProbe3d, Render3dCorePlugin, ShadowConfig3d,
    Skybox, SpotLight, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, MAX_VIEWS_PER_TARGET, PostProcessMode,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    RenderViewId, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, Renderer, WgpuImageOutput, WgpuNativeWorkStats, readback_rgba8,
    },
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialPlugin, Transform};
use nara_world_3d::{
    FogGridDimensions, FoliageField3d, Heightfield3dAsset, InteractorShape3d, Terrain3d,
    TerrainLayer3d, VolumetricFog3d, Water3d, WaterPlanarReflection, WaterPlanarReflections,
    World3dPlugin, WorldInteractor3d, WorldInteractorState3d, install_world_3d_features,
};

mod pixel_env;

struct Offscreen {
    gpu: GpuContext,
    renderer: Renderer,
    generation: RenderFrameSourceGeneration,
    views: [RenderViewId; MAX_VIEWS_PER_TARGET],
    image: RenderImagePacket,
    index: u64,
}

impl Offscreen {
    fn new(width: u32, height: u32) -> Self {
        Self::with_features(width, height, |_| {})
    }

    fn with_features(width: u32, height: u32, register: impl FnOnce(&mut Gpu3dPass)) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: if cfg!(target_os = "macos") {
                    wgpu::Backends::METAL
                } else {
                    wgpu::Backends::VULKAN
                },
                ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
            }),
            None,
        )
        .expect("native WGPU adapter");
        let info = gpu.adapter().get_info();
        assert_eq!(
            info.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        eprintln!("Water probe adapter: {} ({:?})", info.name, info.backend);
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        register(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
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

    fn without_post_processing(mut self) -> Self {
        self.image = self.image.with_post_process_mode(PostProcessMode::Disabled);
        self
    }

    fn render(
        &mut self,
        world: &World,
        camera: Entity,
        pose: Transform,
        projection: CameraProjection,
    ) -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
        self.render_views(world, [(camera, pose)], projection)
    }

    fn render_views<const N: usize>(
        &mut self,
        world: &World,
        cameras: [(Entity, Transform); N],
        projection: CameraProjection,
    ) -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
        let (output, work) = self.submit_views(world, self.image, cameras, projection);
        let bytes = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        self.renderer.check_errors().unwrap();
        (bytes.as_chunks::<4>().0.to_vec(), work)
    }

    fn submit_views<const N: usize>(
        &mut self,
        world: &World,
        image: RenderImagePacket,
        cameras: [(Entity, Transform); N],
        projection: CameraProjection,
    ) -> (WgpuImageOutput, WgpuNativeWorkStats) {
        let extent = image.extent();
        let width = extent.width / N as u32;
        let mut views = ExtractedViews::default();
        for (index, (camera, pose)) in cameras.into_iter().enumerate() {
            let camera_settings = world.get::<Camera>(camera).unwrap();
            let clear = camera_settings.clear_color.unwrap_or(Color::BLACK);
            let viewport =
                ViewportRect::new(index as u32 * width, 0, width, extent.height).unwrap();
            views.push(ExtractedView {
                view_layers: camera_settings.render_layers.mask(),
                id: self.views[index],
                camera_entity: camera,
                target: RenderTarget::Image(image.image()),
                order: index as i32,
                viewport,
                mapping: projection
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
        let packet = build_image_render_frame_packet(self.generation, self.index, &views, image)
            .unwrap()
            .unwrap();
        self.index += 1;
        let input = RenderInput::capture(world, packet);
        let (output, report) = self.renderer.render_to_image(world, &input).unwrap();
        (output, report.work)
    }

    fn center_pixel(&self, pixels: &[[u8; 4]]) -> [u8; 4] {
        let extent = self.image.extent();
        pixels[(extent.width * (extent.height / 2) + extent.width / 2) as usize]
    }

    fn capture(&self, name: &str, pixels: &[[u8; 4]]) {
        if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
            let extent = self.image.extent();
            let path = Path::new(&directory).join(format!("{name}.png"));
            nara_render_host::write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(pixels),
            )
            .unwrap();
        }
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn infinite_ocean_exclusion_and_custom_surface_reuse_pipelines() {
    use nara_core::Vec4;
    use nara_world_3d::{
        WaterExclusion3d, WaterExclusionShape3d, WaterSurfaceHook, WaterSurfaceParams3d,
    };

    const EDGE: usize = 320;
    let mut render = Offscreen::new(EDGE as u32, EDGE as u32).without_post_processing();
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = overhead_camera();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 8.0,
        near: 0.1,
        far: 40.0,
    };
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.9,
    });
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(20.0)).unwrap()),
        StandardMaterial::unlit(Color::rgb(0.82, 0.37, 0.12)),
        GlobalTransform::from_transform(Transform::from_xyz(0.0, -3.0, 0.0)),
    ));
    let (floor, _) = render.render(&world, camera, pose, projection);
    let ocean = world
        .spawn((
            Water3d {
                infinite_ocean: true,
                absorption: Vec3::splat(2.0),
                deep_color: Color::rgb(0.025, 0.21, 0.55),
                wave_amplitude: 0.12,
                ssr_strength: 0.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
        ))
        .id();
    let dock = world
        .spawn((
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Box {
                    half_extents: Vec3::new(1.5, 2.0, 1.0),
                },
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
        ))
        .id();
    let (cutout, _) = render.render(&world, camera, pose, projection);
    render.capture("exclusion_cutout", &cutout);
    // At 40 pixels per meter the edges fall between adjacent pixel centers.
    let check_dock = |pixels: &[[u8; 4]]| {
        for y in 10..EDGE - 10 {
            for x in 10..EDGE - 10 {
                let i = y * EDGE + x;
                let delta = pixels[i][0].abs_diff(floor[i][0]);
                if (100..220).contains(&x) && (120..200).contains(&y) {
                    assert!(
                        pixels[i]
                            .iter()
                            .zip(floor[i])
                            .all(|(a, b)| a.abs_diff(b) <= 2),
                        "dry {x} {y}"
                    );
                } else {
                    assert!(delta > 45, "wet {x} {y} {:?} {:?}", pixels[i], floor[i]);
                }
            }
        }
    };
    check_dock(&cutout);
    let steady = |render: &mut Offscreen, world: &World| {
        let (pixels, work) = render.render(world, camera, pose, projection);
        assert_eq!(
            (work.created_pipeline_calls, work.created_buffer_calls),
            (0, 0),
            "{work:?}"
        );
        check_dock(&pixels);
        pixels
    };
    let stock = steady(&mut render, &world);
    render.capture("stock_water", &stock);
    let source = include_str!("shaders/lagoon.wesl");
    #[cfg(feature = "shader-wesl")]
    let hook = WaterSurfaceHook::from_wesl(
        nara_render_core::shader::WeslSource::new("lagoon.wesl", source),
        |path, _| Err(path.to_string()),
    );
    #[cfg(not(feature = "shader-wesl"))]
    let hook = WaterSurfaceHook::from_wgsl(source);
    let cooked = hook.encode_cooked().unwrap();
    let hook = WaterSurfaceHook::from_cooked(&cooked);
    assert!(hook.diagnostic().is_none(), "{:?}", hook.diagnostic());
    world.entity_mut(ocean).insert((
        hook,
        WaterSurfaceParams3d {
            custom_params: Vec4::new(0.02, 0.95, 0.65, 4.0),
        },
    ));
    let _ = render.render(&world, camera, pose, projection);
    let custom = steady(&mut render, &world);
    render.capture("custom_hook_water", &custom);
    let changed = stock
        .iter()
        .zip(&custom)
        .filter(|(a, b)| a[1].abs_diff(b[1]) > 30)
        .count();
    assert!(changed > EDGE * EDGE / 3, "changed pixels: {changed}");
    world
        .entity_mut(ocean)
        .insert(WaterSurfaceHook::from_cooked(&cooked));
    world
        .get_mut::<WaterSurfaceParams3d>(ocean)
        .unwrap()
        .custom_params
        .y = 0.05;
    let tinted = steady(&mut render, &world);
    assert!(custom[40 * EDGE + 40][1] > tinted[40 * EDGE + 40][1] + 30);
    world
        .entity_mut(ocean)
        .insert(WaterSurfaceHook::from_wgsl("broken"));
    let fallback = steady(&mut render, &world);
    assert_eq!(fallback, stock);

    // Switch shape and pose without rebuilding the water pipeline.
    world.get_mut::<WaterExclusion3d>(dock).unwrap().shape = WaterExclusionShape3d::Cylinder {
        radius: 1.0,
        half_height: 2.0,
    };
    let transform = Transform {
        translation: Vec3::X * 0.5,
        rotation: nara_core::Quat::from_rotation_y(FRAC_PI_4),
        scale: Vec3::new(2.0, 1.0, 0.5),
    };
    world
        .entity_mut(dock)
        .insert(GlobalTransform::from_transform(transform));
    let (ellipse, _) = render.render(&world, camera, pose, projection);
    for (x, y, dry) in [
        (180, 160, true),
        (220, 120, true),
        (220, 200, false),
        (212, 160, false),
    ] {
        let i = y * EDGE + x;
        assert_eq!(ellipse[i][0].abs_diff(floor[i][0]) <= 2, dry);
    }
}

#[path = "wave21b_lighting.rs"]
mod wave21b_lighting;

mod gpu_native {
    use super::*;
    use nara_world_3d::{River3d, RiverControlPoint3d};

    #[test]
    #[ignore = "requires a native Metal or Vulkan adapter"]
    fn grazing_river_filters_rapids_with_and_without_atmosphere() {
        const WIDTH: usize = 384;
        const HEIGHT: usize = 320;
        let mut render = Offscreen::new(WIDTH as u32, HEIGHT as u32).without_post_processing();
        let mut world = World::new();
        let camera = world
            .spawn(Camera {
                clear_color: Some(Color::rgb(0.48, 0.72, 0.94)),
                ..Camera::pbr_3d()
            })
            .id();
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.8,
        });
        let river = world
            .spawn(River3d {
                points: [-125.0, -60.0]
                    .map(|z| RiverControlPoint3d {
                        position: Vec3::new(0.0, 0.0, z),
                        half_width: 6.0,
                        flow_speed: 1.6,
                        rapids: 0.8,
                        ..Default::default()
                    })
                    .to_vec(),
                ..Default::default()
            })
            .id();
        let focus = Vec3::NEG_Z * 90.0;
        let pose = Transform::from_xyz(0.0, 6.0, 0.0)
            .try_looking_at(focus, Vec3::Y)
            .unwrap();
        let projection = CameraProjection::Perspective {
            fov_y: 0.35,
            near: 0.1,
            far: None,
        };
        // Project only the interior 70..115 m reach (Up.V = 0.052..0.085).
        // Even at its far end the center 48 columns lie within half the bank width.
        let viewport = ViewportRect::new(0, 0, WIDTH as u32, HEIGHT as u32).unwrap();
        let lens = Camera {
            projection,
            ..Camera::pbr_3d()
        };
        let row = |distance| {
            lens.world_to_viewport(Vec3::NEG_Z * distance, pose.affine().into(), viewport)
                .unwrap()
                .y
                .round() as usize
        };
        let rows = row(115.0)..row(70.0);
        let columns = WIDTH / 2 - 24..WIDTH / 2 + 24;
        assert!(rows.len() >= 28);
        let luma = |p: [u8; 4]| {
            0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])
        };
        let [clear, sky] = [false, true].map(|atmosphere| {
            if atmosphere {
                world.entity_mut(camera).insert(AtmosphericSky3d::noon());
            }
            let (pixels, _) = render.render(&world, camera, pose, projection);
            render.capture(
                if atmosphere {
                    "river_sky"
                } else {
                    "river_clear"
                },
                &pixels,
            );
            let mut max_step = 0.0_f32;
            let mut sum = 0.0;
            for y in rows.clone() {
                for x in columns.clone() {
                    let i = y * WIDTH + x;
                    assert_ne!(
                        pixels[i][..3],
                        [0; 3],
                        "black river at ({x}, {y}), sky={atmosphere}"
                    );
                    let value = luma(pixels[i]);
                    sum += value;
                    for neighbor in [i + 1, i + WIDTH] {
                        max_step = max_step.max((value - luma(pixels[neighbor])).abs());
                    }
                }
            }
            let mean = sum / (rows.len() * columns.len()) as f32;
            assert!(
                max_step < 12.0,
                "sky={atmosphere}, mean={mean}, max step={max_step}"
            );
            if !atmosphere {
                assert!(mean + 10.0 < luma(pixels[WIDTH / 2]), "missing river");
            }
            mean
        });
        assert!(sky > clear + 10.0, "sky={sky}, clear={clear}");

        // Resolve the 0.42 m chop at the same grazing angle. With constant
        // ambient light and no sky or foam, only Fresnel varies across the strip.
        world.entity_mut(camera).remove::<AtmosphericSky3d>();
        for point in &mut world.get_mut::<River3d>(river).unwrap().points {
            point.rapids = 0.0;
        }
        let close = Transform::from_translation(focus + Vec3::new(0.0, 0.3, 4.5))
            .try_looking_at(focus, Vec3::Y)
            .unwrap();
        let (pixels, _) = render.render(
            &world,
            camera,
            close,
            CameraProjection::Orthographic {
                height: 0.5,
                zoom: 1.0,
                near: 0.1,
                far: 10.0,
            },
        );
        render.capture("river_resolved", &pixels);
        let values = (HEIGHT / 4..3 * HEIGHT / 4).map(|y| pixels[y * WIDTH + WIDTH / 2][2]);
        let minimum = values.clone().min().unwrap();
        assert!(
            minimum > 0,
            "back-facing resolved slopes lost all transmission"
        );
        let range = values.max().unwrap() - minimum;
        assert!(range > 8, "resolved ripple contrast lost: {range}");
    }
}

fn world_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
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
    let pose = Transform::from_translation(Vec3::new(0.0, 6.0, 8.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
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
        let (pixels, _) = render.render(app.world(), camera, pose, CameraProjection::default());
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
    let pose = Transform::from_translation(center);
    world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
            pose,
            GlobalTransform::from_transform(pose),
            StandardMaterial::from_asset(std::sync::Arc::new(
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

fn flat_water() -> Water3d {
    Water3d {
        size: Vec2::splat(30.0),
        shallow_color: Color::WHITE,
        deep_color: Color::WHITE,
        wave_amplitude: 0.0,
        foam_depth: 0.0,
        ssr_strength: 0.0,
        fresnel_f0: 0.0,
        ..Default::default()
    }
}

fn overhead_camera() -> Transform {
    Transform::from_translation(Vec3::Y * 8.0)
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap()
}

fn homogeneous_fog() -> VolumetricFog3d {
    VolumetricFog3d {
        base_density: 0.3,
        height_falloff: 0.0,
        albedo: nara_core::LinearRgb::WHITE,
        ambient_inscatter: nara_core::LinearRgb::BLACK,
        anisotropy: 0.0,
        max_distance: 16.0,
        temporal_blend: 0.0,
        grid_dimensions: FogGridDimensions([48, 48, 24]),
        sky_coupling: 0.0,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn water_refraction_preserves_the_fogged_background_at_unit_transmittance() {
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Fog3d {
                color: Color::rgb(0.12, 0.43, 0.72),
                mode: FogMode3d::Exponential { density: 0.13 },
                ..Default::default()
            },
        ))
        .id();
    for z in -3..=3 {
        world.spawn((
            Mesh3d::from_mesh(geometry::plane(Vec2::new(10.0, 1.0)).unwrap()),
            GlobalTransform::from_transform(Transform::from_xyz(0.0, -3.0, z as f32)),
            StandardMaterial::unlit(if z % 2 == 0 {
                Color::rgb(0.85, 0.19, 0.11)
            } else {
                Color::rgb(0.17, 0.38, 0.06)
            }),
        ));
    }
    let pose = overhead_camera();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 6.0,
        near: 0.1,
        far: 40.0,
    };
    let mut render = Offscreen::new(160, 112).without_post_processing();
    let (background, _) = render.render(&world, camera, pose, projection);
    world.spawn((
        Water3d {
            size: Vec2::new(4.0, 4.0),
            absorption: Vec3::ZERO,
            refraction_strength: 0.0,
            ..flat_water()
        },
        GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, 0.0)),
    ));
    let (through_water, work) = render.render(&world, camera, pose, projection);
    assert!(
        work.created_texture_calls > 0,
        "the render must acquire a visible water surface"
    );
    assert!(
        render.center_pixel(&background)[2] > 120,
        "the test must exercise visible fog"
    );
    let max_error = through_water
        .iter()
        .zip(&background)
        .flat_map(|(left, right)| left.iter().zip(right))
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap();
    assert!(
        max_error <= 1,
        "fog changed the unit-transmittance background by {max_error} levels"
    );
    render.capture("water-refraction-fog-parity", &through_water);
    render.capture("water-fogged-background-reference", &background);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn directional_cookie_projection_matches_mesh_water_froxel_terrain_and_grass() {
    const SIDE: u32 = 96;
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let projector = Transform::from_looking_to(Vec3::ZERO, Vec3::NEG_Y, Vec3::NEG_Z).unwrap();
    let texture = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255, 0, 0, 255, 0, 0, 255, 255],
    )
    .unwrap();
    let light = world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 3.0,
                shadows_enabled: false,
            },
            GlobalTransform::from_transform(projector),
            LightCookie3d {
                directional_tile_size: Vec2::splat(8.0),
                ..LightCookie3d::from_image(texture)
            },
        ))
        .id();
    let field =
        std::sync::Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(10.0), 0.0).unwrap());
    let pose = Transform::from_translation(Vec3::new(0.0, 6.0, 5.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 6.0,
        near: 0.1,
        far: 24.0,
    };
    let mut render = Offscreen::new(SIDE, SIDE).without_post_processing();
    for surface in ["mesh", "water", "froxel", "terrain", "grass"] {
        // Render each receiver alone so the feature-only views must admit the cookie themselves.
        let receiver = match surface {
            "mesh" => world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::new(10.0, 0.1, 10.0)).unwrap()),
                GlobalTransform::IDENTITY,
                StandardMaterial::default(),
            )),
            "water" => world.spawn((flat_water(), GlobalTransform::IDENTITY)),
            "froxel" => world.spawn(homogeneous_fog()),
            "terrain" => {
                let mut terrain = Terrain3d::new(field.clone());
                terrain.settings.layers[0].base_color = Color::WHITE;
                world.spawn((terrain, GlobalTransform::IDENTITY))
            }
            "grass" => {
                let mut grass = FoliageField3d::new(field.clone());
                grass.settings.wind_strength = 0.0;
                grass.settings.blade_width = 0.18;
                grass.settings.root_color = Color::WHITE;
                grass.settings.tip_color = Color::WHITE;
                grass.settings.dry_tip_color = Color::WHITE;
                grass.settings.subsurface_color = Color::WHITE;
                world.spawn((
                    grass,
                    GlobalTransform::from_transform(Transform::from_translation(Vec3::Y * 0.8)),
                ))
            }
            _ => unreachable!(),
        }
        .id();
        for mirrored in [false, true] {
            world.get_mut::<LightCookie3d>(light).unwrap().uv_scale.x =
                if mirrored { -1.0 } else { 1.0 };
            let (pixels, _) = render.render(&world, camera, pose, projection);
            let suffix = if mirrored { "mirrored" } else { "projected" };
            render.capture(&format!("cookie-{surface}-{suffix}"), &pixels);
            for (column, blue) in [(22, mirrored), (74, !mirrored)] {
                let (dominant, suppressed) = if blue { (2, 0) } else { (0, 2) };
                let region = (38..58).flat_map(|y| {
                    &pixels[(y * SIDE + column - 4) as usize..(y * SIDE + column + 4) as usize]
                });
                let count = region
                    .filter(|pixel| pixel[dominant] > pixel[suppressed].saturating_add(20))
                    .count();
                let center = pixels[(48 * SIDE + column) as usize];
                assert!(
                    count > 32,
                    "{surface} {suffix}, column {column}: {count} colored pixels, center {center:?}"
                );
            }
        }
        world.despawn(receiver);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn black_spot_cookie_blocks_light_on_mesh_water_and_froxel() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let projector = Transform::from_looking_to(Vec3::Y * 4.0, Vec3::NEG_Y, Vec3::NEG_Z).unwrap();
    let light = world
        .spawn((
            SpotLight {
                color: Color::WHITE,
                intensity: 180.0,
                range: 10.0,
                inner_angle: 0.3,
                outer_angle: 0.55,
                shadows_enabled: false,
            },
            GlobalTransform::from_transform(projector),
        ))
        .id();
    let black = LightCookie3d::from_image(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![0, 0, 0, 255],
        )
        .unwrap(),
    );
    let mut render = Offscreen::new(64, 64).without_post_processing();
    for surface in ["mesh", "water", "froxel"] {
        let receiver = match surface {
            "mesh" => world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::new(10.0, 0.1, 10.0)).unwrap()),
                GlobalTransform::IDENTITY,
                StandardMaterial::default(),
            )),
            "water" => world.spawn((flat_water(), GlobalTransform::IDENTITY)),
            "froxel" => world.spawn(homogeneous_fog()),
            _ => unreachable!(),
        }
        .id();
        let (lit, _) = render.render(
            &world,
            camera,
            overhead_camera(),
            CameraProjection::default(),
        );
        world.entity_mut(light).insert(black.clone());
        let (blocked, _) = render.render(
            &world,
            camera,
            overhead_camera(),
            CameraProjection::default(),
        );
        render.capture(&format!("spot-{surface}-lit"), &lit);
        render.capture(&format!("spot-{surface}-blocked"), &blocked);
        let (lit, blocked) = (render.center_pixel(&lit), render.center_pixel(&blocked));
        assert!(
            lit[0] > 45 && blocked[0] < 5,
            "{surface}: {lit:?} -> {blocked:?}"
        );
        world.entity_mut(light).remove::<LightCookie3d>();
        world.despawn(receiver);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn distant_water_keeps_its_cluster_light_after_64_nearby_lights() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let target = Vec3::new(0.0, 0.0, -45.0);
    let pose = Transform::from_translation(Vec3::new(0.0, 20.0, 30.0))
        .try_looking_at(target, Vec3::Y)
        .unwrap();
    world.spawn((
        flat_water(),
        GlobalTransform::from_transform(Transform::from_translation(target)),
    ));
    for slot in 0..64 {
        world.spawn((
            PointLight {
                intensity: 120.0,
                range: 3.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(
                (slot % 8) as f32 * 0.2 - 0.7,
                18.0,
                23.0 + (slot / 8) as f32 * 0.1,
            )),
        ));
    }
    let projection = CameraProjection::Perspective {
        fov_y: 0.8,
        near: 0.1,
        far: Some(128.0),
    };
    let mut render = Offscreen::new(112, 96).without_post_processing();
    let (dark, _) = render.render(&world, camera, pose, projection);
    world.spawn((
        PointLight {
            color: Color::rgb(0.0, 0.0, 1.0),
            intensity: 45.0,
            range: 18.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(target + Vec3::Y * 7.0)),
    ));
    let (lit, _) = render.render(&world, camera, pose, projection);
    let [dark, lit] = [&dark, &lit].map(|pixels| render.center_pixel(pixels));
    assert!(
        dark[2] <= 2 && lit[2].saturating_sub(dark[2]) > 50 && lit[0] <= 2,
        "distant water before and after the 65th light: {dark:?} -> {lit:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn a_wall_shadows_the_water_specular_highlight_of_a_spotlight() {
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 1,
        local_shadow_resolution: 256,
        ..Default::default()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = Transform::from_translation(Vec3::new(0.0, 4.0, 7.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let spotlight = Transform::from_translation(Vec3::new(0.0, 4.0, -7.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        Water3d {
            shallow_color: Color::BLACK,
            deep_color: Color::BLACK,
            fresnel_f0: 0.16,
            roughness: 0.28,
            ..flat_water()
        },
        GlobalTransform::IDENTITY,
    ));
    let wall = unlit_box(
        &mut world,
        Vec3::new(0.0, 2.0, -3.5),
        Vec3::new(4.0, 2.8, 0.4),
        Color::BLACK,
    );
    let mut render = Offscreen::new(112, 96).without_post_processing();
    let projection = CameraProjection::default();
    let (dark, _) = render.render(&world, camera, pose, projection);
    world.spawn((
        SpotLight {
            color: Color::rgb(0.0, 0.0, 1.0),
            intensity: 60.0,
            range: 24.0,
            inner_angle: 0.30,
            outer_angle: 0.50,
            shadows_enabled: true,
        },
        GlobalTransform::from_transform(spotlight),
    ));
    let (occluded, _) = render.render(&world, camera, pose, projection);
    world.entity_mut(wall).insert(NotShadowCaster);
    let (lit, _) = render.render(&world, camera, pose, projection);
    let [dark, occluded, lit] = [&dark, &occluded, &lit].map(|pixels| render.center_pixel(pixels));
    assert!(
        occluded[2].abs_diff(dark[2]) <= 4 && lit[2].saturating_sub(occluded[2]) > 70,
        "spotlight specular highlight with no light, shadow, and open path: {dark:?}, {occluded:?}, {lit:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn water_probe_centers_and_view_masks_match_at_large_world_coordinates() {
    const EDGE: usize = 96;
    let mut render = Offscreen::new(2 * EDGE as u32, EDGE as u32).without_post_processing();
    let maps = [[1.6, 0.0, 0.0], [0.0, 0.0, 1.6]]
        .map(|rgb| EnvironmentMap::try_equirectangular(2, 1, vec![rgb; 2]).unwrap());
    let mut draw = |shift: Vec3| {
        let mut world = World::new();
        let at =
            |local| GlobalTransform::from_transform(Transform::from_translation(shift + local));
        world.spawn((
            Water3d {
                render_layers: RenderLayers::ALL,
                fresnel_f0: 0.4,
                deep_color: Color::BLACK,
                shallow_color: Color::BLACK,
                ..flat_water()
            },
            at(Vec3::ZERO),
        ));
        // Both probe boxes overlap. The two eyes straddle their common center,
        // so selecting the wrong center row also moves the blend boundary.
        let cameras = [0, 1].map(|i| {
            let layers = RenderLayers::layer(i as u8 + 1);
            world.spawn((
                ReflectionProbe3d::new(maps[i].clone(), Vec3::splat(1.25)).with_edge_blend(0.35),
                at(Vec3::X * 0.25),
                layers,
            ));
            let camera = world
                .spawn(Camera::pbr_3d().with_render_layers(layers))
                .id();
            let mut pose = overhead_camera();
            pose.translation += shift + Vec3::X * (i as f32 - 0.25);
            (camera, pose)
        });
        let projection = CameraProjection::Orthographic {
            height: 4.0,
            zoom: 1.0,
            near: 0.05,
            far: 32.0,
        };
        render.render_views(&world, cameras, projection).0
    };
    let reference = draw(Vec3::ZERO);
    for (i, channel) in [(0, 0), (1, 2)] {
        let row = EDGE * EDGE + i * EDGE;
        let center = reference[row + EDGE / 2];
        assert!(
            center[channel] > 100 && center[2 - channel] < 8,
            "view {i}: {center:?}"
        );
        assert!(reference[row + 4][channel] < 8 && reference[row + EDGE - 5][channel] < 8);
        // Swapping the per-view center rows would mirror each footprint.
        let [inside, outside] = if i == 0 { [76, 19] } else { [19, 76] };
        assert!(reference[row + inside][channel] > 100);
        assert!(reference[row + outside][channel] < 8);
    }
    for shift in [
        Vec3::new(100_000.0, 250.25, -100_000.0),
        Vec3::new(1_000_000.0, 0.0, 1_000_000.0),
    ] {
        let shifted = draw(shift);
        for (index, (a, b)) in reference.iter().zip(&shifted).enumerate() {
            assert!(
                a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1),
                "pixel {index} at {shift:?}: {a:?} vs {b:?}"
            );
        }
    }
    render.capture("water-layered-probes", &reference);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn hdr_environment_colors_water_diffuse_and_reflection_independently() {
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Skybox {
                color: Color::rgb(0.02, 0.20, 0.02),
                ..Default::default()
            },
        ))
        .id();
    let water = world.spawn((flat_water(), GlobalTransform::IDENTITY)).id();
    let pose = overhead_camera();
    let projection = CameraProjection::default();
    let mut render = Offscreen::new(80, 80).without_post_processing();
    let maps = [[1.6, 0.0, 0.0], [0.0, 0.0, 1.6]]
        .map(|rgb| EnvironmentMap::try_equirectangular(2, 1, vec![rgb; 2]).unwrap());
    for (component, f0, tint) in [
        ("diffuse", 0.0, Color::WHITE),
        ("reflection", 0.4, Color::BLACK),
    ] {
        {
            let mut surface = world.get_mut::<Water3d>(water).unwrap();
            surface.fresnel_f0 = f0;
            surface.deep_color = tint;
            surface.shallow_color = tint;
        }
        let [red, blue] = [("red", &maps[0]), ("blue", &maps[1])].map(|(hue, map)| {
            world.entity_mut(camera).insert(map.clone());
            let (pixels, _) = render.render(&world, camera, pose, projection);
            render.capture(&format!("water-hdr-{component}-{hue}"), &pixels);
            render.center_pixel(&pixels)
        });
        assert!(
            red[0] > 100 && red[1] < 8 && red[2] < 8 && blue[2] > 100 && blue[0] < 8 && blue[1] < 8,
            "HDR water {component}: red map {red:?}, blue map {blue:?}"
        );
    }

    world.entity_mut(camera).remove::<EnvironmentMap>();
    // Sixteen columns over sixteen world units. The two probes fit inside
    // neighboring cells 7 and 8, leaving 6 and 9 empty even after sphere culling.
    let projection = CameraProjection::Orthographic {
        height: 16.0,
        zoom: 1.0,
        near: 0.1,
        far: 40.0,
    };
    let samples = |pixels: &[[u8; 4]]| [32, 37, 42, 47].map(|x| pixels[40 * 80 + x]);
    let (fallback, _) = render.render(&world, camera, pose, projection);
    let sky = samples(&fallback);
    assert!(
        sky.iter().all(|p| p[1] > 45 && p[1] > p[0] && p[1] > p[2]),
        "{sky:?}"
    );
    let probes = [0, 1].map(|i| {
        world
            .spawn((
                ReflectionProbe3d::new(maps[i].clone(), Vec3::splat(0.24)).with_edge_blend(0.0),
                GlobalTransform::from_transform(Transform::from_xyz(i as f32 - 0.5, 0.0, 0.0)),
            ))
            .id()
    });
    // The first probe table starts at word zero, encoded as one.
    let (first, _) = render.render(&world, camera, pose, projection);
    render.capture("water-adjacent-probes", &first);
    let [left, red, blue, right] = samples(&first);
    assert_eq!([left, right], [sky[0], sky[3]]);
    assert!(
        red[0] > 100 && red[2] < 8 && blue[2] > 100 && blue[0] < 8,
        "{red:?} {blue:?}"
    );
    world.spawn((
        PointLight {
            intensity: 1.0,
            range: 0.2,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_xyz(1.0, 1.0, 0.0)),
    ));
    let (shifted, _) = render.render(&world, camera, pose, projection);
    assert_eq!(samples(&shifted), samples(&first));
    // With just the light table left, the zero probe sentinel must bypass it.
    for id in probes {
        world.despawn(id);
    }
    let (removed, _) = render.render(&world, camera, pose, projection);
    assert_eq!(samples(&removed), sky);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn two_unshadowed_directional_lights_both_illuminate_water() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn((flat_water(), GlobalTransform::IDENTITY));
    let [red, blue] = [
        (-0.6, Color::rgb(1.0, 0.0, 0.0)),
        (0.6, Color::rgb(0.0, 0.0, 1.0)),
    ]
    .map(|(x, color)| {
        let pose =
            Transform::from_looking_to(Vec3::ZERO, Vec3::new(x, -1.0, 0.0), Vec3::Y).unwrap();
        world
            .spawn((
                DirectionalLight {
                    color,
                    intensity: 1.4,
                    shadows_enabled: false,
                },
                GlobalTransform::from_transform(pose),
            ))
            .id()
    });
    let mut render = Offscreen::new(80, 80).without_post_processing();
    let pose = overhead_camera();
    let projection = CameraProjection::default();
    let (both, _) = render.render(&world, camera, pose, projection);
    world.entity_mut(blue).insert(InheritedVisibility::HIDDEN);
    let (only_red, _) = render.render(&world, camera, pose, projection);
    world.entity_mut(blue).insert(InheritedVisibility::VISIBLE);
    world.entity_mut(red).insert(InheritedVisibility::HIDDEN);
    let (only_blue, _) = render.render(&world, camera, pose, projection);
    let [both, red, blue] =
        [&both, &only_red, &only_blue].map(|pixels| render.center_pixel(pixels));
    assert!(
        red[0] > 80
            && red[2] <= 2
            && blue[2] > 80
            && blue[0] <= 2
            && both[0].abs_diff(red[0]) <= 2
            && both[2].abs_diff(blue[2]) <= 2,
        "both lights {both:?}, only red {red:?}, only blue {blue:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn nine_water_views_pack_two_surfaces_without_steady_gpu_buffer_allocations() {
    const VIEW_COUNT: usize = 9;
    const EDGE: usize = 48;
    let mut world = World::new();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.45,
    });
    for (x, tint) in [
        (-2.0, Color::rgb(1.0, 0.0, 0.0)),
        (2.0, Color::rgb(0.0, 0.0, 1.0)),
    ] {
        world.spawn((
            Water3d {
                size: Vec2::new(3.2, 7.0),
                deep_color: tint,
                ..flat_water()
            },
            GlobalTransform::from_transform(Transform::from_xyz(x, 0.0, 0.0)),
        ));
    }
    let cameras: [_; VIEW_COUNT] =
        std::array::from_fn(|_| (world.spawn(Camera::pbr_3d()).id(), overhead_camera()));
    let mut render =
        Offscreen::new((EDGE * VIEW_COUNT) as u32, EDGE as u32).without_post_processing();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 8.0,
        near: 0.1,
        far: 40.0,
    };
    let _ = render.render_views(&world, cameras, projection);
    let _ = render.render_views(&world, cameras, projection);
    for _ in 0..3 {
        let (pixels, work) = render.render_views(&world, cameras, projection);
        assert_eq!(work.created_buffer_calls, 0, "{work:?}");
        for view in 0..VIEW_COUNT {
            let first = (EDGE / 2) * EDGE * VIEW_COUNT + view * EDGE;
            let red = pixels[first + EDGE / 4];
            let blue = pixels[first + EDGE * 3 / 4];
            assert!(
                red[0] > 70 && red[2] <= 2 && blue[2] > 70 && blue[0] <= 2,
                "view {view} must draw both packed surfaces: {red:?}, {blue:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn local_light_highlights_and_ssr_use_opaque_geometry_without_steady_allocations() {
    let mut world = World::new();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.10,
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = Transform::from_translation(Vec3::new(0.0, 4.0, 8.0))
        .try_looking_at(Vec3::new(0.0, 0.5, -2.0), Vec3::Y)
        .unwrap();
    let projection = CameraProjection::Perspective {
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
            GlobalTransform::IDENTITY,
        ))
        .id();

    // Surround the highlight fixture with more local lights than the former per-view budget.
    let weak = (0..80)
        .map(|x| {
            world
                .spawn((
                    PointLight {
                        intensity: 0.001,
                        range: 7.0,
                        ..Default::default()
                    },
                    GlobalTransform::from_transform(Transform::from_xyz(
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
    let point_pose = GlobalTransform::from_transform(Transform::from_xyz(-3.5, 3.0, -3.5));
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

    let spot_pose = Transform::from_translation(Vec3::new(3.5, 3.0, -3.5))
        .try_looking_at(Vec3::new(2.0, 0.0, 1.4), Vec3::Y)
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
            GlobalTransform::from_transform(spot_pose),
        ))
        .id();
    let (spot_pixels, _) = render.render(&world, camera, pose, projection);
    let spot_delta = brightest_increase(&baseline, &spot_pixels, 2);
    assert!(spot_delta > 40, "spot reflection blue delta {spot_delta}");
    world
        .entity_mut(spot)
        .insert(GlobalTransform::from_transform(
            Transform::from_looking_to(spot_pose.translation, Vec3::Y, Vec3::Z).unwrap(),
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

fn wake_lighting(world: &mut World) {
    world.spawn((
        AmbientLight {
            color: Color::WHITE,
            intensity: 0.55,
        },
        RenderLayers::ALL,
    ));
}

fn wake_water(render_layers: RenderLayers) -> Water3d {
    Water3d {
        size: Vec2::splat(40.0),
        subdivisions: 96,
        wave_amplitude: 0.0,
        foam_depth: 0.0,
        ssr_strength: 0.0,
        render_layers,
        ..Default::default()
    }
}

fn wake_camera(rotation: Quat) -> Transform {
    Transform::from_translation(rotation * Vec3::new(0.0, 8.0, 15.0))
        .try_looking_at(rotation * Vec3::new(0.0, 0.0, -3.0), rotation * Vec3::Y)
        .unwrap()
}

const WAKE_PROJECTION: CameraProjection = CameraProjection::Perspective {
    fov_y: 0.8,
    near: 0.1,
    far: Some(80.0),
};

fn wake_boat() -> WorldInteractor3d {
    WorldInteractor3d {
        shape: InteractorShape3d::Capsule {
            half_height: 0.85,
            radius: 0.60,
            axis: Vec3::Z,
        },
        velocity_override: Some(Vec3::NEG_Z * 8.0),
        wake_strength: 1.4,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn water_optics_and_wakes_preserve_detail_at_large_coordinates() {
    let mut render = Offscreen::new(192, 144);
    let mut draw = |offset: Vec3, projection| {
        let mut world = World::new();
        wake_lighting(&mut world);
        let camera = world.spawn(Camera::pbr_3d()).id();
        let mut pose = Transform::from_translation(Vec3::new(0.0, 4.0, 8.0))
            .try_looking_at(Vec3::new(0.0, 0.5, -2.0), Vec3::Y)
            .unwrap();
        pose.translation += offset;
        let at = |translation| {
            GlobalTransform::from_transform(Transform::from_translation(offset + translation))
        };
        world.spawn((
            Water3d {
                size: Vec2::splat(50.0),
                subdivisions: 64,
                refraction_strength: 0.07,
                fresnel_f0: 0.10,
                ssr_strength: 1.0,
                ..Default::default()
            },
            at(Vec3::ZERO),
        ));
        unlit_box(
            &mut world,
            offset + Vec3::new(-4.0, -1.0, 1.0),
            Vec3::new(9.0, 1.5, 26.0),
            Color::rgb(0.42, 0.52, 0.18),
        );
        unlit_box(
            &mut world,
            offset + Vec3::new(0.0, 2.0, -4.0),
            Vec3::new(2.5, 2.4, 1.3),
            Color::rgb(1.0, 0.02, 0.09),
        );
        world.spawn((
            PointLight {
                color: Color::rgb(0.20, 0.43, 1.0),
                intensity: 16.0,
                range: 18.0,
                ..Default::default()
            },
            at(Vec3::new(4.0, 4.0, -4.0)),
        ));
        let boat = wake_boat();
        let boat_pose = at(Vec3::new(0.0, 0.0, -6.0));
        let entity = world.spawn((boat, boat_pose)).id();
        let mut wakes = WorldInteractorState3d::default();
        wakes.extract(
            0.0,
            Default::default(),
            std::iter::once((entity, &boat, &boat_pose)),
        );
        world.insert_resource(wakes);
        render.render(&world, camera, pose, projection).0
    };

    for projection in [
        WAKE_PROJECTION,
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 15.0,
            near: 0.1,
            far: 80.0,
        },
    ] {
        let nearby = draw(Vec3::ZERO, projection);
        let distant = draw(Vec3::new(16_777_216.0, 16_777_216.0, 0.0), projection);
        let differences = nearby.iter().zip(&distant).map(|(near, far)| {
            near[..3]
                .iter()
                .zip(&far[..3])
                .map(|(&near, &far)| near.abs_diff(far))
                .max()
                .unwrap()
        });
        let outliers = differences.filter(|&difference| difference > 5).count();
        assert!(
            outliers < nearby.len() / 100,
            "{projection:?}: {outliers} water pixels differ"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn overlapping_split_screen_wakes_keep_their_layer_budget() {
    const WIDTH: usize = 192;
    const HEIGHT: usize = 144;
    let mut app = world_app();
    let world = app.world_mut().unwrap();
    wake_lighting(world);
    let layers = [RenderLayers::layer(0), RenderLayers::layer(1)];
    let pose = wake_camera(Quat::IDENTITY);
    let cameras = layers.map(|layer| {
        world.spawn(wake_water(layer));
        (
            world
                .spawn((Camera::pbr_3d().with_render_layers(layer), pose))
                .id(),
            pose,
        )
    });
    let mut render = Offscreen::new((WIDTH * 2) as u32, HEIGHT as u32);
    let boat = wake_boat();
    app.update_with_delta(Duration::ZERO).unwrap();
    let (still, _) = render.render_views(app.world(), cameras, WAKE_PROJECTION);
    app.world_mut()
        .unwrap()
        .spawn((boat, Transform::from_xyz(0.0, 0.1, -6.0), layers[1]));
    app.update_with_delta(Duration::ZERO).unwrap();
    let (one_boat, _) = render.render_views(app.world(), cameras, WAKE_PROJECTION);

    // Both cameras cover the same world. The left boats rank ahead of the right boat by distance.
    let world = app.world_mut().unwrap();
    for i in 0..72 {
        world.spawn((
            WorldInteractor3d {
                wake_strength: 0.15,
                ..boat
            },
            Transform::from_xyz(
                (i % 12) as f32 * 0.55 - 3.0,
                0.1,
                2.5 + (i / 12) as f32 * 0.7,
            ),
            layers[0],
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
    let (crowded, _) = render.render_views(app.world(), cameras, WAKE_PROJECTION);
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
    let right_boat_leak = changes(&still, &one_boat, 0, 0);
    let left_wakes = changes(&one_boat, &crowded, 0, 12);
    let left_fleet_leak = changes(&one_boat, &crowded, 1, 0);
    assert!(
        right_wake > 100 && left_wakes > 100 && right_boat_leak == 0 && left_fleet_leak == 0,
        "right boat {right_wake} pixels, left fleet {left_wakes}, right boat leak {right_boat_leak}, left fleet leak {left_fleet_leak}"
    );
    let _ = render.render_views(app.world(), cameras, WAKE_PROJECTION);
    let (_, work) = render.render_views(app.world(), cameras, WAKE_PROJECTION);
    assert_eq!(
        (work.created_buffer_calls, work.created_texture_calls),
        (0, 0)
    );
    render.capture("split-screen-boat-wakes", &crowded);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn tilted_water_reserves_the_wake_budget_for_moving_contacts() {
    let mut app = world_app();
    let world = app.world_mut().unwrap();
    wake_lighting(world);
    let rotation = Quat::from_rotation_z(FRAC_PI_4);
    world.spawn((
        wake_water(RenderLayers::DEFAULT),
        Transform::from_rotation(rotation),
    ));
    let pose = wake_camera(rotation);
    let camera = world.spawn((Camera::pbr_3d(), pose)).id();
    let mut render = Offscreen::new(192, 144).without_post_processing();
    let boat = wake_boat();
    app.update_with_delta(Duration::ZERO).unwrap();
    let (still, _) = render.render(app.world(), camera, pose, WAKE_PROJECTION);
    app.world_mut().unwrap().spawn((
        boat,
        Transform::from_translation(rotation * Vec3::new(0.0, 0.1, -6.0)),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let (sailing, _) = render.render(app.world(), camera, pose, WAKE_PROJECTION);
    let changed = sailing
        .iter()
        .zip(still)
        .filter(|(a, b)| (0..3).any(|channel| a[channel].abs_diff(b[channel]) > 12))
        .count();
    assert!(changed > 100, "sailing boat changed {changed} water pixels");

    // Each set can fill the budget by itself. The tilted plane's normal has an X component.
    for (height, velocity) in [(0.1, rotation * Vec3::Y * 8.0), (3.5, Vec3::NEG_Z * 8.0)] {
        let world = app.world_mut().unwrap();
        for i in 0..72 {
            let center = Vec3::new(
                (i % 12) as f32 * 0.50 - 2.75,
                height,
                1.5 + (i / 12) as f32 * 0.5,
            );
            world.spawn((
                WorldInteractor3d {
                    velocity_override: Some(velocity),
                    ..boat
                },
                Transform::from_translation(rotation * center),
            ));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let (crowded, _) = render.render(app.world(), camera, pose, WAKE_PROJECTION);
        let changed = crowded.iter().zip(&sailing).filter(|(a, b)| a != b).count();
        assert_eq!(
            changed, 0,
            "ineligible interactors at plane height {height} changed the wake"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn planar_reflection_removes_the_producer_exposure_before_blending() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let producer = world
        .spawn((
            Camera::pbr_3d().with_render_layers(RenderLayers::layer(1)),
            Skybox {
                color: Color::rgb(0.18, 0.02, 0.12),
                ..Default::default()
            },
        ))
        .id();
    let mut render = Offscreen::new(80, 80).without_post_processing();
    let reflection = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        render.image.extent(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    world.spawn((
        Water3d {
            fresnel_f0: 1.0,
            ..flat_water()
        },
        GlobalTransform::IDENTITY,
        WaterPlanarReflection(reflection.image()),
    ));
    let pose = overhead_camera();
    let projection = CameraProjection::default();
    let [neutral, boosted] = [0.0_f32, 1.0].map(|exposure| {
        world
            .get_mut::<Camera>(producer)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .exposure = exposure;
        let (output, _) = render.submit_views(&world, reflection, [(producer, pose)], projection);
        world
            .get_resource_or_init::<WaterPlanarReflections>()
            .publish_with_exposure(reflection.image(), output, &render.gpu, exposure.exp2())
            .unwrap();
        let (pixels, _) = render.render(&world, camera, pose, projection);
        render.center_pixel(&pixels)
    });
    assert!(
        neutral[0] > 70
            && neutral[2] > 50
            && (0..3).all(|channel| neutral[channel].abs_diff(boosted[channel]) <= 3),
        "water reflected the 0 EV and +1 EV producers as {neutral:?} and {boosted:?}"
    );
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
                    (143.0 + 110.0 * relief) as u8,
                    (155.0 + 100.0 * relief) as u8,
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
            Camera::pbr_3d(),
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
        GlobalTransform::from_transform(
            Transform::from_looking_to(Vec3::ZERO, -sun, Vec3::Y).unwrap(),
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
    terrain.settings.layers[0].base_color = Color::rgb(0.42, 0.29, 0.16);
    terrain.settings.layers[1] = TerrainLayer3d {
        base_color: Color::WHITE,
        albedo_texture: Some(cliff_texture(&mut world, 1, ImageColorSpace::Srgb).into()),
        normal_texture: Some(cliff_texture(&mut world, 2, ImageColorSpace::Linear).into()),
        ao_roughness_height_texture: Some(
            cliff_texture(&mut world, 3, ImageColorSpace::Linear).into(),
        ),
        uv_scale: 0.23,
        ..Default::default()
    };
    terrain.settings.slope_layer = Some(1);
    terrain.settings.slope_start = 0.12;
    terrain.settings.slope_end = 0.36;
    terrain.settings.ring_grid_resolution = 128;
    world.spawn((terrain, GlobalTransform::IDENTITY));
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
            GlobalTransform::IDENTITY,
        ))
        .id();
    let pose = Transform::from_translation(Vec3::new(4.0, 4.8, 14.0))
        .try_looking_at(Vec3::new(0.0, 1.7, -9.0), Vec3::Y)
        .unwrap();
    let projection = CameraProjection::Perspective {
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
        GlobalTransform::from_transform(Transform::from_xyz(-4.3, 2.3, -3.5)),
    ));
    let (lit, _) = render.render(&world, camera, pose, projection);
    let bottom = (WIDTH * HEIGHT / 2) as usize;
    let cliff_delta = brightest_increase(&sky_reflection[bottom..], &cliff_reflection[bottom..], 0);
    let light_delta = brightest_increase(&cliff_reflection[bottom..], &lit[bottom..], 0);
    eprintln!("Cliff and water capture: SSR red Δ{cliff_delta}, point red Δ{light_delta}");
    render.capture("textured-cliff-water", &lit);
    assert!(cliff_delta > 8 && light_delta > 16);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn snell_n2_window_and_silhouette_safe_refraction() {
    // Part A: Verify underwater Snell's window applies the n^2 = 1.7778 radiance boost.
    let mut world = World::new();
    let sky_color = Color::rgb(0.18, 0.24, 0.30);
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            Skybox {
                color: sky_color,
                ..Default::default()
            },
        ))
        .id();
    let up_pose = Transform::from_looking_to(Vec3::NEG_Y * 2.0, Vec3::Y, Vec3::Z).unwrap();
    let wide_proj = CameraProjection::Perspective {
        fov_y: 2.2,
        near: 0.05,
        far: Some(60.0),
    };
    let mut render = Offscreen::new(160, 160).without_post_processing();
    let (raw_sky, _) = render.render(&world, camera, up_pose, wide_proj);
    let raw_center = render.center_pixel(&raw_sky);

    let water = world
        .spawn((
            Water3d {
                size: Vec2::splat(60.0),
                wave_amplitude: 0.0,
                absorption: Vec3::ZERO,
                deep_color: Color::rgb(0.01, 0.02, 0.04),
                foam_depth: 0.0,
                ssr_strength: 0.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
        ))
        .id();
    let (snell, _) = render.render(&world, camera, up_pose, wide_proj);
    render.capture("water1b-snell-window", &snell);
    let snell_center = render.center_pixel(&snell);
    let snell_corner = snell[4 * 160 + 4];
    let to_linear = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    let ratio = to_linear(snell_center[2]) / to_linear(raw_center[2]).max(1e-4);
    eprintln!(
        "Snell n^2 check: raw={raw_center:?} snell={snell_center:?} tir={snell_corner:?} linear_ratio={ratio:.3}"
    );
    assert!(
        ratio > 1.55 && snell_center[2] > snell_corner[2].saturating_add(80),
        "Snell's window must apply n^2 boost ({ratio:.3}) above TIR ({snell_corner:?})"
    );

    // Part A2: Near-FP16-limit HDR sky (40,000) under Snell's n^2 gain must clamp finitely
    // instead of overflowing RGBA16Float to +Inf / poisoning post-processing.
    world.get_mut::<Skybox>(camera).unwrap().color = Color::rgb(40_000.0, 40_000.0, 40_000.0);
    let mut hdr_render = Offscreen::new(64, 64);
    let (hdr_snell, _) = hdr_render.render(&world, camera, up_pose, wide_proj);
    let hdr_center = hdr_render.center_pixel(&hdr_snell);
    assert!(
        hdr_center[0] > 200 && hdr_center[1] > 200 && hdr_center[2] > 200,
        "40,000 HDR Snell window overflowed/corrupted output: {hdr_center:?}"
    );
    world.get_mut::<Skybox>(camera).unwrap().color = sky_color;

    // Part B: Silhouette-safe refraction hard-rejects emergent foreground objects even 5 mm
    // above flat shallow water at bright HDR radiance (200.0) without bleeding into water.
    world.despawn(water);
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(30.0)).unwrap()),
        StandardMaterial::unlit(Color::rgb(0.08, 0.55, 0.65)),
        GlobalTransform::from_transform(Transform::from_xyz(0.0, -0.20, 0.0)),
    ));
    // Bright HDR crimson bar bottom at y = +0.005 m (5 mm above flat water plane).
    let bar_pose = Transform::from_xyz(0.0, 0.505, 0.0);
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.2, 1.0, 1.2)).unwrap()),
        bar_pose,
        GlobalTransform::from_transform(bar_pose),
        StandardMaterial::from_asset(std::sync::Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::Pbr,
                base_color: Color::BLACK,
                emissive: nara_core::LinearRgb::new(200.0, 0.0, 0.0),
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    let water_pose = Transform::from_xyz(0.0, 5.5, 6.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let refr_proj = CameraProjection::Perspective {
        fov_y: 0.75,
        near: 0.1,
        far: Some(60.0),
    };
    let (no_water, _) = render.render(&world, camera, water_pose, refr_proj);
    world.spawn((
        Water3d {
            size: Vec2::splat(24.0),
            subdivisions: 48,
            wave_amplitude: 0.0,
            refraction_strength: 0.08,
            absorption: Vec3::splat(0.15),
            foam_depth: 0.0,
            ssr_strength: 0.0,
            fresnel_f0: 0.02,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
    ));
    let (refracted, _) = render.render(&world, camera, water_pose, refr_proj);
    render.capture("water1b-silhouette-refraction", &refracted);

    // Every pixel that was teal floor (not crimson bar) in the dry reference must not turn
    // red via refracted foreground silhouette bleeding even at 5 mm clearance and HDR 200.
    let bleed_pixels = no_water
        .iter()
        .zip(&refracted)
        .filter(|(dry, wet)| {
            dry[1] > dry[0].saturating_add(40) && wet[0] > wet[1].saturating_add(25)
        })
        .count();
    assert_eq!(
        bleed_pixels, 0,
        "emergent 5 mm HDR foreground bar leaked crimson into {bleed_pixels} refracted water pixels"
    );
}
