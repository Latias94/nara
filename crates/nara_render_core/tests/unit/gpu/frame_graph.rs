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
        extent,
        None,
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
                finish: false
            },
            ..
        }
    ));
    for pair in tail.windows(2) {
        assert_eq!(pair[0].writes[0], pair[1].reads[0]);
    }
    assert_eq!(tail[4].writes[0], target);
}
