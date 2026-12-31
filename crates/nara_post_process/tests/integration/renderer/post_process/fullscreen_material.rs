use nara_ecs::Component;
use nara_post_process::{
    CustomPostProcess, FullscreenMaterial, FullscreenMaterialAppExt, FullscreenShader,
    PostProcessRegistryExt,
};
use nara_render_core::{RenderFrameBuilder, RenderFrameSourceGeneration, gpu::PostProcessStage};

use super::*;

#[derive(Component)]
struct Tint([f32; 4]);

impl FullscreenMaterial for Tint {
    const STAGE: PostProcessStage = PostProcessStage::AfterToneMapping;
    const SHADER: FullscreenShader = FullscreenShader::Wgsl(
        r"
            @group(0) @binding(0) var source: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            struct Tint { color: vec4f };
            @group(0) @binding(2) var<uniform> tint: Tint;
            @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                return textureLoad(source, vec2i(pixel.xy), 0) * tint.color;
            }
        ",
    );
    type Uniform = [f32; 4];

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn typed_material_pixels_are_isolated_and_gpu_allocations_stop_after_warmup() {
    let extent = Extent2d::new(16, 8).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image =
        || RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let [split, separate] = [image(), image()];
    let mut app = App::new();
    app.register_fullscreen_material::<Tint>().unwrap();
    let world = app.world_mut().unwrap();
    let left = world.spawn(Tint([1.0, 0.0, 0.0, 1.0])).id();
    let right = world.spawn(Tint([0.0, 1.0, 0.0, 1.0])).id();
    let other = world.spawn_empty().id();
    let mut views = ExtractedViews::default();
    for (order, (camera, target, viewport)) in [
        (left, split, ViewportRect::new(0, 0, 8, 8).unwrap()),
        (right, split, ViewportRect::new(8, 0, 8, 8).unwrap()),
        (other, separate, viewport),
    ]
    .into_iter()
    .enumerate()
    {
        let mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport).unwrap();
        views.push(ExtractedView {
            load: ViewLoadOp::ClearViewport(Color::WHITE),
            ..ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                Default::default(),
                RenderTarget::Image(target.image()),
                viewport,
                mapping,
                order as i32,
                Some(Color::WHITE),
            )
        });
    }
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut renderer = vulkan_renderer();
    renderer.adopt_passes(world).unwrap();
    let gpu = renderer.context().clone();
    for frame in 0..10 {
        let right_color = if frame % 2 == 0 {
            [0.0, 1.0, 0.0, 1.0]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        world.get_mut::<Tint>(right).unwrap().0 = right_color;
        let mut batch = RenderFrameBuilder::new(source, frame, &views);
        batch.add_image(split);
        batch.add_image(separate);
        batch.add_dependency(nara_render_core::RenderTargetDependency {
            producer: split.image(),
            consumer: RenderTarget::Image(separate.image()),
        });
        let result = renderer
            .render_frame(world, &batch.build().unwrap(), &[])
            .unwrap();
        let expected_right = right_color.map(|channel| (channel * 255.0) as u8);
        for (packet, image) in &result.images {
            let pixels = read(
                gpu.device(),
                gpu.queue(),
                image.native_texture().unwrap(),
                extent,
            );
            for row in pixels.as_chunks::<16>().0.iter() {
                if *packet == split {
                    assert_eq!(row[..8], [[255, 0, 0, 255]; 8]);
                    assert_eq!(row[8..], [expected_right; 8]);
                } else {
                    assert_eq!(*row, [[255; 4]; 16]);
                }
            }
        }
        if frame >= 2 {
            assert_no_native_creates(result.report.work);
            assert_eq!(result.report.work.created_post_process_bind_group_calls, 0);
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn typed_material_binds_its_uniform_range_in_an_oversized_pool_buffer() {
    struct SeedUniformPool;

    impl RenderPass for SeedUniformPool {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let size = context.device.limits().max_uniform_buffer_binding_size as usize;
            let bytes = vec![0; size.next_multiple_of(4) + 4];
            // The camera composite and the material will each take a buffer from the pool.
            for _ in 0..2 {
                context.upload_buffer(
                    "test oversized uniform",
                    wgpu::BufferUsages::UNIFORM,
                    &bytes,
                )?;
            }
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let mut renderer = vulkan_renderer();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::WHITE, camera);
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8UnormSrgb);
    let seed = PassId("test.uniform_pool_seed");
    renderer
        .passes_mut()
        .register_overlay(seed, SeedUniformPool)
        .unwrap();
    let draw = |renderer: &mut Renderer, world: &World| {
        target
            .draw_with_world(
                renderer,
                world,
                &RenderInput::capture(world, packet.clone()),
            )
            .0
    };
    assert_eq!(draw(&mut renderer, &world), [[255; 4]; 64]);
    renderer.passes_mut().remove_overlay(seed).unwrap();
    renderer
        .passes_mut()
        .register_fullscreen_material::<Tint>()
        .unwrap();
    world.entity_mut(camera).insert(Tint([0.0, 0.0, 1.0, 1.0]));
    assert_eq!(draw(&mut renderer, &world), [[0, 0, 255, 255]; 64]);
    renderer.check_errors().unwrap();
}

#[test]
fn wrong_uniform_abi_is_rejected_at_registration() {
    #[derive(Component)]
    struct WrongUniform;

    impl FullscreenMaterial for WrongUniform {
        const STAGE: PostProcessStage = PostProcessStage::AfterView;
        const SHADER: FullscreenShader = Tint::SHADER;
        type Uniform = ();

        fn uniform(&self) -> Self::Uniform {}
    }

    let mut registry = RenderPassRegistry::default();
    assert!(matches!(
        registry.register_fullscreen_material::<WrongUniform>(),
        Err(WgpuRenderError::Validation(message)) if message.contains("binding 2")
    ));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn two_dimensional_camera_reports_an_unsupported_scene_texture() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_render_core::gpu::RenderShaderErrors;
    use nara_render_core::shader::PostProcessShaderAsset;

    let mut world = World::new();
    let shader = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
        .insert(
            shader,
            PostProcessShaderAsset::from_wgsl(
                r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @group(0) @binding(3) var depth: texture_depth_2d;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            let pixel = vec2i(p.xy);
            return textureLoad(source, pixel, 0) * textureLoad(depth, pixel, 0);
        }
    ",
            )
            .unwrap(),
        );
    let stage = PostProcessStage::AfterView;
    let camera = world.spawn(CustomPostProcess::new(shader, stage)).id();
    let mut renderer = vulkan_renderer();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let packet = window_camera_packet(extent, None, Color::WHITE, camera)
        .with_image_target(image)
        .unwrap();
    let view = packet.views()[0].id;
    let result = renderer.render_to_image(&world, &RenderInput::capture(&world, packet.clone()));
    assert!(
        matches!(result, Err(WgpuRenderError::InvalidTarget(message)) if message.contains("2D post-process"))
    );
    renderer.publish_telemetry(&mut world);
    assert!(
        world
            .resource::<RenderShaderErrors>()
            .custom_post_process_error(view, stage, shader)
            .is_some()
    );

    let invalid = world
        .resource::<Assets<PostProcessShaderAsset>>()
        .get(shader)
        .unwrap()
        .clone();
    let valid = PostProcessShaderAsset::from_wgsl(
        r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
        return textureLoad(source, vec2i(p.xy), 0) * vec4f(1.,0.,0.,1.);
    }
",
    )
    .unwrap();
    for (candidate, rejected) in [(valid, false), (invalid, true)] {
        world
            .resource_mut::<Assets<PostProcessShaderAsset>>()
            .insert(shader, candidate);
        let result = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        let gpu = renderer.context();
        assert_eq!(
            read(
                gpu.device(),
                gpu.queue(),
                result.0.native_texture().unwrap(),
                extent
            ),
            vec![[255, 0, 0, 255]; 64]
        );
        renderer.publish_telemetry(&mut world);
        assert_eq!(
            world
                .resource::<RenderShaderErrors>()
                .custom_post_process_error(view, stage, shader)
                .is_some(),
            rejected
        );
    }
    world.get_mut::<CustomPostProcess>(camera).unwrap().enabled = false;
    renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    renderer.publish_telemetry(&mut world);
    assert!(
        world
            .resource::<RenderShaderErrors>()
            .custom_post_process_errors
            .is_empty()
    );
}
