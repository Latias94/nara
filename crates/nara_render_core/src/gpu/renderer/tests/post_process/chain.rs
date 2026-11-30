use crate::{
    RenderFrameBuilder, RenderFrameSourceGeneration, RenderTargetDependency,
    gpu::{ColorGrading, Fxaa, PostProcessPass, PostProcessStage, SelectionOutline, Vignette},
};

use super::*;

const AFTER: PostProcessStage = PostProcessStage::AfterToneMapping;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_chain_preserves_canvas_and_overlays_for_eight_steady_frames() {
    let mut renderer = gpu();
    let gpu = renderer.context().clone();
    let raster = Extent2d::new(17, 17).unwrap();
    let physical = Extent2d::new(34, 50).unwrap();
    let canvas = WorldCanvas::new(raster.width, raster.height)
        .unwrap()
        .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
        .unwrap();
    let packet = window_packet(physical, Some(canvas), Color::rgba(0.25, 0.5, 0.75, 0.5));
    let mut world = World::new();
    world.insert_resource(PostProcess2d {
        bloom: Some(Bloom2d {
            threshold: 2.0,
            intensity: 0.5,
            radius: 2.0,
        }),
        screen_fade: Some(ScreenFade2d {
            color: Color::BLACK,
            alpha: 0.25,
        }),
        ..Default::default()
    });
    let input = RenderInput::capture(&world, packet);
    let target = ReadbackTarget::new(&renderer, physical, wgpu::TextureFormat::Rgba8Unorm);
    let mask = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("test selection mask"),
        size: size(raster),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let mut data = vec![0u8; (raster.width * raster.height) as usize];
    for row in data
        .chunks_exact_mut(raster.width as usize)
        .take(12)
        .skip(5)
    {
        row[5..12].fill(255);
    }
    gpu.queue().write_texture(
        mask.as_image_copy(),
        &data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(raster.width),
            rows_per_image: Some(raster.height),
        },
        size(raster),
    );
    let mask = mask.create_view(&Default::default());
    let lut = (0..8)
        .map(|index| {
            let inverse = |bit| if index & bit == 0 { 255 } else { 0 };
            [inverse(1), inverse(4), inverse(2), 0]
        })
        .collect::<Vec<_>>();
    let passes = renderer.passes_mut();
    passes
        .register_post_process(PassId("test.fxaa"), AFTER, Fxaa::default())
        .unwrap();
    passes
        .register_post_process(
            PassId("test.grade"),
            AFTER,
            ColorGrading::new(2, lut).unwrap(),
        )
        .unwrap();
    passes
        .register_post_process(PassId("test.vignette"), AFTER, Vignette::new(1.0, 1.0))
        .unwrap();
    passes
        .register_post_process(
            PassId("test.outline"),
            AFTER,
            SelectionOutline::new(Color::rgb(1.0, 0.0, 0.0), move |_, _| Some(mask.clone())),
        )
        .unwrap();
    passes
        .register_overlay(
            EDITOR_PASS,
            editor_overlay(gpu.device(), target.texture.format()),
        )
        .unwrap();

    let (pixels, cold) = target.draw(&mut renderer, &input);
    let at = |x, y| pixels[y * physical.width as usize + x];
    assert_eq!(at(0, 0), [0, 0, 255, 255]);
    assert_eq!(at(4, 4), [0, 255, 0, 255]);
    assert_eq!(at(8, 24), [255, 0, 0, 255]);
    assert_eq!(at(8, 24), at(9, 25));
    assert!(at(0, 8)[0] < at(16, 24)[0]);
    assert_eq!(at(0, 8)[3], at(16, 24)[3]);
    // The LUT remaps straight RGB after the existing fade. Alpha is unaffected by grading.
    assert!(
        at(16, 24)
            .into_iter()
            .zip([135, 88, 112, 159])
            .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
    );
    assert_eq!(
        cold.work.created_texture_calls, 5,
        "two scene slots, two bloom slots, one LUT"
    );
    assert_eq!(cold.work.issued_texture_write_calls, 1);
    for _ in 0..8 {
        let (repeated, report) = target.draw(&mut renderer, &input);
        assert_eq!(repeated, pixels);
        assert_no_native_creates(report.work);
        assert_eq!(report.work.issued_texture_write_calls, 0);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_passes_read_scene_radiance_before_and_display_linear_after_tone_mapping() {
    struct ScaleColor {
        scale: f32,
        pipeline: Option<wgpu::RenderPipeline>,
    }

    impl PostProcessPass for ScaleColor {
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            bindings: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let source = bindings.read(0)?.target.view;
            assert_ne!(source.texture(), context.target.view.texture());
            let pipeline = self.pipeline.get_or_insert_with(|| {
                let shader = format!(
                    r"
                    @group(0) @binding(0) var source: texture_2d<f32>;
                    @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {{
                        let color = textureLoad(source, vec2i(pixel.xy), 0);
                        return vec4f(color.rgb * {:?}, color.a);
                    }}",
                    self.scale
                );
                test_pipeline(context.device, context.target.format, &shader)
            });
            let source = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(source),
                    }],
                });
            let mut pass = context.begin_color_pass(
                "test scale post process",
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &source, &[]);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }

    let extent = Extent2d::new(1, 1).unwrap();
    let mut world = World::new();
    world.insert_resource(HdrSettings {
        tone_mapping: ToneMapping::Aces,
        ..Default::default()
    });
    let input = |value| {
        RenderInput::capture(
            &world,
            window_packet(extent, None, Color::rgba(value, value, value, 0.5)),
        )
    };
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let mapped = target.draw(&mut renderer, &input(1.0)).0[0];
    let passes = renderer.passes_mut();
    passes
        .register_post_process(
            PassId("test.display_scale"),
            AFTER,
            ScaleColor {
                scale: 0.5,
                pipeline: None,
            },
        )
        .unwrap();
    passes
        .register_post_process(
            PassId("test.scene_scale"),
            PostProcessStage::BeforeToneMapping,
            ScaleColor {
                scale: 0.125,
                pipeline: None,
            },
        )
        .unwrap();
    let actual = target.draw(&mut renderer, &input(8.0)).0[0];
    assert_eq!(mapped[3], actual[3]);
    for channel in 0..3 {
        assert!((15..120).contains(&mapped[channel]));
        assert!(actual[channel].abs_diff(mapped[channel].div_ceil(2)) <= 1);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_softens_a_diagonal_world_edge() {
    #[derive(Default)]
    struct Diagonal(Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>);

    impl RenderPass for Diagonal {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let format = context.target.format;
            if self.0.as_ref().is_some_and(|(cached, _)| *cached != format) {
                self.0 = None;
            }
            let (_, pipeline) = self.0.get_or_insert_with(|| {
                (
                    format,
                    test_pipeline(
                        context.device,
                        format,
                        r"
                @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                    let gray = select(0.0, 1.0, pixel.x >= pixel.y);
                    return vec4f(vec3f(gray), 1.0);
                }",
                    ),
                )
            });
            let mut pass = context.begin_color_pass("test diagonal", wgpu::LoadOp::Load);
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }

    let extent = Extent2d::new(17, 17).unwrap();
    let packet = window_packet(extent, None, Color::BLACK);
    let input = RenderInput::capture(&World::new(), packet);
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.diagonal"),
            Diagonal::default(),
        )
        .unwrap();
    let baseline = target.draw(&mut renderer, &input).0;
    renderer
        .passes_mut()
        .register_post_process(PassId("test.fxaa"), AFTER, Fxaa::default())
        .unwrap();
    let filtered = target.draw(&mut renderer, &input).0;
    let edge = 8 * 17 + 8;
    assert_eq!(baseline[edge], [255; 4]);
    assert_eq!(baseline[edge - 1], [0, 0, 0, 255]);
    assert!((1..255).contains(&filtered[edge][0]));
    assert!((1..255).contains(&filtered[edge - 1][0]));
    assert_eq!(filtered[16], baseline[16]);
    assert_eq!(filtered[16 * 17], baseline[16 * 17]);
    assert!(filtered.iter().all(|pixel| pixel[3] == 255));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn outline_reads_a_declared_mask_image_in_the_same_submission() {
    struct MaskProducer {
        target: RenderFrameTarget,
        pipeline: wgpu::RenderPipeline,
    }

    impl RenderPass for MaskProducer {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            if context.frame.target() == self.target {
                let mut pass = context.begin_color_pass("test mask image", wgpu::LoadOp::Load);
                pass.set_pipeline(&self.pipeline);
                pass.draw(0..3, 0..1);
            }
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let image =
        || RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mask = image();
    let consumer = image();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(consumer);
    builder.add_image(mask);
    builder.add_dependency(RenderTargetDependency {
        producer: mask.image(),
        consumer: RenderTarget::Image(consumer.image()),
    });
    let batch = builder.build().unwrap();
    let mut renderer = gpu();
    let context = renderer.context().clone();
    let pipeline = test_pipeline(
        context.device(),
        WgpuImageOutput::FORMAT,
        r"
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            return vec4f(select(0.0, 1.0, pixel.x >= 4.0), 0.0, 0.0, 1.0);
        }",
    );
    let passes = renderer.passes_mut();
    passes
        .register_overlay(
            PassId("test.mask"),
            MaskProducer {
                target: RenderFrameTarget::Image(mask),
                pipeline,
            },
        )
        .unwrap();
    passes
        .register_post_process(
            PassId("test.outline"),
            AFTER,
            SelectionOutline::from_frame_image(Color::rgb(0.0, 1.0, 0.0), mask.image()),
        )
        .unwrap();
    let mut world = World::new();
    world.insert_resource(ClearColor(Color::BLACK));
    let output = renderer.render_frame(&world, &batch, &[]).unwrap();
    let [(mask_packet, mask_output), (color_packet, color_output)] = output.images.as_slice()
    else {
        panic!("expected a mask image followed by its consumer");
    };
    assert_eq!((*mask_packet, *color_packet), (mask, consumer));
    let read_output = |output: &WgpuImageOutput| {
        read(
            context.device(),
            context.queue(),
            output.native_texture().unwrap(),
            extent,
        )
    };
    assert_eq!(read_output(mask_output)[4], [255, 0, 0, 255]);
    let pixels = read_output(color_output);
    assert!(pixels.chunks_exact(8).all(|row| {
        row[0] == [0, 0, 0, 255] && row[3..5] == [[0, 255, 0, 255]; 2] && row[7] == row[0]
    }));
    assert_eq!(
        output.report.work.created_texture_calls, 4,
        "two images and two graph color slots"
    );
    drop(output);
    let repeated = renderer.render_frame(&world, &batch, &[]).unwrap();
    assert_no_native_creates(repeated.report.work);
    assert_eq!(read_output(&repeated.images[1].1), pixels);
    renderer.check_errors().unwrap();
}

fn test_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    fragment: &str,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            format!(
                r"
            @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {{
                let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
                return vec4f(positions[i], 0.0, 1.0);
            }}
            {fragment}"
            )
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}
