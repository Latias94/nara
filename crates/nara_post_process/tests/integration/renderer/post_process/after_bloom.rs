use nara_render_core::gpu::{PostProcessPass, PostProcessStage, PostProcessViewScope};

use super::{chain::test_pipeline, *};

struct ProbeBloom {
    view: RenderViewId,
    inspect: bool,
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
        if !self.inspect {
            return Ok(());
        }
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
#[ignore = "requires a native Vulkan adapter"]
fn soft_2d_bloom_spreads_a_highlight_below_the_hard_cutoff() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let mut renderer = vulkan_renderer();
    install_highlight(&mut renderer, Color::rgb(0.65, 0.25, 0.0));
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8UnormSrgb);
    let soft = BloomSettings::soft_2d();
    let [off, hdr, hard_cutoff, glow] = [
        BloomSettings {
            enabled: false,
            ..soft
        },
        BloomSettings::hdr(),
        BloomSettings {
            soft_knee: 0.0,
            ..soft
        },
        soft,
    ]
    .map(|settings| {
        world.entity_mut(camera).insert(settings);
        let (pixels, report) =
            target.draw(&mut renderer, &RenderInput::capture(&world, packet.clone()));
        assert_eq!(
            report
                .pass_ids(packet.target())
                .contains(&PassId("nara.bloom.extract")),
            settings.enabled
        );
        pixels
    });
    assert_eq!(off, hdr);
    assert_eq!(off, hard_cutoff);
    let neighbor = 8 * 17 + 9;
    assert!(glow[neighbor][0] > off[neighbor][0]);
    write_readback_proof("post-process-soft-2d-bloom.png", extent, &[&off, &glow]);
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn after_bloom_reads_hdr_glow_and_feeds_tone_mapping() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn(HdrSettings::aces()).id();
    let mut renderer = vulkan_renderer();
    install_highlight(&mut renderer, Color::rgb(512.0, 0.0, 0.0));
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let neighbor = 8 * 17 + 9;
    let [dim, bright] = [0.25, 2.0].map(|value| {
        let packet =
            window_camera_packet(extent, None, Color::rgba(value, value, value, 0.5), camera);
        let input = linear_capture(&world, packet);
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
            camera,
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
        let mut entity = world.entity_mut(camera);
        if let Some(mode) = bloom {
            entity.insert(BloomSettings {
                mode,
                threshold: 1.0,
                intensity: 12.0,
                radius: 8.0,
                ..BloomSettings::hdr()
            });
        } else {
            entity.remove::<BloomSettings>();
        }
        linear_capture(&world, packet.clone())
    });
    let probe = PassId("test.probe_bloom");
    renderer
        .passes_mut()
        .register_post_process(
            probe,
            PostProcessStage::AfterBloom,
            ProbeBloom {
                view: packet.views()[0].id,
                inspect: false,
                pipeline: None,
            },
        )
        .unwrap();
    // Compare the seeded output and the probe using the same materialized HDR raster.
    let baseline = inputs
        .each_ref()
        .map(|input| target.draw(&mut renderer, input).0);
    renderer
        .passes_mut()
        .post_process_mut::<ProbeBloom>(probe)
        .unwrap()
        .inspect = true;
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

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn fused_bloom_applies_exposure_before_materializing_half_float_radiance() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_post_process::CustomPostProcess;
    use nara_render_core::shader::PostProcessShaderAsset;

    struct FixedExposure(wgpu::TextureView);

    impl RenderPass for FixedExposure {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            context.publish_view_exposure(context.active_view_id().unwrap(), self.0.clone());
            Ok(())
        }
    }

    let mut renderer = vulkan_renderer();
    let gpu = renderer.context();
    let exposure = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("test fixed exposure"),
        size: size(Extent2d::new(1, 1).unwrap()),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    gpu.queue().write_texture(
        exposure.as_image_copy(),
        bytemuck::bytes_of(&(1.0f32 / 524_288.0)),
        Default::default(),
        exposure.size(),
    );
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.fixed_exposure"),
            FixedExposure(exposure.create_view(&Default::default())),
        )
        .unwrap();

    let mut world = World::new();
    let camera = world
        .spawn((
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                mode: BloomMode::MipChain,
                threshold: 0.0,
                intensity: 14.0,
                radius: 0.0,
            },
        ))
        .id();
    let extent = Extent2d::new(2, 2).unwrap();
    let packet = window_camera_packet(
        extent,
        None,
        Color::rgba(32_768.0, 8_192.0, 0.0, 0.5),
        camera,
    );
    let input = linear_capture(&world, packet);
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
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
            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                let color = textureLoad(source, vec2i(p.xy), 0);
                if bitcast<u32>(color.r) >= 0x7f800000u {
                    return vec4f(1.0, 0.0, 1.0, 1.0);
                }
                return color;
            }",
            )
            .unwrap(),
        );

    // The sum is 131072 in red. The fused path exposes that to 0.25, while a finite
    // Rgba16Float store bounds the sum to 65504 and exposes that to about 0.125.
    for (stage, red) in [
        (None, 64),
        (Some(PostProcessStage::AfterToneMapping), 64),
        (Some(PostProcessStage::AfterBloom), 32),
    ] {
        if let Some(stage) = stage {
            world
                .entity_mut(camera)
                .insert(CustomPostProcess::new(handle, stage));
        }
        let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
        for pixel in pixels {
            assert!(
                pixel
                    .into_iter()
                    .zip([red, 16, 0, 128])
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
                "{stage:?}: {pixel:?}"
            );
        }
        if stage.is_some() {
            world.entity_mut(camera).remove::<CustomPostProcess>();
        }
    }
    renderer.check_errors().unwrap();
}
