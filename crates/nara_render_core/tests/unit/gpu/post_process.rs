use super::*;
use crate::gpu::frame_graph::FrameNode;
use crate::graph::{CompiledRenderGraph, PassId};

fn declare_test_graph(bloom: Option<(BloomMode, f32)>) -> FrameGraph {
    let mut graph = FrameGraph::default();
    let scene = graph.import("test.scene");
    let output = graph.import("test.output");
    let extent = Extent2d::new(17, 9).unwrap();
    declare_test_composite(&mut graph, scene, output, extent, &[], bloom);
    graph
}

fn declare_test_composite(
    graph: &mut FrameGraph,
    scene: ResourceId,
    output: ResourceId,
    extent: Extent2d,
    after: &[PassIndex],
    bloom: Option<(BloomMode, f32)>,
) {
    let mut inputs = vec![scene];
    if let Some((mode, radius)) = bloom {
        inputs.push(SceneComposite::declare_bloom(
            graph,
            scene,
            extent,
            after,
            (
                BloomSettings {
                    mode,
                    radius,
                    ..Default::default()
                },
                false,
            ),
            None,
            None,
        ));
    }
    graph.add_pass(
        PassId("test.composite"),
        FrameNode::PostProcess {
            step: PostProcessStep::Composite {
                bloom: bloom.map(|(mode, _)| mode),
                finish: true,
            },
            view: None,
        },
        &inputs,
        &[output],
        after,
    );
}

fn steps(
    graph: &CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
) -> impl Iterator<Item = FrameNode> {
    graph.passes().iter().map(|pass| pass.node)
}

#[test]
fn classic_bloom_graph_pings_and_pongs_two_slots() {
    use BloomStep::{Extract, Horizontal, Vertical};
    use PostProcessStep::{Bloom, Composite};

    let graph = declare_test_graph(Some((BloomMode::Classic, 8.0)))
        .compile()
        .unwrap();
    assert!(
        steps(&graph).eq([
            Bloom(Extract {
                mode: BloomMode::Classic,
                velocity: false
            }),
            Bloom(Horizontal),
            Bloom(Vertical),
            Composite {
                bloom: Some(BloomMode::Classic),
                finish: true
            },
        ]
        .map(|step| FrameNode::PostProcess { step, view: None }))
    );
    let [extract, horizontal, vertical, composite] = graph.passes() else {
        panic!("unexpected classic bloom graph");
    };
    let first = graph.slot(extract.writes[0]).unwrap();
    let second = graph.slot(horizontal.writes[0]).unwrap();
    assert_eq!(graph.slot_descriptors().len(), 2);
    assert_ne!(first, second);
    assert_eq!(graph.slot(vertical.writes[0]), Some(first));
    assert_eq!(composite.reads[1], vertical.writes[0]);
}

#[test]
fn mip_bloom_graph_uses_one_compatible_slot_across_depths() {
    use BloomStep::{Downsample, Extract, Upsample};
    use PostProcessStep::{Bloom, Composite};

    let local = declare_test_graph(Some((BloomMode::MipChain, 0.0)))
        .compile()
        .unwrap();
    let wide = declare_test_graph(Some((BloomMode::MipChain, 6.0)));
    assert_eq!(wide, declare_test_graph(Some((BloomMode::MipChain, 7.0))));
    let wide = wide.compile().unwrap();
    assert_eq!(wide.slot_descriptors(), local.slot_descriptors());
    assert_eq!(wide.slot_descriptors().len(), 1);
    assert_eq!(wide.slot_descriptors()[0].mip_level_count, 4);
    assert!(
        steps(&local).eq([
            Bloom(Extract {
                mode: BloomMode::MipChain,
                velocity: false
            }),
            Composite {
                bloom: Some(BloomMode::MipChain),
                finish: true
            },
        ]
        .map(|step| FrameNode::PostProcess { step, view: None }))
    );
    assert!(
        steps(&wide).eq([
            Bloom(Extract {
                mode: BloomMode::MipChain,
                velocity: false
            }),
            Bloom(Downsample { fine_mip: 0 }),
            Bloom(Downsample { fine_mip: 1 }),
            Bloom(Upsample { fine_mip: 1 }),
            Bloom(Upsample { fine_mip: 0 }),
            Composite {
                bloom: Some(BloomMode::MipChain),
                finish: true
            },
        ]
        .map(|step| FrameNode::PostProcess { step, view: None }))
    );
    let (composite, levels) = wide.passes().split_last().unwrap();
    assert!(
        levels
            .iter()
            .all(|pass| wide.slot(pass.writes[0]) == Some(0))
    );
    assert_eq!(wide.slot(composite.reads[1]), Some(0));
    assert_eq!(composite.reads[1], levels.last().unwrap().writes[0]);
}

#[test]
fn post_process_waits_for_a_final_view_without_a_color_write() {
    let extent = Extent2d::new(17, 9).unwrap();
    for bloom in [None, Some((BloomMode::Classic, 8.0))] {
        let mut graph = FrameGraph::default();
        let scene = graph.import("test.scene");
        let output = graph.import("test.output");
        let signal = graph.transient(
            "test.view.signal",
            PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm),
        );
        let prepare_view = FrameNode::View {
            view: 0,
            pipeline: crate::ViewPipelineId::RENDER_3D,
            step: crate::gpu::ViewStepId::new("view_0"),
            keys_start: 0,
            kind: crate::gpu::RenderGraphPassKind::View,
            scene,
        };
        let finish_view = FrameNode::View {
            view: 0,
            pipeline: crate::ViewPipelineId::RENDER_3D,
            step: crate::gpu::ViewStepId::new("view_1"),
            keys_start: 0,
            kind: crate::gpu::RenderGraphPassKind::View,
            scene,
        };
        let last = graph.add_pass(PassId("test.finish"), finish_view, &[signal], &[], &[]);
        declare_test_composite(&mut graph, scene, output, extent, &[last], bloom);
        graph.add_pass(PassId("test.prepare"), prepare_view, &[], &[signal], &[]);

        let compiled = graph.compile().unwrap();
        let mut nodes = steps(&compiled);
        assert_eq!(nodes.next(), Some(prepare_view));
        assert_eq!(nodes.next(), Some(finish_view));
        assert!(matches!(nodes.next(), Some(FrameNode::PostProcess { .. })));
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn classic_bloom_checks_metadata_backing_textures_and_aliases() {
    use bloom::validate_classic_bloom;

    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let format = SceneComposite::FORMAT;
    let scene_extent = Extent2d::new(5, 3).unwrap();
    let half = Extent2d::new(3, 2).unwrap();
    let texture = |extent, usage| {
        let descriptor = PooledTextureDescriptor::target(extent, format);
        gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: descriptor.size,
            mip_level_count: descriptor.mip_level_count,
            sample_count: descriptor.sample_count,
            dimension: descriptor.dimension,
            format,
            usage,
            view_formats: &[],
        })
    };
    let view =
        |texture: wgpu::Texture| texture.create_view(&wgpu::TextureViewDescriptor::default());
    let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
    let sampled = attachment | wgpu::TextureUsages::TEXTURE_BINDING;
    let scene = RenderTargetView {
        view: &view(texture(scene_extent, sampled)),
        extent: scene_extent,
        format,
    };
    let first = RenderTargetView {
        view: &view(texture(half, sampled)),
        extent: half,
        format,
    };
    let second = RenderTargetView {
        view: &view(texture(half, sampled)),
        ..first
    };
    assert!(validate_classic_bloom(scene, first, half).is_ok());
    assert!(validate_classic_bloom(first, second, half).is_ok());

    let wrong_metadata = RenderTargetView {
        extent: scene_extent,
        ..first
    };
    let wrong_texture_size = RenderTargetView {
        view: &view(texture(scene_extent, sampled)),
        ..first
    };
    let missing_usage = RenderTargetView {
        view: &view(texture(half, attachment)),
        ..first
    };
    for invalid in [wrong_metadata, wrong_texture_size, missing_usage] {
        assert!(matches!(
            validate_classic_bloom(scene, invalid, half),
            Err(WgpuRenderError::InvalidTarget(
                "invalid classic bloom attachment"
            ))
        ));
    }

    let aliased = RenderTargetView {
        view: &view(first.view.texture().clone()),
        ..first
    };
    assert_ne!(first.view, aliased.view);
    assert!(matches!(
        validate_classic_bloom(first, aliased, half),
        Err(WgpuRenderError::InvalidTarget(
            "classic bloom attachments must use distinct textures"
        ))
    ));
}

#[test]
fn intermediate_settings_distinguish_hdr_and_normalized_outputs() {
    let viewport = ViewportRect::new(0, 0, 4, 4).unwrap();
    let hdr = CompositeOptions {
        final_output: false,
        finish: CameraFinish::None,
        format: HDR_SCENE_FORMAT,
    };
    let ldr = CompositeOptions {
        format: wgpu::TextureFormat::Rgba8Unorm,
        ..hdr
    };
    assert!(hdr != ldr);
    let limit = |options: CompositeOptions| {
        Settings::new(
            Default::default(),
            viewport.extent(),
            [0.; 4],
            viewport,
            options.format,
        )
        .rgb_limit
    };
    assert_eq!(limit(hdr), HALF_FLOAT_MAX);
    assert_eq!(limit(ldr), 1.0);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn present_pipeline_needs_one_group_one_texture_and_no_sampler() {
    let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits {
            max_bind_groups: 1,
            max_bindings_per_bind_group: 1,
            max_sampled_textures_per_shader_stage: 1,
            max_samplers_per_shader_stage: 0,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(device.limits().max_bind_groups, 1);
    let pass = PresentPass::new(&device);
    let _pipeline = FullscreenPipeline::new(
        &device,
        &pass.shader,
        &pass.layout,
        wgpu::TextureFormat::Rgba8Unorm,
        "nara_present_srgb",
        ["vs_main", "fs_present"],
        None,
        None,
    );
}
