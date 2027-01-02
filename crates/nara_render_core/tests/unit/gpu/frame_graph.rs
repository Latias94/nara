use super::*;
use PostProcessStage::{AfterToneMapping, BeforeToneMapping};

#[test]
fn target_effects_resolve_camera_boundaries_and_composed_output() {
    use PostProcessStage::{AfterBloom, AfterView, BeforeTransparent};
    let mut world = World::new();
    let extent = Extent2d::new(64, 32).unwrap();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let target = crate::RenderImagePacket::new(image, extent).unwrap();
    let source = crate::RenderFrameSourceGeneration::try_acquire().unwrap();
    for (count, width) in [(0, 64), (1, 64), (1, 32), (2, 32)] {
        let mut views = crate::ExtractedViews::default();
        for index in 0..count {
            let viewport = crate::ViewportRect::new(index * width, 0, width, 32).unwrap();
            let pipeline = if index == 0 {
                ViewPipelineId::RENDER_2D
            } else {
                ViewPipelineId::new("test.second")
            };
            views.push(crate::ExtractedView {
                view_layers: Default::default(),
                id: crate::RenderViewId::try_acquire().unwrap(),
                camera_entity: world.spawn(pipeline).id(),
                target: crate::RenderTarget::Image(image),
                viewport,
                mapping: crate::ViewMapping2d::orthographic(
                    nara_core::Mat3::IDENTITY,
                    2.0,
                    viewport,
                )
                .unwrap()
                .into(),
                order: index as i32,
                load: ViewLoadOp::Clear(crate::Color::BLACK),
            });
        }
        let mut builder = crate::RenderFrameBuilder::new(source, 1, &views);
        builder.add_image(target);
        let frame = builder.build().unwrap();
        let packet = &frame.packets()[0];
        let resolve = |stage, pipeline, scope: &PostProcessViewScope| {
            resolve_post_process_invocations(&world, packet, extent, stage, pipeline, scope)
                .collect::<Vec<_>>()
        };
        let scope = PostProcessViewScope::default();
        let cameras: Vec<_> = (0..count as usize).map(Some).collect();
        assert_eq!(resolve(BeforeTransparent, None, &scope), cameras);
        assert!(resolve(AfterView, None, &scope).is_empty());
        for stage in [BeforeToneMapping, AfterBloom] {
            if count == 0 {
                assert_eq!(resolve(stage, None, &scope), [None]);
            } else {
                assert_eq!(resolve(stage, None, &scope), cameras);
            }
        }
        assert_eq!(
            resolve(AfterToneMapping, None, &scope),
            [(count == 1 && width == 64).then_some(0)]
        );
        for stage in [
            BeforeTransparent,
            AfterView,
            BeforeToneMapping,
            AfterBloom,
            AfterToneMapping,
        ] {
            assert_eq!(
                resolve(stage, Some(ViewPipelineId::RENDER_2D), &scope),
                &cameras[..cameras.len().min(1)]
            );
            if count == 2 {
                let id = packet.views()[1].id;
                let selected = PostProcessViewScope::Views(vec![id, id]);
                assert_eq!(resolve(stage, None, &selected), [Some(1)]);
                assert!(resolve(stage, Some(ViewPipelineId::RENDER_2D), &selected).is_empty());
            }
        }
    }
}

#[test]
fn effects_order_around_bloom_and_composite_and_ping_pong_color() {
    let extent = Extent2d::new(16, 16).unwrap();
    let color = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut graph = FrameGraph::default();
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
            kind: crate::gpu::RenderGraphPassKind::View,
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
        exposure: None,
        compact_bloom: false,
        copy_output: false,
        graph: &mut graph,
        extent,
        format: color.format,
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
        &mut effects,
        None,
        |_| false,
        extent,
        (None, None),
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
        let mut graph = FrameGraph::default();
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

#[test]
fn overlay_and_effect_scratch_intents_match_their_physical_slots() {
    use wgpu::{TextureFormat, TextureUsages as Usage};
    let extent = Extent2d::new(16, 16).unwrap();
    let output = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    for saves in [false, true] {
        let mut graph = FrameGraph::default();
        let scene = graph.import("scene");
        let scratch = [TextureFormat::Depth32Float, TextureFormat::Rgba8Unorm].map(|format| {
            PooledTextureDescriptor {
                format,
                usage: Usage::RENDER_ATTACHMENT,
                ..output
            }
            .with_transient_attachment(saves)
        });
        let effect = PlannedEffect {
            seed: false,
            index: 0,
            invocation: 0,
            id: PassId("test.effect"),
            stage: BeforeToneMapping,
            output,
            view_reads: vec![],
            scratch: scratch.to_vec(),
        };
        let (color, _) = append_effect(&mut graph, scene, &[], &effect, None);
        let mut writes = vec![graph.next_version(color)];
        append_overlay_scratch(&mut graph, &mut writes, &scratch);
        graph.add_pass(
            PassId("test.overlay"),
            FrameNode::Overlay(0),
            &[color],
            &writes,
            &[],
        );
        let compiled = graph.compile().unwrap();
        let info = graph.inspect(&compiled, &[]);
        assert_eq!(info.passes.len(), 2);
        for (pass, step) in info.passes.iter().zip(compiled.passes()) {
            assert_eq!(pass.attachments.len(), 3);
            for (index, role) in [(1, AttachmentRole::Depth), (2, AttachmentRole::Color)] {
                let slot = compiled.slot(step.writes[index]).unwrap();
                let usage = compiled.slot_descriptors()[slot].usage;
                let attachment = pass.attachments[index];
                assert_eq!(usage.contains(Usage::TRANSIENT_ATTACHMENT), saves);
                assert_eq!(attachment.attachment_eligible_for_memoryless, saves);
                if saves {
                    assert_eq!(
                        attachment.intent,
                        AttachmentIntent::single_clear_discard(role)
                    );
                }
            }
        }
    }
}

#[test]
fn inspection_follows_compilation_versions_aliases_and_quoted_labels() {
    let mut graph = FrameGraph::default();
    let desc =
        PooledTextureDescriptor::target(Extent2d::new(16, 16).unwrap(), SceneComposite::FORMAT);
    let a = graph.transient("first|map", desc);
    let next = graph.next_version(a);
    let b = graph.transient("second", desc);
    let out = graph.import("output");
    let consumer = graph.add_pass(
        PassId("consume"),
        FrameNode::BlitScene,
        &[next],
        &[out],
        &[],
    );
    graph.add_pass(
        PassId("reuse"),
        FrameNode::Clear(None),
        &[],
        &[b],
        &[consumer],
    );
    graph.add_pass(PassId("update"), FrameNode::Overlay(0), &[a], &[next], &[]);
    graph.add_pass(PassId("seed \"A\""), FrameNode::Clear(None), &[], &[a], &[]);
    let info = graph.inspect(&graph.compile().unwrap(), &[]);
    assert_eq!(
        info.passes.iter().map(|p| p.name).collect::<Vec<_>>(),
        ["seed \"A\"", "update", "consume", "reuse"]
    );
    assert_eq!(info.passes[1].kind, RenderGraphPassKind::Overlay);
    assert_eq!(info.passes[1].reads, ["first|map"]);
    assert_eq!(info.passes[1].writes, ["first|map"]);
    assert_eq!(info.resources.len(), 3);
    assert_eq!(info.physical_slot_count, 1);
    assert_eq!(
        info.resources[0],
        RenderGraphResourceInfo {
            name: "first|map",
            first_pass: 0,
            last_pass: 2,
            alias_group: Some(0)
        }
    );
    assert_eq!(info.resources[1].alias_group, None);
    assert_eq!(
        info.resources[2],
        RenderGraphResourceInfo {
            name: "second",
            first_pass: 3,
            last_pass: 3,
            alias_group: Some(0)
        }
    );
    assert_eq!(
        info.edges,
        [
            RenderGraphEdgeInfo {
                from: 0,
                to: 1,
                resource: 0
            },
            RenderGraphEdgeInfo {
                from: 1,
                to: 2,
                resource: 0
            }
        ]
    );
    let diagram = info.to_mermaid();
    assert!(diagram.starts_with("flowchart LR\n  p0[\"seed #quot;A#quot; (Clear)\"]\n"));
    assert!(diagram.contains("p1 -->|\"first#124;map\"| p2"));
    assert!(
        info.to_summary_text()
            .contains("2 transients, 1 physical slots")
    );
    assert!(info.to_summary_text().contains("second [3..=3] slot 0"));
}

const MASK: GraphResourceKey = GraphResourceKey::new("test", "mask");

fn mask_step(scene: ResourceId, keys_start: usize) -> FrameNode {
    FrameNode::View {
        view: 0,
        pipeline: ViewPipelineId::RENDER_3D,
        step: ViewStepId::new("mask"),
        kind: RenderGraphPassKind::View,
        keys_start,
        scene,
    }
}

fn mask_descriptor() -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        ..PooledTextureDescriptor::target(
            Extent2d::new(8, 8).unwrap(),
            wgpu::TextureFormat::R8Unorm,
        )
    }
}

#[test]
fn attachment_liveness_follows_exact_versions_and_multiple_readers() {
    let mut graph = FrameGraph::default();
    let first = graph.transient("mask", mask_descriptor());
    let last = graph.next_version(first);
    let opt_in = AttachmentIntent::single_clear_discard(AttachmentRole::Mask);
    graph.set_intent(first, opt_in).unwrap();
    graph.set_intent(last, opt_in).unwrap();
    graph.add_pass(PassId("first"), mask_step(first, 0), &[], &[first], &[]);
    graph.add_pass(PassId("overwrite"), mask_step(first, 1), &[], &[last], &[]);
    for id in ["consumer.a", "consumer.b"] {
        graph.add_pass(PassId(id), FrameNode::BlitScene, &[first], &[], &[]);
    }
    let plan = graph.compile().unwrap();
    let info = graph.inspect(&plan, &[MASK, MASK]);
    assert_eq!(info.edges.len(), 2);
    assert!(!info.passes[0].write_is_discardable(MASK));
    assert!(!info.passes[0].attachment_eligible_for_memoryless(MASK));
    assert_eq!(info.passes[3].name, "overwrite");
    assert!(info.passes[3].write_is_discardable(MASK));
    assert!(info.passes[3].attachment_eligible_for_memoryless(MASK));
    assert!(!info.passes[3].write_is_discardable(GraphResourceKey::SCENE_COLOR));
    assert_eq!(plan.slot_descriptors(), &[mask_descriptor()]);
}

fn inspect_mask(
    intent: Option<AttachmentIntent>,
    extra: wgpu::TextureUsages,
    imported: bool,
) -> RenderGraphPassInfo {
    let mut graph = FrameGraph::default();
    let mut desc = mask_descriptor();
    desc.usage |= extra;
    let id = if imported {
        graph.import("target.color")
    } else {
        graph.transient("mask", desc)
    };
    if let Some(intent) = intent {
        graph.set_intent(id, intent).unwrap();
    }
    graph.add_pass(PassId("mask"), mask_step(id, 0), &[], &[id], &[]);
    graph
        .inspect(&graph.compile().unwrap(), &[MASK])
        .passes
        .remove(0)
}

#[test]
fn escaping_target_history_and_continuation_never_discard() {
    let intent = AttachmentIntent::single_clear_discard(AttachmentRole::Mask);
    for step in [
        inspect_mask(Some(intent), wgpu::TextureUsages::empty(), true),
        inspect_mask(
            Some(AttachmentIntent {
                escape: AttachmentEscape::External,
                ..intent
            }),
            wgpu::TextureUsages::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                escape: AttachmentEscape::History,
                ..intent
            }),
            wgpu::TextureUsages::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                continuation: true,
                ..intent
            }),
            wgpu::TextureUsages::empty(),
            false,
        ),
    ] {
        assert!(!step.write_is_discardable(MASK));
        assert!(!step.attachment_eligible_for_memoryless(MASK));
    }
}

#[test]
fn memoryless_requires_complete_single_pass_opt_in_and_attachment_only_usage() {
    use wgpu::TextureUsages as Usage;
    let intent = AttachmentIntent::single_clear_discard(AttachmentRole::Mask);
    let mut desc = mask_descriptor();
    desc.usage = Usage::RENDER_ATTACHMENT;
    assert_eq!(
        desc.transient_attachment_usage(true),
        Usage::RENDER_ATTACHMENT | Usage::TRANSIENT_ATTACHMENT
    );
    assert_eq!(desc.transient_attachment_usage(false), desc.usage);
    desc.size.depth_or_array_layers = 2;
    assert!(
        !AttachmentWriteInfo::new(Some(MASK), intent, true, Some(&desc))
            .attachment_eligible_for_memoryless
    );
    assert_eq!(desc.transient_attachment_usage(true), desc.usage);
    let eligible = inspect_mask(Some(intent), Usage::empty(), false);
    assert!(eligible.write_is_discardable(MASK));
    assert!(eligible.attachment_eligible_for_memoryless(MASK));
    for step in [
        inspect_mask(None, Usage::empty(), false),
        inspect_mask(
            Some(AttachmentIntent {
                physical_passes: PhysicalPassCount::MultiPhysicalPass,
                ..intent
            }),
            Usage::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                initial: AttachmentInitial::Load,
                ..intent
            }),
            Usage::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                initial: AttachmentInitial::Undefined,
                ..intent
            }),
            Usage::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                full_coverage: false,
                ..intent
            }),
            Usage::empty(),
            false,
        ),
        inspect_mask(
            Some(AttachmentIntent {
                discard: false,
                ..intent
            }),
            Usage::empty(),
            false,
        ),
        inspect_mask(Some(intent), Usage::TEXTURE_BINDING, false),
        inspect_mask(Some(intent), Usage::COPY_SRC, false),
        inspect_mask(Some(intent), Usage::STORAGE_BINDING, false),
    ] {
        assert!(step.write_is_discardable(MASK));
        assert!(!step.attachment_eligible_for_memoryless(MASK));
    }
}

#[test]
fn isolated_camera_seed_survives_only_a_declared_load() {
    for load in [false, true] {
        let mut graph = FrameGraph::default();
        let layer = graph.transient("post.camera", mask_descriptor());
        let seed = graph.seed_camera_layer(layer, &[]);
        let next = graph.next_version(layer);
        graph.add_pass(
            PassId("view"),
            FrameNode::Clear(None),
            load.then_some(layer).as_slice(),
            &[next],
            &[seed],
        );
        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.passes().len(), 1 + usize::from(load));
        assert_eq!(
            compiled
                .culled_passes()
                .contains(&PassId("nara.view.layer_clear")),
            !load
        );
        assert!(compiled.slot(layer).is_some());
        assert_eq!(compiled.slot(layer), compiled.slot(next));
    }
}

#[test]
fn srgb_transfer_is_only_applied_to_unorm_windows() {
    use wgpu::TextureFormat::*;
    for format in [Bgra8Unorm, Rgba8Unorm] {
        assert_eq!(
            presentation_intermediate(true, format),
            Some(Rgba8UnormSrgb)
        );
        assert_eq!(
            presentation_intermediate(true, format.add_srgb_suffix()),
            None
        );
        assert_eq!(presentation_intermediate(false, format), None);
    }
    assert_eq!(presentation_intermediate(true, Rgba16Float), None);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn inactive_view_overlays_request_no_depth_and_emit_no_nodes() {
    use crate::gpu::{RenderPass, RenderPassContext, RenderViewPass};
    struct CameraPass(bool);
    impl RenderViewPass for CameraPass {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &crate::ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(graph.has_view_overlays(), self.0);
            graph.clear(false);
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &crate::ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
    }
    struct Overlay(bool, wgpu::Device);
    impl RenderPass for Overlay {
        fn needs_target_copy_dst(&self) -> bool {
            assert!(
                self.0,
                "inactive overlays must not contribute texture usage"
            );
            true
        }
        fn is_active_for_view(
            &self,
            _: &World,
            _: &RenderFramePacket,
            _: &crate::ExtractedView,
        ) -> bool {
            self.0
        }
        fn scratch_textures(
            &self,
            gpu: &GpuContext,
            _: &World,
            _: &RenderFramePacket,
            extent: Extent2d,
            format: wgpu::TextureFormat,
        ) -> Vec<PooledTextureDescriptor> {
            assert!(self.0);
            assert_eq!(gpu.device(), &self.1);
            vec![PooledTextureDescriptor::target(extent, format)]
        }
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
    }
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let mut world = World::new();
    let extent = Extent2d::new(32, 32).unwrap();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let viewport = crate::ViewportRect::from_extent(extent).unwrap();
    let mut views = crate::ExtractedViews::default();
    views.push(crate::ExtractedView::from_camera(
        crate::RenderViewId::try_acquire().unwrap(),
        world.spawn_empty().id(),
        Default::default(),
        crate::RenderTarget::Image(image),
        viewport,
        crate::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        0,
        Some(crate::Color::BLACK),
    ));
    let packet = crate::build_image_render_frame_packet(
        crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        crate::RenderImagePacket::new(image, extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled),
    )
    .unwrap()
    .unwrap();
    let frame = RenderInput::capture(&world, packet);
    for active in [false, true] {
        let mut passes = RenderPassRegistry::default();
        passes
            .register_view_pass(ViewPipelineId::RENDER_3D, CameraPass(active))
            .unwrap();
        let id = PassId("test.overlay");
        passes
            .register_view_overlay(
                crate::ViewDimension::ThreeD,
                id,
                Overlay(active, gpu.device().clone()),
            )
            .unwrap();
        // Plan the view before registering any screen overlays. The disabled
        // post-process mode keeps the overlay on the scene attachment.
        for separate in [false, true] {
            let mut declared = declare_views(
                &world,
                &frame,
                &gpu,
                (wgpu::TextureFormat::Rgba8UnormSrgb, true),
                separate,
                &passes,
                &[],
                &[vec![]],
                (&[], None),
            )
            .unwrap();
            if separate {
                declared.graph.add_pass(
                    PassId("test.blit"),
                    FrameNode::BlitScene,
                    &[declared.color],
                    &[declared.output],
                    declared.last.as_slice(),
                );
            }
            let compiled = declared
                .graph
                .compile_with_reuse(PooledTextureDescriptor::can_alias)
                .unwrap();
            let copy_dst = |id| {
                compiled.slot_descriptors()[compiled.slot(id).unwrap()]
                    .usage
                    .contains(wgpu::TextureUsages::COPY_DST)
            };
            assert_eq!(copy_dst(declared.scene), active);
            assert_eq!(copy_dst(declared.output), active && !separate);
        }
        let screen = PassId("test.screen");
        passes
            .register_overlay(screen, Overlay(true, gpu.device().clone()))
            .unwrap();
        let requirements = FrameRequirements::inspect(&world, &frame, &gpu, &passes);
        let plan = FrameDeclaration::new(
            &world,
            &frame,
            &gpu,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &mut passes,
            None,
            requirements,
        )
        .unwrap()
        .compile()
        .unwrap();
        assert!(plan.pass_ids.contains(&screen));
        assert_eq!(plan.pass_ids.contains(&id), active);
        for pass in plan
            .inspection
            .passes
            .iter()
            .filter(|pass| pass.name == screen.0 || pass.name == id.0)
        {
            assert_eq!(pass.writes.len(), 2);
        }
        assert!(!plan.inspection.culled_passes.contains(&id));
    }
}

#[test]
fn fused_grade_stops_at_fxaa_and_after_bloom_receives_the_merged_color() {
    use crate::gpu::{CompositeInvocation, CompositeParameters, GradingSnapshot};
    let extent = Extent2d::new(13, 9).unwrap();
    let output = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut graph = FrameGraph::default();
    let scene = graph.import("hdr");
    let target = graph.import("display");
    let grade = CompositeInvocation {
        pass: COLOR_GRADING_PASS,
        effect_index: 1,
        invocation_index: 0,
        parameters: CompositeParameters::ColorGrading(Arc::new(GradingSnapshot {
            settings: Default::default(),
            images: [None, None],
        })),
    };
    let mut effects = [PassId("custom.bloom"), COLOR_GRADING_PASS, FXAA_PASS]
        .into_iter()
        .enumerate()
        .map(|(index, id)| PlannedEffect {
            index,
            id,
            invocation: 0,
            seed: false,
            output,
            stage: if index == 0 {
                PostProcessStage::AfterBloom
            } else {
                AfterToneMapping
            },
            view_reads: vec![],
            scratch: vec![],
        })
        .collect::<Vec<_>>();
    let mut chain = PostChain {
        exposure: None,
        compact_bloom: false,
        copy_output: false,
        graph: &mut graph,
        extent,
        format: output.format,
        view: Some(0),
        color: scene,
        last: None,
    };
    chain.camera(
        CameraPostProcess {
            bloom: Some(crate::gpu::BloomSettings::hdr()),
            vignette: Some(Default::default()),
            fade: Some(Default::default()),
            ..Default::default()
        },
        &mut effects,
        Some(&grade),
        |_| false,
        extent,
        (None, None),
        Some(target),
    );
    let compiled = graph.compile().unwrap();
    let passes = compiled.passes();
    let tail = &passes[passes.len() - 5..];
    assert!(tail.iter().map(|p| p.id).eq([
        PassId("nara.bloom.composite"),
        PassId("custom.bloom"),
        PassId("nara.composite"),
        FXAA_PASS,
        PassId("nara.post.finish")
    ]));
    assert!(matches!(
        tail[2].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Graded {
                bloom: None,
                finish: crate::gpu::post_process::CameraFinish {
                    vignette: false,
                    film_grain: false,
                    fade: false,
                }
            },
            ..
        }
    ));
    for pair in tail.windows(2) {
        assert_eq!(pair[0].writes[0], pair[1].reads[0]);
    }
    assert_eq!(tail[4].writes[0], target);
}

#[test]
fn uber_tail_fuses_color_grading_and_finish_into_single_graded_pass_with_zero_intermediate_rts() {
    use crate::gpu::{
        ChromaticAberrationSettings, ColorGradingSettings, CompositeInvocation,
        CompositeParameters, FilmGrainSettings, GradingSnapshot, LensDistortionSettings,
        ScreenFadeSettings, ToneMapping, VignetteSettings,
    };

    let extent = Extent2d::new(32, 16).unwrap();
    let desc = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut graph = FrameGraph::default();
    let scene = graph.transient("test.scene", desc);
    let output = graph.import("test.output");
    let view = graph.add_pass(
        PassId("test.view"),
        FrameNode::Clear(None),
        &[],
        &[scene],
        &[],
    );
    let grade = CompositeInvocation {
        pass: COLOR_GRADING_PASS,
        effect_index: 0,
        invocation_index: 0,
        parameters: CompositeParameters::ColorGrading(Arc::new(GradingSnapshot {
            settings: ColorGradingSettings {
                hue_shift: 45.0,
                ..Default::default()
            },
            images: [None, None],
        })),
    };
    let mut effects = vec![PlannedEffect {
        seed: false,
        index: 0,
        invocation: 0,
        id: COLOR_GRADING_PASS,
        stage: AfterToneMapping,
        output: desc,
        view_reads: Vec::new(),
        scratch: Vec::new(),
    }];
    let mut chain = PostChain {
        exposure: None,
        compact_bloom: false,
        copy_output: false,
        graph: &mut graph,
        extent,
        format: desc.format,
        view: Some(0),
        color: scene,
        last: Some(view),
    };
    chain.camera(
        CameraPostProcess {
            tone_mapping: ToneMapping::PbrNeutral,
            bloom: None,
            vignette: Some(VignetteSettings::default()),
            fade: Some(ScreenFadeSettings {
                enabled: true,
                color: crate::Color::BLACK,
                alpha: 0.25,
            }),
            sharpen_strength: 0.0,
            lens_distortion: Some(LensDistortionSettings {
                intensity: 0.4,
                ..Default::default()
            }),
            chromatic_aberration: Some(ChromaticAberrationSettings {
                intensity: 0.5,
                ..Default::default()
            }),
            film_grain: Some(FilmGrainSettings {
                intensity: 0.3,
                ..Default::default()
            }),
        },
        &mut effects,
        Some(&grade),
        |_| false,
        extent,
        (None, None),
        Some(output),
    );
    assert_eq!(chain.color, output);
    let compiled = graph
        .compile_with_reuse(PooledTextureDescriptor::can_alias)
        .unwrap();
    let pass_names: Vec<_> = compiled.passes().iter().map(|p| p.id.0).collect();
    assert_eq!(pass_names, ["test.view", "nara.composite"]);
    assert_eq!(
        compiled.slot_descriptors().len(),
        1,
        "only scene slot; 0 intermediate post-process RTs"
    );
    assert!(matches!(
        compiled.passes()[1].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Graded {
                bloom: None,
                finish: crate::gpu::post_process::CameraFinish {
                    vignette: true,
                    film_grain: true,
                    fade: true,
                },
            },
            ..
        }
    ));
}

#[test]
fn fusion_barrier_preserves_fused_head_fuses_finish_tail_and_honors_pre_grading_barrier() {
    use crate::gpu::{
        ColorGradingSettings, CompositeInvocation, CompositeParameters, FilmGrainSettings,
        GradingSnapshot, ScreenFadeSettings, VignetteSettings, post_process::CameraFinish,
    };

    let extent = Extent2d::new(16, 16).unwrap();
    let desc = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let grading_inv = |index, id| CompositeInvocation {
        pass: id,
        effect_index: index,
        invocation_index: 0,
        parameters: CompositeParameters::ColorGrading(Arc::new(GradingSnapshot {
            settings: ColorGradingSettings {
                saturation: 0.5,
                ..Default::default()
            },
            images: [None, None],
        })),
    };
    let effect_node = |id: PassId, index| PlannedEffect {
        seed: false,
        index,
        invocation: 0,
        id,
        stage: AfterToneMapping,
        output: desc,
        view_reads: Vec::new(),
        scratch: Vec::new(),
    };
    let settings = CameraPostProcess {
        vignette: Some(VignetteSettings::default()),
        film_grain: Some(FilmGrainSettings {
            intensity: 0.25,
            ..Default::default()
        }),
        fade: Some(ScreenFadeSettings {
            enabled: true,
            color: crate::Color::BLACK,
            alpha: 0.5,
        }),
        ..Default::default()
    };
    let run = |mut effects: Vec<PlannedEffect>,
               grading: Option<CompositeInvocation>,
               extra_pre: PassId| {
        let mut graph = FrameGraph::default();
        let scene = graph.transient("test.scene", desc);
        let output = graph.import("test.output");
        let view = graph.add_pass(
            PassId("test.view"),
            FrameNode::Clear(None),
            &[],
            &[scene],
            &[],
        );
        let mut chain = PostChain {
            exposure: None,
            compact_bloom: false,
            copy_output: false,
            graph: &mut graph,
            extent,
            format: desc.format,
            view: Some(0),
            color: scene,
            last: Some(view),
        };
        chain.camera(
            settings,
            &mut effects,
            grading.as_ref(),
            |e| e.id == extra_pre,
            extent,
            (None, None),
            Some(output),
        );
        let compiled = graph
            .compile_with_reuse(PooledTextureDescriptor::can_alias)
            .unwrap();
        let names: Vec<_> = compiled.passes().iter().map(|p| p.id.0).collect();
        (names, compiled)
    };
    let no_extra = PassId("");

    // Case 1: ColorGrading + FXAA -> ColorGrading fused into Graded; Vignette+FilmGrain+Fade fused into single FinishCamera.
    let (names, compiled) = run(
        vec![
            effect_node(COLOR_GRADING_PASS, 0),
            effect_node(FXAA_PASS, 1),
        ],
        Some(grading_inv(0, COLOR_GRADING_PASS)),
        no_extra,
    );
    assert_eq!(
        names,
        [
            "test.view",
            "nara.composite",
            "nara.fxaa",
            "nara.post.finish"
        ]
    );
    assert!(matches!(
        compiled.passes()[1].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Graded {
                finish: CameraFinish::NONE,
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        compiled.passes()[3].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish::ALL),
            ..
        }
    ));

    // Case 2: ColorGrading + FXAA + Outline -> Vignette+FilmGrain before outline, Fade after outline.
    let (names, compiled) = run(
        vec![
            effect_node(COLOR_GRADING_PASS, 0),
            effect_node(FXAA_PASS, 1),
            effect_node(PassId("test.outline"), 2),
        ],
        Some(grading_inv(0, COLOR_GRADING_PASS)),
        no_extra,
    );
    assert_eq!(
        names,
        [
            "test.view",
            "nara.composite",
            "nara.fxaa",
            "nara.post.finish",
            "test.outline",
            "nara.post.fade",
        ]
    );
    assert!(matches!(
        compiled.passes()[3].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish {
                vignette: true,
                film_grain: true,
                fade: false,
            }),
            ..
        }
    ));
    assert!(matches!(
        compiled.passes()[5].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish {
                vignette: false,
                film_grain: false,
                fade: true,
            }),
            ..
        }
    ));

    // Case 3: Barrier BEFORE ColorGrading -> ColorGrading stays standalone after the barrier,
    // and Vignette+FilmGrain+Fade run AFTER ColorGrading in a single FinishCamera pass.
    let (names, compiled) = run(
        vec![
            effect_node(PassId("test.barrier"), 0),
            effect_node(COLOR_GRADING_PASS, 1),
        ],
        Some(grading_inv(1, COLOR_GRADING_PASS)),
        no_extra,
    );
    assert!(matches!(
        compiled.passes()[1].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Composite {
                finish: CameraFinish::NONE,
                ..
            },
            ..
        }
    ));
    assert_eq!(
        names,
        [
            "test.view",
            "nara.composite",
            "test.barrier",
            "nara.color_grading",
            "nara.post.finish",
        ]
    );
    assert!(matches!(
        compiled.passes()[4].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish::ALL),
            ..
        }
    ));

    // Case 4: ColorGrading + SelectionOutline (no pre-finish standalone passes) ->
    // ColorGrading, Vignette, and FilmGrain fuse into nara.composite (0 intermediate finish RT),
    // followed by SelectionOutline and then Fade.
    let (names, compiled) = run(
        vec![
            effect_node(COLOR_GRADING_PASS, 0),
            effect_node(PassId("test.outline"), 1),
        ],
        Some(grading_inv(0, COLOR_GRADING_PASS)),
        no_extra,
    );
    assert_eq!(
        names,
        [
            "test.view",
            "nara.composite",
            "test.outline",
            "nara.post.fade",
        ]
    );
    assert!(matches!(
        compiled.passes()[1].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Graded {
                finish: CameraFinish {
                    vignette: true,
                    film_grain: true,
                    fade: false,
                },
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        compiled.passes()[3].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish {
                vignette: false,
                film_grain: false,
                fade: true,
            }),
            ..
        }
    ));

    // Case 5: Second ColorGrading with custom PassId -> first fuses into Graded, second stays
    // before Vignette+FilmGrain+Fade instead of running after FinishCamera.
    let custom_second = PassId("custom.second_grading");
    let (names, compiled) = run(
        vec![
            effect_node(COLOR_GRADING_PASS, 0),
            effect_node(custom_second, 1),
        ],
        Some(grading_inv(0, COLOR_GRADING_PASS)),
        custom_second,
    );
    assert!(matches!(
        compiled.passes()[1].node,
        FrameNode::PostProcess {
            step: PostProcessStep::Graded {
                finish: CameraFinish::NONE,
                ..
            },
            ..
        }
    ));
    assert_eq!(
        names,
        [
            "test.view",
            "nara.composite",
            "custom.second_grading",
            "nara.post.finish",
        ]
    );
    assert!(matches!(
        compiled.passes()[3].node,
        FrameNode::PostProcess {
            step: PostProcessStep::FinishCamera(CameraFinish::ALL),
            ..
        }
    ));
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn non_grading_composite_and_history_passes_never_fuse_or_drop() {
    use crate::gpu::{
        ColorGradingSettings, CompositeInvocation, CompositeParameters, GradingSnapshot,
        PostProcessInvocation, PostProcessPass, RenderPassContext, VignetteSettings,
    };

    struct NonGradingComposite;
    impl PostProcessPass for NonGradingComposite {
        fn overwrites_viewport(&self) -> bool {
            true
        }
        fn composite_parameters(
            &self,
            _: &World,
            _: &RenderFramePacket,
            _: PostProcessInvocation<'_>,
        ) -> Option<CompositeParameters> {
            Some(CompositeParameters::Vignette(VignetteSettings::default()))
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct HistoryGrading(Extent2d);
    impl PostProcessPass for HistoryGrading {
        fn overwrites_viewport(&self) -> bool {
            true
        }
        fn composite_parameters(
            &self,
            _: &World,
            _: &RenderFramePacket,
            _: PostProcessInvocation<'_>,
        ) -> Option<CompositeParameters> {
            Some(CompositeParameters::ColorGrading(Arc::new(
                GradingSnapshot {
                    settings: ColorGradingSettings::default(),
                    images: [None, None],
                },
            )))
        }
        fn history_textures(
            &self,
            _: &crate::ExtractedView,
        ) -> Vec<(&'static str, PooledTextureDescriptor)> {
            vec![(
                "test.history",
                PooledTextureDescriptor::target(self.0, SceneComposite::FORMAT),
            )]
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let mut world = World::new();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let viewport = crate::ViewportRect::from_extent(extent).unwrap();
    let mut views = crate::ExtractedViews::default();
    let view_id = crate::RenderViewId::try_acquire().unwrap();
    views.push(crate::ExtractedView {
        view_layers: Default::default(),
        id: view_id,
        camera_entity: world.spawn_empty().id(),
        target: crate::RenderTarget::Image(image),
        viewport,
        mapping: crate::ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(crate::Color::BLACK),
    });
    let packet = crate::build_image_render_frame_packet(
        crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        crate::RenderImagePacket::new(image, extent).unwrap(),
    )
    .unwrap()
    .unwrap();
    let mut frame = RenderInput::capture(&world, packet);
    let mut passes = RenderPassRegistry::default();
    passes
        .register_post_process(
            PassId("test.non_grading"),
            AfterToneMapping,
            NonGradingComposite,
        )
        .unwrap();
    passes
        .register_post_process(
            PassId("test.history_grading"),
            AfterToneMapping,
            HistoryGrading(extent),
        )
        .unwrap();

    let requirements = FrameRequirements::inspect(&world, &frame, &gpu, &passes);
    assert_eq!(requirements.candidates.len(), 2);
    assert!(requirements.candidates[1].history.is_some());
    requirements.capture_grading(&world, &mut frame, &gpu, &passes);
    assert!(
        frame.grading.is_empty(),
        "neither non-grading nor history-bearing passes may be captured for fusion"
    );

    // Even if a non-ColorGrading CompositeInvocation reaches PostChain::camera, it must
    // stay standalone rather than being silently dropped.
    let desc = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut graph = FrameGraph::default();
    let scene = graph.transient("test.scene", desc);
    let output = graph.import("test.output");
    let view = graph.add_pass(
        PassId("test.view"),
        FrameNode::Clear(None),
        &[],
        &[scene],
        &[],
    );
    let mut effects = vec![PlannedEffect {
        seed: false,
        index: 0,
        invocation: 0,
        id: PassId("test.non_grading"),
        stage: AfterToneMapping,
        output: desc,
        view_reads: Vec::new(),
        scratch: Vec::new(),
    }];
    let fake_non_grading = CompositeInvocation {
        pass: PassId("test.non_grading"),
        effect_index: 0,
        invocation_index: 0,
        parameters: CompositeParameters::Vignette(VignetteSettings::default()),
    };
    let mut chain = PostChain {
        exposure: None,
        compact_bloom: false,
        copy_output: false,
        graph: &mut graph,
        extent,
        format: desc.format,
        view: Some(0),
        color: scene,
        last: Some(view),
    };
    chain.camera(
        CameraPostProcess::default(),
        &mut effects,
        Some(&fake_non_grading),
        |_| false,
        extent,
        (None, None),
        Some(output),
    );
    let compiled = graph
        .compile_with_reuse(PooledTextureDescriptor::can_alias)
        .unwrap();
    let names: Vec<_> = compiled.passes().iter().map(|p| p.id.0).collect();
    assert_eq!(names, ["test.view", "nara.composite", "test.non_grading"]);
}

#[test]
fn reconstruct_only_multi_view_preserves_prior_view_and_avoids_read_only_write() {
    use crate::gpu::{
        HistoryTransactionHandle, HistoryTransactions, HistoryVersionPoolConfig,
        ReconstructionBinding, ReconstructionContext, ReconstructionHistory, ReconstructionMode,
        ReconstructionPass, ReconstructionRequirements, ReconstructionSources, RegionTexture,
        RenderPassContext, RenderViewPass, ResolvedViewPlan, TemporalExposure, TemporalViewId,
        ViewStepId,
    };

    struct SimpleView {
        id: &'static str,
        temporal: bool,
    }
    impl RenderViewPass for SimpleView {
        fn plan(
            &self,
            g: &mut ViewGraph<'_>,
            view: &crate::ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let prev = g.scene_color();
            let next = g.next_version(prev);
            let reads = if matches!(view.load, ViewLoadOp::Load) {
                vec![prev]
            } else {
                Vec::new()
            };
            let mut writes = vec![next];
            let mut sources = None;
            if self.temporal {
                let region = g.render_region();
                let depth = RegionTexture {
                    texture: g.transient(
                        GraphResourceKey::new("test", "depth"),
                        PooledTextureDescriptor::target(
                            region.allocation,
                            wgpu::TextureFormat::Depth32Float,
                        ),
                    ),
                    region,
                };
                let motion = RegionTexture {
                    texture: g.transient(
                        GraphResourceKey::new("test", "motion"),
                        PooledTextureDescriptor::target(
                            region.allocation,
                            crate::gpu::TEMPORAL_VELOCITY_FORMAT,
                        ),
                    ),
                    region,
                };
                writes.push(depth.texture);
                writes.push(motion.texture);
                sources = Some(ReconstructionSources {
                    depth,
                    motion,
                    exposure: TemporalExposure {
                        scene_pre_exposure: 1.0,
                        previous_pre_exposure: 1.0,
                        display_exposure: None,
                    },
                    previous: None,
                });
            }
            g.add_pass(PassId(self.id), ViewStepId::new(self.id), &reads, &writes);
            g.set_scene_color(next);
            if let Some(sources) = sources {
                g.set_reconstruction_sources(sources)?;
            }
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &crate::ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct BuiltinReconstruct;
    impl ReconstructionPass for BuiltinReconstruct {
        fn requirements(
            &self,
            _: &ResolvedViewPlan,
        ) -> Result<ReconstructionRequirements, WgpuRenderError> {
            Ok(ReconstructionRequirements {
                output: SceneComposite::FORMAT,
                history: Some(ReconstructionHistory {
                    color: SceneComposite::FORMAT,
                    depth: wgpu::TextureFormat::R32Float,
                    statistics: None,
                }),
                usage: wgpu::TextureUsages::empty(),
            })
        }
        fn record(
            &mut self,
            _: ReconstructionContext<'_>,
            _: ReconstructionBinding<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let extent = Extent2d::new(32, 32).unwrap();
    let full = crate::ViewportRect::from_extent(extent).unwrap();
    let half = crate::ViewportRect::new(0, 0, 16, 32).unwrap();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let mut world = World::new();

    let make_view_2d = |world: &mut World, viewport, order, load| crate::ExtractedView {
        view_layers: Default::default(),
        id: crate::RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: crate::RenderTarget::Image(image),
        viewport,
        mapping: crate::ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order,
        load,
    };
    let make_view_3d = |world: &mut World, viewport, order, load| crate::ExtractedView {
        view_layers: Default::default(),
        id: crate::RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: crate::RenderTarget::Image(image),
        viewport,
        mapping: crate::ViewMapping3d::new(nara_core::Mat4::IDENTITY)
            .unwrap()
            .into(),
        order,
        load,
    };

    let build_plan = |world: &World,
                      passes: &mut RenderPassRegistry,
                      views_list: &[crate::ExtractedView],
                      temporal_views: &[crate::RenderViewId]| {
        let mut extracted = crate::ExtractedViews::default();
        for &v in views_list {
            extracted.push(v);
        }
        let source = crate::RenderFrameSourceGeneration::try_acquire().unwrap();
        let packet = crate::build_image_render_frame_packet(
            source,
            1,
            &extracted,
            crate::RenderImagePacket::new(image, extent)
                .unwrap()
                .with_hdr()
                .with_post_process_mode(PostProcessMode::ReconstructOnly),
        )
        .unwrap()
        .unwrap();
        let mut input = RenderInput::capture(world, packet);
        let mut tx_pool = HistoryTransactions::new(gpu.epoch());
        for &v in views_list {
            let mut plan = ResolvedViewPlan::native(
                crate::ViewResolution::native(v.viewport, extent).unwrap(),
            );
            if temporal_views.contains(&v.id) {
                let tv = TemporalViewId {
                    epoch: gpu.epoch(),
                    source,
                    target: crate::RenderTarget::Image(image),
                    view_id: v.id,
                    registration_generation: 0,
                };
                let id = tx_pool
                    .reserve(
                        tv,
                        HistoryVersionPoolConfig { max_in_flight: 1 },
                        Vec::new(),
                    )
                    .unwrap();
                let handle: HistoryTransactionHandle = tx_pool.handle(id).unwrap();
                plan.reconstruction = ReconstructionMode::BuiltinTier0;
                plan.transaction = Some(handle);
            }
            input = input.with_view_plan(v.id, plan).unwrap();
        }
        let requirements = FrameRequirements::inspect(world, &input, &gpu, passes);
        FrameDeclaration::new(
            world,
            &input,
            &gpu,
            SceneComposite::FORMAT,
            passes,
            None,
            requirements,
        )
        .unwrap()
        .compile()
    };

    // (a) Prior view preserved via MergeView under ReconstructOnly when a second isolated view
    // overlays it with ViewLoadOp::Load.
    {
        let mut passes = RenderPassRegistry::default();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_2D,
                SimpleView {
                    id: "test.base_2d",
                    temporal: false,
                },
            )
            .unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_3D,
                SimpleView {
                    id: "test.overlay_3d",
                    temporal: false,
                },
            )
            .unwrap();
        let v0 = make_view_2d(&mut world, full, 0, ViewLoadOp::Clear(crate::Color::BLACK));
        let v1 = make_view_3d(&mut world, full, 1, ViewLoadOp::Load);
        let compiled = build_plan(&world, &mut passes, &[v0, v1], &[]).unwrap();
        let merge = compiled
            .graph
            .passes()
            .iter()
            .find(|p| p.id == PassId("nara.post.camera_composite"))
            .expect("MergeView must composite isolated ReconstructOnly view over prior view");
        assert!(matches!(
            merge.node,
            FrameNode::PostProcess {
                step: PostProcessStep::MergeView { blend: true },
                view: Some(1),
            }
        ));
        assert_eq!(merge.reads.len(), 2);
        assert!(
            compiled.pass_ids.contains(&PassId("test.base_2d")),
            "prior view pass must remain live in the compiled graph"
        );
    }

    // (b) ReconstructOnly View 0 ending on WriteOnce reconstruction history followed by a
    // non-isolated Load View 1 writing `color` must copy to a mutable transient and compile
    // without GraphError::ReadOnlyWrite.
    {
        let mut passes = RenderPassRegistry::default();
        passes.register_reconstruction(BuiltinReconstruct).unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_3D,
                SimpleView {
                    id: "test.main_3d",
                    temporal: true,
                },
            )
            .unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_2D,
                SimpleView {
                    id: "test.hud_2d",
                    temporal: false,
                },
            )
            .unwrap();
        let v0 = make_view_3d(&mut world, full, 0, ViewLoadOp::Clear(crate::Color::BLACK));
        let v1 = make_view_2d(&mut world, full, 1, ViewLoadOp::Load);
        let compiled = build_plan(&world, &mut passes, &[v0, v1], &[v0.id])
            .expect("downstream view writing color after WriteOnce reconstruction must compile");
        let names: Vec<_> = compiled.pass_ids.iter().map(|id| id.0).collect();
        let reconstruct_pos = names
            .iter()
            .position(|&name| name == "nara.reconstruct")
            .unwrap();
        let copy_pos = names
            .iter()
            .position(|&name| name == "nara.reconstruct.copy")
            .expect("must insert copy into mutable transient");
        let hud_pos = names
            .iter()
            .position(|&name| name == "test.hud_2d")
            .unwrap();
        assert!(reconstruct_pos < copy_pos && copy_pos < hud_pos);
    }

    // (c) ReconstructOnly View 0 ending on WriteOnce followed by a partial-viewport Clear 3D
    // View 1 must both copy to a mutable transient and merge View 1 cleanly.
    {
        let mut passes = RenderPassRegistry::default();
        passes.register_reconstruction(BuiltinReconstruct).unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_3D,
                SimpleView {
                    id: "test.split_3d",
                    temporal: true,
                },
            )
            .unwrap();
        let v0 = make_view_3d(&mut world, full, 0, ViewLoadOp::Clear(crate::Color::BLACK));
        let v1 = make_view_3d(&mut world, half, 1, ViewLoadOp::Clear(crate::Color::BLACK));
        let compiled = build_plan(&world, &mut passes, &[v0, v1], &[v0.id, v1.id])
            .expect("partial-viewport view after WriteOnce reconstruction must compile");
        assert!(compiled.pass_ids.contains(&PassId("nara.reconstruct.copy")));
        assert!(
            compiled
                .pass_ids
                .contains(&PassId("nara.post.camera_composite"))
        );
    }

    // (d) Single-view ReconstructOnly ending on WriteOnce does not emit a redundant copy pass.
    {
        let mut passes = RenderPassRegistry::default();
        passes.register_reconstruction(BuiltinReconstruct).unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::RENDER_3D,
                SimpleView {
                    id: "test.solo_3d",
                    temporal: true,
                },
            )
            .unwrap();
        let v0 = make_view_3d(&mut world, full, 0, ViewLoadOp::Clear(crate::Color::BLACK));
        let compiled = build_plan(&world, &mut passes, &[v0], &[v0.id]).unwrap();
        assert!(!compiled.pass_ids.contains(&PassId("nara.reconstruct.copy")));
    }
}

#[test]
fn reconstruct_only_spatial_propagates_downstream_copy_dst_usage() {
    use crate::gpu::{
        ReconstructionBinding, ReconstructionContext, ReconstructionMode, ReconstructionPass,
        ReconstructionRequirements, RenderPass, RenderPassContext, RenderViewPass,
        ResolvedViewPlan, ViewStepId,
    };

    struct PassView(&'static str);
    impl RenderViewPass for PassView {
        fn plan(
            &self,
            g: &mut ViewGraph<'_>,
            view: &crate::ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let prev = g.scene_color();
            let next = g.next_version(prev);
            let reads = if matches!(view.load, ViewLoadOp::Load) {
                vec![prev]
            } else {
                Vec::new()
            };
            g.add_pass(PassId(self.0), ViewStepId::new(self.0), &reads, &[next]);
            g.set_scene_color(next);
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &crate::ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct SpatialReconstruct;
    impl ReconstructionPass for SpatialReconstruct {
        fn requirements(
            &self,
            _: &ResolvedViewPlan,
        ) -> Result<ReconstructionRequirements, WgpuRenderError> {
            Ok(ReconstructionRequirements {
                output: SceneComposite::FORMAT,
                history: None,
                usage: wgpu::TextureUsages::empty(),
            })
        }
        fn record(
            &mut self,
            _: ReconstructionContext<'_>,
            _: ReconstructionBinding<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct CopyDstOverlay(bool);
    impl RenderPass for CopyDstOverlay {
        fn needs_target_copy_dst(&self) -> bool {
            self.0
        }
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop.enable = true;
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let extent = Extent2d::new(32, 32).unwrap();
    let full = crate::ViewportRect::from_extent(extent).unwrap();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let mut world = World::new();

    for needs_copy in [false, true] {
        let mut passes = RenderPassRegistry::default();
        passes.register_reconstruction(SpatialReconstruct).unwrap();
        passes
            .register_view_pass(ViewPipelineId::RENDER_3D, PassView("test.main_3d"))
            .unwrap();
        passes
            .register_view_pass(ViewPipelineId::RENDER_2D, PassView("test.hud_2d"))
            .unwrap();
        passes
            .register_view_overlay(
                crate::ViewDimension::TwoD,
                PassId("test.hud_copy_overlay"),
                CopyDstOverlay(needs_copy),
            )
            .unwrap();

        let v0 = crate::ExtractedView {
            view_layers: Default::default(),
            id: crate::RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: crate::RenderTarget::Image(image),
            viewport: full,
            mapping: crate::ViewMapping3d::new(nara_core::Mat4::IDENTITY)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(crate::Color::BLACK),
        };
        let v1 = crate::ExtractedView {
            view_layers: Default::default(),
            id: crate::RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: crate::RenderTarget::Image(image),
            viewport: full,
            mapping: crate::ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, full)
                .unwrap()
                .into(),
            order: 1,
            load: ViewLoadOp::Load,
        };
        let mut extracted = crate::ExtractedViews::default();
        extracted.push(v0);
        extracted.push(v1);
        let source = crate::RenderFrameSourceGeneration::try_acquire().unwrap();
        let packet = crate::build_image_render_frame_packet(
            source,
            1,
            &extracted,
            crate::RenderImagePacket::new(image, extent)
                .unwrap()
                .with_hdr()
                .with_post_process_mode(PostProcessMode::ReconstructOnly),
        )
        .unwrap()
        .unwrap();
        let mut input = RenderInput::capture(&world, packet);
        let mut spatial_plan =
            ResolvedViewPlan::native(crate::ViewResolution::native(full, extent).unwrap());
        spatial_plan.reconstruction = ReconstructionMode::Spatial;
        input = input.with_view_plan(v0.id, spatial_plan).unwrap();
        input = input
            .with_view_plan(
                v1.id,
                ResolvedViewPlan::native(crate::ViewResolution::native(full, extent).unwrap()),
            )
            .unwrap();

        let requirements = FrameRequirements::inspect(&world, &input, &gpu, &passes);
        let compiled = FrameDeclaration::new(
            &world,
            &input,
            &gpu,
            SceneComposite::FORMAT,
            &mut passes,
            None,
            requirements,
        )
        .unwrap()
        .compile()
        .unwrap();
        let reconstruct_pass = compiled
            .graph
            .passes()
            .iter()
            .find(|p| p.id == PassId("nara.reconstruct"))
            .expect("spatial reconstruction pass must be scheduled");
        let output_resource = reconstruct_pass.writes[0];
        let slot = compiled.graph.slot(output_resource).unwrap();
        let usage = compiled.graph.slot_descriptors()[slot].usage;
        assert_eq!(
            usage.contains(wgpu::TextureUsages::COPY_DST),
            needs_copy,
            "ReconstructOnly Spatial output must preserve downstream COPY_DST demand (needs_copy={needs_copy})"
        );
    }
}
