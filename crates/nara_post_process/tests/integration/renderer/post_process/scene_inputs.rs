use nara_asset::{Assets, allocate_anonymous_handle};
use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_post_process::{CustomPostProcess, CustomPostProcessStack};
use nara_render_core::{
    RenderFrameSourceGeneration, ViewMapping3d, build_image_render_frame_packet,
    gpu::{
        PostProcessStage, ViewFrameContext3d, ViewTemporalContext, begin_color_pass,
        begin_raster_pass, depth_attachment,
        post_process::{DEPTH_LABEL, NORMAL_LABEL},
    },
    shader::{PostProcessShaderAsset, WeslSource},
};

use super::*;

const EFFECT: PassId = CustomPostProcess::pass_id(PostProcessStage::AfterView);

fn scene_shader() -> PostProcessShaderAsset {
    PostProcessShaderAsset::from_wesl(WeslSource::new(
        "reflected_scene.post.wesl",
        include_str!("../../shaders/reflected_scene.post.wesl"),
    ))
    .unwrap()
}

#[test]
fn post_process_wesl_import_supplies_the_canonical_view_layout() {
    let shader = scene_shader();
    assert!(shader.wgsl().contains("time_seconds: f32"));
    assert!(!shader.wgsl().contains("import nara::post"));
}

struct SceneAttachments;

impl RenderViewPass for SceneAttachments {
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        if graph.view_index() == 0 {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.scene_color"),
                nara_render_core::gpu::ViewStepId::new("scene_color"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
        }
        for (step, label, format) in [
            (
                nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL),
                DEPTH_LABEL,
                wgpu::TextureFormat::Depth32Float,
            ),
            (
                nara_render_core::gpu::ViewStepId::new(NORMAL_LABEL),
                NORMAL_LABEL,
                wgpu::TextureFormat::Rgba16Float,
            ),
        ] {
            if graph.has_shared_transient_consumer(label) {
                let descriptor = PooledTextureDescriptor::target(graph.extent(), format);
                let (texture, first) = graph.shared_transient(
                    label,
                    nara_render_core::gpu::GraphResourceKey::new("test", label),
                    descriptor,
                )?;
                let texture = if first {
                    texture
                } else {
                    graph.next_version(texture)
                };
                graph.add_pass(PassId(label), step, &[], &[texture]);
            }
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: nara_render_core::gpu::ViewStepId,
        pass: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let binding = if step == nara_render_core::gpu::ViewStepId::new("scene_color") {
            nara_render_core::gpu::GraphResourceKey::SCENE_COLOR
        } else {
            nara_render_core::gpu::GraphResourceKey::new(
                "test",
                if step == nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL) {
                    DEPTH_LABEL
                } else {
                    NORMAL_LABEL
                },
            )
        };
        let target = pass.write(binding)?.target;
        if step == nara_render_core::gpu::ViewStepId::new("scene_color") {
            begin_color_pass(
                context.encoder,
                target.view,
                "test.scene_color",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            return Ok(());
        }
        let offset = 0.125 * view.order as f32;
        if step == nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL) {
            context.publish_view_frame_context_3d(
                view.id,
                ViewFrameContext3d {
                    view_proj: Mat4::from_translation(Vec3::NEG_Z * 0.125),
                    inv_view_proj: Mat4::from_translation(Vec3::Z * 0.125),
                    projection: Mat4::IDENTITY,
                    jitter_pixels: Vec2::ZERO,
                    previous_jitter_pixels: Vec2::ZERO,
                    view_to_prev_clip: Mat4::IDENTITY,
                    camera_position: Vec3::X * offset,
                    viewport: view.viewport,
                    attachment_extent: target.extent,
                    scene_color_bounds: Vec4::ZERO,
                    sun_direction: Vec3::NEG_Y,
                    sun_radiance: nara_core::LinearRgb::WHITE,
                    ambient_color: nara_core::LinearRgb::BLACK,
                    sky_horizon: nara_core::LinearRgb::BLACK,
                    sky_zenith: nara_core::LinearRgb::BLACK,
                    fog_color: nara_core::LinearRgb::BLACK,
                    fog_params: Vec4::ZERO,
                    fog_mode: 0,
                    temporal: ViewTemporalContext {
                        prev_world_to_clip: Mat4::IDENTITY,
                        prev_relative_world_to_clip: Mat4::IDENTITY,
                        prev_origin: Vec3::ZERO,
                        prev_forward: Vec3::NEG_Z,
                        world_origin_offset: [0.0; 3],
                        time_seconds: 0.125 + f64::from(offset),
                        delta_seconds: 0.0,
                        frame_index: 0,
                        reset_geometry: true,
                        reset_lighting: true,
                        target: view.target,
                        target_sequence: 1,
                    },
                },
            );
            begin_raster_pass(
                context.encoder,
                DEPTH_LABEL,
                &[],
                Some(depth_attachment(
                    target.view,
                    Some(wgpu::LoadOp::Clear(0.125 + offset)),
                    wgpu::StoreOp::Store,
                )),
            );
        } else {
            begin_color_pass(
                context.encoder,
                target.view,
                NORMAL_LABEL,
                wgpu::LoadOp::Clear(wgpu::Color {
                    g: f64::from(0.25 + offset),
                    ..wgpu::Color::BLACK
                }),
            );
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn custom_post_process_binds_3d_depth_normals_and_distinct_view_uniforms() {
    let mut renderer = vulkan_renderer();
    let mut world = World::new();
    let shader = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
        .insert(shader, scene_shader());
    let extent = Extent2d::new(48, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    for index in 0..3 {
        let id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::new(index * 16, 0, 16, 16).unwrap();
        let mapping = if index < 2 {
            ViewMapping3d::new(Mat4::IDENTITY).unwrap().into()
        } else {
            ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into()
        };
        let mut camera = world.spawn(HdrSettings::linear());
        if index < 2 {
            camera.insert(CustomPostProcess::new(shader, PostProcessStage::AfterView));
        }
        views.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity: camera.id(),
            target: RenderTarget::Image(image.image()),
            order: index as i32,
            viewport,
            mapping,
            load: ViewLoadOp::ClearViewport(Color::BLACK),
        });
    }
    let packet = build_image_render_frame_packet(source, 1, &views, image)
        .unwrap()
        .unwrap();
    let passes = renderer.passes_mut();
    passes
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            SceneAttachments,
        )
        .unwrap();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    assert!(
        report
            .pass_ids(RenderFrameTarget::Image(image))
            .contains(&EFFECT)
    );
    let context = renderer.context();
    let pixels = read(
        context.device(),
        context.queue(),
        output.native_texture().unwrap(),
        extent,
    );
    for (index, pixel) in pixels.iter().enumerate() {
        let expected = match (index % extent.width as usize) / 16 {
            0 => [137, 137, 137, 255],
            1 => [188, 165, 165, 255],
            _ => [0, 0, 0, 255],
        };
        assert!(
            pixel
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
            "pixel {index}: {pixel:?}, expected {expected:?}"
        );
    }
    write_readback_proof("custom-post-process-3d-scene.png", extent, &[&pixels]);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn two_dimensional_stack_reads_view_uniforms_and_runs_in_vector_order() {
    use nara_app::VirtualTime;
    use nara_render_core::material::MaterialParameters;

    #[derive(MaterialParameters)]
    struct Adjustment {
        factors: Vec4,
    }

    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: std::time::Duration::from_millis(250),
        ..Default::default()
    });
    let shader = PostProcessShaderAsset::from_wesl(WeslSource::new(
        "stack.post.wesl",
        r"
        import nara::post::{PostProcessView, post_pixel};
        @group(0) @binding(0) var scene: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        struct Adjustment { factors: vec4f }
        @group(0) @binding(2) var<uniform> adjustment: Adjustment;
        @group(0) @binding(6) var<uniform> view: PostProcessView;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            let color = textureLoad(scene, post_pixel(p), 0);
            let context = vec3f(view.time_seconds, f32(view.viewport_rect.x) / 32.0,
                view.inv_view_proj[3].x * 0.125);
            return vec4f(color.rgb * adjustment.factors.x + context * adjustment.factors.y, color.a);
        }
        ",
    )).unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
        .insert(handle, shader);
    let stage = PostProcessStage::AfterToneMapping;
    let effect = |scale, offset| {
        CustomPostProcess::new(handle, stage)
            .with_parameters(&Adjustment {
                factors: Vec4::new(scale, offset, 0.0, 0.0),
            })
            .unwrap()
    };
    let mut disabled = effect(0.0, 0.0);
    disabled.enabled = false;
    let camera = world
        .spawn(CustomPostProcessStack(vec![
            effect(0.0, 1.0),
            effect(0.5, 0.0),
            disabled,
        ]))
        .id();
    let extent = Extent2d::new(16, 8).unwrap();
    let viewport = ViewportRect::new(8, 0, 8, 8).unwrap();
    let mut views = ExtractedViews::default();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        Default::default(),
        target,
        viewport,
        ViewMapping2d::orthographic(Mat3::from_translation(Vec2::new(2.0, 0.0)), 2.0, viewport)
            .unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let mut renderer = vulkan_renderer();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    assert_eq!(
        report
            .pass_ids(RenderFrameTarget::Image(image))
            .iter()
            .filter(|&&id| id == CustomPostProcess::pass_id(stage))
            .count(),
        2
    );
    let gpu = renderer.context();
    let pixels = read(
        gpu.device(),
        gpu.queue(),
        output.native_texture().unwrap(),
        extent,
    );
    for row in pixels.as_chunks::<16>().0.iter() {
        for pixel in &row[8..] {
            assert!(
                pixel[..3].iter().all(|&channel| channel.abs_diff(99) <= 1),
                "{pixel:?}"
            );
            assert_eq!(pixel[3], 255);
        }
    }
    write_readback_proof("custom-post-process-2d-stack.png", extent, &[&pixels]);
}

const SCENE_AND_USER_TEXTURES_WESL: &str = r"
    import nara::post::{PostProcessView, post_pixel, post_viewport_uv};
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @group(0) @binding(3) var depth_image: texture_depth_2d;
    @group(0) @binding(4) var normal_image: texture_2d<f32>;
    @group(0) @binding(6) var<uniform> view: PostProcessView;
    @group(0) @binding(7) var user_tex_0: texture_2d<f32>;
    @group(0) @binding(8) var user_tex_1: texture_2d<f32>;
    @fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
        let pixel = post_pixel(position);
        let uv = post_viewport_uv(view, position);
        let depth = textureLoad(depth_image, pixel, 0);
        let normal = textureLoad(normal_image, pixel, 0);
        let u0 = textureSample(user_tex_0, linear_sampler, uv);
        let u1 = textureSample(user_tex_1, linear_sampler, uv);
        _ = textureLoad(source, pixel, 0);
        // depth = 0.125, normal.g = 0.25, view.time_seconds = 0.125
        // u0 = (0.5, 1.0, 1.0, 1.0), u1 = white fallback (1.0, 1.0, 1.0, 1.0)
        return vec4f(
            depth * 4.0 * u0.r,
            normal.g * 2.0 * u0.g,
            view.time_seconds * 4.0 * u1.b,
            1.0,
        );
    }
";

#[test]
fn scene_and_user_textures_wesl_compiles_with_naga() {
    let shader = PostProcessShaderAsset::from_wesl(WeslSource::new(
        "scene_and_user_textures.post.wesl",
        SCENE_AND_USER_TEXTURES_WESL,
    ))
    .unwrap();
    assert_eq!(shader.scene_inputs().user_textures, [true, true]);
    assert!(shader.scene_inputs().view_uniform);
}

mod gpu_native {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_post_process::PostBlendMode;

    use super::*;

    fn solid_image(rgba: [u8; 4]) -> ImageAsset {
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            rgba.into_iter().cycle().take(16).collect(),
        )
        .unwrap()
    }

    fn linear_to_srgb_u8(linear: f32) -> u8 {
        let c = linear.clamp(0.0, 1.0);
        let encoded = if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round() as u8
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_3d_combines_scene_inputs_with_user_textures_and_blend_mode() {
        let mut renderer = vulkan_renderer();
        let mut world = World::new();

        let shader = PostProcessShaderAsset::from_wesl(WeslSource::new(
            "scene_and_user_textures.post.wesl",
            SCENE_AND_USER_TEXTURES_WESL,
        ))
        .unwrap();
        let shader_handle = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, shader);

        let img0 = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(img0, solid_image([128, 255, 255, 255]));

        let extent = Extent2d::new(16, 16).unwrap();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let camera = world
            .spawn((
                HdrSettings::linear(),
                // Blend Add @ 0.5 onto SceneAttachments' black clear (0, 0, 0, 1):
                // effect = (0.25, 0.5, 0.5, 1.0) -> Add @ 0.5 -> (0.125, 0.25, 0.25, 1.0)
                // Window UNORM target applies sRGB presentation transfer: [99, 137, 137, 255].
                CustomPostProcess::new(shader_handle, PostProcessStage::AfterView)
                    .with_texture(0, img0)
                    .with_blend_mode(PostBlendMode::Add)
                    .with_opacity(0.5),
            ))
            .id();

        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let window = Window::new(
            "3d user tex",
            WindowResolution::new(extent.width, extent.height),
        );
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Window(window.id),
            order: 0,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: ViewLoadOp::ClearViewport(Color::BLACK),
        });
        let generation = runtime.generation();
        runtime.finish().unwrap();

        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                SceneAttachments,
            )
            .unwrap();

        for frame in 0..6u64 {
            let packet = build_render_frame_packet_with_world_canvas(
                generation,
                frame + 1,
                Some(window.id),
                [&window],
                &views,
                None,
            )
            .unwrap()
            .unwrap();
            let (pixels, mut report) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            renderer
                .present_window(&mut world, &mut report, packet.target())
                .unwrap();
            renderer.poll_gpu().unwrap();
            assert!(report.pass_ids(packet.target()).contains(&EFFECT));
            let expected = [
                linear_to_srgb_u8(0.125),
                linear_to_srgb_u8(0.25),
                linear_to_srgb_u8(0.25),
                255,
            ];
            assert!(
                pixels[0]
                    .iter()
                    .zip(expected)
                    .all(|(a, e)| a.abs_diff(e) <= 2),
                "frame {frame}: actual={:?}, expected={expected:?}",
                pixels[0]
            );
            if frame >= 2 {
                assert_no_native_creates(report.work);
                assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            }
        }
        renderer.check_errors().unwrap();
    }
}
