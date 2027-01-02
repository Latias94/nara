use crate::{common, request_gpu};
use nara_vfx_3d::{Billboard3d, install_vfx_3d};
include!("../common/extensions.rs");

mod audit;
#[cfg(feature = "shader-reflect")]
mod aux_vertex;
#[cfg(feature = "shader-reflect")]
mod binding_limits;
mod compute_csm;
#[cfg(feature = "shader-reflect")]
mod hook_coverage;
mod lod_presentation;
mod lod_render_tests;
#[cfg(feature = "shader-reflect")]
mod multimesh_lod;
mod oit;
#[cfg(feature = "shader-wesl")]
mod per_light_material;
#[cfg(feature = "shader-reflect")]
mod pso;
mod scale;
#[cfg(feature = "shader-reflect")]
mod scene_color;
#[cfg(feature = "shader-reflect")]
mod shared_textures;
#[cfg(feature = "shader-reflect")]
mod specialization;
#[cfg(feature = "shader-reflect")]
mod surface_outputs;
mod transparent_state;
#[cfg(feature = "shader-reflect")]
mod wind;

// Full instance upload combines DrawData (240 bytes) and DrawAppearance (32 bytes).
const DRAW_DATA_SIZE: u64 = 240;
const DRAW_APPEARANCE_SIZE: u64 = 32;
const DRAW_DATA_BYTES: u64 = DRAW_DATA_SIZE + DRAW_APPEARANCE_SIZE;

#[cfg(feature = "shader-reflect")]
fn constrained_graph_preserves_shared_surfaces_without_ssr_targets() {
    use nara_render_3d::{GtaoSettings, MotionVectors3d, SsrSettings};
    use nara_render_core::gpu::GpuDeviceRequirements;
    for (colors, storage, invocations) in [
        (1, 16384, 256),
        (2, 16384, 256),
        (3, 16384, 256),
        (3, 0, 256),
        (3, 16384, 32),
    ] {
        let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        let limits = wgpu::Limits {
            max_color_attachments: colors,
            max_compute_workgroup_storage_size: storage,
            max_compute_invocations_per_workgroup: invocations,
            ..Default::default()
        };
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(descriptor),
            None,
            GpuDeviceRequirements {
                contract: nara_render_settings::GpuShaderContract::Restricted,
                required_limits: limits,
                optional_features: wgpu::Features::empty(),
                ..Default::default()
            },
        )
        .unwrap();
        gpu.device()
            .on_uncaptured_error(std::sync::Arc::new(|e| panic!("{e}")));
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        register_probe(&mut renderer);
        nara_post_process_3d::register_camera_post_process(
            renderer.passes_mut(),
            nara_render_core::ViewPipelineId::RENDER_3D,
        )
        .unwrap();
        let mut world = scene_world();
        let mut camera = Camera::pbr_3d();
        camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
        let entity = world
            .spawn((
                camera,
                HdrSettings::linear(),
                GtaoSettings::default(),
                MotionVectors3d::default(),
                SsrSettings::default(),
            ))
            .id();
        spawn_quad(
            &mut world,
            Vec2::ONE,
            Vec3::NEG_Z,
            StandardMaterial::metal(Color::WHITE, 0.08),
        );
        propagate_scene(&mut world);
        let image = image_target(32, 32);
        let packet = single_target(image, [full_view(image, entity, Mat4::IDENTITY)]);
        for enabled in [true, false] {
            world.get_mut::<SsrSettings>(entity).unwrap().enabled = enabled;
            let input = RenderInput::capture(&world, packet.clone());
            let (_, report) = renderer.render_to_image(&world, &input).unwrap();
            let outputs = report.shared_outputs(packet.target());
            let passes = report.pass_ids(packet.target());
            let ssr = enabled && colors >= 3 && storage >= 16 && invocations >= 64;
            assert_eq!(
                passes.contains(&PassId("3d.reflectance")),
                ssr,
                "{colors} {passes:?}"
            );
            for label in [
                Render3dShared::SSR_SURFACE_LABEL,
                Render3dShared::SSR_F0_LABEL,
                Render3dShared::SSR_ENVIRONMENT_LABEL,
            ] {
                assert_eq!(outputs.contains(&label), ssr, "{colors} {outputs:?}");
            }
            if !ssr {
                assert!(!outputs.contains(&Render3dShared::SSR_DEPTH_LABEL));
            }
            assert!(outputs.contains(&Render3dShared::NORMAL_LABEL));
            assert!(outputs.contains(&Render3dShared::VELOCITY_LABEL));
            assert!(passes.contains(&PassId("3d.gtao")));
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn shared_depth_and_normals_read_back_across_mixed_sample_views() {
    constrained_graph_preserves_shared_surfaces_without_ssr_targets();
    let gpu = request_gpu();
    let image = image_target(96, 40);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let tilt = Quat::from_rotation_y(0.35) * Quat::from_rotation_x(0.28);
    let plane_center = Vec3::new(0.0, 0.0, -3.0);
    let world_normal = tilt * Vec3::Z;
    let shading_normal = Vec3::new(0.55, 0.45, 1.0).normalize();
    world.spawn((
        quad(Vec2::splat(0.85)),
        StandardMaterial::metal(Color::WHITE, 0.08),
        // The material returns a normal pointing away from both cameras.
        nara_render_3d::MaterialInstanceData3d((-shading_normal).extend(0.0)),
        nara_render_3d::ShaderMaterial3d::from_wgsl(
            r"
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(input.base_color, input.instance_custom.xyz, input.metallic,
        input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}
",
        )
        .unwrap(),
        Transform {
            rotation: tilt,
            translation: plane_center,
            ..Default::default()
        },
    ));
    let roll = Quat::from_rotation_z(0.9);
    let perspective = CameraProjection::Perspective {
        fov_y: 1.0,
        near: 0.7,
        far: None,
    };
    let [left, right, empty] = [
        (4, Mat4::IDENTITY, perspective),
        (36, Mat4::from_quat(roll), ORTHOGRAPHIC),
        (68, Mat4::from_translation(Vec3::X * 16.0), ORTHOGRAPHIC),
    ]
    .map(|(x, pose, projection)| {
        let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
        let viewport = ViewportRect::new(x, 4, 24, 32).unwrap();
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            projection.view_mapping(pose, viewport).unwrap(),
            x as i32,
            (x == 4).then_some(Color::BLACK),
        )
    });
    propagate_scene(&mut world);
    let packet = single_target(image, [left, right, empty]);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    register_probe(&mut renderer);
    nara_post_process_3d::register_camera_post_process(
        renderer.passes_mut(),
        nara_render_core::ViewPipelineId::RENDER_3D,
    )
    .unwrap();
    world
        .entity_mut(left.camera_entity)
        .insert(nara_render_3d::SsrSettings::default());

    for (left_samples, right_samples) in [
        (MsaaSamples::Off, MsaaSamples::X4),
        (MsaaSamples::X4, MsaaSamples::Off),
    ] {
        for (view, samples) in [
            (left, left_samples),
            (right, right_samples),
            (empty, MsaaSamples::X4),
        ] {
            world
                .get_mut::<Camera>(view.camera_entity)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
        }
        let input = RenderInput::capture(&world, packet.clone());
        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            assert!(
                report
                    .shared_outputs(packet.target())
                    .contains(&Render3dShared::SSR_SURFACE_LABEL)
            );
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            let pixels = readback.read(&gpu, &output);
            let pixel = |x, y| raster_pixel(&pixels, image.extent(), x, y);
            for (view, expected_normal) in [
                (left, shading_normal),
                (right, roll.inverse() * shading_normal),
            ] {
                let x = view.viewport.physical_x + 12;
                let ray = view
                    .viewport_to_ray(Vec2::new(x as f32 + 0.5, 20.5))
                    .unwrap();
                let point = ray.origin()
                    + ray.direction()
                        * (world_normal.dot(plane_center - ray.origin())
                            / world_normal.dot(ray.direction()));
                let depth = view.world_to_viewport_3d(point).unwrap().z;
                assert_srgb(pixel(x, 20), Vec3::new(depth, 1.0, 0.0), 4);
                assert_srgb(pixel(x, 21), expected_normal * 0.5 + Vec3::splat(0.5), 4);
            }
            for x in [1, 32, 80] {
                assert_eq!(pixel(x, 20), [0, 0, 0, 255]);
                assert_eq!(pixel(x, 21), [0, 0, 0, 255]);
            }
            if frame == 9 {
                common::capture_pixels("shading-normals", left_samples, image.extent(), &pixels);
            }
        }
    }

    // The same camera and graph consumer can remain installed across a live quality change.
    world
        .entity_mut(left.camera_entity)
        .insert(nara_render_3d::GtaoSettings::default());
    let compact = nara_render_core::gpu::RenderBudgetPreset::CompactTbdr;
    for (quality, enabled) in [
        (
            nara_render_3d::RenderQualityTier::default_for_preset(compact),
            false,
        ),
        (nara_render_3d::RenderQualityTier::High, true),
    ] {
        world.insert_resource(quality);
        let input = RenderInput::capture(&world, packet.clone());
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        let outputs = report.shared_outputs(packet.target());
        for label in [
            Render3dShared::SSR_SURFACE_LABEL,
            Render3dShared::SSR_ENVIRONMENT_LABEL,
            Render3dShared::SSR_F0_LABEL,
        ] {
            assert_eq!(outputs.contains(&label), enabled, "{label}");
        }
        assert!(outputs.contains(&Render3dShared::NORMAL_LABEL));
        let passes = report.pass_ids(packet.target());
        assert_eq!(passes.contains(&PassId("3d.reflectance")), enabled);
        assert!(passes.contains(&PassId("3d.gtao")));
        if !enabled {
            assert!(!outputs.contains(&Render3dShared::SSR_DEPTH_LABEL));
        }
    }
    // A full clear before the second viewport also retires the preceding view's data.
    let clearing = single_target(
        image,
        [
            left,
            ExtractedView {
                load: nara_render_core::ViewLoadOp::Clear(Color::BLACK),
                ..right
            },
        ],
    );
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, clearing))
        .unwrap();
    let pixels = readback.read(&gpu, &output);
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 16, 20),
        [0, 0, 0, 255]
    );
    assert_eq!(raster_pixel(&pixels, image.extent(), 48, 20)[1], 255);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn no_shared_transient_for_unrequested_depth_and_normals() {
    let gpu = request_gpu();
    let image = image_target(32, 32);
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::splat(0.9),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Opaque),
    );
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let input = RenderInput::capture(&world, single_target(image, [view]));
    for mode in [
        nara_render_3d::GpuDrivenMode::CpuDirect,
        nara_render_3d::GpuDrivenMode::Auto,
    ] {
        world.insert_resource(nara_render_3d::GpuDrivenConfig::new(mode));
        for samples in SAMPLE_MODES {
            world
                .get_mut::<Camera>(camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
            let mut renderer = renderer(&gpu, Gpu3dPass::default());
            for frame in 0..10 {
                let (output, report) = renderer.render_to_image(&world, &input).unwrap();
                // Output, HDR color, depth prepass, and (at 4×) multisampled color.
                assert_eq!(
                    renderer.texture_cache_stats().created,
                    3 + u64::from(samples == MsaaSamples::X4)
                );
                assert_no_shared_transient(&report, input.packet().target(), mode, frame);
                if frame >= 2 {
                    assert_allocation_free(&report);
                }
                drop(output);
                wait_for_submission(&gpu, report.submission);
            }
            renderer.check_errors().unwrap();
        }
    }
}

fn assert_no_shared_transient(
    report: &RenderReport,
    target: nara_render_core::RenderFrameTarget,
    mode: nara_render_3d::GpuDrivenMode,
    frame: usize,
) {
    let direct = [
        PassId("3d.depth_prepass"),
        PassId("3d.opaque_sky"),
        PassId("nara.composite"),
    ];
    let indirect = [
        PassId("3d.cull_main"),
        PassId("3d.depth_prepass"),
        PassId("3d.hiz_pass_one"),
        PassId("3d.cull_recover"),
        PassId("3d.depth_recover"),
        PassId("3d.hiz_history"),
        PassId("3d.opaque_sky"),
        PassId("nara.composite"),
    ];
    assert!(report.shared_outputs(target).is_empty());
    let auto = mode == nara_render_3d::GpuDrivenMode::Auto;
    assert_eq!(
        report.pass_ids(target),
        if auto {
            indirect.as_slice()
        } else {
            direct.as_slice()
        }
    );
    assert_eq!(
        report.draw_calls(target),
        3 + usize::from(auto && frame > 0)
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_features_write_color_and_depth_before_and_after_transparent_vfx() {
    let gpu = request_gpu();
    let image = image_target(48, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::new(1.4, 0.95),
        Vec3::NEG_Z * 6.0,
        unlit(Color::rgb(0.0, 0.0, 1.0), AlphaMode::Opaque),
    );
    spawn_quad(
        &mut world,
        Vec2::new(1.4, 0.95),
        Vec3::NEG_Z * 4.0,
        unlit(
            Color::rgb(0.0, 1.0, 0.0),
            AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        ),
    );
    world.spawn((
        Billboard3d {
            size: Vec2::new(2.2, 0.6),
            color: Color::rgb(0.0, 1.0, 1.0),
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(0.0, 0.57, -3.0)),
    ));
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let view = full_view(image, camera, Mat4::IDENTITY);
    let input = RenderInput::capture(&world, single_target(image, [view]));
    let raw = RenderInput::capture(
        &world,
        single_target(
            image.with_post_process_mode(PostProcessMode::Disabled),
            [view],
        ),
    );
    let mut pass = Gpu3dPass::default();
    install_vfx_3d(&mut pass);
    let mut renderer = renderer(&gpu, pass);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    pass.register_feature(FeatureQuad::new(
        RenderFeature3dStage::AfterOpaque,
        [-0.85, -0.9, 0.0, 0.9],
        0.75,
        Vec3::X,
    ));
    for (depth, color) in [(0.6, Vec3::new(1.0, 1.0, 0.0)), (0.55, Vec3::Z)] {
        pass.register_feature(FeatureQuad::new(
            RenderFeature3dStage::AfterTransparent,
            [-0.85, 0.38, 0.85, 0.6],
            depth,
            color,
        ));
    }
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            let pixels = readback.read(&gpu, &output);
            let pixel = |x, y| raster_pixel(&pixels, image.extent(), x, y);
            assert_eq!(
                pixel(16, 16),
                [255, 0, 0, 255],
                "feature occludes transparent mesh"
            );
            assert_eq!(
                pixel(32, 16),
                [0, 255, 0, 255],
                "transparent mesh outside feature"
            );
            assert_eq!(
                pixel(16, 8),
                [255, 0, 0, 255],
                "opaque feature depth occludes VFX and late feature"
            );
            assert_eq!(
                pixel(32, 8),
                [255, 255, 0, 255],
                "late feature draws after VFX and writes depth"
            );
            assert_eq!(
                pixel(32, 5),
                [0, 255, 255, 255],
                "VFX outside the late feature"
            );
        }
    }
    register_probe(&mut renderer);
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        for (x, y, depth) in [(16, 16, 0.75), (32, 8, 0.6), (32, 16, 0.25)] {
            assert_srgb(
                raster_pixel(&pixels, image.extent(), x, y),
                Vec3::new(depth, 1.0, 0.0),
                2,
            );
        }
        let (output, _) = renderer.render_to_image(&world, &raw).unwrap();
        let pixels = readback.read(&gpu, &output);
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 16, 16),
            [255, 0, 0, 255]
        );
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 32, 8),
            [255, 255, 0, 255]
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_material_rtt_samples_live_pixels_and_rejects_target_feedback() {
    let gpu = request_gpu();
    let (producer, consumer) = (image_target(48, 32), image_target(48, 32));
    let readback = ImageReadback::new(&gpu, producer.extent());
    let mut world = scene_world();
    let producer_position = Vec3::X * 10.0;
    let foreground = spawn_quad(
        &mut world,
        Vec2::new(0.62, 0.95),
        producer_position + Vec3::new(-0.67, 0.0, -3.0),
        StandardMaterial::default(),
    );
    spawn_quad(
        &mut world,
        Vec2::new(0.62, 0.95),
        producer_position + Vec3::new(0.67, 0.0, -3.0),
        unlit(Color::rgb(0.0, 0.0, 1.0), AlphaMode::Opaque),
    );
    let screen = world
        .spawn((
            quad(Vec2::new(1.5, 1.0)),
            Transform::from_translation(Vec3::NEG_Z * 3.0),
            unlit(Color::WHITE, AlphaMode::Mask { cutoff: 0.5 })
                .base_color_texture(nara_asset::TextureRef::render_target(producer.image())),
        ))
        .id();
    let mut views = ExtractedViews::default();
    let local = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::X4,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    let remote = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    views.push(full_view(consumer, local, Mat4::IDENTITY));
    views.push(full_view(
        producer,
        remote,
        Mat4::from_translation(producer_position),
    ));
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut pass = Gpu3dPass::default();
    pass.set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
    let mut renderer = renderer(&gpu, pass);
    let colors = [
        (Color::rgb(0.25, 1.0, 0.0), Vec3::new(0.25, 1.0, 0.0)),
        (Color::rgb(1.0, 0.0, 0.35), Vec3::new(1.0, 0.0, 0.35)),
    ];
    let build = |frame| {
        let mut builder = RenderFrameBuilder::new(generation, frame, &views);
        builder.add_image(consumer);
        builder.add_image(producer);
        builder.build().unwrap()
    };
    for frame in 0..10 {
        let (color, expected) = colors[frame as usize % colors.len()];
        world
            .entity_mut(foreground)
            .insert(unlit(color, AlphaMode::Opaque));
        let frame_packet = build(frame);
        assert_eq!(
            frame_packet.packets()[0].target().logical_id(),
            RenderTarget::Image(consumer.image())
        );
        let rendered = renderer.render_frame(&world, &frame_packet, &[]).unwrap();
        if frame == 0 {
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            let stats = pass.frame_pso_stats();
            assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            assert_eq!(
                stats.stock_draw_misses
                    + stats.custom_missing_keys
                    + stats.unexpected_fallback_draws,
                0
            );
            assert!(pass.startup_prewarm_report().unwrap().resident > 0);
            assert!(stats.prewarm_creations_by_pass["mesh"] >= 2);
        }
        let slots = if frame == 0 { 3 } else { 0 };
        assert_eq!(rendered.report.work.dirty_draw_slots, slots);
        assert_eq!(
            rendered.report.work.draw_data_uploaded_bytes,
            slots as u64 * DRAW_DATA_BYTES
        );
        if frame >= 2 {
            assert_allocation_free(&rendered.report);
        }
        assert_eq!(
            rendered
                .images
                .iter()
                .map(|(packet, _)| *packet)
                .collect::<Vec<_>>(),
            [producer, consumer]
        );
        let source = readback.read(&gpu, &rendered.images[0].1);
        let result = readback.read(&gpu, &rendered.images[1].1);
        for (x, y, color) in [(12, 10, expected), (36, 22, Vec3::Z)] {
            let texel = raster_pixel(&source, producer.extent(), x, y);
            assert_srgb(texel, color, 1);
            assert_srgb(raster_pixel(&result, consumer.extent(), x, y), color, 2);
        }
    }
    let direct = RenderInput::capture(&world, build(10).packets()[0].clone());
    assert!(matches!(renderer.render_to_image(&world, &direct),
        Err(WgpuRenderError::Frame(RenderFramePacketError::MissingTarget { target })) if target == RenderTarget::Image(producer.image())));

    let foreground_material = world.get::<StandardMaterial>(foreground).unwrap().clone();
    world.entity_mut(foreground).insert(
        foreground_material
            .clone()
            .base_color_texture(nara_asset::TextureRef::render_target(consumer.image())),
    );
    let frame = build(11);
    assert!(matches!(renderer.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::Frame(RenderFramePacketError::TargetCycle { targets }))
            if targets.contains(&RenderTarget::Image(producer.image())) && targets.contains(&RenderTarget::Image(consumer.image()))));
    world.entity_mut(foreground).insert(foreground_material);
    let rendered = renderer.render_frame(&world, &frame, &[]).unwrap();
    assert_allocation_free(&rendered.report);
    assert_eq!(rendered.report.work.draw_data_uploaded_bytes, 0);
    drop(rendered);

    // A wireframe material samples alpha only when its translucent outline is requested.
    world
        .get_mut::<Camera>(local)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::Wireframe;
    world.entity_mut(screen).insert((
        unlit(
            Color::WHITE,
            AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        )
        .base_color_texture(nara_asset::TextureRef::render_target(producer.image())),
        Outline3d::VISIBLE,
    ));
    world
        .entity_mut(local)
        .insert(nara_render_3d::OutlineSettings3d {
            width_px: 0.0,
            ..Default::default()
        });
    let draw = |renderer: &mut Renderer, world: &World| {
        let rendered = renderer.render_frame(world, &build(12), &[]).unwrap();
        let first = rendered.images[0].0;
        drop(rendered.images);
        wait_for_submission(&gpu, rendered.report.submission);
        first
    };
    assert_eq!(draw(&mut renderer, &world), consumer);
    world
        .entity_mut(local)
        .remove::<nara_render_3d::OutlineSettings3d>();
    assert_eq!(draw(&mut renderer, &world), producer);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_csm_publishes_offscreen_caster_with_no_visible_batches() {
    use nara_render_3d::{DirectionalLight, GpuDrivenConfig, GpuDrivenMode, ShadowConfig3d};
    struct CascadeProbe;
    impl PostProcessPass for CascadeProbe {
        fn required_view_transients(&self) -> &[&'static str] {
            &[Render3dShared::CSM_LABEL]
        }
        fn plan(
            &self,
            _: &World,
            _: &RenderFramePacket,
            _: Extent2d,
            _: &wgpu::Device,
        ) -> Result<Option<Vec<nara_render_core::gpu::PooledTextureDescriptor>>, WgpuRenderError>
        {
            Ok(Some(vec![]))
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let depth = graph.read(1)?.target;
            assert_eq!(depth.view.texture().size().depth_or_array_layers, 3);
            let probe = pipeline(
                context.device,
                r"
                @group(0) @binding(0) var depth: texture_depth_2d_array;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
                }
                @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                    let d = textureLoad(depth,vec2i(p.xy),2,0);
                    return vec4f(select(0.0, 1.0, d > 0.0), 0.0, 0.0, 1.0);
                }",
                context.target.format,
                1,
                None,
                &[],
            );
            let group = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &probe.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(depth.view),
                    }],
                });
            let mut pass = begin_color_pass(
                context.encoder,
                graph.write(0)?.target.view,
                "test.csm",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            pass.set_pipeline(&probe);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }
    let gpu = request_gpu();
    let image = image_target(128, 128);
    let mut world = scene_world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 128,
        ..Default::default()
    });
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = full_view(image, camera, Mat4::IDENTITY);
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(-0.7),
            ..Default::default()
        },
    ));
    // Orthographic X spans [-1,1]. The light projects this cube onto the far split.
    world.spawn((
        Mesh3d::from_mesh(nara_render_3d::geometry::cuboid(Vec3::splat(0.25)).unwrap()),
        Transform::from_translation(Vec3::new(-1.4, 0., -5.0)),
    ));
    propagate_scene(&mut world);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.csm"),
            PostProcessStage::BeforeToneMapping,
            CascadeProbe,
        )
        .unwrap();
    let frame = single_target(image, [view]);
    let input = RenderInput::capture(&world, frame.clone());
    let readback = ImageReadback::new(&gpu, image.extent());
    for index in 0..2 {
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert!(
            report
                .shared_outputs(frame.target())
                .contains(&Render3dShared::CSM_LABEL)
        );
        let pixels = readback.read(&gpu, &output);
        common::capture_pixels("shared-csm", MsaaSamples::Off, image.extent(), &pixels);
        let count = pixels.iter().filter(|p| p[0] > 100).count();
        assert!(count > 10 && count < 1000, "far depth coverage {count}");
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        assert_eq!(
            pass.cascade_stats(view.id).unwrap().reused_cascades[2],
            index
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a Vulkan or DX12 GPU adapter"]
#[cfg(feature = "shader-reflect")]
fn target_only_wrapper_preserves_multi_target_materials_and_lods() {
    use nara_asset::Assets;
    use nara_render_core::gpu::{RenderViewPass, ViewGraph};

    use nara_render_3d::{
        LodGroup3d, LodLevel3d, Material3dOptions, MaterialLayoutTier, ShaderMaterial3d,
    };

    struct TargetOnlyWrapper(Gpu3dPass);

    impl RenderViewPass for TargetOnlyWrapper {
        fn prepare_device(&mut self, gpu: &GpuContext) {
            self.0.prepare_device(gpu);
        }
        fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
            self.0.begin_frame(world, frames);
        }
        fn begin_target(&mut self, target: nara_render_core::RenderFrameTarget) {
            self.0.begin_target(target);
        }
        fn extract(
            &mut self,
            world: &World,
            frame: &RenderFramePacket,
            has_consumer: &dyn Fn(nara_render_core::RenderViewId, &'static str) -> bool,
        ) {
            self.0.extract(world, frame, has_consumer);
        }
        fn requires_linear_scene(&self) -> bool {
            self.0.requires_linear_scene()
        }
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            self.0.plan(graph, view)
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            step: nara_render_core::gpu::ViewStepId,
            pass: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            self.0.record(context, view, step, pass)
        }
    }

    let gpu = request_gpu();
    let mut world = scene_world();
    let mut server = nara_asset::AssetServer::new();
    let mut meshes = Assets::<MeshAsset>::default();
    let cam_close = world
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
            Transform::from_translation(Vec3::new(0.0, 0.0, 2.0)),
            HdrSettings::linear(),
        ))
        .id();
    let cam_far = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::X4,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, 12.0)),
            HdrSettings::linear(),
        ))
        .id();

    let green_hook = ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return vec3f(0.0, 1.0, 0.0); }",
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            ..Default::default()
        },
    )
    .unwrap();
    let make_quad = |half: f32| {
        MeshAsset::new(
            vec![
                Vec3::new(-half, -half, 0.0),
                Vec3::new(half, -half, 0.0),
                Vec3::new(half, half, 0.0),
                Vec3::new(-half, half, 0.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes::default(),
        )
        .unwrap()
    };
    let close_handle = meshes.add(&mut server, make_quad(2.0)).unwrap();
    let far_handle = meshes.add(&mut server, make_quad(10.0)).unwrap();
    world.insert_resource(server);
    world.insert_resource(meshes);
    world.spawn((
        LodGroup3d {
            levels: vec![
                LodLevel3d {
                    max_distance: Some(6.0),
                    mesh: close_handle.into(),
                    material: None,
                },
                LodLevel3d {
                    max_distance: Some(50.0),
                    mesh: far_handle.into(),
                    material: None,
                },
            ],
            ..Default::default()
        },
        unlit(Color::WHITE, AlphaMode::Opaque),
        green_hook,
        Transform::IDENTITY,
    ));
    propagate_scene(&mut world);

    let img_a = image_target(32, 32);
    let img_b = image_target(32, 32);
    let perspective = CameraProjection::Perspective {
        fov_y: std::f32::consts::FRAC_PI_2,
        near: 0.1,
        far: Some(100.0),
    };
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_close,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(img_a.image()),
        ViewportRect::from_extent(img_a.extent()).unwrap(),
        perspective
            .view_mapping(
                Mat4::from_translation(Vec3::new(0.0, 0.0, 2.0)),
                ViewportRect::from_extent(img_a.extent()).unwrap(),
            )
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_far,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(img_b.image()),
        ViewportRect::from_extent(img_b.extent()).unwrap(),
        perspective
            .view_mapping(
                Mat4::from_translation(Vec3::new(0.0, 0.0, 12.0)),
                ViewportRect::from_extent(img_b.extent()).unwrap(),
            )
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(source, 0, &views);
    builder.add_image(img_a);
    builder.add_image(img_b);
    let render_frame = builder.build().unwrap();

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            TargetOnlyWrapper(Gpu3dPass::default()),
        )
        .unwrap();
    let readback = ImageReadback::new(&gpu, img_a.extent());

    for _ in 0..2 {
        let output = renderer.render_frame(&world, &render_frame, &[]).unwrap();
        assert_eq!(output.images.len(), 2);
        for (_, out) in &output.images {
            let pixels = readback.read(&gpu, out);
            let center = raster_pixel(&pixels, img_a.extent(), 16, 16);
            assert!(
                center[1] > 200 && center[0] < 30 && center[2] < 30 && center[3] == 255,
                "expected green custom material on both targets, got {center:?}"
            );
        }
        renderer.check_errors().unwrap();
    }
}
