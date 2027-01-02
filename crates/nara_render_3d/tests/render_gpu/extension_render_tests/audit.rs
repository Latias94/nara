use std::f32::consts::FRAC_PI_4;

use nara_render_core::{
    RenderFrameTarget, RenderTargetDependency,
    gpu::{PooledTextureDescriptor, WgpuImageOutput},
};
use nara_window::{Window, WindowResolution};

use nara_render_core::gpu::TextureCache;
use nara_vfx_3d::{Decal3d, DecalCoverage3d};

use super::*;
use crate::common::capture_pixels;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn selection_outline_requires_an_explicit_mask_dependency_per_target() {
    let gpu = request_gpu();
    let extent = Extent2d::new(32, 32).unwrap();
    let mask = image_target(32, 32).with_post_process_mode(PostProcessMode::Disabled);
    let window = Window::new("primary", WindowResolution::new(32, 32));
    let texture_pool = TextureCache::default();
    let window_output = WgpuImageOutput::new(
        texture_pool
            .acquire(
                &gpu,
                PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT),
                &mut Default::default(),
            )
            .unwrap(),
    )
    .unwrap();
    let window_readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    let mask_position = Vec3::X * 20.0;
    let mask_camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let secondary_camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let primary_camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let mask_view = full_view(mask, mask_camera, Mat4::from_translation(mask_position));
    let primary_view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: primary_camera,
        target: RenderTarget::PrimaryWindow,
        mapping: ORTHOGRAPHIC
            .view_mapping(
                Mat4::from_translation(Vec3::NEG_X * 20.0),
                mask_view.viewport,
            )
            .unwrap()
            .into(),
        ..mask_view
    };
    spawn_quad(
        &mut world,
        Vec2::new(0.5, 1.0),
        mask_position + Vec3::new(0.5, 0.0, -3.0),
        unlit(Color::rgb(1.0, 0.0, 0.0), AlphaMode::Opaque),
    );
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.explicit_outline"),
            PostProcessStage::BeforeToneMapping,
            SelectionOutline::from_frame_image(Color::rgb(0.0, 1.0, 0.0), mask.image()),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for width in [32, 48] {
        let secondary = image_target(width, 32);
        let screen = world
            .spawn((
                quad(Vec2::new(width as f32 / 32.0, 1.0)),
                Transform::from_translation(Vec3::NEG_Z * 3.0),
                unlit(Color::WHITE, AlphaMode::Opaque)
                    .base_color_texture(nara_asset::TextureRef::render_target(mask.image())),
            ))
            .id();
        propagate_scene(&mut world);
        let mut views = ExtractedViews::default();
        views.push(full_view(secondary, secondary_camera, Mat4::IDENTITY));
        views.push(mask_view);
        views.push(primary_view);
        let mut builder = RenderFrameBuilder::new(generation, u64::from(width), &views);
        builder.primary_window(Some(window.id));
        builder.add_window(&window, false);
        builder.add_image(secondary);
        builder.add_image(mask);
        builder.add_dependency(RenderTargetDependency {
            producer: mask.image(),
            consumer: RenderTarget::PrimaryWindow,
        });
        let frame = builder.build().unwrap();
        let output = renderer
            .render_frame(
                &world,
                &frame,
                &[(window.id, window_output.target().unwrap())],
            )
            .unwrap();
        let (slots, bytes) = if width == 32 {
            (2, 2 * DRAW_DATA_BYTES)
        } else {
            (1, DRAW_DATA_SIZE)
        };
        assert_eq!(output.report.work.dirty_draw_slots, slots);
        assert_eq!(output.report.work.draw_data_uploaded_bytes, bytes);
        assert_eq!(output.images[0].0, mask);
        assert_eq!(output.images[1].0, secondary);
        let primary = window_readback.read(&gpu, &window_output);
        assert_eq!(raster_pixel(&primary, extent, 15, 16), [0, 255, 0, 255]);
        let sampled = ImageReadback::new(&gpu, secondary.extent()).read(&gpu, &output.images[1].1);
        assert_eq!(
            raster_pixel(&sampled, secondary.extent(), 4, 16),
            [0, 0, 0, 255]
        );
        assert_eq!(
            raster_pixel(&sampled, secondary.extent(), width - 5, 16),
            [255, 0, 0, 255]
        );
        assert!(sampled.iter().all(|pixel| pixel[1] == 0));
        world.despawn(screen);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn after_opaque_depth_occludes_visible_outlines() {
    let gpu = request_gpu();
    let image = image_target(32, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let mesh = spawn_quad(
        &mut world,
        Vec2::splat(0.55),
        Vec3::NEG_Z * 4.0,
        unlit(Color::rgb(0.0, 0.0, 1.0), AlphaMode::Opaque),
    );
    world
        .entity_mut(mesh)
        .insert(Outline3d::VISIBLE.with_color(Color::rgb(0.0, 1.0, 0.0)));
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
    );
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.visible_outline"),
                PostProcessStage::BeforeToneMapping,
                nara_render_3d::selection_outline_3d(),
            )
            .unwrap();
        let (baseline, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &baseline);
        let left_edge = |pixels: &[[u8; 4]]| raster_pixel(pixels, image.extent(), 7, 16);
        assert!(left_edge(&pixels)[1] > 180);
        drop(baseline);

        renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .register_feature(FeatureQuad::new(
                RenderFeature3dStage::AfterOpaque,
                [-1.0, -1.0, 0.0, 1.0],
                0.75,
                Vec3::X,
            ));
        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            let pixels = readback.read(&gpu, &output);
            assert_eq!(left_edge(&pixels), [255, 0, 0, 255]);
            assert!(raster_pixel(&pixels, image.extent(), 24, 16)[1] > 180);
            if frame == 9 {
                capture_pixels("outline", samples, image.extent(), &pixels);
            }
        }
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn decals_project_on_after_opaque_receivers_without_stock_meshes() {
    let gpu = request_gpu();
    let image = image_target(32, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    world.spawn((
        Decal3d {
            half_extents: Vec3::new(0.4, 0.4, 0.1),
            color: Color::rgb(1.0, 0.0, 0.0),
            coverage: DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
            ..Default::default()
        },
        Transform::from_translation(Vec3::NEG_Z * 3.0),
    ));
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
    );
    let mut pass = Gpu3dPass::default();
    install_vfx_3d(&mut pass);
    pass.register_feature(FeatureQuad::new(
        RenderFeature3dStage::AfterOpaque,
        [-0.8, -0.8, 0.8, 0.8],
        0.625,
        Vec3::Z,
    ));
    let mut renderer = renderer(&gpu, pass);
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
            assert_eq!(
                raster_pixel(&pixels, image.extent(), 16, 16),
                [255, 0, 0, 255]
            );
            assert_eq!(
                raster_pixel(&pixels, image.extent(), 6, 16),
                [0, 0, 255, 255]
            );
            assert_eq!(raster_pixel(&pixels, image.extent(), 1, 16), [0, 0, 0, 255]);
            if frame == 9 {
                capture_pixels("decal", samples, image.extent(), &pixels);
            }
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skipped_post_process_does_not_request_depth_or_normals() {
    let gpu = request_gpu();
    let (skipped, enabled) = (image_target(32, 32), image_target(32, 32));
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::splat(0.9),
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, AlphaMode::Opaque),
    );
    let camera = world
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
    propagate_scene(&mut world);
    let input = |image| {
        RenderInput::capture(
            &world,
            single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
        )
    };
    let skipped_input = input(skipped);
    let enabled_input = input(enabled);
    for mode in [
        nara_render_3d::GpuDrivenMode::CpuDirect,
        nara_render_3d::GpuDrivenMode::Auto,
    ] {
        world.insert_resource(nara_render_3d::GpuDrivenConfig::new(mode));
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.target_filtered_shared_probe"),
                PostProcessStage::BeforeToneMapping,
                SharedProbe {
                    only_target: Some(RenderTarget::Image(enabled.image())),
                    ..Default::default()
                },
            )
            .unwrap();

        for frame in 0..10 {
            let (output, report) = renderer.render_to_image(&world, &skipped_input).unwrap();
            assert_eq!(renderer.texture_cache_stats().created, 4);
            assert_no_shared_transient(&report, RenderFrameTarget::Image(skipped), mode, frame);
            if frame >= 2 {
                assert_allocation_free(&report);
            }
            drop(output);
            wait_for_submission(&gpu, report.submission);
        }
        let (output, report) = renderer.render_to_image(&world, &enabled_input).unwrap();
        assert!(renderer.texture_cache_stats().created > 4);
        assert!(report.draw_calls(RenderFrameTarget::Image(enabled)) > 3);
        let pixels = ImageReadback::new(&gpu, enabled.extent()).read(&gpu, &output);
        assert_srgb(
            raster_pixel(&pixels, enabled.extent(), 16, 16),
            Vec3::new(0.625, 1.0, 0.0),
            2,
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn view_normals_use_inverse_transpose_for_a_scaled_camera() {
    let gpu = request_gpu();
    let image = image_target(48, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let pose = Mat4::from_scale(Vec3::new(2.0, 1.0, 1.0));
    let plane_center = Vec3::NEG_Z * 3.0;
    world.spawn((
        quad(Vec2::splat(1.5)),
        unlit(Color::WHITE, AlphaMode::Opaque),
        Transform {
            rotation: Quat::from_rotation_y(FRAC_PI_4),
            translation: plane_center,
            ..Default::default()
        },
    ));
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, pose)]),
    );
    let expected = Vec3::new(2.0, 0.0, 1.0).normalize();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    register_probe(&mut renderer);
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
            for x in [21, 24, 27] {
                assert_srgb(
                    raster_pixel(&pixels, image.extent(), x, 17),
                    expected * 0.5 + Vec3::splat(0.5),
                    2,
                );
            }
            if frame == 9 {
                capture_pixels("scaled-camera-normal", samples, image.extent(), &pixels);
            }
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn custom_post_process_uses_the_captured_eye_and_material_clock() {
    use std::time::Duration;

    use nara_app::VirtualTime;
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_post_process::CustomPostProcess;
    use nara_render_core::{ViewLoadOp, shader::PostProcessShaderAsset};

    let gpu = request_gpu();
    let image = image_target(32, 32);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let background_camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let position = Vec3::X * 0.5;
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let background = full_view(image, background_camera, Mat4::IDENTITY);
    let view = ExtractedView {
        order: 1,
        ..full_view(image, camera, Mat4::from_translation(position))
    };
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(
            handle,
            PostProcessShaderAsset::from_wgsl(
                r"
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(4) var normal_image: texture_2d<f32>;
struct PostProcessView {
    inv_view_proj: mat4x4f,
    projection_params: vec4f,
    camera_position: vec3f,
    time_seconds: f32,
    sun_direction: vec3f,
    viewport_rect: vec4u,
}
@group(0) @binding(6) var<uniform> view: PostProcessView;
@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return vec4f(view.camera_position.x, view.time_seconds,
        textureLoad(source, vec2i(position.xy), 0).b, 1.0);
}
",
            )
            .unwrap(),
        );
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    world
        .entity_mut(camera)
        .insert(CustomPostProcess::new(handle, PostProcessStage::AfterView));
    for (load, material_time) in [
        (ViewLoadOp::Clear(Color::BLACK), 0.0),
        (ViewLoadOp::Load, 0.25),
    ] {
        if material_time > 0.0 {
            world.spawn((
                quad(Vec2::splat(0.9)),
                unlit(Color::BLACK, AlphaMode::Opaque),
                nara_render_3d::ShaderMaterial3d::from_wgsl(
                    r"
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let base = vec4f(0.0, 0.0, input.time_seconds, 1.0);
    return SurfaceOverrideOutput(base, input.world_normal, input.metallic, input.roughness,
        input.ao, input.emissive, input.alpha_cutoff);
}",
                )
                .unwrap(),
                Transform::from_translation(position + Vec3::NEG_Z * 3.0),
            ));
            propagate_scene(&mut world);
        }
        let packet = single_target(image, [background, ExtractedView { load, ..view }]);
        assert!(packet.captured_time().is_none());
        let target = packet.target();
        world.insert_resource(VirtualTime {
            elapsed: Duration::from_millis(250),
            ..Default::default()
        });
        let input = RenderInput::capture(&world, packet);
        world.resource_mut::<VirtualTime>().elapsed = Duration::from_millis(750);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(
            report
                .pass_ids(target)
                .iter()
                .filter(|&&id| id == PassId(Render3dShared::NORMAL_LABEL))
                .count(),
            1
        );
        let pixels = readback.read(&gpu, &output);
        let pixel = raster_pixel(&pixels, image.extent(), 16, 16);
        assert_srgb(pixel, Vec3::new(0.5, 0.25, material_time), 2);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn late_velocity_effect_requests_motion_unless_the_camera_disables_it() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_post_process::CustomPostProcess;
    use nara_render_core::shader::PostProcessShaderAsset;

    let gpu = request_gpu();
    let image = image_target(32, 16);
    let mut world = scene_world();
    let moving = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let still = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d(),
            nara_render_3d::MotionVectors3d { enabled: false },
        ))
        .id();
    let views = [(moving, 0), (still, 16)].map(|(camera, x)| {
        let viewport = ViewportRect::new(x, 0, 16, 16).unwrap();
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            ORTHOGRAPHIC.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            x as i32,
            (x == 0).then_some(Color::BLACK),
        )
    });
    let shader = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
        .insert(
            shader,
            PostProcessShaderAsset::from_wgsl(
                r"
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(5) var velocity: texture_2d<f32>;
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let motion = textureLoad(velocity, vec2i(pos.xy), 0).xy;
    return vec4f(1.0, abs(motion.x), abs(motion.y), 1.0);
}",
            )
            .unwrap(),
        );
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    for camera in [moving, still] {
        world.entity_mut(camera).insert(CustomPostProcess::new(
            shader,
            PostProcessStage::AfterToneMapping,
        ));
    }
    let input = RenderInput::capture(&world, single_target(image, views));
    let (output, _) = renderer.render_to_image(&world, &input).unwrap();
    let pixels = ImageReadback::new(&gpu, image.extent()).read(&gpu, &output);
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 8, 8),
        [255, 0, 0, 255]
    );
    assert_eq!(raster_pixel(&pixels, image.extent(), 24, 8), [0, 0, 0, 255]);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn pso_decal_exclusions_skip_indirect_displaced_multimesh_depth() {
    use nara_render_3d::{GpuDrivenConfig, GpuDrivenMode, ShaderMaterial3d};
    use nara_render_data_3d::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, NotDecalReceiver,
    };
    let gpu = request_gpu();
    let mut world = scene_world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let image = image_target(32, 32);
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = full_view(image, camera, Mat4::IDENTITY);
    let material = ShaderMaterial3d::from_wgsl(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
        return VertexDisplacement(vec3f(0.01, 0.0, 0.0), input.world_normal, input.world_tangent);
    }",
    )
    .unwrap();
    let mesh = quad(Vec2::splat(0.34));
    world.spawn((
        MultiMesh3d::new(
            mesh.0.clone(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        ),
        material.clone(),
        unlit(Color::WHITE, AlphaMode::Opaque),
        Transform::from_translation(Vec3::new(-0.5, 0.0, -3.0)),
    ));
    world.spawn((
        mesh,
        material,
        NotDecalReceiver,
        unlit(Color::WHITE, AlphaMode::Opaque),
        Transform::from_translation(Vec3::new(0.5, 0.0, -3.0)),
    ));
    world.spawn((
        Decal3d {
            half_extents: Vec3::new(1.0, 1.0, 0.1),
            color: Color::rgb(1.0, 0.0, 0.0),
            coverage: DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
            ..Default::default()
        },
        Transform::from_translation(Vec3::NEG_Z * 3.0),
    ));
    propagate_scene(&mut world);
    let input = RenderInput::capture(&world, single_target(image, [view]));
    let mut pass = Gpu3dPass::default();
    install_vfx_3d(&mut pass);
    pass.set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
    let mut renderer = renderer(&gpu, pass);
    let (output, _) = renderer.render_to_image(&world, &input).unwrap();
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
    assert!(stats.prewarm_creations_by_pass["depth"] >= 2);
    let stats = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .gpu_driven_stats(view.target, view.id)
        .unwrap();
    assert_eq!(stats.eligible_indirect_draws, 1);
    let pixels = ImageReadback::new(&gpu, image.extent()).read(&gpu, &output);
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 8, 16),
        [255, 0, 0, 255]
    );
    assert_eq!(raster_pixel(&pixels, image.extent(), 24, 16), [255; 4]);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn steady_state_viewport_sky_and_scene_color_reuse_bind_groups() {
    use nara_render_core::ViewLoadOp;
    let gpu = request_gpu();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let image = image_target(96, 48).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let sky = world
        .spawn((
            Camera::pbr_3d(),
            nara_render_3d::Skybox {
                color: Color::rgb(0.15, 0.35, 0.8),
                ..Default::default()
            },
        ))
        .id();
    let empty = world.spawn(Camera::pbr_3d()).id();
    let glass = spawn_quad(
        &mut world,
        Vec2::splat(0.6),
        Vec3::NEG_Z * 3.,
        unlit(Color::WHITE, AlphaMode::Opaque),
    );
    world.entity_mut(glass).insert(nara_render_3d::ShaderMaterial3d::from_wgsl_with_options(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0).bgr;
        }",
        nara_render_3d::Material3dOptions { uses_scene_color: true, ..Default::default() },
    ).unwrap());
    propagate_scene(&mut world);
    let clear = ExtractedView {
        viewport: ViewportRect::new(0, 0, 48, 48).unwrap(),
        load: ViewLoadOp::ClearViewport(Color::rgb(0.6, 0.1, 0.05)),
        ..full_view(image, empty, Mat4::from_translation(Vec3::X * 20.))
    };
    let viewport = ViewportRect::new(48, 0, 48, 48).unwrap();
    let scene = ExtractedView {
        viewport,
        mapping: ORTHOGRAPHIC
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        order: 1,
        load: ViewLoadOp::ClearViewport(Color::BLACK),
        ..full_view(image, sky, Mat4::IDENTITY)
    };
    for (samples, step) in [
        (MsaaSamples::Off, "3d.scene_color_copy"),
        (MsaaSamples::X4, "3d.msaa_seed"),
    ] {
        world
            .get_mut::<Camera>(sky)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let input = RenderInput::capture(&world, single_target(image, [clear, scene]));
        for iteration in 0..5 {
            let (output, report) = renderer.render_to_image(&world, &input).unwrap();
            wait_for_submission(&gpu, report.submission.clone());
            let passes = report.pass_ids(RenderFrameTarget::Image(image));
            for id in ["3d.clear_viewport", step, "3d.opaque_sky"] {
                assert!(passes.contains(&PassId(id)), "{id}: {passes:?}");
            }
            if iteration >= 3 {
                assert_eq!(
                    report.work.total_bind_group_calls(),
                    0,
                    "{samples:?}: {:?}",
                    report.work
                );
            }
            if iteration == 4 {
                let pixels = readback.read(&gpu, &output);
                capture_pixels("cached-views", samples, image.extent(), &pixels);
                assert!(pixels[12][0] > pixels[12][2]);
                assert!(pixels[90][2] > pixels[90][0]);
            }
        }
    }
    renderer.check_errors().unwrap();
}
