use std::f32::consts::FRAC_PI_4;

use nara_render_core::{
    RenderFrameTarget, RenderTargetDependency, ViewLoadOp,
    gpu::{PooledTextureDescriptor, TextureCache, WgpuImageOutput},
};
use nara_window::{Window, WindowResolution};

use crate::vfx::{Decal3d, DecalCoverage3d};

use super::*;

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
    let mask_camera = world.spawn(Camera3d::default()).id();
    let secondary_camera = world.spawn(Camera3d::default()).id();
    let primary_camera = world.spawn(Camera3d::default()).id();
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
        unlit(Color::rgb(1.0, 0.0, 0.0), MaterialAlphaMode::Opaque),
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
                Transform3d::from_translation(Vec3::NEG_Z * 3.0),
                unlit(Color::WHITE, MaterialAlphaMode::Opaque)
                    .with_base_color_render_image(mask.image()),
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
        let slots = if width == 32 { 2 } else { 1 };
        assert_eq!(output.report.work.dirty_draw_slots, slots);
        assert_eq!(
            output.report.work.draw_data_uploaded_bytes,
            slots as u64 * 160
        );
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
        unlit(Color::rgb(0.0, 0.0, 1.0), MaterialAlphaMode::Opaque),
    );
    world.entity_mut(mesh).insert(Outline3d::VISIBLE);
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
    );
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
        let mut renderer = renderer(&gpu, Gpu3dPass::default());
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.visible_outline"),
                PostProcessStage::BeforeToneMapping,
                SelectionOutline::from_view_mask(Color::rgb(0.0, 1.0, 0.0), Outline3d::MASK_LABEL),
            )
            .unwrap();
        let (baseline, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &baseline);
        let left_edge = |pixels: &[[u8; 4]]| raster_pixel(pixels, image.extent(), 7, 16);
        assert!(left_edge(&pixels)[1] > 180);
        drop(baseline);

        renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
            .unwrap()
            .register_feature(
                RenderFeature3dStage::AfterOpaque,
                FeatureQuad::new([-1.0, -1.0, 0.0, 1.0], 0.75, Vec3::X),
            );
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
        },
        Transform3d::from_translation(Vec3::NEG_Z * 3.0),
    ));
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, Mat4::IDENTITY)]),
    );
    let mut pass = Gpu3dPass::default();
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        FeatureQuad::new([-0.8, -0.8, 0.8, 0.8], 0.625, Vec3::Z),
    );
    let mut renderer = renderer(&gpu, pass);
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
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
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
    );
    let camera = world
        .spawn(Camera3d {
            msaa: MsaaSamples::X4,
            ..Default::default()
        })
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
        assert_eq!(report.draw_calls(RenderFrameTarget::Image(skipped)), 3);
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn blended_rtt_color_and_bindings_survive_reuse_resize_and_eviction() {
    let gpu = request_gpu();
    let consumer = image_target(32, 32);
    let producer = image_target(20, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, consumer.extent());
    let mut world = scene_world();
    let screen = spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        unlit(Color::WHITE, MaterialAlphaMode::Blend),
    );
    world
        .entity_mut(screen)
        .insert(BaseColorRenderImage(producer.image()));
    let camera = world.spawn(Camera3d::default()).id();
    let source_camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let consumer_view = full_view(consumer, camera, Mat4::IDENTITY);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let build = |source: RenderImagePacket, alpha| {
        let mut views = ExtractedViews::default();
        views.push(consumer_view);
        views.push(ExtractedView {
            load: ViewLoadOp::Clear(Color::rgba(1.0, 0.0, 0.0, alpha)),
            ..full_view(
                source,
                source_camera,
                Mat4::from_translation(Vec3::X * 20.0),
            )
        });
        let mut builder = RenderFrameBuilder::new(generation, 0, &views);
        builder.add_image(consumer);
        builder.add_image(source);
        builder.build().unwrap()
    };
    let mut steady_binding = None;
    for frame in 0..10 {
        let alpha = if frame == 0 { 0.0 } else { 0.5 };
        let output = renderer
            .render_frame(&world, &build(producer, alpha), &[])
            .unwrap();
        assert_eq!(output.images[0].0, producer);
        let source_view = output.images[0].1.native_view().unwrap();
        let group = cached_group(&mut renderer, source_view).unwrap();
        if let Some((previous_view, previous_group)) = &steady_binding {
            assert_eq!(source_view, previous_view);
            assert_eq!(&group, previous_group);
        } else {
            steady_binding = Some((source_view.clone(), group));
        }
        if frame >= 2 {
            assert_allocation_free(&output.report);
        }
        let pixels = readback.read(&gpu, &output.images[1].1);
        assert_srgb(
            raster_pixel(&pixels, consumer.extent(), 16, 16),
            Vec3::X * alpha,
            2,
        );
        if frame == 9 {
            capture_pixels(
                "translucent-rtt",
                MsaaSamples::Off,
                consumer.extent(),
                &pixels,
            );
        }
    }

    let resized = RenderImagePacket::new(producer.image(), Extent2d::new(24, 32).unwrap())
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let output = renderer
        .render_frame(&world, &build(resized, 0.5), &[])
        .unwrap();
    let view = output.images[0].1.native_view().unwrap().clone();
    let group = cached_group(&mut renderer, &view).unwrap();
    let (old_view, old_group) = steady_binding.unwrap();
    assert_ne!(view, old_view);
    assert_ne!(group, old_group);
    let pixels = readback.read(&gpu, &output.images[1].1);
    assert_srgb(
        raster_pixel(&pixels, consumer.extent(), 16, 16),
        Vec3::X * 0.5,
        2,
    );
    drop(output);

    renderer.set_idle_texture_budget_bytes(0);
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    renderer.set_idle_texture_budget_bytes(TextureCache::DEFAULT_IDLE_BUDGET_BYTES);
    let output = renderer
        .render_frame(&world, &build(resized, 0.25), &[])
        .unwrap();
    let recreated = output.images[0].1.native_view().unwrap();
    assert_ne!(recreated, &view);
    assert_ne!(cached_group(&mut renderer, recreated).unwrap(), group);
    assert!(cached_group(&mut renderer, &view).is_none());
    assert!(cached_group(&mut renderer, &old_view).is_none());
    let pixels = readback.read(&gpu, &output.images[1].1);
    assert_srgb(
        raster_pixel(&pixels, consumer.extent(), 16, 16),
        Vec3::X * 0.25,
        2,
    );
    renderer.check_errors().unwrap();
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
        unlit(Color::WHITE, MaterialAlphaMode::Opaque),
        Transform3d {
            rotation: Quat::from_rotation_y(FRAC_PI_4),
            translation: plane_center,
            ..Default::default()
        },
    ));
    let camera = world.spawn(Camera3d::default()).id();
    propagate_scene(&mut world);
    let input = RenderInput::capture(
        &world,
        single_target(image, [full_view(image, camera, pose)]),
    );
    let expected = Vec3::new(2.0, 0.0, 1.0).normalize();
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    register_probe(&mut renderer);
    for samples in SAMPLE_MODES {
        world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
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

fn cached_group(renderer: &mut Renderer, view: &wgpu::TextureView) -> Option<wgpu::BindGroup> {
    renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)?
        .gpu
        .as_ref()?
        .images
        .frame_image_group(view)
        .cloned()
}

fn capture_pixels(name: &str, samples: MsaaSamples, extent: Extent2d, pixels: &[[u8; 4]]) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let path = std::path::PathBuf::from(directory).join(format!(
            "{name}-{samples:?}-{}x{}.rgba",
            extent.width, extent.height
        ));
        std::fs::write(path, bytemuck::cast_slice(pixels)).unwrap();
    }
}
