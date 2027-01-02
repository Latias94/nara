use super::*;
use crate::gpu::{ImageProducerContext, ImageProduction, RenderGraphPassKind, begin_color_pass};

// The worker instantiates recording with () and has no path to an ECS borrow.
// Synchronous extensions keep their per-invocation preparation semantics.
pub(super) trait RecordingInputs: Copy {
    const FROZEN: bool;
    fn prepare_overlays(self, _: &mut RenderPassRegistry, _: &RenderFramePacket) {}
    fn prepare_effect(
        self,
        _: &mut dyn crate::gpu::PostProcessPass,
        _: &RenderFramePacket,
        _: crate::gpu::PostProcessInvocation<'_>,
    ) {
    }
    fn produce(
        self,
        producer: &mut dyn crate::gpu::PersistentImageProducer,
        context: &mut ImageProducerContext<'_, ()>,
    ) -> Result<ImageProduction, WgpuRenderError>;
}

#[cfg(not(target_family = "wasm"))]
impl RecordingInputs for () {
    const FROZEN: bool = true;
    fn produce(
        self,
        producer: &mut dyn crate::gpu::PersistentImageProducer,
        context: &mut ImageProducerContext<'_, ()>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        producer.record_extracted(context)
    }
}

impl RecordingInputs for &World {
    const FROZEN: bool = false;
    fn prepare_overlays(self, passes: &mut RenderPassRegistry, packet: &RenderFramePacket) {
        passes.prepare(self, packet);
    }
    fn prepare_effect(
        self,
        effect: &mut dyn crate::gpu::PostProcessPass,
        frame: &RenderFramePacket,
        invocation: crate::gpu::PostProcessInvocation<'_>,
    ) {
        effect.prepare_view(self, frame, invocation);
    }
    fn produce(
        self,
        producer: &mut dyn crate::gpu::PersistentImageProducer,
        context: &mut ImageProducerContext<'_, ()>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        let mut local = ImageProducerContext {
            world: self,
            frame: context.frame,
            image: context.image,
            gpu: context.gpu,
            encoder: context.encoder,
            #[cfg(feature = "timestamp-support")]
            timing: context.timing.as_deref_mut(),
            work: context.work,
            resources: context.resources,
            remaining: context.remaining,
            committed: context.committed,
        };
        let production = producer.record(&mut local)?;
        context.remaining = local.remaining;
        Ok(production)
    }
}

#[derive(Default)]
pub(super) struct RecordedOutputs {
    pub images: Vec<(RenderImagePacket, WgpuImageOutput)>,
    pub bindings: crate::frame::RecordedImages,
    pub allocations: HashSet<crate::gpu::GpuAllocationId>,
}
impl Renderer {
    pub(super) fn record_target(
        &mut self,
        inputs: impl RecordingInputs,
        frame: &RenderInput,
        target: Option<RenderTargetView<'_>>,
        (plan, submission): (&TargetPlan, &SubmissionBindings),
        outputs: &mut RecordedOutputs,
        recording: &mut SubmissionRecording<'_>,
    ) -> Result<(usize, usize, usize), WgpuRenderError> {
        nara_app::profile_scope!("nara.render.record");
        let images = &mut outputs.images;
        let recorded = &outputs.bindings;
        let plan = match plan {
            TargetPlan::Graph(graph) => graph,
            TargetPlan::Producer(plan) => {
                let RenderFrameTarget::Image(image) = frame.packet.target() else {
                    return Err(WgpuRenderError::InvalidTarget("producer needs an image"));
                };

                let entry = self
                    .passes
                    .producers
                    .get_mut(&image.image())
                    .expect("planned producer");
                if entry.state.verifying() {
                    let (output, _) = entry
                        .state
                        .committed
                        .as_ref()
                        .ok_or(WgpuRenderError::TargetsBusy)?;
                    output.texture_for_submission(&self.context)?;
                    images.push((image, output.clone()));
                    return Ok((0, 0, 0));
                }
                entry.state.registration = frame.packet.image_registration().cloned();
                entry.state.pending = true;
                let mut context = ImageProducerContext {
                    world: (),
                    frame: frame.packet(),
                    image,
                    gpu: &self.context,
                    encoder: recording.encoder,
                    #[cfg(feature = "timestamp-support")]
                    timing: recording.timing.as_deref_mut(),
                    work: recording.work,
                    resources: &mut self.resources,
                    remaining: *plan,
                    committed: entry.state.committed.as_ref().map(|(output, _)| output),
                };
                let production = inputs.produce(entry.producer.as_mut(), &mut context)?;
                let output = match production {
                    ImageProduction::Updated(output) => {
                        if output.producer().is_some()
                            || !output.matches_target(&self.context, image)
                            || context
                                .committed
                                .is_some_and(|old| Arc::ptr_eq(&old.0, &output.0))
                            || outputs.allocations.contains(&output.allocation_id())
                        {
                            return Err(WgpuRenderError::InvalidTarget(
                                "producer returned an invalid fresh output",
                            ));
                        }
                        output
                    }
                    ImageProduction::ReuseCommitted(output) => {
                        if context.committed != Some(&output) {
                            return Err(WgpuRenderError::InvalidTarget(
                                "image was not committed by this producer",
                            ));
                        }
                        output.texture_for_submission(&self.context)?;
                        entry.abort();
                        output
                    }
                    ImageProduction::NotReady => {
                        let output = if let Some(output) = context.committed {
                            output.texture_for_submission(&self.context)?;
                            output.clone()
                        } else {
                            let output = WgpuImageOutput::new(context.acquire_output(false)?)?;
                            drop(begin_color_pass(
                                &mut context,
                                output.native_view().ok_or(WgpuRenderError::DeviceLost)?,
                                "nara_pending_image",
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            ));
                            output
                        };
                        entry.abort();
                        output
                    }
                };
                images.push((image, output));
                return Ok((0, 0, 0));
            }
        };
        let graph = &plan.graph;
        let slots = self.resources.graph_textures(
            &self.context,
            graph.slot_descriptors(),
            recording.work,
        )?;
        let output = if target.is_none() {
            let RenderFrameTarget::Image(packet) = frame.packet.target() else {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing window attachment for frame",
                ));
            };
            let lease = self.resources.textures.acquire(
                &self.context,
                PooledTextureDescriptor::image_output(packet),
                recording.work,
            )?;
            Some((packet, WgpuImageOutput::new(lease)?))
        } else {
            None
        };
        let target = target
            .or_else(|| output.as_ref().and_then(|(_, output)| output.target()))
            .ok_or(WgpuRenderError::DeviceLost)?;
        let histories =
            plan.persistent_bindings(&mut self.resources, &self.context, recording.work)?;
        let bindings = GraphBindings::new(&histories, plan, &slots, target, submission);
        let scene_target = bindings.scene_target()?;
        let mut packet = frame.packet.clone();
        if !packet.image_inputs().is_empty() {
            crate::frame::bind_recorded_images(&mut packet, recorded);
        }
        let views = packet.views();
        let mut pipeline_frames = frame.scoped.clone();
        for scoped in pipeline_frames.values_mut() {
            if !scoped.image_inputs().is_empty() {
                crate::frame::bind_recorded_images(scoped, recorded);
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let batch = recording
            .parallel
            .then(std::sync::Mutex::<crate::gpu::frame_graph::ParallelCommandBatch>::default);
        let mut context = RenderPassContext::new(
            &self.context,
            recording.encoder,
            scene_target,
            &packet,
            recording.work,
            &mut self.resources,
        );
        context.plans = Some(&frame.plans);
        #[cfg(feature = "timestamp-support")]
        context.set_recorders(
            recording.timing.as_deref_mut(),
            recording.counters.as_deref_mut(),
        );
        #[cfg(feature = "debug-draw")]
        if recording.debug_shadows {
            context.shadow_debug = Some(crate::DebugDraw3d::default());
        }

        self.post_process.begin_target();
        #[cfg(not(target_family = "wasm"))]
        let mut worker_stats = WgpuNativeWorkStats::default();
        let recorded = record_graph_nodes(
            &mut context,
            recording.parallel,
            graph.passes(),
            |context, compiled, i| {
                let pass = bindings.pass(compiled);
                match compiled.node {
                    FrameNode::ClearTransparent => {
                        context.set_node(pass.write(0)?.target, None, None, None);
                        context.clear(Color::TRANSPARENT);
                    }
                    FrameNode::Clear(view) => {
                        let view = view.map(|index| views[index]);
                        let clear = match view.map(|view| view.load) {
                            Some(ViewLoadOp::Clear(clear) | ViewLoadOp::ClearViewport(clear)) => {
                                clear
                            }
                            _ => frame.clear,
                        };
                        context.set_node(pass.write(0)?.target, view, None, None);
                        if let Some(view) =
                            view.filter(|view| matches!(view.load, ViewLoadOp::ClearViewport(_)))
                        {
                            self.canvas.clear_viewport(
                                context,
                                frame
                                    .view_plan(view.id)
                                    .map_or(view.viewport, |p| p.resolution.render_rect),
                                clear,
                                !compiled.reads.is_empty(),
                            )?;
                        } else {
                            context.clear(clear);
                        }
                    }
                    FrameNode::View {
                        pipeline,
                        view,
                        step,
                        kind,
                        keys_start,
                        scene,
                    } => {
                        let resources = crate::gpu::ViewPassResources::new(
                            bindings.view_pass(compiled, keys_start, i),
                        );
                        #[cfg(not(target_family = "wasm"))]
                        let resources = crate::gpu::ViewPassResources {
                            commands: batch.as_ref(),
                            ..resources
                        };
                        let active = Some(views[view]);
                        match kind {
                            RenderGraphPassKind::Geometry => {
                                let key = crate::gpu::FEATURE_DEPTH;
                                let depth = if resources.has_write(key) {
                                    Some(resources.write(key)?.target)
                                } else if resources.has_read(key) {
                                    Some(resources.read(key)?.target)
                                } else {
                                    None
                                };
                                context.set_node(pass.write(0)?.target, active, depth, None);
                            }
                            RenderGraphPassKind::Fullscreen => {
                                context.set_effect_target(pass.write(0)?.target, active)
                            }
                            _ => context.set_node(bindings.bind(scene)?.target, active, None, None),
                        }
                        if let Some(scoped) = pipeline_frames.get(&pipeline) {
                            context.frame = scoped;
                        }
                        let result = self.passes.record_view(
                            context,
                            (pipeline, &views[view]),
                            step,
                            resources,
                        );
                        context.frame = &packet;
                        result?;
                    }
                    FrameNode::Reconstruct { view, index } => {
                        let view_id = views[view].id;
                        let admitted = frame
                            .view_plan(view_id)
                            .ok_or(WgpuRenderError::InvalidTarget("missing view plan"))?;
                        let identity = crate::gpu::TemporalViewId {
                            epoch: context.epoch,
                            source: packet.source_generation(),
                            target: packet.temporal_target(),
                            registration_generation: packet.image_registration().map_or_else(
                                || packet.window_generation().map_or(0, |g| g.0),
                                |r| r.generation(),
                            ),
                            view_id,
                        };
                        if admitted.transaction.is_some_and(|t| t.view() != identity) {
                            return Err(WgpuRenderError::InvalidTarget(
                                "view transaction registration changed",
                            ));
                        }
                        context.set_node(pass.write(0)?.target, Some(views[view]), None, None);
                        let binding = bindings.reconstruct(index, identity, admitted)?;
                        #[cfg(not(target_family = "wasm"))]
                        if let crate::gpu::ReconstructionMode::External(backend) =
                            admitted.reconstruction
                            && !frame.explicit_plans.contains(&view_id)
                        {
                            self.passes
                                .encode_native(
                                    context.encoder,
                                    binding,
                                    packet
                                        .virtual_time()
                                        .map_or(0., |t| t.delta_seconds().max(0.)),
                                )
                                .inspect_err(|e| {
                                    if let WgpuRenderError::External(error) = e {
                                        frame
                                            .external_retry
                                            .record_failure(identity, backend, backend, *error);
                                    }
                                })?;
                            context.mark_scene_color_dejittered();
                            return Ok(());
                        }
                        self.passes.record_reconstruction(
                            context.device,
                            context.encoder,
                            binding,
                        )?;
                        if admitted.reconstruction != crate::gpu::ReconstructionMode::Spatial {
                            context.mark_scene_color_dejittered();
                        }
                    }
                    FrameNode::ViewOverlay {
                        mask,
                        view,
                        overlay,
                        depth,
                    } => {
                        let depth = depth
                            .then(|| pass.read(1).map(|depth| depth.target))
                            .transpose()?;
                        context.set_node(
                            pass.write(0)?.target,
                            Some(views[view]),
                            depth,
                            Some(pass),
                        );
                        if let Some(index) = mask {
                            context.reactive = Some((
                                bindings.mask(index),
                                pass.write(compiled.writes.len() - 1)?.target,
                            ));
                        }
                        self.passes.record_overlay(overlay, true, context)?;
                    }
                    FrameNode::PostProcess { step, view } => {
                        context.set_node(
                            bindings.composite_target()?,
                            view.map(|index| views[index]),
                            None,
                            None,
                        );
                        self.post_process.record(
                            context,
                            step,
                            pass,
                            view.map(|index| frame.camera_post_process(index)),
                            frame.fusion.get(&i),
                        )?;
                    }
                    FrameNode::Effect {
                        index,
                        invocation,
                        view,
                    } => {
                        let render_domain = self.passes.post_processes().nth(index).is_some_and(
                            |(_, _, stage, _, pass)| {
                                stage == crate::gpu::PostProcessStage::BeforeTransparent
                                    || pass.render_domain()
                                        == Some(crate::gpu::RenderDomain::Render)
                            },
                        );
                        let active = view.map(|index| {
                            let mut v = views[index];
                            if render_domain && let Some(plan) = frame.view_plan(v.id) {
                                v.viewport = plan.resolution.render_rect;
                            }
                            v
                        });
                        context.set_effect_target(pass.write(0)?.target, active);
                        let effect = self.passes.effect_mut(index);
                        inputs.prepare_effect(
                            effect,
                            context.frame,
                            crate::gpu::PostProcessInvocation {
                                view: context.active_view(),
                                index: invocation,
                            },
                        );
                        effect.record_invocation(context, pass, invocation)?;
                    }
                    FrameNode::PresentSrgb => {
                        context.set_node(target, None, None, None);
                        self.post_process
                            .present_srgb(context, pass.read(0)?.target, target);
                    }
                    FrameNode::BlitScene => {
                        context.set_node(pass.write(0)?.target, None, None, None);
                        self.canvas.composite(
                            context,
                            pass.read(0)?,
                            frame.packet.world_canvas(),
                        )?;
                    }
                    FrameNode::Overlay(overlay) => {
                        context.set_node(pass.write(0)?.target, None, None, Some(pass));
                        self.passes.record_overlay(overlay, false, context)?;
                    }
                }
                Ok(())
            },
        )
        .and_then(|()| {
            #[cfg(not(target_family = "wasm"))]
            if let Some(batch) = &batch {
                let batch = std::mem::take(
                    &mut *crate::gpu::frame_graph::ParallelCommandBatch::lock(batch)?,
                );
                let (buffers, count, stats) = batch.finish(&mut context)?;
                recording.extra = buffers;
                recording.parallel_encoders = count;
                worker_stats = stats;
            }
            Ok((
                context.world_instances,
                context.draw_calls,
                context.ui_draws,
            ))
        });
        if recorded.is_ok() {
            #[cfg(not(target_family = "wasm"))]
            if recording.parallel {
                crate::gpu::work::merge_work_stats(recording.work, worker_stats);
            }
            images.extend(output);
        } else if let Some((_, output)) = output {
            output.0.discard();
        }
        recorded
    }
}

// A debug group cannot straddle command buffers. In a segmented target keep
// timestamps across segments and emit markers on the owner. Each worker uses
// its own balanced encoder group.
fn profiled<'a, R>(
    context: &mut RenderPassContext<'a>,
    parallel: bool,
    kind: GpuScopeKind,
    record: impl FnOnce(&mut RenderPassContext<'a>) -> R,
) -> R {
    if !parallel {
        return context.record_profiled(kind, record);
    }
    context.insert_debug_marker(kind.label());
    #[cfg(feature = "timestamp-support")]
    let index = {
        let parts = context.scope_parts();
        parts
            .timing
            .and_then(|t| t.begin_nested_scope(parts.encoder, kind))
    };
    let result = record(context);
    #[cfg(feature = "timestamp-support")]
    if let Some(index) = index {
        let parts = context.scope_parts();
        parts
            .timing
            .expect("active scope")
            .end_scope(parts.encoder, index);
    }
    result
}

fn record_graph_nodes<'a>(
    context: &mut RenderPassContext<'a>,
    parallel: bool,
    nodes: &'a [CompiledPass<FrameNode>],
    mut record: impl FnMut(
        &mut RenderPassContext<'a>,
        &'a CompiledPass<FrameNode>,
        usize,
    ) -> Result<(), WgpuRenderError>,
) -> Result<(), WgpuRenderError> {
    let mut pass_index = 0;
    let mut record_nodes = |context: &mut RenderPassContext<'a>,
                            nodes: &'a [CompiledPass<FrameNode>]| {
        for node in nodes {
            profiled(context, parallel, GpuScopeKind::Pass(node.id), |context| {
                record(context, node, pass_index)
            })?;
            pass_index += 1;
        }
        Ok::<(), WgpuRenderError>(())
    };
    profiled(
        context,
        parallel,
        GpuScopeKind::Target(context.frame.target().logical_id()),
        |context| {
            // The compiled graph can return to a view later in the same target.
            // Group contiguous nodes so the trace follows actual encoder order.
            for nodes in nodes.chunk_by(|a, b| scope_view(a.node) == scope_view(b.node)) {
                if let Some(view) = scope_view(nodes[0].node) {
                    let id = context.frame.views()[view].id;
                    profiled(context, parallel, GpuScopeKind::View(id), |context| {
                        record_nodes(context, nodes)
                    })?;
                } else {
                    record_nodes(context, nodes)?;
                }
            }
            Ok(())
        },
    )
}

fn scope_view(node: FrameNode) -> Option<usize> {
    match node {
        FrameNode::Clear(view) | FrameNode::Effect { view, .. } => view,
        FrameNode::Reconstruct { view, .. }
        | FrameNode::View { view, .. }
        | FrameNode::ViewOverlay { view, .. } => Some(view),
        FrameNode::PostProcess { view, .. } => view,
        FrameNode::ClearTransparent
        | FrameNode::PresentSrgb
        | FrameNode::BlitScene
        | FrameNode::Overlay(_) => None,
    }
}

/// Capture identity before reordering, deferred acquisition or producer reuse.
/// A submission spanning different frame keys has no single owner.
#[cfg(feature = "gpu-resource-stats")]
pub(super) fn capture_key(
    _world: &World,
    packet: &RenderFramePacket,
) -> Option<nara_telemetry::FrameKey> {
    use nara_telemetry::{FrameKey, FrameSource};
    let source = packet.source_generation();
    if let Some((_generation, _index)) = packet.runtime_frame_identity() {
        return nara_app::with_telemetry!(
            {
                _world
                    .get_resource::<nara_app::RuntimeTelemetry>()?
                    .display_key(_generation.get(), _index)
            },
            None
        );
    }
    let current: Option<FrameKey> = nara_app::with_telemetry!(
        {
            _world
                .get_resource::<nara_app::RuntimeTelemetry>()
                .and_then(|t| t.frame)
        },
        None
    );
    let generation = source.independent_generation()?;
    Some(FrameKey {
        session_epoch: current.map_or(generation, |k| k.session_epoch),
        source: FrameSource::Independent(generation),
        sequence: packet.frame_index(),
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn parallel_threshold_and_mode_are_sampled_per_submission() {
    use crate::{
        ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderViewId, ViewMapping2d,
        ViewPipelineId, ViewportRect, build_image_render_frame_packet,
        gpu::{RenderViewPass, ViewGraph, ViewPassResources, ViewStepId},
        graph::PassId,
    };
    use nara_render_settings::RenderThreadingConfig;
    struct Commands(usize);
    impl RenderViewPass for Commands {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.camera"),
                ViewStepId::new("camera"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
            Ok(())
        }
        fn record(
            &mut self,
            ctx: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: ViewStepId,
            resources: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            let device = ctx.device.clone();
            let count = self.0;
            resources.record_view_commands(
                ctx,
                "test.commands",
                ctx.frame.views().len(),
                count,
                |tasks| {
                    nara_app::tasks::compute_pool().scope(|scope| {
                        for task in tasks {
                            scope.spawn(async move { task() });
                        }
                    });
                },
                move |encoder| {
                    let layout =
                        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                            label: Some("nara_test_worker_layout"),
                            entries: &[],
                        });
                    let _group =
                        crate::gpu::bind_group(&device, "nara_test_worker_group", &layout, &[]);
                    for _ in 0..count {
                        encoder.insert_debug_marker("test.command");
                    }
                    Ok(0)
                },
            )
        }
    }
    for draws in [1, 16] {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
        let mut renderer =
            Renderer::new(GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap());
        let mut world = World::new();
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_2D, Commands(draws))
            .unwrap();
        let extent = Extent2d::new(8, 8).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let mut views = ExtractedViews::default();
        for order in 0..2 {
            views.push(ExtractedView {
                view_layers: Default::default(),
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: world.spawn_empty().id(),
                target: RenderTarget::Image(image.image()),
                order,
                viewport,
                mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                    .unwrap()
                    .into(),
                load: ViewLoadOp::Clear(Color::BLACK),
            });
        }
        let packet = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let input = RenderInput::capture(&world, packet);
        for mode in [
            RenderThreadingMode::SingleThreaded,
            RenderThreadingMode::SameFrameParallel,
            RenderThreadingMode::Pipelined,
        ] {
            world.insert_resource(RenderThreadingConfig::new(mode));
            let (_, report) = renderer.render_to_image(&world, &input).unwrap();
            #[cfg(feature = "gpu-resource-stats")]
            assert_eq!(report.work.created_other_bind_group_calls, 2);
            let status = report.threading_status;
            assert_eq!(status.requested, mode);
            assert_eq!(
                status.parallel_encoders,
                if draws == 16 && mode == RenderThreadingMode::SameFrameParallel {
                    2
                } else {
                    1
                }
            );
            assert_eq!(
                status.fallback_reason,
                match mode {
                    RenderThreadingMode::Pipelined =>
                        Some(RenderThreadingFallback::MainThreadPassRequired),
                    RenderThreadingMode::SameFrameParallel if draws < 16 =>
                        Some(RenderThreadingFallback::BelowParallelThreshold),
                    _ => None,
                }
            );
            renderer.poll_gpu().unwrap();
            renderer.check_errors().unwrap();
        }
        let mut builder = crate::RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            2,
            &views,
        );
        builder.add_image(image);
        let frame = builder.build().unwrap();
        assert!(!renderer.passes().supports_pipelined_execution());
        renderer
            .passes_mut()
            .enable_pipelined_view_pass::<Commands>(ViewPipelineId::RENDER_2D)
            .unwrap();
        let job = renderer
            .extract_pipelined_frame(&world, &frame, &[])
            .unwrap();
        let mut foreign = Renderer::new(renderer.context().clone());
        assert!(matches!(
            foreign.execute_extracted_frame(job),
            Err(WgpuRenderError::StaleExtraction)
        ));
        let job = renderer
            .extract_pipelined_frame(&world, &frame, &[])
            .unwrap();
        let transfer = renderer.into_thread_renderer();
        let (transfer, mut output) = std::thread::spawn(move || {
            let mut renderer = transfer.unpack();
            let output = renderer.execute_extracted_frame(job).unwrap();
            (renderer.into_thread_renderer(), output)
        })
        .join()
        .unwrap();
        let mut renderer = transfer.unpack();
        renderer
            .finish_pipelined_output(&mut world, &mut output)
            .unwrap();
        assert_eq!(
            output.report.threading_status.effective,
            RenderThreadingMode::Pipelined
        );
        assert_eq!(output.report.threading_status.pipelined_depth, 1);
        assert_eq!(output.images.len(), 1);
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        use crate::gpu::post_process::{
            PostProcessPass, PostProcessPassTransfer, PostProcessStage, transfer_post_process,
        };
        struct Effect;
        impl PostProcessPass for Effect {
            fn pipelined_transfer(&self) -> Option<PostProcessPassTransfer> {
                Some(transfer_post_process::<Self>)
            }
            fn record(
                &mut self,
                _: &mut RenderPassContext<'_>,
                _: crate::gpu::GraphPass<'_>,
            ) -> Result<(), WgpuRenderError> {
                panic!("stale effect recorded")
            }
        }
        let id = crate::graph::PassId("test.effect");
        renderer
            .passes_mut()
            .register_post_process(id, PostProcessStage::AfterToneMapping, Effect)
            .unwrap();
        let job = renderer
            .extract_pipelined_frame(&world, &frame, &[])
            .unwrap();
        renderer.passes_mut().remove_post_process(id).unwrap();
        assert!(matches!(
            renderer.execute_extracted_frame(job),
            Err(WgpuRenderError::StaleExtraction)
        ));
        renderer
            .passes_mut()
            .remove_view_pass(ViewPipelineId::RENDER_2D)
            .unwrap();
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_2D, Commands(draws))
            .unwrap();
        assert!(!renderer.passes().supports_pipelined_execution());
    }
}
