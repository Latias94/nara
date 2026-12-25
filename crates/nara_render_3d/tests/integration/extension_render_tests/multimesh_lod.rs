use nara_asset::{
    AssetSlot,
    model::{AuxVertexStream3d, MeshAuxVertex},
};
use nara_core::{Affine3A, Vec4};
use nara_render_3d::{
    GpuDrivenConfig, GpuDrivenMode, Material3dOptions, MaterialLayoutTier, ShaderMaterial3d,
};
use nara_render_core::gpu::GpuDeviceRequirements;
use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d};

use super::*;

#[test]
fn multimesh_lod_transitions_validate_nested_distance_and_screen_bands() {
    let mesh = quad(Vec2::ONE).0;
    let near = MultiMeshLod3d {
        mesh: mesh.clone(),
        min_distance: 10.0,
        max_screen_fraction: Some(0.6),
    };
    let far = MultiMeshLod3d {
        mesh,
        min_distance: 28.0,
        max_screen_fraction: Some(0.3),
    };
    assert!(MultiMeshLod3d::valid_levels(&[near.clone(), far.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[far.clone(), near.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[near.clone(), near.clone()]));
    assert!(!MultiMeshLod3d::valid_levels(&[MultiMeshLod3d {
        min_distance: f32::NAN,
        ..far.clone()
    }]));
    assert!(!MultiMeshLod3d::valid_levels(&[MultiMeshLod3d {
        max_screen_fraction: Some(1.2),
        ..far
    }]));
}

#[test]
#[ignore = "requires native Vulkan"]
fn custom_aux_multimesh_draws_three_gpu_lods_and_conservative_bounds() {
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        },
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    println!(
        "Core-limits forest on {} {:?}",
        adapter.name, adapter.backend
    );
    let image = image_target(768, 384).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 8.0,
        near: 0.1,
        far: 80.0,
    };
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        projection.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::rgb(0.025, 0.05, 0.09)),
    );
    let geometry = |id, width| {
        let quad = quad(Vec2::new(width, 0.45));
        let quad = quad.0.inline_asset().unwrap();
        let mesh = MeshAsset::new(
            quad.positions().to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                colors: Some(vec![
                    Vec4::splat((id - 1) as f32 * 0.5);
                    quad.positions().len()
                ]),
                ..quad.attributes().clone()
            },
        )
        .unwrap();
        let aux: AuxVertexStream3d = vec![
            MeshAuxVertex {
                cluster_id: id,
                wind_bend_weight: 1.0,
                ..Default::default()
            };
            mesh.positions().len()
        ];
        Arc::new(mesh.with_aux(Some(aux)).unwrap())
    };
    let mesh = geometry(1, 0.42);
    let middle = geometry(2, 0.33);
    let far = geometry(3, 0.24);
    let instance = |x, y, z, shift, color| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, y, z)),
        custom: Vec4::new(color, 0.0, 0.0, shift),
        ..Default::default()
    };
    let mut records = Vec::with_capacity(12_288);
    for (x, z, hue) in [(-5.0, -6.0, 0.0), (0.0, -22.0, 1.0), (5.0, -46.0, 2.0)] {
        for row in 0..5 {
            for col in 0..7 {
                records.push(instance(
                    x + (col as f32 - 3.0) * 0.72,
                    (row as f32 - 2.0) * 1.25,
                    z,
                    0.0,
                    hue,
                ));
            }
        }
    }
    // Motion through the right frustum plane must use the authored displacement padding.
    records.push(instance(8.6, 0.0, -15.0, -1.1, 3.0));
    // This white off-screen fixture would move into view if the GPU skipped frustum testing.
    records.push(instance(50.0, 0.0, -20.0, -50.0, 4.0));
    while records.len() < 12_288 {
        records.push(instance(
            40.0 + (records.len() % 17) as f32,
            0.0,
            -24.0,
            0.0,
            0.0,
        ));
    }
    let mut multi = MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new(records).unwrap());
    multi.displacement_margin = 1.25;
    multi.lods = vec![
        MultiMeshLod3d {
            mesh: AssetSlot::inline(middle),
            min_distance: 14.0,
            max_screen_fraction: Some(0.75),
        },
        MultiMeshLod3d {
            mesh: AssetSlot::inline(far),
            min_distance: 34.0,
            max_screen_fraction: Some(0.75),
        },
    ];
    let hook = ShaderMaterial3d::from_wgsl_with_options(r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let id = input.aux_cluster_flags.x;
            let valid = id == u32(round(input.color.x * 2.0)) + 1u;
            let shift = input.instance_custom.w * input.aux_motion_accumulation.x;
            return VertexDisplacement(vec3f(shift, select(100.0, 0.0, valid), 0.0),
                input.world_normal, input.world_tangent);
        }
        fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
            let colors = array(vec3f(0.85, 0.23, 0.055), vec3f(0.055, 0.69, 0.20),
                vec3f(0.045, 0.34, 0.51), vec3f(0.98, 0.64, 0.035), vec3f(1.0));
            let level = u32(round(input.vertex_color.x * 2.0));
            let color_id = select(level, u32(input.instance_custom.x), input.instance_custom.x >= 3.0);
            let x = abs(input.uv0.x - 0.5);
            let y = input.uv0.y;
            let branches = (y < 0.42 && x < y * 0.74)
                || (y > 0.19 && y < 0.61 && x < (y - 0.19) * 0.91)
                || (y > 0.36 && y < 0.81 && x < (y - 0.36) * 1.04);
            let trunk = y > 0.62 && y < 0.97 && x < 0.075;
            let color = select(colors[color_id], colors[color_id] * vec3f(0.49, 0.36, 0.24), trunk && !branches);
            return SurfaceOverrideOutput(vec4f(color, select(0.0, 1.0, branches || trunk)),
                input.world_normal, input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
        }
        ", Material3dOptions { tier: MaterialLayoutTier::UnlitCustom, ..Default::default() }).unwrap();
    let forest = world
        .spawn((
            multi,
            hook,
            unlit(Color::WHITE, AlphaMode::Mask { cutoff: 0.5 }),
        ))
        .id();
    propagate_scene(&mut world);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    views.push(view);
    for frame in 0..10 {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        if frame >= 5 {
            assert_allocation_free(&report);
        }
        if frame == 9 {
            let stats = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap()
                .gpu_driven_stats(view.target, view.id)
                .unwrap();
            assert_eq!(stats.active_mode, GpuDrivenMode::Indirect);
            assert_eq!(stats.eligible_indirect_draws, 3);
            assert_eq!(stats.cpu_fallback_draws, 0);
            assert!(stats.hiz_pass1_active && stats.hiz_pass2_active);
            let pixels = readback.read(&gpu, &output);
            for (x, color) in [
                (144, Vec3::new(0.85, 0.23, 0.055)),
                (384, Vec3::new(0.055, 0.69, 0.20)),
                (624, Vec3::new(0.045, 0.34, 0.51)),
                (744, Vec3::new(0.98, 0.64, 0.035)),
            ] {
                assert_srgb(raster_pixel(&pixels, extent, x, 192), color, 5);
            }
            assert!(pixels.iter().all(|p| p[..3] != [255; 3]));
            if let Some(directory) = std::env::var_os("NARA_TEST_VEGETATION_DIR") {
                nara_render_host::write_rgba8_png(
                    std::path::PathBuf::from(directory).join("multimesh_indirect_lod.png"),
                    extent.width,
                    extent.height,
                    pixels.as_flattened(),
                )
                .unwrap();
            }
        }
        renderer.check_errors().unwrap();
    }
    let mut moved_view = view;
    moved_view.mapping = projection
        .view_mapping(Mat4::from_translation(Vec3::Z * 9.0), viewport)
        .unwrap()
        .into();
    let mut moved_views = ExtractedViews::default();
    moved_views.push(moved_view);
    let moved = build_image_render_frame_packet(generation, 10, &moved_views, image)
        .unwrap()
        .unwrap();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, moved))
        .unwrap();
    assert_allocation_free(&report);
    let pixels = readback.read(&gpu, &output);
    assert_srgb(
        raster_pixel(&pixels, extent, 144, 192),
        Vec3::new(0.055, 0.69, 0.20),
        5,
    );

    world.increment_change_tick();
    world.get_mut::<MultiMesh3d>(forest).unwrap().lods[1].max_screen_fraction = Some(0.1);
    let packet = build_image_render_frame_packet(generation, 11, &views, image)
        .unwrap()
        .unwrap();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    assert_allocation_free(&report);
    let pixels = readback.read(&gpu, &output);
    assert_srgb(
        raster_pixel(&pixels, extent, 624, 192),
        Vec3::new(0.055, 0.69, 0.20),
        5,
    );

    world.increment_change_tick();
    world
        .get_mut::<MultiMesh3d>(forest)
        .unwrap()
        .displacement_margin = 0.0;
    let packet = build_image_render_frame_packet(generation, 12, &views, image)
        .unwrap()
        .unwrap();
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pixels = readback.read(&gpu, &output);
    assert_srgb(
        raster_pixel(&pixels, extent, 744, 192),
        Vec3::new(0.025, 0.05, 0.09),
        5,
    );
    renderer.check_errors().unwrap();
}
