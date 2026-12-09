use nara_render_core::gpu::{PostProcessPass, PostProcessStage, PostProcessViewScope};

use super::{chain::test_pipeline, *};

struct ProbeBloom {
    view: RenderViewId,
    pipeline: Option<wgpu::RenderPipeline>,
}

impl PostProcessPass for ProbeBloom {
    fn view_scope(&self, _: &World, _: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Views(vec![self.view])
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = bindings.read(0)?.target;
        assert_eq!(source.format, wgpu::TextureFormat::Rgba16Float);
        assert_eq!(source.extent, context.target.extent);
        assert_eq!(context.active_view_id(), Some(self.view));
        let pipeline = self.pipeline.get_or_insert_with(|| {
            test_pipeline(
                context.device,
                context.target.format,
                r"
                @group(0) @binding(0) var source: texture_2d<f32>;
                @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                    let scene = textureLoad(source, vec2i(pixel.xy), 0);
                    let straight = select(0.25, 2.0, scene.r > 1.0);
                    return vec4f(vec3f(straight * scene.a), scene.a);
                }",
            )
        });
        let source = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source.view),
                }],
            });
        let mut pass = context.begin_color_pass(
            "test bloom probe",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &source, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn after_bloom_reads_hdr_glow_and_feeds_tone_mapping() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    world.insert_resource(HdrSettings {
        tone_mapping: ToneMapping::Aces,
        ..Default::default()
    });
    let mut renderer = vulkan_renderer();
    install_highlight(&mut renderer, Color::rgb(512.0, 0.0, 0.0));
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let neighbor = 8 * 17 + 9;
    let [dim, bright] = [0.25, 2.0].map(|value| {
        let packet = window_packet(extent, None, Color::rgba(value, value, value, 0.5));
        let input = RenderInput::capture(&world, packet);
        target.draw(&mut renderer, &input).0[neighbor]
    });
    assert!(dim[0] < bright[0] && bright[0] < 128);
    assert!(dim[3].abs_diff(128) <= 1);
    assert_eq!(bright[3], dim[3]);

    let viewport = ViewportRect::new(4, 4, 8, 8).unwrap();
    let packet = viewport_packet(
        extent,
        None,
        [(
            viewport,
            ViewLoadOp::Clear(Color::rgba(0.125, 0.125, 0.125, 0.5)),
        )],
    );
    let cases = [
        ("disabled", None),
        ("Classic", Some(BloomMode::Classic)),
        ("MipChain", Some(BloomMode::MipChain)),
    ];
    let inputs = cases.map(|(_, bloom)| {
        world.resource_mut::<HdrSettings>().bloom = bloom.unwrap_or_default();
        world.insert_resource(PostProcess2d {
            bloom: bloom.map(|_| Bloom2d {
                threshold: 1.0,
                intensity: 4.0,
                radius: 8.0,
            }),
            ..Default::default()
        });
        RenderInput::capture(&world, packet.clone())
    });
    let baseline = inputs
        .each_ref()
        .map(|input| target.draw(&mut renderer, input).0);
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.probe_bloom"),
            PostProcessStage::AfterBloom,
            ProbeBloom {
                view: packet.views()[0].id,
                pipeline: None,
            },
        )
        .unwrap();
    let [disabled, classic, mip_chain] = inputs
        .each_ref()
        .map(|input| target.draw(&mut renderer, input).0);
    for (((name, bloom), before), after) in cases
        .into_iter()
        .zip(baseline)
        .zip([&disabled, &classic, &mip_chain])
    {
        let outside = max_lsb_outside(extent, viewport, &before, after);
        let pixel = after[neighbor];
        let expected = if bloom.is_some() { bright } else { dim };
        println!(
            "AfterBloom {name} neighbor (9, 8): HDR red > 1.0 = {}, ACES RGBA8 {pixel:?} (reference {expected:?}), max difference outside the selected viewport: {outside} LSB",
            pixel == bright,
        );
        assert_eq!(pixel, expected, "{name}");
        assert_eq!(outside, 0, "{name}");
    }
    write_readback_proof(
        "post-process-after-bloom.png",
        extent,
        &[&disabled, &classic, &mip_chain],
    );
    renderer.check_errors().unwrap();
}
