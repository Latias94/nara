//! External implementors use only the public core ABI. No hardware adapter is needed.
use nara_render_core::{gpu::*, graph::PassId, *};
use std::{cell::Cell, rc::Rc};
use wgpu::TextureFormat as Format;

#[derive(Clone, Default)]
struct Events(
    Rc<std::cell::RefCell<Vec<Event>>>,
    Rc<Cell<Option<(HistoryTransactionId, SubmissionTicket)>>>,
);
type Event = (&'static str, HistoryTransactionId);
impl HistoryHook for Events {
    fn submitted(&mut self, id: HistoryTransactionId, ticket: SubmissionTicket) {
        self.1.set(Some((id, ticket)));
    }
    fn commit(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().push(("commit", id));
    }
    fn abort(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().push(("abort", id));
    }
    fn retire(&mut self, id: HistoryTransactionId) {
        self.0.borrow_mut().push(("retire", id));
    }
}
struct Effect(ResolvedViewPlan, Events);
impl PostProcessPass for Effect {
    fn view_scope(&self, _: &nara_ecs::World, frame: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Views(frame.views().iter().map(|v| v.id).collect())
    }
    fn history_hook(&mut self) -> Option<&mut dyn HistoryHook> {
        Some(&mut self.1)
    }
    fn plan_resolved_view(
        &self,
        _: &nara_ecs::World,
        _: &RenderFramePacket,
        _: PooledTextureDescriptor,
        _: &GpuContext,
        _: PostProcessInvocation<'_>,
        plan: Option<&ResolvedViewPlan>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        assert_eq!(plan, Some(&self.0));
        Ok(Some(Vec::new()))
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(self.resolved_view_plan(context), Some(self.0));
        assert_eq!(
            context.scene_color_dejittered(),
            self.0.reconstruction != ReconstructionMode::Spatial
        );
        assert_eq!(
            pass.read(0)?.target.extent,
            self.0.resolution.display_allocation
        );
        Ok(())
    }
}
struct Producer {
    events: Events,
    writers: bool,
    plan: ResolvedViewPlan,
}
impl RenderViewPass for Producer {
    fn history_hook(&mut self) -> Option<&mut dyn HistoryHook> {
        Some(&mut self.events)
    }
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        assert_eq!(*graph.resolved_view_plan(), self.plan);
        let region = graph.render_region();
        let color = graph.next_version(graph.scene_color());
        let mut input = |name, format| RegionTexture {
            region,
            texture: graph.transient(
                GraphResourceKey::new("test", name),
                PooledTextureDescriptor::target(region.allocation, format),
            ),
        };
        let depth = input("depth", Format::Depth32Float);
        let motion = input("motion", TEMPORAL_VELOCITY_FORMAT);
        let display_exposure = self
            .writers
            .then(|| input("display.exposure", Format::R32Float));
        let mut outputs = vec![color, depth.texture, motion.texture];
        outputs.extend(display_exposure.map(|t| t.texture));
        graph.add_pass(
            PassId("test.inputs"),
            ViewStepId::new("inputs"),
            &[],
            &outputs,
        );
        graph.set_scene_color(color);
        if self.writers {
            let mut prior = None;
            for name in ["opaque", "transparent", "oit", "clouds"] {
                let write = graph.reactive_mask_write()?;
                assert_eq!(write.previous(), prior);
                assert_ne!(Some(write.output()), prior);
                assert_eq!(
                    matches!(write, ReactiveMaskWrite::ClearZero { .. }),
                    prior.is_none()
                );
                let reads = prior.map(|p| p.texture);
                graph.add_pass(
                    PassId(name),
                    ViewStepId::new(name),
                    reads.as_slice(),
                    &[write.output().texture],
                );
                prior = Some(write.output());
                assert_eq!(graph.final_reactive_mask()?, write.output());
            }
        }
        graph.set_reconstruction_sources(ReconstructionSources {
            depth,
            motion,
            exposure: TemporalExposure {
                scene_pre_exposure: 4.,
                previous_pre_exposure: 1.,
                display_exposure,
            },
            previous: None,
        })
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(self.resolved_view_plan(context), Some(self.plan));
        if step == ViewStepId::new("inputs") {
            let metadata = ViewFrameContext3d::build(context, view, Default::default())?;
            context.publish_view_frame_context_3d(view.id, metadata);
        } else {
            assert_eq!(
                pass.has_read(REACTIVE_MASK),
                step != ViewStepId::new("opaque")
            );
            let attachment = pass.write(REACTIVE_MASK)?.target;
            assert_eq!(attachment.format, REACTIVE_MASK_FORMAT);
            let load = if pass.has_read(REACTIVE_MASK) {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            drop(begin_color_pass(
                context,
                attachment.view,
                "test.mask",
                load,
            ));
        }
        Ok(())
    }
}
struct Overlay(Rc<Cell<bool>>);
impl RenderPass for Overlay {
    fn writes_reactive_mask(&self, _: &ResolvedViewPlan) -> bool {
        true
    }
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let (mask, target) = context.overlay_reactive_mask().unwrap();
        assert!(matches!(mask, ReactiveMaskWrite::LoadMax { .. }));
        assert_eq!(target.format, REACTIVE_MASK_FORMAT);
        assert_eq!(target.extent, mask.output().region.allocation);
        drop(begin_color_pass(
            context,
            target.view,
            "test.ui.mask",
            mask.load(),
        ));
        self.0.set(true);
        Ok(())
    }
}
struct Kernel {
    events: Events,
    plan: ResolvedViewPlan,
    recorded: Rc<Cell<bool>>,
    overlay: Option<Rc<Cell<bool>>>,
}
impl ReconstructionPass for Kernel {
    fn history_hook(&mut self) -> Option<&mut dyn HistoryHook> {
        Some(&mut self.events)
    }
    fn requirements(
        &self,
        plan: &ResolvedViewPlan,
    ) -> Result<ReconstructionRequirements, WgpuRenderError> {
        assert_eq!(plan, &self.plan);
        let output = Format::Rgba16Float;
        Ok(ReconstructionRequirements {
            output,
            history: matches!(
                plan.reconstruction,
                ReconstructionMode::BuiltinTier1 | ReconstructionMode::BuiltinTier0
            )
            .then_some(ReconstructionHistory {
                color: output,
                depth: Format::R32Float,
                statistics: (plan.reconstruction == ReconstructionMode::BuiltinTier1)
                    .then_some(output),
            }),
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        })
    }
    fn record(
        &mut self,
        context: ReconstructionContext<'_>,
        b: ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        assert!(self.overlay.as_ref().is_none_or(|flag| flag.get()));
        assert_eq!(b.plan, self.plan);
        assert_eq!(b.color.target.extent.width, 8);
        assert_eq!(b.output.target.extent.width, 16);
        let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
        let mut targets = vec![color_attachment(b.output.target.view, clear, None)];
        if b.plan.reconstruction == ReconstructionMode::Spatial {
            assert!(b.temporal.is_none());
            drop(begin_raster_pass(
                context.encoder,
                "test.spatial",
                &targets,
                None,
            ));
            self.recorded.set(true);
            return Ok(());
        }
        let t = b.temporal.unwrap();
        assert_eq!(t.inputs.reactive.target.format, REACTIVE_MASK_FORMAT);
        assert_eq!(
            t.inputs.exposure.scene_pre_exposure / t.inputs.exposure.previous_pre_exposure,
            4.
        );
        assert_eq!(
            t.inputs.exposure.display_exposure.map(|e| e.target.format),
            self.overlay.is_some().then_some(Format::R32Float)
        );
        match t.history {
            ReconstructionHistoryBinding::Builtin {
                candidate,
                previous,
            } => {
                assert!(previous.is_none());
                targets.push(color_attachment(candidate.depth.target.view, clear, None));
                if let Some(stats) = candidate.statistics {
                    targets.push(color_attachment(stats.target.view, clear, None));
                }
                assert_eq!(candidate.color.target.view, b.output.target.view);
                assert_eq!(candidate.depth.target.format, Format::R32Float);
                assert_eq!(
                    candidate.statistics.map(|s| s.target.extent.width),
                    (self.plan.reconstruction == ReconstructionMode::BuiltinTier1).then_some(16)
                );
            }
            ReconstructionHistoryBinding::External => {
                assert_eq!(self.plan.reconstruction, ReconstructionMode::External(42))
            }
        }
        drop(begin_raster_pass(
            context.encoder,
            "test.reconstruction",
            &targets,
            None,
        ));
        self.recorded.set(true);
        Ok(())
    }
}
#[test]
fn graph_records_reconstruction_after_all_mask_writers_or_zero_fallback() {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    for (writers, mode) in [
        (false, ReconstructionMode::Spatial),
        (false, ReconstructionMode::BuiltinTier0),
        (false, ReconstructionMode::External(42)),
        (true, ReconstructionMode::BuiltinTier1),
    ] {
        let mut renderer = Renderer::new(gpu.clone());
        let mut world = nara_ecs::World::new();
        let id = RenderViewId::try_acquire().unwrap();
        let extent = Extent2d::new(16, 16).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut views = ExtractedViews::default();
        let rect = ViewportRect::from_extent(extent).unwrap();
        views.push(ExtractedView::from_camera(
            id,
            world.spawn_empty().id(),
            RenderLayerMask::ALL,
            RenderTarget::Image(image.image()),
            rect,
            ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
            0,
            Some(Color::BLACK),
        ));
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let packet = build_image_render_frame_packet(source, 1, &views, image)
            .unwrap()
            .unwrap();
        let mut transactions = HistoryTransactions::new(gpu.epoch());
        let view = TemporalViewId {
            source,
            view_id: id,
            registration_generation: 0,
            target: packet.temporal_target(),
            epoch: gpu.epoch(),
        };
        let transaction = transactions
            .reserve(view, HistoryVersionPoolConfig { max_in_flight: 2 }, vec![])
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let mut plan = input.view_plan(id).unwrap();
        assert!(plan.resolution.is_native());
        plan.resolution = ViewResolution::new(
            ImageRegion::full(extent).unwrap(),
            ImageRegion::full(Extent2d::new(8, 8).unwrap()).unwrap(),
        )
        .unwrap();
        plan.sampling.current.resolution = plan.resolution;
        plan.reconstruction = mode;
        plan.transaction = transactions.handle(transaction);
        let input = input.with_view_plan(id, plan).unwrap();
        let recorded = Rc::new(Cell::new(false));
        let overlay = writers.then(|| Rc::new(Cell::new(false)));
        let events = Events::default();
        let passes = renderer.passes_mut();
        passes
            .register_post_process(
                PassId("test.display"),
                PostProcessStage::BeforeToneMapping,
                Effect(plan, events.clone()),
            )
            .unwrap();
        passes
            .register_view_pass(
                ViewPipelineId::for_dimension(ViewDimension::ThreeD),
                Producer {
                    writers,
                    plan,
                    events: events.clone(),
                },
            )
            .unwrap();
        if let Some(flag) = overlay.clone() {
            passes
                .register_view_overlay(ViewDimension::ThreeD, PassId("world.ui"), Overlay(flag))
                .unwrap();
        }
        passes
            .register_reconstruction(Kernel {
                events: events.clone(),
                plan,
                recorded: recorded.clone(),
                overlay,
            })
            .unwrap();
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        let graph = report.graph_inspection(input.packet().target()).unwrap();
        assert_eq!(
            graph
                .passes
                .iter()
                .filter(|p| p.name == "nara.reactive.zero")
                .count(),
            usize::from(!writers && mode != ReconstructionMode::Spatial)
        );
        let node = graph
            .passes
            .iter()
            .find(|p| p.kind == RenderGraphPassKind::Reconstruct)
            .unwrap();
        let expected = match mode {
            ReconstructionMode::BuiltinTier1 => 3,
            ReconstructionMode::BuiltinTier0 => 2,
            _ => 1,
        };
        assert_eq!(node.writes.len(), expected);
        assert!(recorded.get());
        assert!(transactions.record(transaction));
        assert_eq!(events.1.get(), Some((transaction, report.ticket.ticket())));
        assert!(transactions.submit(transaction, report.ticket.ticket()));
        let hooks = renderer.passes_mut();
        if writers {
            assert!(transactions.commit(transaction, hooks));
        } else {
            assert!(transactions.abort(transaction, hooks));
        }
        assert!(transactions.retire(transaction, hooks));
        let trace = events.0.borrow();
        assert_eq!(
            &trace[..3],
            &[(if writers { "commit" } else { "abort" }, transaction); 3]
        );
        assert_eq!(&trace[3..], &[("retire", transaction); 3]);
    }
}

#[test]
fn zero_sharpen_skips_the_display_draw_and_both_tiers_reuse_the_candidate() {
    use nara_post_process_3d::{BuiltinReconstruction, RcasPass, prelude::TaaSettings};
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let display = ImageRegion::full(extent).unwrap();
    let render = ImageRegion::full(Extent2d::new(8, 8).unwrap()).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut world = nara_ecs::World::new();
    let camera = world.spawn(TaaSettings::default()).id();
    let mut views = ExtractedViews::default();
    let id = RenderViewId::try_acquire().unwrap();
    views.push(ExtractedView::from_camera(
        id,
        camera,
        RenderLayerMask::ALL,
        RenderTarget::Image(image.image()),
        display.active,
        ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = build_image_render_frame_packet(source, 1, &views, image)
        .unwrap()
        .unwrap();
    let view = &frame.views()[0];
    let mut pass = RcasPass::new();
    assert_eq!(pass.render_domain(), Some(RenderDomain::Display));
    let kernel = BuiltinReconstruction::new(Default::default(), nara_core::Mat4::IDENTITY);
    for mode in [
        ReconstructionMode::BuiltinTier0,
        ReconstructionMode::BuiltinTier1,
    ] {
        let mut plan = ResolvedViewPlan::native(ViewResolution::new(display, render).unwrap());
        plan.reconstruction = mode;
        let req = kernel.requirements(&plan).unwrap();
        assert_eq!(req.output, req.history.unwrap().color);
        assert!(req.usage.contains(wgpu::TextureUsages::TEXTURE_BINDING));
        for strength in [0., 0.17] {
            world
                .get_mut::<TaaSettings>(camera)
                .unwrap()
                .sharpen_strength = strength;
            pass.begin_planning();
            let draw = pass
                .plan_resolved_view(
                    &world,
                    &frame,
                    PooledTextureDescriptor::target(extent, Format::Rgba16Float),
                    &gpu,
                    PostProcessInvocation {
                        view: Some(view),
                        index: 0,
                    },
                    Some(&plan),
                )
                .unwrap();
            assert_eq!(draw.is_some(), strength > 0.);
            if draw.is_some() {
                assert!(pass.history_textures(view).is_empty());
            }
        }
    }
}
