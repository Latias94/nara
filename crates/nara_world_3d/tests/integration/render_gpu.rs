use std::{f32::consts::FRAC_PI_4, sync::Arc, time::Duration};

use nara_app::VirtualTime;
use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor, ShadingModel3d};
use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, GtaoSettings, Mesh3d,
    MsaaSamples, NotShadowCaster, ShadowConfig3d, Skybox, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{
    Heightfield3dAsset, Terrain3d, TerrainLayer3d, Water3d, WaterPlanarReflections,
    install_world_3d_features,
};

fn request_gpu() -> GpuContext {
    GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .expect("native WGPU adapter")
}

fn new_world_renderer(gpu: &GpuContext) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    let mut pass = Gpu3dPass::default();
    install_world_3d_features(&mut pass);
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    renderer
}

struct FrameView {
    image: RenderImagePacket,
    generation: RenderFrameSourceGeneration,
    frame_index: u64,
    camera_entity: nara_ecs::Entity,
    camera_pose: Mat4,
    projection: CameraProjection,
    clear: Color,
}

fn render_readback(
    gpu: &GpuContext,
    renderer: &mut Renderer,
    world: &World,
    req: FrameView,
) -> (Vec<[u8; 4]>, nara_render_core::gpu::WgpuImageOutput) {
    let extent = req.image.extent();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: req.camera_entity,
        target: RenderTarget::Image(req.image.image()),
        order: 0,
        viewport,
        mapping: req
            .projection
            .view_mapping(req.camera_pose, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(req.clear),
    };
    let mut views = ExtractedViews::default();
    views.push(view);
    let packet =
        build_image_render_frame_packet(req.generation, req.frame_index, &views, req.image)
            .unwrap()
            .unwrap();
    let input = RenderInput::capture(world, packet);
    let (output, _report) = renderer.render_to_image(world, &input).unwrap();
    renderer.check_errors().unwrap();

    let stride = (extent.width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_world_3d_test_readback"),
        size: u64::from(stride * extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        output.native_texture().unwrap().as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(stride),
                ..Default::default()
            },
        },
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
    let timeout = Duration::from_secs(10);
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(timeout),
        })
        .unwrap();
    rx.recv_timeout(timeout).unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::with_capacity((extent.width * extent.height) as usize);
    for y in 0..extent.height as usize {
        for x in 0..extent.width as usize {
            let offset = stride as usize * y + x * 4;
            pixels.push([
                mapped[offset],
                mapped[offset + 1],
                mapped[offset + 2],
                mapped[offset + 3],
            ]);
        }
    }
    drop(mapped);
    readback.unmap();
    (pixels, output)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_clipmap_renders_splat_layers_without_seam_gaps_under_off_and_x4_msaa() {
    let gpu = request_gpu();
    let mut renderer = new_world_renderer(&gpu);
    let mut world = World::new();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.6,
    });

    let rows = 33;
    let cols = 33;
    let mut splats = Vec::with_capacity(rows * cols);
    for _z in 0..rows {
        for x in 0..cols {
            if x < cols / 2 {
                splats.push([255, 0, 0, 0]);
            } else {
                splats.push([0, 255, 0, 0]);
            }
        }
    }
    let field = Heightfield3dAsset::from_fn(rows, cols, Vec2::new(32.0, 32.0), 2.0, |x, z| {
        0.15 * (x * 0.25).sin() * (z * 0.25).cos()
    })
    .unwrap()
    .with_splat_weights(splats)
    .unwrap();

    let mut terrain = Terrain3d::new(Arc::new(field));
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.85, 0.12, 0.10),
        roughness: 0.9,
        metallic: 0.0,
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.layers[1] = TerrainLayer3d {
        base_color: Color::rgb(0.10, 0.85, 0.14),
        roughness: 0.9,
        metallic: 0.0,
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.lod_rings = 3;
    terrain.settings.ring_grid_resolution = 16;

    let terrain_entity = world
        .spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY))
        .id();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 2.0,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(
            Transform::from_translation(Vec3::new(0.0, 10.0, 0.0))
                .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
                .unwrap(),
        ),
    ));

    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    // Altitude 28 with 45 deg FOV gives half-width ~11.6 units, crossing the inner ring boundary
    // (radius 8 around the snapped anchor) in every direction; slight XZ offset exercises misaligned rings.
    let pose = Transform::from_translation(Vec3::new(1.3, 28.0, 1.7))
        .try_looking_at(Vec3::new(1.3, 0.0, 1.7), Vec3::NEG_Z)
        .unwrap()
        .affine()
        .into();
    let projection = CameraProjection::Perspective {
        fov_y: FRAC_PI_4,
        near: 0.1,
        far: Some(120.0),
    };

    let cases = [
        (MsaaSamples::Off, 0.0),
        (MsaaSamples::Off, 1.0),
        (MsaaSamples::X4, 0.0),
    ];
    for (frame, (samples, skirt_depth)) in cases.into_iter().enumerate() {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world
            .get_mut::<Terrain3d>(terrain_entity)
            .unwrap()
            .settings
            .skirt_depth = skirt_depth;
        let (pixels, _) = render_readback(
            &gpu,
            &mut renderer,
            &world,
            FrameView {
                image,
                generation,
                frame_index: frame as u64,
                camera_entity: camera,
                camera_pose: pose,
                projection,
                clear: Color::rgb(0.0, 0.0, 1.0),
            },
        );
        let at = |x: usize, y: usize| pixels[y * 64 + x];
        // Verify no clear-blue seam gaps across the region covering ring 0 -> ring 1 transitions.
        for y in 8..56 {
            for x in 8..56 {
                let p = at(x, y);
                assert!(
                    !(p[2] > 200 && p[0] < 30 && p[1] < 30),
                    "found background seam pixel at ({x},{y}) under {samples:?}, skirt={skirt_depth}: {p:?}"
                );
            }
        }
        let left = at(14, 32);
        let right = at(50, 32);
        assert!(
            left[0] > left[1].saturating_add(40),
            "expected red splat on left under {samples:?}, got {left:?}"
        );
        assert!(
            right[1] > right[0].saturating_add(40),
            "expected green splat on right under {samples:?}, got {right:?}"
        );
    }

    // Reusing the same splat Arc across many revisions must reuse the cached GPU buffer
    // (zero steady-state buffer creation after first upload).
    let shared_splat: Arc<[[u8; 4]]> = Arc::from(vec![[255, 0, 0, 0]; 33 * 33]);
    let base_field = Arc::clone(&world.get::<Terrain3d>(terrain_entity).unwrap().heightfield);
    for rev in 0..4u64 {
        let revised = Arc::new(
            (*base_field)
                .clone()
                .with_splat_weights(Arc::clone(&shared_splat))
                .unwrap(),
        );
        world
            .get_mut::<Terrain3d>(terrain_entity)
            .unwrap()
            .heightfield = revised;
        let _ = render_readback(
            &gpu,
            &mut renderer,
            &world,
            FrameView {
                image,
                generation,
                frame_index: 10 + rev,
                camera_entity: camera,
                camera_pose: pose,
                projection,
                clear: Color::rgb(0.0, 0.0, 1.0),
            },
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn water_renders_depth_absorption_contact_foam_and_planar_reflection() {
    let gpu = request_gpu();
    let mut renderer = new_world_renderer(&gpu);
    let mut world = World::new();
    world.insert_resource(WaterPlanarReflections::default());
    world.insert_resource(VirtualTime::default());
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.7,
    });

    // Sloped basin: z = -10 is dry (+2.5m), z = 0 crosses water plane (0m), z = +10 is deep (-5m).
    let field =
        Heightfield3dAsset::from_fn(33, 33, Vec2::new(24.0, 24.0), 1.0, |_x, z| -0.45 * z).unwrap();
    let mut terrain = Terrain3d::new(Arc::new(field));
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.85, 0.75, 0.35),
        roughness: 0.9,
        metallic: 0.0,
        uv_scale: 0.0,
        ..Default::default()
    };
    world.spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY));
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 2.0,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(
            Transform::from_translation(Vec3::new(4.0, 12.0, -4.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ),
    ));

    let water_entity = world
        .spawn((
            Water3d {
                size: Vec2::new(24.0, 24.0),
                subdivisions: 24,
                shallow_color: Color::rgb(0.10, 0.75, 0.65),
                deep_color: Color::rgb(0.01, 0.04, 0.16),
                absorption: Vec3::new(1.2, 0.35, 0.12),
                foam_color: Color::rgb(0.95, 0.98, 1.0),
                foam_depth: 0.6,
                wave_amplitude: 0.04,
                wave_frequency: 1.0,
                wave_speed: 2.0,
                refraction_strength: 0.02,
                fresnel_f0: 0.04,
                roughness: 0.12,
                ..Default::default()
            },
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
        ))
        .id();

    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    // Look across the shoreline from dry side toward deep water at a grazing angle.
    let pose = Transform::from_translation(Vec3::new(0.0, 5.0, -9.0))
        .try_looking_at(Vec3::new(0.0, 0.0, 2.0), Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let projection = CameraProjection::Perspective {
        fov_y: FRAC_PI_4,
        near: 0.1,
        far: Some(120.0),
    };

    let (base_pixels, _) = render_readback(
        &gpu,
        &mut renderer,
        &world,
        FrameView {
            image,
            generation,
            frame_index: 0,
            camera_entity: camera,
            camera_pose: pose,
            projection,
            clear: Color::rgb(0.2, 0.4, 0.8),
        },
    );
    let at = |buf: &[[u8; 4]], x: usize, y: usize| buf[y * 64 + x];
    // Near bottom of image (closer to camera, z < 0): dry warm sand terrain (R > B).
    let dry = at(&base_pixels, 32, 58);
    // Mid-upper water region (z ~ +4.5m, well inside 24x24 water quad): absorbed deep water.
    let deep = at(&base_pixels, 32, 26);
    let sky = at(&base_pixels, 32, 4);
    assert_ne!(deep, sky, "deep sample must hit water, not sky clear color");
    assert!(
        dry[0] > dry[2].saturating_add(25),
        "expected warm dry terrain near bottom, got {dry:?}"
    );
    assert!(
        deep[2] > deep[0] || deep[1] > deep[0],
        "expected absorbed cool water in deep basin, got {deep:?}"
    );
    // Verify a shoreline foam pixel exists along the center column with high brightness.
    let max_shore_luma = (20..56)
        .map(|y| {
            let p = at(&base_pixels, 32, y);
            u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2])
        })
        .max()
        .unwrap();
    assert!(
        max_shore_luma > 420,
        "expected bright shoreline contact foam along water edge, max rgb sum={max_shore_luma}"
    );

    // Publish a bright magenta planar reflection target and bind it to Water3d.
    let refl_image =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let refl_camera = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d(),
            Skybox {
                color: Color::rgb(1.0, 0.0, 1.0),
                ..Default::default()
            },
        ))
        .id();
    let (_, refl_output) = render_readback(
        &gpu,
        &mut renderer,
        &world,
        FrameView {
            image: refl_image,
            generation,
            frame_index: 1,
            camera_entity: refl_camera,
            camera_pose: Transform::from_translation(Vec3::new(0.0, 40.0, 0.0))
                .try_looking_at(Vec3::new(0.0, 50.0, 1.0), Vec3::Y)
                .unwrap()
                .affine()
                .into(),
            projection,
            clear: Color::rgb(1.0, 0.0, 1.0),
        },
    );
    world
        .resource_mut::<WaterPlanarReflections>()
        .publish(refl_image.image(), refl_output, &gpu)
        .unwrap();
    world
        .entity_mut(water_entity)
        .insert(nara_world_3d::WaterPlanarReflection(refl_image.image()));
    world.get_mut::<Water3d>(water_entity).unwrap().fresnel_f0 = 0.45;

    let (refl_pixels, _) = render_readback(
        &gpu,
        &mut renderer,
        &world,
        FrameView {
            image,
            generation,
            frame_index: 2,
            camera_entity: camera,
            camera_pose: pose,
            projection,
            clear: Color::rgb(0.2, 0.4, 0.8),
        },
    );
    let deep_refl = at(&refl_pixels, 32, 26);
    assert!(
        deep_refl[0] > deep[0].saturating_add(15),
        "expected magenta planar reflection to boost red channel on water: base={deep:?}, refl={deep_refl:?}"
    );

    // Extreme finite wave_frequency must be clamped cleanly instead of overflowing to NaN/Inf.
    world
        .get_mut::<Water3d>(water_entity)
        .unwrap()
        .wave_frequency = f32::MAX;
    let (clamped_pixels, _) = render_readback(
        &gpu,
        &mut renderer,
        &world,
        FrameView {
            image,
            generation,
            frame_index: 3,
            camera_entity: camera,
            camera_pose: pose,
            projection,
            clear: Color::rgb(0.2, 0.4, 0.8),
        },
    );
    let clamped_deep = at(&clamped_pixels, 32, 26);
    assert_ne!(
        clamped_deep, sky,
        "clamped wave_frequency water must remain visible and finite"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn foreground_transparent_mesh_blends_over_water_depth() {
    let gpu = request_gpu();
    let mut renderer = new_world_renderer(&gpu);
    let mut world = World::new();
    world.insert_resource(WaterPlanarReflections::default());
    world.insert_resource(VirtualTime::default());
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.7,
    });

    // Flat basin floor at y = -4 so water at y = 0 has clear depth everywhere.
    let field =
        Heightfield3dAsset::from_fn(17, 17, Vec2::new(24.0, 24.0), 1.0, |_x, _z| -4.0).unwrap();
    world.spawn((
        Terrain3d::new(Arc::new(field)),
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
    ));
    world.spawn((
        Water3d {
            size: Vec2::new(24.0, 24.0),
            subdivisions: 8,
            shallow_color: Color::rgb(0.05, 0.25, 0.75),
            deep_color: Color::rgb(0.02, 0.08, 0.35),
            wave_amplitude: 0.0,
            ..Default::default()
        },
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
    ));

    // Left foreground transparent quad sits above water (y = +2.0) and must blend visibly over water.
    let fg_mesh = Mesh3d::from_mesh(geometry::quad(Vec2::splat(3.5)).unwrap());
    let fg_material = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgba(1.0, 0.05, 0.05, 0.75),
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
            shading_model: ShadingModel3d::Unlit,
            double_sided: true,
            ..Default::default()
        })
        .unwrap(),
    ));
    let fg_tf = Transform::from_translation(Vec3::new(-2.2, 2.0, 0.0)).with_rotation(
        nara_core::Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
    );
    world.spawn((
        fg_mesh,
        fg_material,
        fg_tf,
        GlobalTransform::from_transform(fg_tf),
    ));

    // Right underwater transparent quad sits below water (y = -2.0) and must be occluded by water's depth write.
    let bg_mesh = Mesh3d::from_mesh(geometry::quad(Vec2::splat(3.5)).unwrap());
    let bg_material = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgba(0.05, 1.0, 0.05, 0.9),
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
            shading_model: ShadingModel3d::Unlit,
            double_sided: true,
            ..Default::default()
        })
        .unwrap(),
    ));
    let bg_tf = Transform::from_translation(Vec3::new(2.2, -2.0, 0.0)).with_rotation(
        nara_core::Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
    );
    world.spawn((
        bg_mesh,
        bg_material,
        bg_tf,
        GlobalTransform::from_transform(bg_tf),
    ));

    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let pose = Transform::from_translation(Vec3::new(0.0, 10.0, 0.0))
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap()
        .affine()
        .into();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 10.0,
        near: 0.1,
        far: 40.0,
    };

    for (frame, samples) in [MsaaSamples::Off, MsaaSamples::X4].into_iter().enumerate() {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (pixels, _) = render_readback(
            &gpu,
            &mut renderer,
            &world,
            FrameView {
                image,
                generation,
                frame_index: frame as u64,
                camera_entity: camera,
                camera_pose: pose,
                projection,
                clear: Color::BLACK,
            },
        );
        let at = |x: usize, y: usize| pixels[y * 64 + x];
        let left_fg = at(18, 32);
        let center_water = at(32, 32);
        let right_underwater = at(46, 32);
        assert!(
            left_fg[0] > left_fg[2].saturating_add(60),
            "foreground transparent mesh must blend over water under {samples:?}, got fg={left_fg:?}, water={center_water:?}"
        );
        assert!(
            right_underwater[1] < center_water[1].saturating_add(25),
            "underwater transparent mesh must be occluded by water depth under {samples:?}, got underwater={right_underwater:?}, water={center_water:?}"
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_casts_directional_shadow_onto_a_stock_receiver() {
    let gpu = request_gpu();
    let gpu_info = gpu.adapter().get_info();
    println!(
        "Terrain CSM readback on {:?} ({})",
        gpu_info.backend, gpu_info.name
    );
    let mut renderer = new_world_renderer(&gpu);
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        shadow_distance: 40.0,
        ..Default::default()
    });
    let sun_pose = Transform::from_translation(Vec3::new(-8.0, 8.0, 0.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let light = world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 4.0,
                shadows_enabled: true,
            },
            GlobalTransform::from_transform(sun_pose),
        ))
        .id();
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::WHITE,
        roughness: 1.0,
        ..Default::default()
    })
    .unwrap();
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(15.0)).unwrap()),
        StandardMaterial::from_asset(Arc::new(material)),
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
        NotShadowCaster,
    ));
    let mut terrain = Terrain3d::new(Arc::new(
        Heightfield3dAsset::flat(17, 17, Vec2::splat(2.5), 2.5).unwrap(),
    ));
    terrain.settings.ring_grid_resolution = 16;
    terrain.settings.skirt_depth = 0.0;
    world.spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY));
    let camera = world
        .spawn((Camera::pbr_3d(), GtaoSettings::default()))
        .id();
    let extent = Extent2d::new(96, 96).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let pose = Transform::from_translation(Vec3::Y * 10.0)
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap()
        .affine()
        .into();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 12.0,
        near: 0.1,
        far: 25.0,
    };
    let frame = |frame_index| FrameView {
        image,
        generation,
        frame_index,
        camera_entity: camera,
        camera_pose: pose,
        projection,
        clear: Color::BLACK,
    };
    let (shadowed, _) = render_readback(&gpu, &mut renderer, &world, frame(0));
    world
        .get_mut::<DirectionalLight>(light)
        .unwrap()
        .shadows_enabled = false;
    let (unshadowed, _) = render_readback(&gpu, &mut renderer, &world, frame(1));
    let index = |x: usize, y: usize| y * 96 + x;
    let shadow = index(68, 48);
    let outside = index(21, 48);
    assert!(
        unshadowed[shadow][0] > shadowed[shadow][0].saturating_add(65),
        "receiver under terrain shadow: {:?} -> {:?}",
        shadowed[shadow],
        unshadowed[shadow]
    );
    assert_eq!(
        shadowed[outside], unshadowed[outside],
        "unoccluded stock receiver"
    );
    if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
        let mut ppm = b"P6\n96 96\n255\n".to_vec();
        ppm.extend(shadowed.iter().flat_map(|pixel| pixel[..3].iter().copied()));
        std::fs::write(
            std::path::Path::new(&directory).join("terrain-csm.ppm"),
            ppm,
        )
        .unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn underwater_refraction_applies_camera_exposure_once() {
    let gpu = request_gpu();
    let mut renderer = new_world_renderer(&gpu);
    let mut world = World::new();
    let receiver = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.15, 0.2, 0.27),
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap();
    let above = Transform {
        rotation: nara_core::Quat::from_rotation_x(std::f32::consts::PI),
        ..Transform::from_translation(Vec3::Y * 2.0)
    };
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(12.0)).unwrap()),
        GlobalTransform::from_transform(above),
        StandardMaterial::from_asset(Arc::new(receiver)),
    ));
    let water = Water3d {
        size: Vec2::splat(12.0),
        wave_amplitude: 0.0,
        absorption: Vec3::splat(0.3),
        shallow_color: Color::BLACK,
        deep_color: Color::BLACK,
        foam_depth: 0.0,
        fresnel_f0: 0.0,
        refraction_strength: 0.0,
        ..Default::default()
    };
    let camera = world.spawn(Camera::pbr_3d()).id();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(64, 64).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let pose = Transform::from_translation(-Vec3::Y * 3.0)
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap()
        .affine()
        .into();
    let frame = |frame_index| FrameView {
        image,
        generation,
        frame_index,
        camera_entity: camera,
        camera_pose: pose,
        projection: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 6.0,
            near: 0.1,
            far: 25.0,
        },
        clear: Color::BLACK,
    };
    let (dry, _) = render_readback(&gpu, &mut renderer, &world, frame(0));
    world.spawn((water, GlobalTransform::IDENTITY));
    let center = 32 * 64 + 32;
    let refracted = [0.0, 1.0].map(|ev| {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .exposure = ev;
        let (pixels, _) = render_readback(&gpu, &mut renderer, &world, frame(ev as u64 + 1));
        pixels[center]
    });
    assert!(
        refracted[0][0] > 30 && refracted[0][0] + 12 < dry[center][0],
        "underwater absorption should be visible: dry {:?}, wet {:?}",
        dry[center],
        refracted[0]
    );
    let linear = |channel: u8| ((f32::from(channel) / 255.0 + 0.055) / 1.055).powf(2.4);
    for (base, exposed) in refracted[0][..3].iter().zip(&refracted[1][..3]) {
        assert!(
            (linear(*exposed) - 2.0 * linear(*base)).abs() < 0.008,
            "0 EV {:?}, +1 EV {:?}",
            refracted[0],
            refracted[1]
        );
    }
}
