use super::*;
use crate::gpu::readback::capture_pixels;
use nara_render_core::{ViewLoadOp, gpu::TextureCache};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn raster_preflight_rejects_a_limited_device_before_creating_layouts() {
    use nara_render_core::gpu::GpuDeviceRequirements;
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        GpuDeviceRequirements {
            contract: nara_render_settings::GpuShaderContract::Restricted,
            required_limits: wgpu::Limits {
                max_storage_buffers_per_shader_stage: 4,
                max_storage_buffers_in_vertex_stage: 4,
                max_storage_buffers_in_fragment_stage: 4,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        gpu.device().limits().max_storage_buffers_per_shader_stage,
        4
    );
    let mut pass = Gpu3dPass::default();
    assert!(
        matches!(pass.device_data(&gpu), Err(WgpuRenderError::Capacity(message)) if message.contains("storage buffers"))
    );
    assert!(pass.gpu.is_none());
    gpu.poll().unwrap();
    gpu.collect(&gpu.owner().unwrap()).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn blended_rtt_color_and_bindings_survive_reuse_resize_and_eviction() {
    let gpu = request_gpu();
    let consumer = image_target(32, 32);
    let producer = image_target(20, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, consumer.extent());
    let mut world = scene_world();
    spawn_quad(
        &mut world,
        Vec2::ONE,
        Vec3::NEG_Z * 3.0,
        unlit(
            Color::WHITE,
            AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        )
        .base_color_texture(nara_asset::TextureRef::render_target(producer.image())),
    );
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let source_camera = world.spawn(Camera::pbr_3d()).id();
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

fn cached_group(renderer: &mut Renderer, view: &wgpu::TextureView) -> Option<wgpu::BindGroup> {
    renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)?
        .gpu
        .as_ref()?
        .images
        .frame_image_group(view)
        .cloned()
}
