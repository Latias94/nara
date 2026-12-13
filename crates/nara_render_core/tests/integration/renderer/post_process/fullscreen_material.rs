use nara_ecs::Component;
use nara_render_core::{
    RenderFrameBuilder, RenderFrameSourceGeneration,
    gpu::{FullscreenMaterial, FullscreenMaterialAppExt, FullscreenShader, PostProcessStage},
};

use super::*;

#[derive(Component)]
struct Tint([f32; 4]);

impl FullscreenMaterial for Tint {
    const STAGE: PostProcessStage = PostProcessStage::AfterToneMapping;
    type Uniform = [f32; 4];

    fn shader(&self) -> FullscreenShader {
        FullscreenShader::Wgsl(
            r"
            @group(0) @binding(0) var source: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            struct Tint { color: vec4f };
            @group(0) @binding(2) var<uniform> tint: Tint;
            @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                return textureLoad(source, vec2i(pixel.xy), 0) * tint.color;
            }
        ",
        )
    }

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
            for row in pixels.chunks_exact(16) {
                if *packet == split {
                    assert_eq!(row[..8], [[255, 0, 0, 255]; 8]);
                    assert_eq!(row[8..], [expected_right; 8]);
                } else {
                    assert_eq!(row, [[255; 4]; 16]);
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
#[ignore = "requires a native Vulkan adapter"]
fn invalid_shader_errors_in_both_camera_orders_with_missing_scene_inputs() {
    #[derive(Component)]
    struct CameraMaterial(&'static str);

    impl FullscreenMaterial for CameraMaterial {
        const STAGE: PostProcessStage = PostProcessStage::AfterView;
        type Uniform = ();

        fn shader(&self) -> FullscreenShader {
            FullscreenShader::Wgsl(self.0)
        }
        fn uniform(&self) -> Self::Uniform {}
    }

    let mut world = World::new();
    let wants_depth = world
        .spawn(CameraMaterial(
            r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @group(0) @binding(3) var depth: texture_depth_2d;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            let pixel = vec2i(p.xy);
            return textureLoad(source, pixel, 0) * textureLoad(depth, pixel, 0);
        }
    ",
        ))
        .id();
    let invalid = world
        .spawn(CameraMaterial("invalid fullscreen shader"))
        .id();
    let mut renderer = vulkan_renderer();
    renderer
        .passes_mut()
        .register_fullscreen_material::<CameraMaterial>()
        .unwrap();
    let extent = Extent2d::new(16, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (index, cameras) in [[wants_depth, invalid], [invalid, wants_depth]]
        .into_iter()
        .enumerate()
    {
        let mut views = ExtractedViews::default();
        for (order, camera) in cameras.into_iter().enumerate() {
            views.push(ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                RenderTarget::Image(image.image()),
                ViewportRect::new(order as u32 * 8, 0, 8, 8).unwrap(),
                nara_render_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
                order as i32,
                Some(Color::WHITE),
            ));
        }
        let packet =
            nara_render_core::build_image_render_frame_packet(source, index as u64, &views, image)
                .unwrap()
                .unwrap();
        let result = renderer.render_to_image(&world, &RenderInput::capture(&world, packet));
        assert!(
            matches!(result, Err(WgpuRenderError::Validation(message)) if message.contains("invalid fullscreen shader"))
        );
    }
}
