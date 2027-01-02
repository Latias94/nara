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

const USER_TEXTURES_BOTH_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @group(0) @binding(7) var user_tex_0: texture_2d<f32>;
    @group(0) @binding(8) var user_tex_1: texture_2d<f32>;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        let uv = pixel.xy / vec2f(textureDimensions(source));
        let base = textureLoad(source, vec2i(pixel.xy), 0);
        let t0 = textureSample(user_tex_0, linear_sampler, uv);
        let t1 = textureSample(user_tex_1, linear_sampler, uv);
        return vec4f(base.rgb * t0.rgb * t1.rgb, base.a);
    }
";

const USER_TEXTURE_SPARSE_SLOT_1_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @group(0) @binding(8) var user_tex_1: texture_2d<f32>;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        let uv = pixel.xy / vec2f(textureDimensions(source));
        let base = textureLoad(source, vec2i(pixel.xy), 0);
        let t1 = textureSample(user_tex_1, linear_sampler, uv);
        return vec4f(base.rgb * t1.rgb, base.a);
    }
";

const BLEND_CONSTANT_EFFECT_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        _ = textureLoad(source, vec2i(pixel.xy), 0);
        return vec4f(0.6, 0.2, 0.64, 0.8);
    }
";

const BLEND_EMIT_COLOR_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    struct Emit { color: vec4f };
    @group(0) @binding(2) var<uniform> emit: Emit;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        _ = textureLoad(source, vec2i(pixel.xy), 0);
        return emit.color;
    }
";

const BLEND_FORCE_OPAQUE_ALPHA_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        let c = textureLoad(source, vec2i(pixel.xy), 0);
        return vec4f(c.rgb, 1.0);
    }
";

const BLEND_SCALE_QUARTER_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        let c = textureLoad(source, vec2i(pixel.xy), 0);
        return vec4f(c.rgb * 0.25, c.a);
    }
";

const BLEND_NON_FINITE_EFFECT_WGSL: &str = r"
    @group(0) @binding(0) var source: texture_2d<f32>;
    @group(0) @binding(1) var linear_sampler: sampler;
    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
        _ = textureLoad(source, vec2i(pixel.xy), 0);
        let zero_u = u32(pixel.x < 0.0);
        let nan_val = bitcast<f32>(0x7fc00000u | zero_u);
        let inf_val = bitcast<f32>(0x7f800000u | zero_u);
        let neg_val = -2.0 + f32(zero_u);
        return vec4f(nan_val, inf_val, neg_val, 1.0);
    }
";

#[test]
fn gpu_native_custom_post_test_shaders_parse_with_naga() {
    use nara_render_core::shader::PostProcessShaderAsset;

    for source in [
        USER_TEXTURES_BOTH_WGSL,
        USER_TEXTURE_SPARSE_SLOT_1_WGSL,
        BLEND_CONSTANT_EFFECT_WGSL,
        BLEND_EMIT_COLOR_WGSL,
        BLEND_FORCE_OPAQUE_ALPHA_WGSL,
        BLEND_SCALE_QUARTER_WGSL,
        BLEND_NON_FINITE_EFFECT_WGSL,
    ] {
        PostProcessShaderAsset::from_wgsl(source).unwrap();
    }
}

mod gpu_native {
    use std::time::{Duration, Instant};

    use nara_asset::{
        AssetSlot, Assets, Handle, allocate_anonymous_handle,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_core::Vec4;
    use nara_post_process::{CustomPostProcessStack, PostBlendMode};
    use nara_render_core::{material::MaterialParameters, shader::PostProcessShaderAsset};

    use super::*;

    #[derive(MaterialParameters)]
    struct EmitColor {
        color: Vec4,
    }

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

    // Mirrors `fs_output` (premultiplied RGB clamp to [0, alpha] on 8-bit UNORM/sRGB targets)
    // followed by `fs_present` (`linear_to_srgb` on RGB with linear alpha).
    fn encode_window_srgb(rgba: [f32; 4]) -> [u8; 4] {
        let a = rgba[3].clamp(0.0, 1.0);
        [
            linear_to_srgb_u8(rgba[0].clamp(0.0, a)),
            linear_to_srgb_u8(rgba[1].clamp(0.0, a)),
            linear_to_srgb_u8(rgba[2].clamp(0.0, a)),
            (a * 255.0).round() as u8,
        ]
    }

    fn sanitize_color(v: [f32; 4]) -> [f32; 4] {
        const HALF_FLOAT_MAX: f32 = 65504.0;
        let finite = v.map(|c| if c.is_finite() { c } else { 0.0 });
        [
            finite[0].clamp(0.0, HALF_FLOAT_MAX),
            finite[1].clamp(0.0, HALF_FLOAT_MAX),
            finite[2].clamp(0.0, HALF_FLOAT_MAX),
            finite[3].clamp(0.0, 1.0),
        ]
    }

    fn expected_blend_linear(
        mode: PostBlendMode,
        dst: [f32; 4],
        src: [f32; 4],
        opacity: f32,
    ) -> [f32; 4] {
        const HALF_FLOAT_MAX: f32 = 65504.0;
        const ALPHA_EPS: f32 = 1e-5;
        let dst = sanitize_color(dst);
        let src = sanitize_color(src);
        let t = if opacity.is_finite() {
            opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        match mode {
            PostBlendMode::Replace => [
                (dst[0] + (src[0] - dst[0]) * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[1] + (src[1] - dst[1]) * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[2] + (src[2] - dst[2]) * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[3] + (src[3] - dst[3]) * t).clamp(0.0, 1.0),
            ],
            PostBlendMode::Alpha => {
                let s_a = (src[3] * t).clamp(0.0, 1.0);
                let inv = 1.0 - s_a;
                [
                    (src[0] * t + dst[0] * inv).clamp(0.0, HALF_FLOAT_MAX),
                    (src[1] * t + dst[1] * inv).clamp(0.0, HALF_FLOAT_MAX),
                    (src[2] * t + dst[2] * inv).clamp(0.0, HALF_FLOAT_MAX),
                    (s_a + dst[3] * inv).clamp(0.0, 1.0),
                ]
            }
            PostBlendMode::Add => [
                (dst[0] + src[0] * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[1] + src[1] * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[2] + src[2] * t).clamp(0.0, HALF_FLOAT_MAX),
                (dst[3] + src[3] * t * (1.0 - dst[3])).clamp(0.0, 1.0),
            ],
            PostBlendMode::Screen
            | PostBlendMode::Multiply
            | PostBlendMode::Overlay
            | PostBlendMode::SoftLight => {
                if src[3] <= ALPHA_EPS {
                    dst
                } else if dst[3] <= ALPHA_EPS {
                    [0.0; 4]
                } else {
                    let d = [
                        (dst[0] / dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                        (dst[1] / dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                        (dst[2] / dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                    ];
                    let s = [
                        (src[0] / src[3]).clamp(0.0, HALF_FLOAT_MAX),
                        (src[1] / src[3]).clamp(0.0, HALF_FLOAT_MAX),
                        (src[2] / src[3]).clamp(0.0, HALF_FLOAT_MAX),
                    ];
                    let blended: [f32; 3] = std::array::from_fn(|i| {
                        let b = match mode {
                            PostBlendMode::Screen => d[i] + s[i] * (1.0 - d[i]).clamp(0.0, 1.0),
                            PostBlendMode::Multiply => d[i] * s[i],
                            PostBlendMode::Overlay => {
                                let dc = d[i].clamp(0.0, 1.0);
                                let sc = s[i].clamp(0.0, 1.0);
                                let excess = (d[i] - 1.0).max(0.0);
                                let b = if dc <= 0.5 {
                                    2.0 * dc * sc
                                } else {
                                    1.0 - 2.0 * (1.0 - dc) * (1.0 - sc)
                                };
                                b + excess
                            }
                            PostBlendMode::SoftLight => {
                                let dc = d[i].clamp(0.0, 1.0);
                                let sc = s[i].clamp(0.0, 1.0);
                                let excess = (d[i] - 1.0).max(0.0);
                                let b = if sc <= 0.5 {
                                    dc - (1.0 - 2.0 * sc) * dc * (1.0 - dc)
                                } else {
                                    let g = if dc <= 0.25 {
                                        ((16.0 * dc - 12.0) * dc + 4.0) * dc
                                    } else {
                                        dc.sqrt()
                                    };
                                    dc + (2.0 * sc - 1.0) * (g - dc)
                                };
                                b + excess
                            }
                            _ => unreachable!(),
                        };
                        b.clamp(0.0, HALF_FLOAT_MAX)
                    });
                    let w = t * src[3];
                    [
                        ((d[0] + (blended[0] - d[0]) * w) * dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                        ((d[1] + (blended[1] - d[1]) * w) * dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                        ((d[2] + (blended[2] - d[2]) * w) * dst[3]).clamp(0.0, HALF_FLOAT_MAX),
                        dst[3],
                    ]
                }
            }
        }
    }

    fn expected_blend(mode: PostBlendMode, dst: [f32; 4], src: [f32; 4], opacity: f32) -> [u8; 4] {
        encode_window_srgb(expected_blend_linear(mode, dst, src, opacity))
    }

    fn assert_pixel_close(actual: [u8; 4], expected: [u8; 4], label: &str) {
        assert!(
            actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 2),
            "{label}: actual={actual:?}, expected={expected:?}"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_binds_user_textures_on_2d_with_white_fallback_and_hotswap() {
        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        let shader_handle = allocate_anonymous_handle().unwrap();
        let shader = PostProcessShaderAsset::from_wgsl(USER_TEXTURES_BOTH_WGSL).unwrap();
        world
            .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, shader);

        let img0 = allocate_anonymous_handle().unwrap();
        let img1 = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(img0, solid_image([255, 128, 255, 255]));

        let stage = PostProcessStage::AfterToneMapping;
        // Slot 0 is bound; slot 1 is unset and must fall back to 1x1 linear white.
        let camera = world
            .spawn((
                HdrSettings::linear(),
                CustomPostProcess::new(shader_handle, stage).with_texture(0, img0),
            ))
            .id();
        let packet = window_camera_packet(extent, None, Color::WHITE, camera);
        let draw = |renderer: &mut Renderer, world: &World| {
            target.draw_with_world(
                renderer,
                world,
                &RenderInput::capture(world, packet.clone()),
            )
        };

        let (pixels, _) = draw(&mut renderer, &world);
        assert_pixel_close(
            pixels[0],
            encode_window_srgb([1.0, 128.0 / 255.0, 1.0, 1.0]),
            "slot1 white fallback",
        );

        // Bind slot 1 (initially missing -> still white fallback), then insert asset.
        world
            .get_mut::<CustomPostProcess>(camera)
            .unwrap()
            .set_texture(1, img1);
        let (pixels, _) = draw(&mut renderer, &world);
        assert_pixel_close(
            pixels[0],
            encode_window_srgb([1.0, 128.0 / 255.0, 1.0, 1.0]),
            "slot1 missing fallback",
        );

        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(img1, solid_image([128, 255, 64, 255]));
        let (pixels, _) = draw(&mut renderer, &world);
        assert_pixel_close(
            pixels[0],
            encode_window_srgb([128.0 / 255.0, 128.0 / 255.0, 64.0 / 255.0, 1.0]),
            "both slots bound",
        );

        // Hot-swap slot 0's image asset and verify immediate rebind + zero steady-state allocations.
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(img0, solid_image([255, 64, 255, 255]));
        for frame in 0..6 {
            let (pixels, report) = draw(&mut renderer, &world);
            assert_pixel_close(
                pixels[0],
                encode_window_srgb([128.0 / 255.0, 64.0 / 255.0, 64.0 / 255.0, 1.0]),
                "hotswapped slot0",
            );
            if frame >= 2 {
                assert_no_native_creates(report.work);
                assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            }
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_binds_sparse_user_texture_slot_1_without_slot_0() {
        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        let shader_handle = allocate_anonymous_handle().unwrap();
        let shader = PostProcessShaderAsset::from_wgsl(USER_TEXTURE_SPARSE_SLOT_1_WGSL).unwrap();
        world
            .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, shader);

        let ignored_slot0 = allocate_anonymous_handle().unwrap();
        let img1 = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(ignored_slot0, solid_image([255, 0, 0, 255]));

        let stage = PostProcessStage::AfterToneMapping;
        // Slot 0 is populated (must be ignored since shader omits @binding(7)); slot 1 is unset -> white fallback.
        let camera = world
            .spawn((
                HdrSettings::linear(),
                CustomPostProcess::new(shader_handle, stage).with_texture(0, ignored_slot0),
            ))
            .id();
        let packet = window_camera_packet(extent, None, Color::WHITE, camera);
        let draw = |renderer: &mut Renderer, world: &World| {
            target.draw_with_world(
                renderer,
                world,
                &RenderInput::capture(world, packet.clone()),
            )
        };

        let (pixels, _) = draw(&mut renderer, &world);
        assert_pixel_close(pixels[0], [255, 255, 255, 255], "sparse slot1 fallback");

        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(img1, solid_image([64, 128, 255, 255]));
        world
            .get_mut::<CustomPostProcess>(camera)
            .unwrap()
            .set_texture(1, img1);
        for frame in 0..6 {
            let (pixels, report) = draw(&mut renderer, &world);
            assert_pixel_close(
                pixels[0],
                encode_window_srgb([64.0 / 255.0, 128.0 / 255.0, 1.0, 1.0]),
                "sparse slot1 bound",
            );
            if frame >= 2 {
                assert_no_native_creates(report.work);
                assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            }
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_all_blend_modes_opacity_and_zero_alpha_preservation() {
        let extent = Extent2d::new(16, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        // Exercises every branch of Overlay and W3C SoftLight:
        // dst = (0.2, 0.8, 0.4, 1.0), src = premultiplied (0.75, 0.25, 0.8) with alpha 0.8
        // -> src_premul = (0.6, 0.2, 0.64, 0.8)
        let dst = [0.2f32, 0.8, 0.4, 1.0];
        let src = [0.6f32, 0.2, 0.64, 0.8];

        let shader_handle = allocate_anonymous_handle().unwrap();
        let shader = PostProcessShaderAsset::from_wgsl(BLEND_CONSTANT_EFFECT_WGSL).unwrap();
        world
            .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, shader);

        let stage = PostProcessStage::AfterToneMapping;
        let opaque_cam = world
            .spawn((
                HdrSettings::linear(),
                CustomPostProcess::new(shader_handle, stage),
            ))
            .id();
        let transparent_cam = world
            .spawn((
                HdrSettings::linear(),
                CustomPostProcess::new(shader_handle, stage),
            ))
            .id();

        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let window = Window::new(
            "blend test",
            WindowResolution::new(extent.width, extent.height),
        );
        let left_vp = ViewportRect::new(0, 0, 8, 8).unwrap();
        let right_vp = ViewportRect::new(8, 0, 8, 8).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: opaque_cam,
            target: RenderTarget::Window(window.id),
            order: 0,
            viewport: left_vp,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, left_vp)
                .unwrap()
                .into(),
            load: ViewLoadOp::ClearViewport(Color::rgba(dst[0], dst[1], dst[2], dst[3])),
        });
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: transparent_cam,
            target: RenderTarget::Window(window.id),
            order: 1,
            viewport: right_vp,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, right_vp)
                .unwrap()
                .into(),
            load: ViewLoadOp::ClearViewport(Color::rgba(0.0, 0.0, 0.0, 0.0)),
        });
        let packet = build_render_frame_packet_with_world_canvas(
            runtime.generation(),
            1,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        runtime.finish().unwrap();

        let all_modes = [
            PostBlendMode::Replace,
            PostBlendMode::Alpha,
            PostBlendMode::Add,
            PostBlendMode::Screen,
            PostBlendMode::Multiply,
            PostBlendMode::Overlay,
            PostBlendMode::SoftLight,
        ];

        for mode in all_modes {
            for opacity in [0.0f32, 0.5, 1.0] {
                for cam in [opaque_cam, transparent_cam] {
                    let mut effect = world.get_mut::<CustomPostProcess>(cam).unwrap();
                    effect.blend_mode = mode;
                    effect.opacity = opacity;
                }
                let (pixels, report) = target.draw_with_world(
                    &mut renderer,
                    &world,
                    &RenderInput::capture(&world, packet.clone()),
                );
                let left_pixel = pixels[0];
                let right_pixel = pixels[8];
                if opacity == 0.0 {
                    assert!(
                        !report
                            .pass_ids(packet.target())
                            .contains(&CustomPostProcess::pass_id(stage)),
                        "opacity=0 must skip pass for {mode:?}"
                    );
                    assert_pixel_close(
                        left_pixel,
                        expected_blend(PostBlendMode::Replace, dst, dst, 1.0),
                        "opacity=0 opaque",
                    );
                    assert_eq!(right_pixel, [0, 0, 0, 0], "opacity=0 transparent");
                } else {
                    assert_pixel_close(
                        left_pixel,
                        expected_blend(mode, dst, src, opacity),
                        &format!("{mode:?} opacity={opacity} opaque"),
                    );
                    assert_pixel_close(
                        right_pixel,
                        expected_blend(mode, [0.0; 4], src, opacity),
                        &format!("{mode:?} opacity={opacity} alpha0"),
                    );
                    if matches!(
                        mode,
                        PostBlendMode::Screen
                            | PostBlendMode::Multiply
                            | PostBlendMode::Overlay
                            | PostBlendMode::SoftLight
                    ) {
                        assert_eq!(
                            right_pixel,
                            [0, 0, 0, 0],
                            "{mode:?} must preserve alpha==0 as zero"
                        );
                    }
                }
            }
        }

        // Steady-state multi-view blended path with distinct per-view modes and animated
        // per-frame opacity must allocate zero buffers, textures, or post-process bind groups.
        for frame in 0..8 {
            let left_opacity = 0.25 + 0.1 * (frame as f32 % 4.0);
            let right_opacity = 0.8 - 0.1 * (frame as f32 % 4.0);
            {
                let mut left_fx = world.get_mut::<CustomPostProcess>(opaque_cam).unwrap();
                left_fx.blend_mode = PostBlendMode::SoftLight;
                left_fx.opacity = left_opacity;
            }
            {
                let mut right_fx = world.get_mut::<CustomPostProcess>(transparent_cam).unwrap();
                right_fx.blend_mode = PostBlendMode::Add;
                right_fx.opacity = right_opacity;
            }
            let (pixels, report) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            assert_pixel_close(
                pixels[0],
                expected_blend(PostBlendMode::SoftLight, dst, src, left_opacity),
                &format!("steady multi-view frame {frame} left"),
            );
            assert_pixel_close(
                pixels[8],
                expected_blend(PostBlendMode::Add, [0.0; 4], src, right_opacity),
                &format!("steady multi-view frame {frame} right"),
            );
            if frame >= 2 {
                assert_no_native_creates(report.work);
                assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            }
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_blend_preserves_pure_additive_dst_partial_alpha_and_sanitizes_non_finite()
     {
        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        let emit_shader = allocate_anonymous_handle().unwrap();
        let force_opaque_shader = allocate_anonymous_handle().unwrap();
        let non_finite_shader = allocate_anonymous_handle().unwrap();
        {
            let mut shaders = world.get_resource_or_init::<Assets<PostProcessShaderAsset>>();
            shaders.insert(
                emit_shader,
                PostProcessShaderAsset::from_wgsl(BLEND_EMIT_COLOR_WGSL).unwrap(),
            );
            shaders.insert(
                force_opaque_shader,
                PostProcessShaderAsset::from_wgsl(BLEND_FORCE_OPAQUE_ALPHA_WGSL).unwrap(),
            );
            shaders.insert(
                non_finite_shader,
                PostProcessShaderAsset::from_wgsl(BLEND_NON_FINITE_EFFECT_WGSL).unwrap(),
            );
        }

        let stage = PostProcessStage::AfterToneMapping;
        let emit = |color: [f32; 4]| {
            CustomPostProcess::new(emit_shader, stage)
                .with_parameters(&EmitColor {
                    color: Vec4::from_array(color),
                })
                .unwrap()
        };

        // 1) Pure-additive dst (rgb > 0, a == 0) must stay intact when src.a == 0.0.
        let pure_additive_dst = [0.5f32, 0.25, 0.75, 0.0];
        let camera = world
            .spawn((HdrSettings::linear(), CustomPostProcessStack::default()))
            .id();
        let packet = window_camera_packet(extent, None, Color::BLACK, camera);
        for mode in [
            PostBlendMode::Alpha,
            PostBlendMode::Add,
            PostBlendMode::Screen,
            PostBlendMode::Multiply,
            PostBlendMode::Overlay,
            PostBlendMode::SoftLight,
        ] {
            world.get_mut::<CustomPostProcessStack>(camera).unwrap().0 = vec![
                emit(pure_additive_dst),
                emit([0.0, 0.0, 0.0, 0.0])
                    .with_blend_mode(mode)
                    .with_opacity(1.0),
                CustomPostProcess::new(force_opaque_shader, stage),
            ];
            let (pixels, _) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            assert_pixel_close(
                pixels[0],
                encode_window_srgb([0.5, 0.25, 0.75, 1.0]),
                &format!("pure additive dst preserved for {mode:?} when src.a == 0"),
            );
        }

        // 2) Partial dst.a compositing across all blend modes.
        // ClearViewport premultiplies Color::rgba(0.4, 0.8, 0.2, 0.5) -> [0.2, 0.4, 0.1, 0.5].
        let partial_dst = [0.2f32, 0.4, 0.1, 0.5];
        let partial_src = [0.3f32, 0.1, 0.32, 0.4];
        let partial_packet =
            window_camera_packet(extent, None, Color::rgba(0.4, 0.8, 0.2, 0.5), camera);
        for mode in [
            PostBlendMode::Replace,
            PostBlendMode::Alpha,
            PostBlendMode::Add,
            PostBlendMode::Screen,
            PostBlendMode::Multiply,
            PostBlendMode::Overlay,
            PostBlendMode::SoftLight,
        ] {
            for opacity in [0.5f32, 1.0] {
                world.get_mut::<CustomPostProcessStack>(camera).unwrap().0 = vec![
                    emit(partial_src)
                        .with_blend_mode(mode)
                        .with_opacity(opacity),
                ];
                let (pixels, _) = target.draw_with_world(
                    &mut renderer,
                    &world,
                    &RenderInput::capture(&world, partial_packet.clone()),
                );
                assert_pixel_close(
                    pixels[0],
                    expected_blend(mode, partial_dst, partial_src, opacity),
                    &format!("partial dst.a {mode:?} opacity={opacity}"),
                );
            }
        }

        // 3) NaN / +Inf / negative effect outputs sanitize to 0.0 without poisoning dst.
        let base_dst = [0.25f32, 0.5, 0.75, 1.0];
        let sanitized_src = [0.0f32, 0.0, 0.0, 1.0];
        for mode in [
            PostBlendMode::Replace,
            PostBlendMode::Alpha,
            PostBlendMode::Add,
            PostBlendMode::Screen,
            PostBlendMode::Multiply,
            PostBlendMode::Overlay,
            PostBlendMode::SoftLight,
        ] {
            world.get_mut::<CustomPostProcessStack>(camera).unwrap().0 = vec![
                emit(base_dst),
                CustomPostProcess::new(non_finite_shader, stage)
                    .with_blend_mode(mode)
                    .with_opacity(0.5),
            ];
            let (pixels, _) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            assert_pixel_close(
                pixels[0],
                expected_blend(mode, base_dst, sanitized_src, 0.5),
                &format!("sanitized NaN/Inf/negative {mode:?}"),
            );
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_blend_preserves_hdr_inputs_above_one() {
        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        let emit_shader = allocate_anonymous_handle().unwrap();
        let scale_quarter_shader = allocate_anonymous_handle().unwrap();
        {
            let mut shaders = world.get_resource_or_init::<Assets<PostProcessShaderAsset>>();
            shaders.insert(
                emit_shader,
                PostProcessShaderAsset::from_wgsl(BLEND_EMIT_COLOR_WGSL).unwrap(),
            );
            shaders.insert(
                scale_quarter_shader,
                PostProcessShaderAsset::from_wgsl(BLEND_SCALE_QUARTER_WGSL).unwrap(),
            );
        }

        let stage = PostProcessStage::AfterToneMapping;
        let emit = |color: [f32; 4]| {
            CustomPostProcess::new(emit_shader, stage)
                .with_parameters(&EmitColor {
                    color: Vec4::from_array(color),
                })
                .unwrap()
        };

        let hdr_dst = [2.0f32, 0.5, 1.5, 1.0];
        let hdr_src = [1.5f32, 2.0, 0.5, 1.0];
        let camera = world
            .spawn((HdrSettings::linear(), CustomPostProcessStack::default()))
            .id();
        let packet = window_camera_packet(extent, None, Color::BLACK, camera);

        for (mode, opacity) in [
            (PostBlendMode::Screen, 1.0),
            (PostBlendMode::Add, 1.0),
            (PostBlendMode::Alpha, 0.5),
            (PostBlendMode::Alpha, 1.0),
            (PostBlendMode::Multiply, 1.0),
            (PostBlendMode::Overlay, 1.0),
            (PostBlendMode::SoftLight, 1.0),
        ] {
            world.get_mut::<CustomPostProcessStack>(camera).unwrap().0 = vec![
                emit(hdr_dst),
                emit(hdr_src).with_blend_mode(mode).with_opacity(opacity),
                CustomPostProcess::new(scale_quarter_shader, stage),
            ];
            let (pixels, _) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            let linear = expected_blend_linear(mode, hdr_dst, hdr_src, opacity);
            let scaled = [
                linear[0] * 0.25,
                linear[1] * 0.25,
                linear[2] * 0.25,
                linear[3],
            ];
            assert_pixel_close(
                pixels[0],
                encode_window_srgb(scaled),
                &format!("HDR > 1.0 {mode:?} opacity={opacity}"),
            );
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn fullscreen_material_trait_supports_user_textures_blend_mode_and_opacity() {
        #[derive(Component)]
        struct TexturedOverlay {
            tex: Handle<ImageAsset>,
            opacity: f32,
            mode: PostBlendMode,
        }

        impl FullscreenMaterial for TexturedOverlay {
            const STAGE: PostProcessStage = PostProcessStage::AfterToneMapping;
            const SHADER: FullscreenShader = FullscreenShader::Wgsl(
                r"
                    @group(0) @binding(0) var source: texture_2d<f32>;
                    @group(0) @binding(1) var linear_sampler: sampler;
                    @group(0) @binding(7) var overlay_tex: texture_2d<f32>;
                    @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                        let uv = pixel.xy / vec2f(textureDimensions(source));
                        return textureSample(overlay_tex, linear_sampler, uv);
                    }
                ",
            );
            type Uniform = ();

            fn uniform(&self) {}

            fn texture(&self, slot: usize) -> Option<AssetSlot<ImageAsset>> {
                (slot == 0).then(|| AssetSlot::from(self.tex))
            }

            fn opacity(&self) -> f32 {
                self.opacity
            }

            fn blend_mode(&self) -> PostBlendMode {
                self.mode
            }
        }

        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        renderer
            .passes_mut()
            .register_fullscreen_material::<TexturedOverlay>()
            .unwrap();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);

        let mut world = World::new();
        let tex = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(tex, solid_image([102, 204, 51, 255]));
        let camera = world
            .spawn((
                HdrSettings::linear(),
                TexturedOverlay {
                    tex,
                    opacity: 0.5,
                    mode: PostBlendMode::Add,
                },
            ))
            .id();
        let packet = window_camera_packet(extent, None, Color::rgba(0.2, 0.2, 0.2, 1.0), camera);

        for frame in 0..6 {
            let (pixels, report) = target.draw_with_world(
                &mut renderer,
                &world,
                &RenderInput::capture(&world, packet.clone()),
            );
            // dst = (0.2, 0.2, 0.2, 1.0), src = (0.4, 0.8, 0.2, 1.0), Add @ 0.5 -> (0.4, 0.6, 0.3, 1.0)
            // Window UNORM target applies sRGB presentation transfer: [169, 203, 149, 255].
            assert_pixel_close(
                pixels[0],
                encode_window_srgb([0.4, 0.6, 0.3, 1.0]),
                "typed Add 0.5",
            );
            if frame >= 2 {
                assert_no_native_creates(report.work);
                assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            }
        }

        let target_id = packet.target();
        world.get_mut::<TexturedOverlay>(camera).unwrap().opacity = 0.0;
        let (pixels, report) =
            target.draw_with_world(&mut renderer, &world, &RenderInput::capture(&world, packet));
        assert!(
            !report
                .pass_ids(target_id)
                .contains(&PassId(std::any::type_name::<TexturedOverlay>()))
        );
        assert_pixel_close(
            pixels[0],
            encode_window_srgb([0.2, 0.2, 0.2, 1.0]),
            "typed opacity=0 skip",
        );
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn custom_post_process_hot_reload_adding_and_removing_user_texture_binding() {
        let extent = Extent2d::new(8, 8).unwrap();
        let mut renderer = vulkan_renderer();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let mut world = World::new();

        let no_user_tex = PostProcessShaderAsset::from_wgsl(
            r"
                @group(0) @binding(0) var source: texture_2d<f32>;
                @group(0) @binding(1) var linear_sampler: sampler;
                @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                    return textureLoad(source, vec2i(pixel.xy), 0) * vec4f(1.0, 0.0, 0.0, 1.0);
                }
            ",
        )
        .unwrap();
        let with_user_tex = PostProcessShaderAsset::from_wgsl(
            r"
                @group(0) @binding(0) var source: texture_2d<f32>;
                @group(0) @binding(1) var linear_sampler: sampler;
                @group(0) @binding(7) var user_tex_0: texture_2d<f32>;
                @fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                    let uv = pixel.xy / vec2f(textureDimensions(source));
                    return textureSample(user_tex_0, linear_sampler, uv);
                }
            ",
        )
        .unwrap();

        let shader_handle = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, no_user_tex.clone());
        let img0 = allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(img0, solid_image([0, 255, 0, 255]));

        let stage = PostProcessStage::AfterToneMapping;
        let camera = world
            .spawn((
                HdrSettings::linear(),
                CustomPostProcess::new(shader_handle, stage).with_texture(0, img0),
            ))
            .id();
        let packet = window_camera_packet(extent, None, Color::WHITE, camera);
        let draw = |renderer: &mut Renderer, world: &World| {
            target
                .draw_with_world(
                    renderer,
                    world,
                    &RenderInput::capture(world, packet.clone()),
                )
                .0
        };

        assert_pixel_close(draw(&mut renderer, &world)[0], [255, 0, 0, 255], "initial");

        // Hot-reload to add @binding(7).
        world
            .resource_mut::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, with_user_tex);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pixel = draw(&mut renderer, &world)[0];
            if pixel[1] >= 250 && pixel[0] <= 5 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out adding @binding(7): {pixel:?}"
            );
            std::thread::yield_now();
        }

        // Hot-reload back to remove @binding(7).
        world
            .resource_mut::<Assets<PostProcessShaderAsset>>()
            .insert(shader_handle, no_user_tex);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pixel = draw(&mut renderer, &world)[0];
            if pixel[0] >= 250 && pixel[1] <= 5 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out removing @binding(7): {pixel:?}"
            );
            std::thread::yield_now();
        }
        renderer.check_errors().unwrap();
    }
}
