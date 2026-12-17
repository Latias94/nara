use std::{path::PathBuf, sync::Arc, time::Duration};

use nara::{
    app::App,
    asset::{AssetPlugin, AssetSlot, Assets, allocate_anonymous_handle, model::MeshAsset},
    core::{Color, Mat4, Vec2, Vec3},
    render_core::{
        Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        build_image_render_frame_packet,
        gpu::{
            GpuContext, RenderInput, Renderer, WgpuImageOutput, WgpuNativeWorkStats,
            post_process::HdrSettings, readback_rgba8,
        },
    },
    render_wgpu::{wgpu, write_rgba8_png},
    render3d::{
        AmbientLight, Camera3d, DirectionalLight, Gpu3dPass, PointLight, Projection3d, geometry,
    },
    scene::spatial::{GlobalTransform3d, Spatial3dPlugin, SpatialPlugin, Transform3d},
    vfx3d::{
        GpuParticleEmitter3d, GpuParticleMesh3d, GpuParticleRenderer3d, GpuParticleSpawnShape3d,
        GpuParticleWorldInteraction3d, Vfx3dSimulationPlugin, install_vfx_3d,
    },
    world3d::{
        Heightfield3dAsset, River3d, RiverControlPoint3d, SurfaceAccumulation3d, Terrain3d,
        TerrainLayer3d, WaterPhase3d, World3dSimulationPlugin, install_world_3d_features,
    },
};

const WIDTH: u32 = 768;
const HEIGHT: u32 = 512;

fn leaf_mesh() -> MeshAsset {
    (*geometry::plane(Vec2::new(1.0, 0.72)).unwrap()).clone()
}

fn read_pixels(gpu: &GpuContext, image: &WgpuImageOutput) -> Vec<[u8; 4]> {
    let bytes = readback_rgba8(gpu, image.native_texture().unwrap()).unwrap();
    bytes.as_chunks::<4>().0.to_vec()
}

fn save_capture(name: &str, pixels: &[[u8; 4]]) {
    let Some(dir) = std::env::var_os("NARA_CAPTURE_DIR") else {
        return;
    };
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes: Vec<u8> = pixels.iter().flat_map(|px| *px).collect();
    write_rgba8_png(&path, WIDTH, HEIGHT, &bytes).unwrap();
}

fn assert_steady_core(work: WgpuNativeWorkStats) {
    assert_eq!(
        (
            work.created_buffer_calls,
            work.created_texture_calls,
            work.created_pipeline_calls,
        ),
        (0, 0, 0),
        "steady frame allocated core GPU resources: {work:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn live_world_fields_couple_terrain_river_and_gpu_mesh_particles() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        }),
        None,
    )
    .expect("native Vulkan adapter");
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        World3dSimulationPlugin,
        Vfx3dSimulationPlugin,
    ))
    .unwrap();

    // Build a live Terrain3d with a dry plateau on the left (x < 0, y = 2.0)
    // and a submerged riverbed valley on the right (x > 0, y = -1.2).
    let cols = 65usize;
    let rows = 65usize;
    let mut heights = vec![0.0f32; cols * rows];
    for z in 0..rows {
        for x in 0..cols {
            let wx = (x as f32 / (cols - 1) as f32 - 0.5) * 20.0;
            let t = ((wx + 0.8) / 2.0).clamp(0.0, 1.0);
            let smooth = t * t * (3.0 - 2.0 * t);
            heights[z * cols + x] = 2.0 * (1.0 - smooth) - 1.2 * smooth;
        }
    }
    let heightfield = Arc::new(
        Heightfield3dAsset::new(cols, rows, Vec2::new(20.0, 20.0), 1.0, heights.into()).unwrap(),
    );
    let mut terrain = Terrain3d::new(heightfield);
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.24, 0.30, 0.22),
        roughness: 0.90,
        ..Default::default()
    };

    let make_river_pt = |z: f32| RiverControlPoint3d {
        position: Vec3::new(3.4, 0.0, z),
        half_width: 3.1,
        bed_depth: 1.2,
        flow_speed: 4.5,
        rapids: 0.35,
        tint: Color::rgb(0.04, 0.26, 0.30),
        clarity: 0.92,
        shoreline_ice_bias: 0.5,
    };

    let leaf_handle = allocate_anonymous_handle::<MeshAsset>().unwrap();
    let camera;
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(WaterPhase3d::default());
        world
            .resource_mut::<Assets<MeshAsset>>()
            .insert(leaf_handle, leaf_mesh());

        camera = world
            .spawn((Camera3d::default(), HdrSettings::linear()))
            .id();
        world.spawn(AmbientLight {
            color: Color::rgb(0.55, 0.65, 0.82),
            intensity: 0.45,
        });
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.94, 0.82),
                intensity: 1.8,
                shadows_enabled: false,
            },
            Transform3d::from_looking_to(Vec3::ZERO, Vec3::new(0.25, -1.0, -0.3), Vec3::Y).unwrap(),
        ));
        // Warm lantern lighting the dry terrain plateau via unified SCENE_LIGHTING.
        world.spawn((
            PointLight {
                color: Color::rgb(1.0, 0.52, 0.16),
                intensity: 44.0,
                range: 9.0,
                shadows_enabled: false,
            },
            Transform3d::from_xyz(-3.5, 4.2, -1.0),
        ));
        world.spawn((SurfaceAccumulation3d::default(), Transform3d::IDENTITY));
        world.spawn((terrain, Transform3d::IDENTITY));
        world.spawn(River3d {
            points: vec![
                make_river_pt(-8.0),
                make_river_pt(-4.0),
                make_river_pt(0.0),
                make_river_pt(4.0),
                make_river_pt(8.0),
            ],
            ..Default::default()
        });

        let base = GpuParticleEmitter3d {
            renderer: GpuParticleRenderer3d::Mesh,
            max_particles: 128,
            initial_burst: 96,
            spawn_rate: 0.0,
            one_shot: true,
            lifetime_range: Vec2::splat(6.0),
            initial_velocity: Vec3::ZERO,
            velocity_spread: Vec3::splat(0.05),
            gravity: Vec3::new(0.0, -9.8, 0.0),
            start_size: 0.55,
            end_size: 0.55,
            world_interaction: GpuParticleWorldInteraction3d {
                collide_terrain_field: true,
                float_on_hydrology: true,
                settle_lifetime_seconds: 6.0,
                flow_drag: 8.0,
                ..Default::default()
            },
            ..Default::default()
        };

        // Emitter A: Magenta petals dropping onto the dry terrain mesa (x = -3.6, y = 2.0).
        // HYDROLOGY writes HYDROLOGY_DRY_HEIGHT (-65504.0) here; petals must settle on TERRAIN_HEIGHT.
        let pink = Color::rgb(1.0, 0.15, 0.85);
        let mut terrain_emitter = base;
        terrain_emitter.start_color = pink;
        terrain_emitter.end_color = pink;
        terrain_emitter.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(1.1, 0.15, 1.1),
        };
        world.spawn((
            terrain_emitter,
            GpuParticleMesh3d(AssetSlot::handle(leaf_handle)),
            Transform3d::from_xyz(-3.6, 3.6, 0.0),
        ));

        // Emitter B: Bright orange autumn leaves dropping into the upstream river (x = 3.4, z = -4.2)
        // and floating downstream along +Z via live HYDROLOGY flow velocity.
        let orange = Color::rgb(1.0, 0.36, 0.02);
        let mut river_emitter = base;
        river_emitter.start_color = orange;
        river_emitter.end_color = orange;
        river_emitter.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(1.0, 0.12, 0.55),
        };
        world.spawn((
            river_emitter,
            GpuParticleMesh3d(AssetSlot::handle(leaf_handle)),
            Transform3d::from_xyz(3.4, 1.2, -4.2),
        ));
    }

    let mut renderer = Renderer::new(gpu.clone());
    let mut pass = Gpu3dPass::default();
    install_world_3d_features(&mut pass);
    install_vfx_3d(&mut pass);
    renderer
        .passes_mut()
        .register_view_pass(nara::render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();

    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let view_id = RenderViewId::try_acquire().unwrap();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let camera_world = Mat4::from(
        GlobalTransform3d::from_transform(
            Transform3d::from_xyz(0.0, 14.5, 10.5)
                .try_looking_at(Vec3::new(0.0, 0.5, 0.0), Vec3::Y)
                .unwrap(),
        )
        .affine(),
    );
    let projection = Projection3d::Orthographic {
        viewport_height: 15.0,
        near: 0.1,
        far: 60.0,
    };

    let mut render_step = |frame: u64| -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
        let dt = Duration::from_millis(50);
        {
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<WaterPhase3d>()
                .advance(1.0, 1.0, dt.as_secs_f64());
        }
        app.update_with_delta(dt).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view_id,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: projection
                .view_mapping(camera_world, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::rgb(0.06, 0.08, 0.11)),
        });
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let world = app.world();
        let (output, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission.clone()),
                timeout: Some(Duration::from_secs(20)),
            })
            .unwrap();
        gpu.poll().unwrap();
        renderer.check_errors().unwrap();
        (read_pixels(&gpu, &output), report.work)
    };

    // Frame 2: petals just spawned; leaves are still upstream (upper half of image, y < HEIGHT/2).
    let _ = render_step(0);
    let _ = render_step(1);
    let (early_pixels, _) = render_step(2);

    let count_orange_in_band = |pixels: &[[u8; 4]], y_range: std::ops::Range<u32>| -> usize {
        let mut count = 0usize;
        for y in y_range {
            for x in (WIDTH / 2)..WIDTH {
                let [r, g, b, _] = pixels[(y * WIDTH + x) as usize];
                if r > 170 && g > 50 && r > g.saturating_add(40) && b < 70 {
                    count += 1;
                }
            }
        }
        count
    };
    let count_pink_on_mesa = |pixels: &[[u8; 4]]| -> usize {
        let mut count = 0usize;
        for y in 0..HEIGHT {
            for x in 0..(WIDTH / 2) {
                let [r, g, b, _] = pixels[(y * WIDTH + x) as usize];
                if r > 150 && b > 120 && r > g.saturating_add(50) && b > g.saturating_add(30) {
                    count += 1;
                }
            }
        }
        count
    };

    let early_upstream = count_orange_in_band(&early_pixels, 0..(HEIGHT / 2));
    let early_downstream = count_orange_in_band(&early_pixels, (HEIGHT / 2)..HEIGHT);
    assert!(
        early_upstream > 80,
        "expected orange leaves upstream early, got {early_upstream}"
    );

    // Advance 32 frames (~1.6s): petals settle on the dry terrain mesa; leaves float downstream.
    let mut final_pixels = Vec::new();
    let mut steady_work = WgpuNativeWorkStats::default();
    for frame in 3..=34 {
        let (pixels, work) = render_step(frame);
        final_pixels = pixels;
        steady_work = work;
    }
    assert_steady_core(steady_work);

    let settled_pink = count_pink_on_mesa(&final_pixels);
    let late_downstream = count_orange_in_band(&final_pixels, (HEIGHT / 2)..HEIGHT);
    assert!(
        settled_pink > 300,
        "pink petals did not settle visibly on live TERRAIN_HEIGHT mesa: {settled_pink} px"
    );
    assert!(
        late_downstream > early_downstream + 120,
        "orange leaves did not float downstream along live HYDROLOGY river: early={early_downstream}, late={late_downstream}"
    );
    save_capture("world_vfx_interop", &final_pixels);
}
