use super::*;
use PostProcessStage::{AfterToneMapping, BeforeToneMapping};

#[test]
fn effects_order_around_bloom_and_composite_and_ping_pong_color() {
    let extent = Extent2d::new(16, 16).unwrap();
    let color = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut graph = RenderGraph::new();
    let scene = graph.transient("test.scene", color);
    let output = graph.import("test.output");
    let view = graph.add_pass(
        PassId("test.view"),
        FrameNode::Clear(None),
        &[],
        &[scene],
        &[],
    );
    let last = graph.add_pass(
        PassId("test.view.finish"),
        FrameNode::View {
            view: 0,
            pipeline: crate::ViewPipelineId::RENDER_3D,
            step: crate::gpu::ViewStepId::new("view_0"),
            keys_start: 0,
            scene,
        },
        &[],
        &[],
        &[view],
    );
    let mut effects = [
        ("test.after.1", AfterToneMapping),
        ("test.before.1", BeforeToneMapping),
        ("test.after.2", AfterToneMapping),
        ("test.before.2", BeforeToneMapping),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (id, stage))| PlannedEffect {
        seed: true,
        invocation: 0,
        index,
        id: PassId(id),
        stage,
        output: color,
        view_reads: Vec::new(),
        scratch: Vec::new(),
    })
    .collect::<Vec<_>>();
    let scratch = PooledTextureDescriptor {
        usage: color.usage | wgpu::TextureUsages::COPY_DST,
        ..color
    };
    effects[0].scratch.push(scratch);
    effects[1].scratch.push(scratch);
    let mut chain = PostChain {
        graph: &mut graph,
        extent,
        view: None,
        color: scene,
        last: Some(last),
    };
    chain.camera(
        CameraPostProcess {
            bloom: Some(crate::gpu::BloomSettings {
                mode: crate::gpu::BloomMode::Classic,
                radius: 2.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        &effects,
        extent,
        None,
        None,
    );
    chain.graph.add_pass(
        PassId("nara.post.output"),
        FrameNode::PostProcess {
            step: PostProcessStep::Output,
            view: None,
        },
        &[chain.color],
        &[output],
        chain.last.as_slice(),
    );
    let presented = graph.next_version(output);
    graph.add_pass(
        PassId("test.overlay"),
        FrameNode::Overlay(0),
        &[output],
        &[presented],
        &[],
    );
    let compiled = graph
        .compile_with_reuse(PooledTextureDescriptor::can_alias)
        .unwrap();
    let passes = compiled.passes();
    assert!(passes.iter().map(|pass| pass.id.0).eq([
        "test.view",
        "test.view.finish",
        "test.before.1",
        "test.before.2",
        "nara.bloom.extract",
        "nara.bloom.horizontal",
        "nara.bloom.vertical",
        "nara.composite",
        "test.after.1",
        "test.after.2",
        "nara.post.output",
        "test.overlay",
    ]));
    let before = &passes[2..4];
    let after = &passes[8..10];
    let first = compiled.slot(scene).unwrap();
    let second = compiled.slot(before[0].writes[0]).unwrap();
    assert_ne!(first, second);
    assert_eq!(compiled.slot(before[1].writes[0]), Some(first));
    assert_eq!(compiled.slot(passes[7].writes[0]), Some(second));
    assert_eq!(compiled.slot(after[0].writes[0]), Some(first));
    assert_eq!(compiled.slot(after[1].writes[0]), Some(second));
    assert_eq!(passes[10].reads, [after[1].writes[0]]);
    assert_eq!(passes[10].writes, [output]);
    assert_ne!(
        compiled.slot(before[0].writes[1]),
        compiled.slot(after[0].writes[1])
    );
    assert_eq!(compiled.slot_descriptors().len(), 6);
}

#[test]
fn conflicting_effect_adoption_keeps_both_registries() {
    struct DummyEffect;

    impl crate::gpu::PostProcessPass for DummyEffect {
        fn record(
            &mut self,
            _: &mut crate::gpu::RenderPassContext<'_>,
            _: crate::gpu::GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let id = PassId("post.effect");
    let mut registered = RenderPassRegistry::default();
    let mut pending = RenderPassRegistry::default();
    registered
        .register_post_process(id, BeforeToneMapping, DummyEffect)
        .unwrap();
    pending
        .register_post_process(id, AfterToneMapping, DummyEffect)
        .unwrap();
    assert!(
        matches!(registered.append(&mut pending), Err(WgpuRenderError::Graph(crate::graph::GraphError::DuplicatePass(previous))) if previous == id)
    );
    assert!(registered.remove_post_process(id).is_some());
    registered.append(&mut pending).unwrap();
    let (_, adopted, stage, _, _) = registered.post_processes().next().unwrap();
    assert_eq!((adopted, stage), (id, AfterToneMapping));
    assert_eq!(pending.post_processes().count(), 0);
}

#[test]
fn scoped_effect_seeds_only_partial_or_preserving_views() {
    let extent = Extent2d::new(64, 32).unwrap();
    for (width, overwrites, seeds) in [(64, true, 0), (32, true, 2), (64, false, 2)] {
        let viewport = crate::ViewportRect::new(0, 0, width, 32).unwrap();
        let mut graph = RenderGraph::new();
        let mut color = graph.import("scene");
        for (index, id) in ["test.a", "test.b"].into_iter().enumerate() {
            let effect = PlannedEffect {
                seed: needs_scope_seed(viewport, extent, overwrites),
                index,
                invocation: 0,
                id: PassId(id),
                stage: BeforeToneMapping,
                output: PooledTextureDescriptor::target(extent, SceneComposite::FORMAT),
                view_reads: vec![],
                scratch: vec![],
            };
            color = append_effect(&mut graph, color, &[], &effect, Some(0)).0;
        }
        let compiled = graph.compile().unwrap();
        assert_eq!(
            compiled
                .passes()
                .iter()
                .filter(|p| p.id == PassId("nara.post.scope_seed"))
                .count(),
            seeds
        );
    }
}
