use super::*;

/// One texture for each image output or exclusive slot, plus the largest working set of
/// each reusable descriptor across the sequential target graphs.
#[derive(Default)]
struct SubmissionLeases {
    backing_bytes: u64,
    reusable: HashMap<PooledTextureDescriptor, usize>,
    required: HashMap<PooledTextureDescriptor, usize>,
    count: usize,
}

impl SubmissionLeases {
    fn include_target(&mut self, slots: &[PooledTextureDescriptor], memoryless: bool) {
        self.required.clear();
        for slot in slots {
            let descriptor = slot.normalized();
            if descriptor.can_alias() {
                let needed = self.required.entry(descriptor).or_default();
                *needed += 1;
                let peak = self.reusable.entry(descriptor).or_default();
                if *needed <= *peak {
                    continue;
                }
                *peak = *needed;
            }
            self.count += 1;
            self.backing_bytes = self
                .backing_bytes
                .saturating_add(descriptor.backing_bytes(memoryless));
        }
    }
}

use crate::gpu::cache::AttachmentBudget;

#[test]
fn graph_and_history_reservations_reduce_the_shared_attachment_budget() {
    let mut budget = AttachmentBudget::new(32 << 20, 6 << 20);
    budget.history = 2 << 20;
    let layer = 1280 * 1280 * 8;
    assert!(2 * layer < budget.limit);
    budget.charge(layer).unwrap();
    let remaining = (24 << 20) - layer;
    assert_eq!(budget.remaining(), remaining);
    assert!(
        matches!(budget.charge(layer), Err(WgpuRenderError::ByteBudget { requested, used, limit, .. }) if requested == layer && used == (8 << 20) + layer && limit == 32 << 20)
    );
    budget.charge(remaining).unwrap();
    assert_eq!(budget.remaining(), 0);
    assert!(budget.charge(1).is_err());
}

type OwnedAttachment = (wgpu::TextureView, wgpu::TextureFormat, Extent2d);

/// All data and attachment views needed to encode one validated submission.
pub struct ExtractedPipelinedFrame {
    renderer: Arc<()>,
    epoch: crate::gpu::GpuEpoch,
    pass_revision: u64,
    extraction: NonZeroU64,
    jobs: Vec<(RenderInput, Option<OwnedAttachment>)>,
    active_plans: Vec<TargetPlan>,
    attachment_budget: Option<AttachmentBudget>,
    submission_plan: SubmissionPlan,
    prepare_overlays: bool,
    commit_empty: bool,
    needs_fresh_extraction: HashSet<RenderTarget>,
    world_id: nara_ecs::bevy_ecs::world::WorldId,
    requested: RenderThreadingMode,
    #[cfg(feature = "timestamp-support")]
    profiling: (bool, bool, bool),
    #[cfg(feature = "debug-draw")]
    debug_shadows: bool,
    work: WgpuNativeWorkStats,
}
impl Renderer {
    pub(super) fn submit(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        frame: Option<&RenderFrame>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let mut prewarm = None;
        let (output, ()) = self.submit_with_acquire::<(), WgpuRenderError>(
            world,
            jobs,
            frame,
            None,
            (None, &mut prewarm),
            |_, _| Ok(()),
        )?;
        output.ok_or(WgpuRenderError::InvalidTarget("missing render submission"))?
    }

    pub(super) fn submit_with_acquire<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        frame: Option<&RenderFrame>,
        selected_images: SelectedImages<'_>,
        prewarm_slice: PrewarmSlice<'_, '_>,
        acquire: impl FnOnce(&crate::gpu::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<RenderFrameOutput, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        let (prepared, acquired) = self.prepare_with_acquire(
            world,
            jobs,
            frame,
            selected_images,
            prewarm_slice,
            |owner, needed| acquire(&owner, needed),
        )?;
        let mut output =
            prepared.map(|prepared| prepared.and_then(|job| self.run_prepared(job, world)));
        if let Some(Ok(frame)) = &mut output
            && let Err(error) = self.finish_submission(world, frame, false)
        {
            output = Some(Err(error));
        }
        Ok((output, acquired))
    }

    /// Extracts an image frame or a set of already acquired window attachments.
    #[cfg(not(target_family = "wasm"))]
    pub fn extract_pipelined_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
    ) -> Result<ExtractedPipelinedFrame, WgpuRenderError> {
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        for (input, slot) in inputs.iter().zip(window_slots(frame, windows, |e| e.0)) {
            let attachment = match input.packet.target() {
                RenderFrameTarget::Image(_) => None,
                RenderFrameTarget::Window(_) => {
                    let &(_, view) =
                        slot.ok_or(WgpuRenderError::InvalidTarget("missing window attachment"))?;
                    self.validate_attachment(input, view)?;
                    Some(JobTarget::Attached(view))
                }
            };
            jobs.push((input, attachment));
        }
        let (result, ()) = self.prepare_with_acquire::<(), WgpuRenderError>(
            world,
            &jobs,
            Some(frame),
            None,
            (None, &mut None),
            |_, _| Ok(()),
        )?;
        let job = result.ok_or(WgpuRenderError::TargetsBusy)??;
        self.freeze_passes(world, &job)?;
        Ok(job)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn freeze_passes(
        &mut self,
        world: &World,
        job: &ExtractedPipelinedFrame,
    ) -> Result<(), WgpuRenderError> {
        if !self.passes.supports_pipelined_execution()
            || job.requested != RenderThreadingMode::Pipelined
        {
            self.extraction = None;
            self.passes.finish_frame_extraction(false);
            return Err(self.abort_pre_record_error(WgpuRenderError::InvalidTarget(
                "frame requires main thread",
            )));
        }
        // View extraction (including begin_frame and extract) ran during planning,
        // before surface acquisition. Freeze only the admitted recording inputs here.
        self.passes.begin_overlays();
        for ((input, _), plan) in job.jobs.iter().zip(&job.active_plans) {
            if let TargetPlan::Producer(_) = plan {
                if let RenderFrameTarget::Image(image) = input.packet.target()
                    && let Some(entry) = self.passes.producers.get_mut(&image.image())
                {
                    entry.producer.extract(world, input.packet());
                }
                continue;
            }
            self.passes
                .for_each_overlay(input.packet(), |pass| pass.freeze(world, input.packet()));
            if let Some(graph) = plan.graph() {
                for pass in graph.graph.passes() {
                    if let FrameNode::Effect {
                        index,
                        invocation,
                        view,
                    } = pass.node
                    {
                        self.passes.effect_mut(index).prepare_view(
                            world,
                            input.packet(),
                            crate::gpu::PostProcessInvocation {
                                view: view.map(|i| &input.packet.views()[i]),
                                index: invocation,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn execute_extracted_frame(
        &mut self,
        job: ExtractedPipelinedFrame,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let output = self.run_prepared(job, ())?;
        self.unpublished = Some((
            output.report.submitted,
            output
                .report
                .targets
                .iter()
                .map(|t| t.packet.clone())
                .collect(),
        ));
        Ok(output)
    }

    pub fn finish_pipelined_output(
        &mut self,
        world: &mut World,
        output: &mut RenderFrameOutput,
    ) -> Result<(), WgpuRenderError> {
        self.finish_submission(world, output, true)?;
        self.publish_telemetry(world);
        Ok(())
    }

    pub(super) fn finish_submission(
        &mut self,
        world: &World,
        output: &mut RenderFrameOutput,
        pipelined: bool,
    ) -> Result<(), WgpuRenderError> {
        let report = &output.report;
        let owns = Arc::ptr_eq(&report.owner, &self.identity);
        let pending = owns
            && self
                .unpublished
                .as_ref()
                .is_some_and(|(ticket, _)| *ticket == report.submitted);
        if !owns
            || pipelined != pending
            || report.world != world.id()
            || report.revision != self.pass_revision
            || self.context.is_lost()
            || report.submitted.epoch != self.context.epoch()
            || report.submitted != report.ticket.ticket()
            || matches!(
                report.ticket.status(),
                crate::gpu::GpuWorkStatus::Failed | crate::gpu::GpuWorkStatus::Cancelled
            )
            || report.bindings.as_ref().is_none_or(|bindings| {
                bindings.len() != output.images.len()
                    || bindings
                        .iter()
                        .zip(&output.images)
                        .any(|((a, x), (b, y))| a != b || !Arc::ptr_eq(&x.0, &y.0))
            })
        {
            if pending {
                self.cancel_extraction();
            }
            if output.report.bindings.take().is_some() {
                for target in &mut output.report.targets {
                    target.publication = Publication::Rejected;
                }
            }
            return Err(WgpuRenderError::StaleSubmission);
        }
        if pending {
            self.unpublished = None;
        }
        let bindings = output
            .report
            .bindings
            .take()
            .ok_or(WgpuRenderError::StaleSubmission)?;
        let mut rejected = HashSet::new();
        let mut published = HashSet::new();
        for target in &mut output.report.targets {
            let packet = &target.packet;
            if !registration_matches(world, packet)
                || !packet
                    .image_inputs()
                    .iter()
                    .all(|id| published.contains(id))
            {
                output
                    .report
                    .needs_fresh_extraction
                    .insert(packet.target().logical_id());
                rejected.insert(packet.temporal_target());
                target.publication = Publication::Rejected;
                self.passes.finish_unpresented_target(packet, true);
                continue;
            }
            if let RenderFrameTarget::Image(image) = packet.target()
                && packet.presentation_window().is_none()
            {
                published.insert(image.image());
            }
            target.publication = if packet.presentation_window().is_some() {
                Publication::AwaitingPresentation
            } else {
                Publication::Published
            };
        }

        if !rejected.is_empty() {
            self.resources
                .retire_history(|target| rejected.contains(&target));
        }
        self.passes.begin_publication(&published);
        for target in output
            .report
            .targets
            .iter()
            .filter(|target| target.publication != Publication::Rejected)
        {
            let image = target.image_output.map(|index| &bindings[index].1);
            self.passes.on_submitted(world, &target.packet, image);
        }
        self.prune_image_presentations(world);
        #[cfg(feature = "gpu-resource-stats")]
        {
            self.threading_status = output.report.threading_status;
            self.material_submission = MaterialSubmissionStats::default();
            if let Some(pass) = self.passes.view_renderer(crate::ViewPipelineId::RENDER_3D) {
                for target in &output.report.targets {
                    let id = target.packet.target().logical_id();
                    let mut views = target
                        .packet
                        .views()
                        .iter()
                        .filter(|view| view.mapping_3d().is_some())
                        .peekable();
                    if let Some(view) = views.peek() {
                        self.mesh_view = Some((id, view.id));
                    }
                    if let Some(provider) = self.material_provider {
                        profile::add_target(
                            &mut self.material_submission,
                            views.filter_map(|view| provider(pass, id, view.id)),
                        );
                    }
                }
            }
            self.native_work = Some((output.report.ticket.ticket(), output.report.work));
        }
        Ok(())
    }
    pub fn mark_sync_barrier(&mut self, output: &mut RenderFrameOutput) {
        if !cfg!(target_family = "wasm")
            && output.report.threading_status.requested == RenderThreadingMode::Pipelined
        {
            output.report.threading_status = RenderThreadingStatus::single_threaded(
                RenderThreadingMode::Pipelined,
                Some(RenderThreadingFallback::SyncBarrierRequested),
            );
            #[cfg(feature = "gpu-resource-stats")]
            {
                self.threading_status = output.report.threading_status;
            }
        }
    }
    pub(super) fn prepare_with_acquire<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        frame: Option<&RenderFrame>,
        selected_images: SelectedImages<'_>,
        prewarm_slice: PrewarmSlice<'_, '_>,
        acquire: impl FnOnce(crate::gpu::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<ExtractedPipelinedFrame, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        self.cancel_extraction();
        if let Err(error) = self.check_errors() {
            return Ok((Some(Err(error)), A::default()));
        }
        for (input, _) in jobs {
            if let RenderFrameTarget::Window(window) = input.packet.target() {
                let pixels = u64::from(window.resolution.physical_width)
                    * u64::from(window.resolution.physical_height);
                self.surface_pixels.insert(window.id, pixels);
            }
        }
        self.update_memory_pressure(world);
        let _pressure =
            PressureScope(EXTRACTION_PRESSURE.replace(Some((world.id(), self.pressure.effective))));
        self.prune_image_presentations(world);
        #[cfg(feature = "timestamp-support")]
        if self.timestamp_policy
            && self.counters.is_none()
            && world
                .get_resource::<crate::gpu::GpuProfilerConfig>()
                .is_some_and(crate::gpu::GpuProfilerConfig::uses_counters)
        {
            match GpuCounterPool::new(&self.context) {
                Ok(pool) => self.counters = Some(pool),
                Err(error) => return Ok((Some(Err(error)), A::default())),
            }
        }
        let submission_id = match next_presentation_id() {
            Ok(id) => id,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        let context = self.context.clone();
        let owner = match context.owner() {
            Ok(owner) => owner,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        if let Err(error) = context.collect(&owner) {
            return Ok((Some(Err(error)), A::default()));
        }
        #[cfg(feature = "gpu-resource-stats")]
        let native_work = crate::gpu::work::FrameWorkScope::begin(context.device());
        let frames: Vec<_> = frame.map_or_else(
            || jobs.iter().map(|(input, _)| input.packet()).collect(),
            |frame| frame.packets().iter().collect(),
        );
        {
            nara_app::profile_scope!("nara.render.prepare");
            self.passes
                .begin_frame_extraction(&self.context, world, &frames, frame.is_some());
        }
        let encoded = self.plan_submission(
            world,
            jobs,
            (frame.is_some(), frames.is_empty(), submission_id),
            (selected_images, prewarm_slice),
            (&context, owner),
            acquire,
        );
        let (result, acquired) = match encoded {
            Ok(pair) => pair,
            Err(error) => {
                self.passes.finish_frame_extraction(false);
                return Err(error);
            }
        };

        if !matches!(result, Some(Ok(_))) {
            self.passes.finish_frame_extraction(false);
        }
        #[cfg(feature = "gpu-resource-stats")]
        let result = result.map(|result| {
            result.map(|mut job| {
                native_work.collect(&mut job.work);
                job
            })
        });
        Ok((result, acquired))
    }
    fn prune_image_presentations(&mut self, world: &World) {
        let mut retired = HashSet::new();
        self.passes.prune_image_presentations(world, |image| {
            retired.insert(RenderTarget::Image(image));
        });
        if !retired.is_empty() {
            self.resources
                .retire_history(|target| retired.contains(&target));
        }
    }

    fn plan_submission<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        (prepare_overlays, commit_empty, submission_id): (bool, bool, NonZeroU64),
        (selected_images, (prewarm_budget, prewarm)): (SelectedImages<'_>, PrewarmSlice<'_, '_>),
        (context, owner): (&GpuContext, crate::gpu::work::GpuBoundary<'_>),
        acquire: impl FnOnce(crate::gpu::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<ExtractedPipelinedFrame, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        let mut requirements =
            self.inspect_requirements(world, jobs.iter().map(|(input, _)| *input));
        let order = match self.resolve_frame_image_order(
            world,
            jobs.iter().map(|(input, _)| input.packet()),
            &requirements,
        ) {
            Ok(order) => order,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        let ordered_inputs = order.map(|order| {
            order
                .into_iter()
                .map(|(index, images)| {
                    let mut input = jobs[index].0.clone();
                    input.packet = input.packet.with_image_inputs(images);
                    (index, input)
                })
                .collect::<Vec<_>>()
        });
        let reordered_jobs = ordered_inputs.as_ref().map(|inputs| {
            inputs
                .iter()
                .map(|(index, input)| (input, jobs[*index].1))
                .collect::<Vec<_>>()
        });
        let jobs = reordered_jobs.as_deref().unwrap_or(jobs);
        let mut needs_fresh_extraction = HashSet::new();
        if selected_images.is_none() {
            let mut ready = HashSet::with_capacity(jobs.len());
            for (input, _) in jobs {
                if let Some(&missing) = input
                    .packet
                    .image_inputs()
                    .iter()
                    .find(|id| !ready.contains(*id))
                {
                    return Ok((
                        Some(Err(WgpuRenderError::IncompleteImage(missing))),
                        A::default(),
                    ));
                }
                if let RenderFrameTarget::Image(image) = input.packet.target() {
                    ready.insert(image.image());
                }
                if let RenderFrameTarget::Image(image) = input.packet.target()
                    && !registration_matches(world, input.packet())
                {
                    return Ok((
                        Some(Err(WgpuRenderError::IncompleteImage(image.image()))),
                        A::default(),
                    ));
                }
            }
        }
        let filtered_jobs = selected_images
            .map(|images| retry_jobs(world, jobs, images, &mut needs_fresh_extraction));
        let jobs = filtered_jobs.as_deref().unwrap_or(jobs);
        for (input, target) in jobs {
            if target.is_none()
                && let Err(error) = self.validate_extent(input, input.packet.target().extent())
            {
                return Ok((Some(Err(error)), A::default()));
            }
        }

        let jobs: Vec<_> = jobs
            .iter()
            .map(|&(frame, target)| {
                let mut frame = frame.clone();
                frame.packet.set_submission(
                    submission_id,
                    crate::frame::PresentationEpoch::new(Arc::downgrade(
                        context.unavailable_signal(),
                    ))
                    .with_gpu_epoch(context.epoch().nonzero())
                    .with_window_generation(
                        frame.packet.presentation_window().and_then(|window| {
                            let state = world
                                .get_resource::<nara_window::LifecycleStateMachine>()?
                                .window(window.id)?;
                            Some((
                                state.generation.get(),
                                state.surface_generation,
                                state.geometry_revision,
                            ))
                        }),
                    ),
                );
                (frame, target)
            })
            .collect();
        let frames: Vec<_> = jobs.iter().map(|(frame, _)| frame.packet()).collect();
        self.passes.begin_view_frame(world, &frames);
        let mut leases = SubmissionLeases::default();
        // Validate every graph, submission field update, and the combined lease budget before
        // acquiring any swapchain surface texture, preparing overlays, or recording commands.
        self.plans.ensure_capacity(jobs.len());
        let plans = (|| {
            nara_app::profile_scope!("nara.render.plan");
            context.callbacks().check_submission_capacity()?;
            let submission = self.passes.plan_submission(world, &frames)?;
            leases.backing_bytes =
                submission.check_updates(&mut self.resources, world.id(), context.epoch())?;
            let mut plans = Vec::with_capacity(jobs.len());
            for (frame, target) in &jobs {
                let format = match target {
                    Some(JobTarget::Attached(view)) => view.format,
                    Some(JobTarget::Deferred { format, .. }) => *format,
                    None => match frame.packet.target() {
                        RenderFrameTarget::Image(image) => WgpuImageOutput::format_for(image),
                        RenderFrameTarget::Window(_) => WgpuImageOutput::FORMAT,
                    },
                };
                let plan = self.compile_target_plan(
                    world,
                    frame,
                    format,
                    Some(&submission),
                    requirements
                        .remove(&frame.packet().target().logical_id())
                        .ok_or(WgpuRenderError::InvalidTarget("missing frame requirements"))?,
                )?;
                match &plan {
                    TargetPlan::Graph(graph) => {
                        if target.is_none() {
                            let RenderFrameTarget::Image(image) = frame.packet.target() else {
                                return Err(WgpuRenderError::InvalidTarget(
                                    "missing window attachment for frame",
                                ));
                            };
                            let output = PooledTextureDescriptor::image_output(image);
                            leases.backing_bytes = leases
                                .backing_bytes
                                .saturating_add(output.backing_bytes(false));
                            leases.count += 1;
                        }
                        leases.include_target(
                            graph.graph.slot_descriptors(),
                            context.memoryless_attachments(),
                        );
                    }
                    TargetPlan::Producer(plan) => {
                        leases.backing_bytes =
                            leases.backing_bytes.saturating_add(plan.new_lease_bytes);
                        leases.count = leases
                            .count
                            .checked_add(plan.new_leases)
                            .ok_or(WgpuRenderError::Capacity("image producer leases"))?;
                        self.resources.textures.check_available(leases.count)?;
                    }
                }
                plans.push(plan);
            }
            let budget = self.effective_memory_budget(world);
            self.resources
                .admit_submission_bytes(leases.backing_bytes, budget.max_active_texture_bytes)?;
            self.resources.textures.check_available(leases.count)?;
            self.resources.plan_history(
                context,
                world.id(),
                plans
                    .iter()
                    .filter_map(TargetPlan::graph)
                    .flat_map(|plan| &plan.declaration.history),
            )?;
            let attachments = self.resources.images.attachments.clone();
            Ok((submission, plans, attachments))
        })();
        let (submission_plan, plans, attachment_budget) = match plans {
            Ok(plans) => plans,
            Err(error) => {
                return Ok((Some(Err(self.abort_pre_record_error(error))), A::default()));
            }
        };
        if let Some(budget) = prewarm_budget {
            let progress = match crate::gpu::prewarm::run_slice(budget, || {
                self.passes.step_startup_prewarm(context, Some(1))
            }) {
                Ok(progress) => progress,
                Err(err) => {
                    return Ok((Some(Err(self.abort_pre_record_error(err))), A::default()));
                }
            };
            if let Some(state) = progress.filter(|state| state.blocking != 0) {
                *prewarm = Some(state);
                self.passes.abort_frame();
                return Ok((None, A::default()));
            }
        }
        if let Err(error) = self.passes.prepare_draw_pipelines(context) {
            return Ok((Some(Err(self.abort_pre_record_error(error))), A::default()));
        }
        let needed: Vec<WindowId> = jobs
            .iter()
            .filter_map(|(_, target)| match *target {
                Some(JobTarget::Deferred { window, .. }) => Some(window),
                _ => None,
            })
            .collect();
        let acquired = match acquire(owner, &needed) {
            Ok(acquired) => acquired,
            Err(error) => {
                self.passes.abort_frame();
                return Err(error);
            }
        };
        let views = acquired.create_views();
        let mut active_jobs = Vec::with_capacity(jobs.len());
        let mut active_plans = Vec::with_capacity(plans.len());
        for ((frame, target), plan) in jobs.into_iter().zip(plans) {
            let resolved = match target {
                None => Some(None),
                Some(JobTarget::Attached(view)) => Some(Some(view)),
                Some(JobTarget::Deferred { window, .. }) => {
                    A::target_view(&views, window).map(Some)
                }
            };
            if let Some(view) = resolved {
                active_jobs.push((frame, view));
                active_plans.push(plan);
            } else {
                self.passes.finish_unpresented_target(frame.packet(), false);
            }
        }
        if active_jobs.is_empty() && !commit_empty {
            self.passes.abort_frame();
            drop(active_jobs);
            drop(views);
            return Ok((None, acquired));
        }
        #[cfg(feature = "gpu-resource-stats")]
        let requested = profile::serial_status(world).requested;
        #[cfg(not(feature = "gpu-resource-stats"))]
        let requested = world
            .get_resource::<nara_render_settings::RenderThreadingConfig>()
            .copied()
            .unwrap_or_default()
            .mode;
        #[cfg(feature = "timestamp-support")]
        let profiling = world.get_resource::<crate::gpu::GpuProfilerConfig>();
        #[cfg(feature = "timestamp-support")]
        let profiling = {
            let pass_profiling = profiling.is_some_and(|config| config.pass_profiling)
                || nara_app::with_telemetry!(
                    {
                        world
                            .get_resource::<nara_app::RuntimeTelemetry>()
                            .is_some_and(|t| t.frame.is_some())
                    },
                    false
                );
            #[cfg(feature = "render-diagnostics")]
            let pass_profiling = pass_profiling
                || world
                    .get_resource::<crate::gpu::RenderDiagnostics>()
                    .is_some_and(crate::gpu::RenderDiagnostics::is_enabled);
            (
                pass_profiling,
                profiling.is_some_and(|c| c.scope_profiling),
                profiling.is_some_and(crate::gpu::GpuProfilerConfig::uses_counters),
            )
        };
        self.resources
            .images
            .set_asset_source(world.get_resource::<RuntimeAssetSource>());
        self.resources.scope_history(world.id());

        for (frame, _) in &mut active_jobs {
            if let Some(registration) = frame.packet.image_registration_mut() {
                registration.bind_presentation_to_epoch(context.unavailable_signal());
            }

            frame.routes = frame
                .packet
                .views()
                .iter()
                .map(|v| v.pipeline(world))
                .collect();
            if frame
                .routes
                .iter()
                .any(|route| Some(route) != frame.routes.first())
            {
                for &route in &frame.routes {
                    frame
                        .scoped
                        .entry(route)
                        .or_insert_with(|| frame.packet.for_pipeline(world, route).into_owned());
                }
            }
        }
        let jobs = active_jobs
            .into_iter()
            .map(|(input, target)| {
                (
                    input,
                    target.map(|view| (view.view.clone(), view.format, view.extent)),
                )
            })
            .collect();
        drop(views);
        self.extraction = Some(submission_id);
        Ok((
            Some(Ok(ExtractedPipelinedFrame {
                renderer: self.identity.clone(),
                epoch: context.epoch(),
                pass_revision: self.pass_revision,
                extraction: submission_id,
                jobs,
                active_plans,
                attachment_budget,
                submission_plan,
                prepare_overlays,
                commit_empty,
                needs_fresh_extraction,
                world_id: world.id(),
                requested,
                #[cfg(feature = "timestamp-support")]
                profiling,
                #[cfg(feature = "debug-draw")]
                debug_shadows: world
                    .get_resource::<crate::gpu::DebugDrawLayers>()
                    .is_some_and(|layers| layers.shadow_frustums),
                work: WgpuNativeWorkStats::default(),
            })),
            acquired,
        ))
    }

    /// Cancel the current frozen or recorded transaction on its owning renderer.
    /// Called automatically before extracting again or mutating the pass registry.
    pub fn cancel_extraction(&mut self) {
        if let Some((_, packets)) = self.unpublished.take() {
            let mut rejected = HashSet::new();
            for packet in packets {
                rejected.insert(packet.temporal_target());
                self.passes.finish_unpresented_target(&packet, true);
            }
            self.resources
                .retire_history(|target| rejected.contains(&target));
            self.passes.abort_frame();
        }
        if self.extraction.take().is_some() {
            self.passes.finish_frame_extraction(false);
            self.passes.abort_frame();
        }
    }

    /// Reject invalid ownership before moving the registry to a worker or recording commands.
    pub fn validate_extracted_frame(
        &mut self,
        job: &ExtractedPipelinedFrame,
    ) -> Result<(), WgpuRenderError> {
        if !Arc::ptr_eq(&self.identity, &job.renderer) || self.extraction != Some(job.extraction) {
            return Err(WgpuRenderError::StaleExtraction);
        }
        if self.context.epoch() != job.epoch || self.pass_revision != job.pass_revision {
            self.cancel_extraction();
            return Err(WgpuRenderError::StaleExtraction);
        }
        Ok(())
    }

    pub(super) fn run_prepared<I: record::RecordingInputs>(
        &mut self,
        job: ExtractedPipelinedFrame,
        inputs: I,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.validate_extracted_frame(&job)?;
        self.extraction = None;
        let commit_empty = job.commit_empty;
        let context = self.context.clone();
        #[cfg(feature = "gpu-resource-stats")]
        let native_work = crate::gpu::work::FrameWorkScope::begin(context.device());
        let result = match context.owner() {
            Ok(owner) => self.encode_extracted_submission(job, inputs, &context, &owner),
            Err(error) => Err(self.abort_pre_record_error(error)),
        };
        self.passes.finish_frame_extraction(
            result
                .as_ref()
                .is_ok_and(|o| commit_empty || !o.report.targets.is_empty()),
        );
        #[cfg(feature = "gpu-resource-stats")]
        let result = result.map(|mut output| {
            native_work.collect(&mut output.report.work);
            output
        });
        result
    }

    fn encode_extracted_submission<I: record::RecordingInputs>(
        &mut self,
        job: ExtractedPipelinedFrame,
        inputs: I,
        context: &GpuContext,
        owner: &crate::gpu::GpuBoundary<'_>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let ExtractedPipelinedFrame {
            jobs,
            active_plans,
            attachment_budget,
            submission_plan,
            prepare_overlays,
            commit_empty,
            needs_fresh_extraction,
            world_id,
            requested,
            #[cfg(feature = "timestamp-support")]
            profiling,
            #[cfg(feature = "debug-draw")]
            debug_shadows,
            mut work,
            ..
        } = job;
        let active_jobs: Vec<_> = jobs
            .iter()
            .map(|(input, view)| {
                (
                    input,
                    view.as_ref()
                        .map(|(view, format, extent)| RenderTargetView {
                            view,
                            format: *format,
                            extent: *extent,
                        }),
                )
            })
            .collect();
        let outputs = active_jobs.iter().filter(|(_, t)| t.is_none()).count();
        let parallel =
            !cfg!(target_family = "wasm") && requested == RenderThreadingMode::SameFrameParallel;
        let mut parallel_encoders = 0u32;
        let mut encoder = self.context.create_command_encoder("nara_frame");
        #[cfg(feature = "timestamp-support")]
        let mut timing = active_jobs.first().and_then(|(frame, _)| {
            self.timing
                .as_mut()?
                .begin_recording(&mut encoder, profiling.0, profiling.1)
                .map(|recording| (recording, frame.packet()))
        });
        #[cfg(feature = "timestamp-support")]
        let mut counters = self
            .counters
            .as_mut()
            .filter(|_| profiling.2)
            .and_then(|pool| pool.begin(context.epoch()));
        // Retention may resume a pending upload before mip migration starts.
        self.resources.images.has_pending_queue_writes = false;
        self.resources.images.attachments = attachment_budget;
        self.resources.begin_frame(context.epoch());
        let mut extracted_demands = Vec::new();
        self.passes.collect_mip_demands(&mut extracted_demands);
        for demand in extracted_demands {
            self.resources.images.submit_mip_demand(demand);
        }
        self.resources
            .submission_fields
            .begin(world_id, context.epoch());
        if !I::FROZEN {
            self.passes.begin_overlays();
        }
        self.canvas.begin_frame();
        self.post_process.begin_frame();
        // Stage mip promote/demote GPU copies on a dedicated pre-consumer upload encoder WITHOUT
        // swapping the live cache entries yet. Only when `queue.submit` succeeds (and at least one
        // target commits or `commit_empty` is set) do we commit the pending migrations; any
        // `TargetsBusy`, abort, or device error rolls them back leaving prior textures intact.
        let mut mip_upload_encoder = self.context.create_command_encoder("nara_mip_migrations");
        // Queue writes bypass encoders. Conservatively retire a failed upload or
        // recording phase even when a third-party pass wrote directly to the queue.
        let staged_migrations = self.resources.images.stage_pending_migrations(
            context,
            &mut mip_upload_encoder,
            &mut work,
            self.resources.frame,
        );
        let has_pending_queue_writes: bool = self.resources.images.has_pending_queue_writes;
        let mip_upload_cmd = match staged_migrations {
            Ok(0) => None,
            Ok(_) => Some(mip_upload_encoder.finish()),
            Err(error) => {
                drop(mip_upload_encoder);
                self.resources.images.rollback_pending_migrations();
                // Retire any queued staging texture/buffer writes so they never leak into the
                // next frame after an aborted migration pass.
                let retired_submission = if has_pending_queue_writes {
                    context
                        .submit_owned(owner, [], std::mem::take(&mut self.resources.queue_charges))
                        .ok()
                        .map(|(ticket, _)| ticket)
                } else {
                    None
                };
                #[cfg(feature = "gpu-resource-stats")]
                let _ = context.take_compute_buffer_creations();
                self.resources
                    .end_frame(context, owner, None, retired_submission.as_ref());
                self.passes.abort_frame();
                if invalidates_gpu_caches(&error) {
                    self.discard_caches();
                }
                drop(active_jobs);

                return Err(error);
            }
        };
        let mut targets = Vec::with_capacity(active_jobs.len());
        let mut recorded_outputs = record::RecordedOutputs {
            images: Vec::with_capacity(outputs),
            bindings: HashMap::with_capacity(outputs),
            allocations: HashSet::with_capacity(outputs),
        };
        // A frame can commit a subset of destinations. Direct renders propagate retries.
        let isolate_targets = prepare_overlays;
        let mut commands = Vec::with_capacity(if isolate_targets {
            active_jobs.len() + 2
        } else {
            1
        });
        #[cfg(feature = "timestamp-support")]
        if isolate_targets
            && timing
                .as_ref()
                .is_some_and(|(r, _)| r.writes_encoder_timestamps())
        {
            commands.push(encoder.finish());
            encoder = self.context.create_command_encoder("nara_frame");
        }
        let mut recording = SubmissionRecording {
            parallel,
            extra: Vec::new(),
            parallel_encoders: 0,
            encoder: &mut encoder,
            work: &mut work,
            #[cfg(feature = "timestamp-support")]
            timing: timing.as_mut().map(|(recording, _)| recording),
            #[cfg(feature = "timestamp-support")]
            counters: counters.as_mut(),
            #[cfg(feature = "debug-draw")]
            debug_shadows,
        };
        let encoded = recording.record_frame(!isolate_targets, |recording| {
            submission_plan.prepare(&mut self.resources, context, recording.work)?;
            for pass in submission_plan.graph.passes() {
                recording.record_pass(pass.id, |recording| {
                    nara_app::profile_scope!("nara.render.record_submission", pass = pass.id.0);
                    self.passes.record_submission(&mut SubmissionPassContext {
                        encoder: recording.encoder,
                        #[cfg(feature = "timestamp-support")]
                        timing: recording.timing.as_deref_mut(),
                        gpu: context,
                        resources: &mut self.resources,
                        work: recording.work,
                        plan: &submission_plan,
                        pass,
                    })
                })?;
            }
            let fields = submission_plan.bindings(&self.resources)?;
            if isolate_targets && !submission_plan.graph.passes().is_empty() {
                // Recoverable target retries can discard their encoder independently.
                let next = context.create_command_encoder("nara_frame");
                commands.push(std::mem::replace(recording.encoder, next).finish());
            }
            let mut producer_busy = false;
            for ((frame, target), plan) in active_jobs.iter().zip(&active_plans) {
                let target = *target;
                if isolate_targets
                    && frame
                        .packet
                        .image_inputs()
                        .iter()
                        .any(|input| !recorded_outputs.bindings.contains_key(input))
                {
                    // A producer in this submission is still waiting for its own image upload.
                    continue;
                }
                let mut frame = (*frame).clone();
                if plan.graph().is_some() {
                    if prepare_overlays {
                        inputs.prepare_overlays(&mut self.passes, frame.packet());
                    }
                    self.passes.begin_view_target(&frame.routes, frame.packet());
                }
                // A target can discover an image dependency in a pass. Keep its commands
                // private until the whole target is ready, so siblings can still present.
                let mut target_encoder =
                    isolate_targets.then(|| context.create_command_encoder("nara_target_encoder"));
                let retained_checkpoint = self.resources.retained.len();
                #[cfg(feature = "timestamp-support")]
                let prior_scopes = recording
                    .timing
                    .as_deref()
                    .map(TimestampRecording::checkpoint);
                #[cfg(feature = "timestamp-support")]
                let prior_counter_use = recording
                    .counters
                    .as_deref()
                    .is_some_and(|counters| counters.used);
                let mut target_recording = SubmissionRecording {
                    parallel,
                    extra: Vec::new(),
                    parallel_encoders: 0,
                    encoder: target_encoder.as_mut().unwrap_or(recording.encoder),
                    work: recording.work,
                    #[cfg(feature = "timestamp-support")]
                    timing: recording.timing.as_deref_mut(),
                    #[cfg(feature = "timestamp-support")]
                    counters: recording.counters.as_deref_mut(),
                    #[cfg(feature = "debug-draw")]
                    debug_shadows: recording.debug_shadows,
                };
                let checkpoint = self.resources.images.attachments.clone();
                let result = target_recording.record_frame(isolate_targets, |recording| {
                    self.record_target(
                        inputs,
                        &frame,
                        target,
                        (plan, &fields),
                        &mut recorded_outputs,
                        recording,
                    )
                });
                let (world_instances, draw_calls, ui_draws) = match result {
                    Ok(recorded) => recorded,
                    Err(WgpuRenderError::TargetsBusy) if isolate_targets => {
                        if let RenderFrameTarget::Image(image) = frame.packet.target()
                            && let Some(entry) = self.passes.producers.get_mut(&image.image())
                        {
                            producer_busy = true;
                            entry.abort();
                        }
                        drop(target_encoder.take());
                        // Pending uploads survive target isolation and still occupy backing.
                        if let (Some(before), Some(current)) =
                            (checkpoint, &mut self.resources.images.attachments)
                        {
                            current.used = before.used;
                            current.history = before.history;
                        }
                        self.resources.retained.truncate(retained_checkpoint);
                        self.resources.discard_target_history(frame.packet());
                        self.passes.finish_unpresented_target(frame.packet(), false);
                        #[cfg(feature = "timestamp-support")]
                        {
                            if let Some((timing, checkpoint)) =
                                recording.timing.as_deref_mut().zip(prior_scopes)
                            {
                                timing.discard_target(checkpoint);
                            }
                            if let Some(counters) = recording.counters.as_deref_mut() {
                                counters.used = prior_counter_use;
                            }
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                parallel_encoders =
                    parallel_encoders.saturating_add(target_recording.parallel_encoders);
                commands.append(&mut target_recording.extra);
                if let Some(encoder) = target_encoder {
                    nara_app::profile_scope!("nara.render.finish_target");
                    commands.push(encoder.finish());
                }
                // Reuse reports the actual production packet. The enclosing report still
                // carries the new submission ticket for this frame's consumers.
                if let RenderFrameTarget::Image(image) = frame.packet.target()
                    && let Some(entry) = self.passes.producers.get(&image.image())
                    && let Some((_, packet)) = &entry.state.committed
                    && !entry.state.pending
                {
                    frame.packet = packet.clone();
                }
                if target.is_none()
                    && let Some((image, output)) = recorded_outputs.images.last()
                {
                    recorded_outputs
                        .bindings
                        .insert(image.image(), output.clone());
                    recorded_outputs.allocations.insert(output.allocation_id());
                }
                self.resources.stage_target(frame.packet.temporal_target());
                targets.push(TargetReport {
                    #[cfg(feature = "gpu-resource-stats")]
                    frame_key: frame.frame_key,
                    views: frame.packet.views().len(),
                    packet: frame.packet,
                    publication: Publication::Recorded,
                    image_output: target.is_none().then(|| recorded_outputs.images.len() - 1),
                    world_instances,
                    ui_draws,
                    draw_calls,
                    passes: plan.graph().map(|g| g.pass_ids.clone()).unwrap_or_default(),
                    inspection: plan
                        .graph()
                        .map(|g| g.inspection.clone())
                        .unwrap_or_default(),
                    shared_outputs: plan
                        .graph()
                        .map(|g| g.shared_outputs.clone())
                        .unwrap_or_default(),
                });
            }
            if producer_busy && targets.is_empty() {
                return Err(WgpuRenderError::TargetsBusy);
            }
            Ok(())
        });
        #[cfg(feature = "timestamp-support")]
        if let Some((recording, _)) = &mut timing {
            recording.end_frame(&mut encoder);
        }
        let images = recorded_outputs.images;
        let encoded = encoded.map(|()| {
            #[cfg(feature = "timestamp-support")]
            if let (Some((recording, _)), Some(profiler)) = (timing.as_ref(), &self.timing)
                && !profiler.defers_resolve()
            {
                profiler.resolve_recording(recording, &mut encoder);
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some(recording), Some(pool)) = (&counters, &self.counters) {
                pool.resolve(recording, &mut encoder);
            }
            commands.push(encoder.finish());
        });
        let mut retired_submission = None;
        let mut committed_migrations = false;
        let rendered = (|| {
            if let Err(error) = self
                .context
                .check_signal(&mut self.error_cursor)
                .and(encoded)
            {
                drop(mip_upload_cmd);
                drop(commands);
                self.resources.images.rollback_pending_migrations();
                // Retire queued staging writes after dropping the failed commands.
                if self.resources.images.has_pending_queue_writes
                    || !self.resources.queue_charges.is_empty()
                    || self.resources.uploads.recording_staging().next().is_some()
                {
                    retired_submission = context
                        .submit_owned(owner, [], std::mem::take(&mut self.resources.queue_charges))
                        .ok()
                        .map(|(ticket, _)| ticket);
                }
                return Err(error);
            }
            // Demand history advances on committed frames even without a GPU copy.
            let should_commit_migrations = commit_empty || !targets.is_empty();
            let mut retained = std::mem::take(&mut self.resources.retained);
            retained.append(&mut self.resources.queue_charges);
            if should_commit_migrations {
                if let Some(cmd) = mip_upload_cmd {
                    commands.insert(0, cmd);
                }
                self.resources
                    .images
                    .retain_migration_sources(&mut retained);
            } else {
                drop(mip_upload_cmd);
                self.resources.images.rollback_pending_migrations();
            }
            if !images.is_empty() {
                retained.push(Box::new(images.clone()) as Box<dyn Send + Sync>);
            }
            self.resources.retain_transients(&mut retained);
            submission_plan.retain(&self.resources, &mut retained);
            #[cfg(feature = "timestamp-support")]
            let submitted_at = timing
                .as_ref()
                .map(|_| nara_app::profiling::TraceInstant::now());
            let (ticket, submission, staging_maps) = {
                nara_app::profile_scope!("nara.render.queue_submit");
                context.submit_owned_with_staging(
                    owner,
                    commands,
                    retained,
                    self.resources.uploads.recording_staging(),
                )?
            };
            self.resources.uploads.finish_mapped(staging_maps);
            if should_commit_migrations {
                self.resources
                    .images
                    .commit_pending_migrations(Some(&ticket));
                committed_migrations = true;
            }
            for target in &targets {
                if let Some(index) = target.image_output {
                    let (image, output) = &images[index];
                    if output.producer().is_none() {
                        output.mark_produced(&ticket, target.packet.presentation_stamp());
                        if let Some(entry) = self.passes.producers.get_mut(&image.image()) {
                            entry.submitted(output, &target.packet, &ticket);
                        }
                    }
                }
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some((recording, packet)), Some(profiler), Some(submitted_at)) =
                (timing, &mut self.timing, submitted_at)
            {
                profiler.submit_recording(
                    recording,
                    (packet, submitted_at),
                    context,
                    owner,
                    &ticket,
                );
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some(recording), Some(pool)) = (counters, &mut self.counters) {
                pool.submit(recording, context, owner, &ticket);
            }
            self.context.check_signal(&mut self.error_cursor)?;
            #[cfg(feature = "gpu-resource-stats")]
            {
                work.created_buffer_calls = work
                    .created_buffer_calls
                    .saturating_add(context.take_compute_buffer_creations());
            }
            Ok(RenderReport {
                owner: self.identity.clone(),
                world: world_id,
                revision: self.pass_revision,
                submitted: ticket.ticket(),
                bindings: Some(images.clone()),
                threading_status: if I::FROZEN {
                    RenderThreadingStatus {
                        requested,
                        effective: RenderThreadingMode::Pipelined,
                        parallel_encoders: 1,
                        pipelined_depth: 1,
                        fallback_reason: None,
                    }
                } else if requested == RenderThreadingMode::Pipelined
                    && !cfg!(target_family = "wasm")
                    && !self.passes.supports_pipelined_execution()
                {
                    RenderThreadingStatus::single_threaded(
                        requested,
                        Some(RenderThreadingFallback::MainThreadPassRequired),
                    )
                } else {
                    threading_status(requested, parallel_encoders, cfg!(target_family = "wasm"))
                },
                #[cfg(feature = "gpu-resource-stats")]
                telemetry_owner: self.telemetry_owner,
                #[cfg(feature = "gpu-resource-stats")]
                frame_key: targets
                    .first()
                    .and_then(|t| t.frame_key)
                    .filter(|k| targets.iter().all(|t| t.frame_key == Some(*k))),
                ticket,
                submission,
                work,
                submission_passes: submission_plan
                    .graph
                    .passes()
                    .iter()
                    .map(|pass| pass.id)
                    .collect(),
                target_indices: targets
                    .iter()
                    .enumerate()
                    .map(|(index, report)| (report.packet.target().logical_id(), index))
                    .collect(),
                targets,
                needs_fresh_extraction,
            })
        })();
        if !committed_migrations {
            self.resources.images.rollback_pending_migrations();
        }
        let report = rendered.as_ref().ok();
        self.resources.end_frame(
            context,
            owner,
            report
                .filter(|report| commit_empty || !report.targets.is_empty())
                .map(|report| &report.ticket),
            report
                .map(|report| &report.ticket)
                .or(retired_submission.as_ref()),
        );
        if rendered.is_err() {
            self.passes.abort_frame();
            for (image, output) in &images {
                if !self.passes.producers.contains_key(&image.image())
                    && output.producer().is_none()
                {
                    output.0.discard();
                }
            }
        }
        if rendered.as_ref().is_err_and(invalidates_gpu_caches) {
            self.discard_caches();
        }
        rendered.map(|report| RenderFrameOutput { report, images })
    }

    fn abort_pre_record_error(&mut self, error: WgpuRenderError) -> WgpuRenderError {
        finish_pre_record_error(
            self,
            error,
            |renderer| renderer.passes.abort_frame(),
            |renderer| renderer.context.check_signal(&mut renderer.error_cursor),
            Renderer::discard_caches,
        )
    }
}

pub(super) fn finish_pre_record_error<S>(
    state: &mut S,
    error: WgpuRenderError,
    abort_frame: impl FnOnce(&mut S),
    check_signal: impl FnOnce(&mut S) -> Result<(), WgpuRenderError>,
    discard_caches: impl FnOnce(&mut S),
) -> WgpuRenderError {
    abort_frame(state);
    let error = check_signal(state).err().unwrap_or(error);
    if invalidates_gpu_caches(&error) {
        discard_caches(state);
    }
    error
}

fn registration_matches(world: &World, packet: &RenderFramePacket) -> bool {
    let RenderFrameTarget::Image(image) = packet.target() else {
        return true;
    };
    let registry = world.get_resource::<crate::RenderImageTargets>();
    let captured = packet.image_registration();
    registry.map_or_else(
        || captured.is_none_or(|r| !r.requires_registry() && r.is_live()),
        |registry| registry.accepts(image, captured),
    )
}

pub(super) fn retry_jobs<'a, 'view>(
    world: &World,
    jobs: &[(&'a RenderInput, Option<JobTarget<'view>>)],
    selected_images: &HashSet<Handle<RenderImage2d>>,
    needs_fresh_extraction: &mut HashSet<RenderTarget>,
) -> Vec<(&'a RenderInput, Option<JobTarget<'view>>)> {
    let mut live = HashSet::new();
    let mut ready = Vec::with_capacity(jobs.len());
    // The inputs are producer-first. Exclude an entire dependency chain as soon as a
    // captured producer is no longer part of the current registration generation.
    for &(input, attachment) in jobs {
        let packet = input.packet();
        if !packet
            .image_inputs()
            .iter()
            .all(|image| live.contains(image))
        {
            needs_fresh_extraction.insert(packet.target().logical_id());
            continue;
        }
        if let RenderFrameTarget::Image(image) = packet.target() {
            if !registration_matches(world, packet) {
                needs_fresh_extraction.insert(packet.target().logical_id());
                continue;
            }
            live.insert(image.image());
        }
        ready.push((input, attachment));
    }
    let mut required = selected_images.clone();
    ready.reverse();
    ready.retain(|(input, _)| {
        if let RenderFrameTarget::Image(image) = input.packet.target()
            && !required.contains(&image.image())
        {
            return false;
        }
        required.extend(input.packet.image_inputs().iter().copied());
        true
    });
    ready.reverse();
    ready
}

fn next_presentation_id() -> Result<NonZeroU64, WgpuRenderError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(WgpuRenderError::Capacity("render presentation IDs"))
}

fn threading_status(
    requested: RenderThreadingMode,
    count: u32,
    wasm: bool,
) -> RenderThreadingStatus {
    use RenderThreadingFallback::*;
    use RenderThreadingMode::*;
    let reason = match requested {
        SingleThreaded => None,
        _ if wasm => Some(UnsupportedPlatform),
        Pipelined => Some(RenderThreadUnavailable),
        SameFrameParallel if count < 2 => Some(BelowParallelThreshold),
        SameFrameParallel => {
            return RenderThreadingStatus {
                requested,
                effective: SameFrameParallel,
                fallback_reason: None,
                parallel_encoders: count,
                pipelined_depth: 0,
            };
        }
    };
    RenderThreadingStatus::single_threaded(requested, reason)
}

#[test]
fn threading_reports_actual_encoder_work_and_platform_fallbacks() {
    use RenderThreadingFallback::*;
    use RenderThreadingMode::*;
    for (requested, count, wasm, reason) in [
        (SingleThreaded, 0, false, None),
        (SameFrameParallel, 0, false, Some(BelowParallelThreshold)),
        (Pipelined, 0, false, Some(RenderThreadUnavailable)),
        (Pipelined, 0, true, Some(UnsupportedPlatform)),
        (SameFrameParallel, 3, true, Some(UnsupportedPlatform)),
    ] {
        assert_eq!(
            threading_status(requested, count, wasm),
            RenderThreadingStatus::single_threaded(requested, reason)
        );
    }
    let status = threading_status(SameFrameParallel, 3, false);
    assert_eq!(status.effective, SameFrameParallel);
    assert_eq!(status.parallel_encoders, 3);
    assert_eq!(status.pipelined_depth, 0);
    assert_eq!(status.fallback_reason, None);
}

#[test]
fn graph_backing_admission_precedes_checkout_and_counts_physical_slots_once() {
    use wgpu::{TextureFormat, TextureUsages};
    let mut color =
        PooledTextureDescriptor::target(Extent2d::new(64, 32).unwrap(), TextureFormat::Rgba16Float);
    color.mip_level_count = 2;
    let transient = PooledTextureDescriptor {
        mip_level_count: 1,
        sample_count: 4,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TRANSIENT_ATTACHMENT,
        ..color
    };
    let mut leases = SubmissionLeases::default();
    leases.include_target(&[color, transient], true);
    leases.include_target(&[color, color], true);
    assert_eq!(leases.count, 3);
    assert_eq!(transient.backing_bytes(true), 0);
    assert_eq!(transient.backing_bytes(false), 65536);
    assert!(matches!(
        GpuFrameResources::check_backing(leases.backing_bytes, Some(40959)),
        Err(WgpuRenderError::ByteBudget {
            requested: 40960,
            used: 0,
            limit: 40959,
            ..
        })
    ));
    GpuFrameResources::check_backing(leases.backing_bytes, Some(40960)).unwrap();
    GpuFrameResources::check_backing(leases.backing_bytes, None).unwrap();
    color.usage |= TextureUsages::COPY_DST;
    leases.include_target(&[color], true);
    leases.include_target(&[color], true);
    assert_eq!(leases.backing_bytes, 81920);
}

#[cfg(all(test, not(target_family = "wasm")))]
mod admission_tests {
    use super::*;
    use crate::gpu::{
        ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
        PersistentImageProducer,
    };
    use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

    fn renderer() -> Renderer {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
        Renderer::new(GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap())
    }

    #[test]
    fn pressure_sources_trim_and_recover_without_overwriting_game_policy() {
        use nara_core::MemoryPressureLevel::*;
        use nara_window::{
            LifecycleEvent, LifecycleStateMachine, MemoryPressureLevel as Platform,
            PlatformServiceState,
        };
        let mut world = World::new();
        let mut renderer = renderer();
        let slot = PooledTextureDescriptor::target(
            Extent2d::new(8, 8).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let populate = |r: &Renderer| {
            drop(
                (0..4)
                    .map(|_| {
                        r.resources
                            .textures
                            .acquire(r.context(), slot, &mut Default::default())
                            .unwrap()
                    })
                    .collect::<Vec<_>>(),
            )
        };
        populate(&renderer);
        assert_eq!(renderer.estimated_idle_texture_bytes(), 1024);
        world.insert_resource(PlatformServiceState {
            memory_pressure: Platform::Warning,
            ..Default::default()
        });
        renderer.sync_memory_pressure(&world, false);
        assert_eq!(renderer.estimated_idle_texture_bytes(), 512);
        world.insert_resource(RenderMemoryPressure(Elevated));
        world.insert_resource(LifecycleStateMachine::default());
        let record = |world: &World, event| {
            world
                .resource::<LifecycleStateMachine>()
                .record(event)
                .unwrap();
        };
        record(&world, LifecycleEvent::ApplicationResumed);
        record(
            &world,
            LifecycleEvent::MemoryPressure {
                level: Platform::Critical,
            },
        );
        renderer.sync_memory_pressure(&world, false);
        populate(&renderer);
        assert_eq!(renderer.estimated_idle_texture_bytes(), 0);
        record(
            &world,
            LifecycleEvent::MemoryPressure {
                level: Platform::Normal,
            },
        );
        renderer.update_memory_pressure(&world);
        assert_eq!(renderer.effective_memory_pressure(), Elevated);
        assert_eq!(world.resource::<RenderMemoryPressure>().0, Elevated);
        world.remove_resource::<RenderMemoryPressure>();
        for (event, expected) in [
            (LifecycleEvent::ApplicationSuspended, 0),
            (LifecycleEvent::ApplicationResumed, 1024),
        ] {
            record(&world, event);
            renderer.sync_memory_pressure(&world, false);
            populate(&renderer);
            assert_eq!(renderer.estimated_idle_texture_bytes(), expected);
        }
    }

    #[test]
    fn trim_peaks_are_once_per_renderer_and_service_writes_can_recover() {
        use nara_core::MemoryPressureLevel::*;
        use nara_window::{
            LifecycleEvent, LifecycleStateMachine, MemoryPressureLevel as Platform,
            PlatformServiceState,
        };
        let mut world = World::new();
        world.insert_resource(LifecycleStateMachine::default());
        world.insert_resource(PlatformServiceState::default());
        let mut first = renderer();
        let mut second = renderer();
        let slot = PooledTextureDescriptor::target(
            Extent2d::new(8, 8).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let warm = |r: &Renderer| {
            drop(
                r.resources
                    .textures
                    .acquire(r.context(), slot, &mut Default::default())
                    .unwrap(),
            )
        };
        for r in [&mut first, &mut second] {
            r.update_memory_pressure(&world);
            warm(r);
            assert_eq!(r.estimated_idle_texture_bytes(), 256);
        }
        let record = |world: &World, level| {
            world
                .resource::<LifecycleStateMachine>()
                .record(LifecycleEvent::MemoryPressure { level })
                .unwrap()
        };
        record(&world, Platform::Critical);
        record(&world, Platform::Normal);
        for r in [&mut first, &mut second] {
            r.update_memory_pressure(&world);
            assert_eq!(r.estimated_idle_texture_bytes(), 0);
            assert_eq!(r.effective_memory_pressure(), Nominal);
            warm(r);
            r.update_memory_pressure(&world);
            assert_eq!(r.estimated_idle_texture_bytes(), 256);
        }
        world.resource_mut::<PlatformServiceState>().memory_pressure = Platform::Warning;
        first.update_memory_pressure(&world);
        assert_eq!(first.effective_memory_pressure(), Elevated);
        record(&world, Platform::Critical);
        first.update_memory_pressure(&world);
        assert_eq!(first.effective_memory_pressure(), Critical);
        world.resource_mut::<PlatformServiceState>().memory_pressure = Platform::Normal;
        first.update_memory_pressure(&world);
        assert_eq!(first.effective_memory_pressure(), Nominal);
        first.set_idle_texture_budget_bytes(0);
        first.set_memory_pressure(Elevated);
        first.replace_lost_device(second.context().clone());
        first.sync_memory_pressure(&world, false);
        assert_eq!(first.effective_memory_pressure(), Elevated);
        warm(&first);
        assert_eq!(first.estimated_idle_texture_bytes(), 0);
    }

    #[test]
    fn replaced_registration_rejects_capture_and_async_dependents() {
        let mut renderer = renderer();
        let mut world = World::new();
        let mut targets = crate::RenderImageTargets::default();
        let make = || {
            RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(8, 8).unwrap(),
            )
            .unwrap()
        };
        let (a, b) = (make(), make());
        targets.insert(a);
        targets.insert(b);
        targets.add_dependency(RenderTargetDependency {
            producer: a.image(),
            consumer: RenderTarget::Image(b.image()),
        });
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image_targets(&targets);
        let frame = builder.build().unwrap();
        world.insert_resource(targets);
        world.insert_resource(nara_render_settings::RenderThreadingConfig {
            mode: RenderThreadingMode::Pipelined,
        });
        let job = renderer
            .extract_pipelined_frame(&world, &frame, &[])
            .unwrap();
        let mut output = renderer.execute_extracted_frame(job).unwrap();
        world
            .resource_mut::<crate::RenderImageTargets>()
            .remove(a.image());
        world.resource_mut::<crate::RenderImageTargets>().insert(a);
        renderer
            .finish_pipelined_output(&mut world, &mut output)
            .unwrap();
        for image in [a, b] {
            let target = RenderFrameTarget::Image(image);
            assert!(output.report.includes_target(target));
            assert!(!output.report.published(target));
            assert!(
                output
                    .report
                    .needs_fresh_extraction
                    .contains(&target.logical_id())
            );
        }
        assert!(
            matches!(renderer.render_frame(&world,&frame,&[]),Err(WgpuRenderError::IncompleteImage(id)) if id==a.image())
        );
    }

    fn image() -> RenderImagePacket {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap()
    }
    fn pipeline_world() -> World {
        let mut world = World::new();
        world.insert_resource(nara_render_settings::RenderThreadingConfig {
            mode: RenderThreadingMode::Pipelined,
        });
        world
    }
    #[test]
    fn completion_is_bound_to_owner_world_epoch_passes_and_outputs() {
        let mut world = pipeline_world();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(image());
        builder.add_image(image());
        let frame = builder.build().unwrap();
        for case in 0..6 {
            let mut owner = renderer();
            let job = owner.extract_pipelined_frame(&world, &frame, &[]).unwrap();
            let mut out = owner.execute_extracted_frame(job).unwrap();
            match case {
                0 => {
                    let mut foreign = Renderer::new(owner.context().clone());
                    assert!(matches!(
                        foreign.finish_pipelined_output(&mut world, &mut out),
                        Err(WgpuRenderError::StaleSubmission)
                    ));
                }
                1 => assert!(matches!(
                    owner.finish_pipelined_output(&mut World::new(), &mut out),
                    Err(WgpuRenderError::StaleSubmission)
                )),
                2 => owner.replace_lost_device(renderer().context().clone()),
                3 => {
                    owner.passes_mut();
                }
                4 => out.images.clear(),
                _ => out.images.reverse(),
            }
            assert!(matches!(
                owner.finish_pipelined_output(&mut world, &mut out),
                Err(WgpuRenderError::StaleSubmission)
            ));
            assert!(owner.unpublished.is_none());
            for packet in frame.packets() {
                assert!(out.report.recorded_packet(packet.target()).is_some());
                assert!(out.report.presented_packet(packet.target()).is_none());
                assert!(out.report.presentation_stamp(packet.target()).is_none());
            }
        }
    }
    #[test]
    fn removing_registry_rejects_sync_and_worker_captures_even_with_live_clones() {
        let mut world = pipeline_world();
        let mut owner = renderer();
        let a = image();
        let backing = image();
        let window = nara_window::Window::new("backed", nara_window::WindowResolution::new(8, 8));
        let mut registry = crate::RenderImageTargets::default();
        registry.insert(a);
        registry.add_dependency(RenderTargetDependency {
            producer: a.image(),
            consumer: RenderTarget::Window(window.id),
        });
        world.insert_resource(registry);
        let snapshot = world.resource::<crate::RenderImageTargets>().clone();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image_targets(&snapshot);
        builder.add_window(&window, true);
        let frame = builder
            .build()
            .unwrap()
            .with_window_backing(window.id, backing)
            .unwrap();
        let job = owner.extract_pipelined_frame(&world, &frame, &[]).unwrap();
        let mut output = owner.execute_extracted_frame(job).unwrap();
        assert!(
            owner
                .resources
                .has_target_commit(RenderTarget::Window(window.id))
        );
        let old = world
            .remove_resource::<crate::RenderImageTargets>()
            .unwrap();
        owner
            .finish_pipelined_output(&mut world, &mut output)
            .unwrap();
        for packet in frame.packets() {
            assert!(
                output
                    .report
                    .needs_fresh_extraction
                    .contains(&packet.target().logical_id())
            );
            assert!(!output.report.awaiting_presentation(packet.target()));
            assert!(output.report.presentation_stamp(packet.target()).is_none());
        }
        assert!(matches!(
            owner.render_frame(&world, &frame, &[]),
            Err(WgpuRenderError::IncompleteImage(_))
        ));
        assert!(
            !owner
                .resources
                .has_target_commit(RenderTarget::Window(window.id))
        );
        assert_eq!(snapshot.get(a.image()), old.get(a.image()));
        assert!(!snapshot.registration(a).unwrap().is_live());
        world.insert_resource(old);
        assert!(
            world
                .resource::<crate::RenderImageTargets>()
                .registration(a)
                .unwrap()
                .is_live()
        );
        assert!(matches!(
            owner.render_frame(&world, &frame, &[]),
            Err(WgpuRenderError::IncompleteImage(_))
        ));
    }
    #[test]
    fn expired_image_batch_retires_each_target_in_one_sweep() {
        let mut world = World::new();
        let mut owner = renderer();
        let mut registry = crate::RenderImageTargets::default();
        for _ in 0..32 {
            registry.insert(image());
        }
        world.insert_resource(registry);
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image_targets(world.resource());
        let frame = builder.build().unwrap();
        let output = owner.render_frame(&world, &frame, &[]).unwrap();
        assert_eq!(output.images.len(), 32);
        world.remove_resource::<crate::RenderImageTargets>();
        let before = owner.resources.history_visits.get();
        owner.prune_image_presentations(&world);
        assert_eq!(owner.resources.history_visits.get() - before, 32);
        for packet in frame.packets() {
            assert!(!owner.resources.has_target_commit(packet.temporal_target()));
        }
    }
    #[test]
    fn producer_cannot_reuse_manual_or_replaced_registration() {
        struct Source;
        impl PersistentImageProducer for Source {
            fn plan(
                &self,
                ctx: &ImagePlanContext<'_>,
            ) -> Result<ImageProducerPlan, WgpuRenderError> {
                Ok(ImageProducerPlan::outputs(ctx.image, 1))
            }
            fn record(
                &mut self,
                ctx: &mut ImageProducerContext<'_>,
            ) -> Result<ImageProduction, WgpuRenderError> {
                if let Some(old) = ctx.committed {
                    return Ok(ImageProduction::ReuseCommitted(old.clone()));
                }
                Ok(ImageProduction::Updated(WgpuImageOutput::new(
                    ctx.acquire_output(false)?,
                )?))
            }
            fn abort(&mut self) {}
            fn commit(&mut self, _: &GpuSubmission) {}
            fn clear_caches(&mut self) {}
        }
        let mut world = World::new();
        let mut owner = renderer();
        let a = image();
        owner
            .passes_mut()
            .register_image_producer(a.image(), Source)
            .unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(a);
        let frame = builder.build().unwrap();
        let mut previous = owner.render_frame(&world, &frame, &[]).unwrap();
        for _ in 0..2 {
            let mut registry = crate::RenderImageTargets::default();
            registry.insert(a);
            world.insert_resource(registry);
            let current = owner.render_frame(&world, &frame, &[]).unwrap();
            assert_ne!(
                current.images[0].1.allocation_id(),
                previous.images[0].1.allocation_id()
            );
            assert!(current.report.published(RenderFrameTarget::Image(a)));
            previous = current;
        }
    }
    #[test]
    fn queue_writes_survive_target_rollback_sibling_success_and_error_flush() {
        use crate::gpu::{
            DirtyRangePolicy, GpuByteBudget, RenderPass, RenderPassContext, ResidentBuffer,
        };
        struct WriteThenFail(Arc<GpuByteBudget>, bool, usize);
        impl RenderPass for WriteThenFail {
            fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                self.2 += 1;
                if self.2 > 1 {
                    assert_eq!(self.0.used(), 16);
                    return Ok(());
                }
                let epoch = ctx.epoch;
                let mut uploads = ctx.uploads();
                let mut buffer = ResidentBuffer::new(
                    "particle dispatch",
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::INDIRECT,
                )?
                .with_growth(crate::gpu::BufferGrowth::Exact);
                buffer.upload_metered(
                    &mut uploads,
                    &[0u32; 3],
                    &mut DirtyRangePolicy::default(),
                    Some(&self.0),
                    |_| unreachable!(),
                )?;
                let size = wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                };
                let texture = uploads.create_texture(
                    &wgpu::TextureDescriptor {
                        label: None,
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        usage: wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    },
                    Some(&self.0),
                )?;
                uploads.retain_charge(&texture);
                uploads.write_texture(
                    texture.get(epoch)?.as_image_copy(),
                    &[0; 4],
                    Default::default(),
                    size,
                );
                if self.1 {
                    Err(WgpuRenderError::InvalidTarget("record failure"))
                } else {
                    Err(WgpuRenderError::TargetsBusy)
                }
            }
        }
        for (hard, sibling) in [(false, false), (false, true), (true, false)] {
            let mut owner = renderer();
            let budget = Arc::new(GpuByteBudget::new(16));
            owner
                .passes_mut()
                .register_overlay(
                    crate::graph::PassId("budget"),
                    WriteThenFail(budget.clone(), hard, 0),
                )
                .unwrap();
            let views = ExtractedViews::default();
            let mut builder = RenderFrameBuilder::new(
                RenderFrameSourceGeneration::try_acquire().unwrap(),
                1,
                &views,
            );
            builder.add_image(image());
            if sibling {
                builder.add_image(image());
            }
            let frame = builder.build().unwrap();
            let result = owner.render_frame(&World::new(), &frame, &[]);
            if hard {
                assert!(matches!(
                    result,
                    Err(WgpuRenderError::InvalidTarget("record failure"))
                ));
            } else {
                assert_eq!(result.unwrap().report.targets.len(), usize::from(sibling));
            }
            assert_eq!(budget.used(), 16);
            owner
                .context()
                .device()
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            owner.poll_gpu().unwrap();
            assert_eq!(budget.used(), 0);
        }
    }
    #[test]
    fn decoded_uploads_share_graph_and_late_history_admission() {
        use crate::gpu::{RenderPass, RenderPassContext};
        use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
        struct Sample(ImageAsset, crate::RenderViewId);
        impl RenderPass for Sample {
            fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                let desc = PooledTextureDescriptor::target(
                    ctx.target.extent,
                    wgpu::TextureFormat::Rgba8Unorm,
                );
                ctx.prepare_history_group(self.1, [("late", desc, false)])?;
                ctx.charge_attachment_bytes(8)?;
                ctx.sampled_image(&self.0)?;
                ctx.sampled_image(&self.0)?;
                Ok(())
            }
        }
        let mut r = renderer();
        let mut world = World::new();
        let asset = ImageAsset::new(
            ImageExtent::new(8, 8),
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![0; 32],
        )
        .unwrap();
        r.passes_mut()
            .register_overlay(
                crate::graph::PassId("sample"),
                Sample(asset, crate::RenderViewId::try_acquire().unwrap()),
            )
            .unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(image());
        let frame = builder.build().unwrap();
        // Output + late pair + UI + physical R8. A single byte short must fail before staging.
        let required = 256 + 512 + 8 + 64;
        world.insert_resource(RenderMemoryBudget {
            max_active_texture_bytes: Some(required - 1),
            staging_bytes_per_frame: Some(1024),
            sampled_image_budget_bytes: Some(64),
            ..Default::default()
        });
        let err = r.render_frame(&world, &frame, &[]).err().unwrap();
        assert!(
            matches!(
                err,
                WgpuRenderError::ByteBudget {
                    requested: 64,
                    used: 776,
                    limit: 839,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(r.mip_residency_stats().pending_upload_bytes, 0);
        world
            .resource_mut::<RenderMemoryBudget>()
            .max_active_texture_bytes = Some(required);
        match r.render_frame(&world, &frame, &[]) {
            Ok(out) => assert!(out.images.is_empty()),
            Err(err) => assert!(matches!(err, WgpuRenderError::TargetsBusy), "{err:?}"),
        }
        assert_eq!(r.mip_residency_stats().pending_upload_bytes, 64);
        #[cfg(feature = "gpu-resource-stats")]
        assert_eq!(
            r.vram_ledger().sampled_images,
            nara_telemetry::Measurement::Measured(64)
        );
        world
            .resource_mut::<RenderMemoryBudget>()
            .max_active_texture_bytes = Some(required - 64);
        let output = r.render_frame(&world, &frame, &[]).unwrap();
        assert_eq!(output.images.len(), 1);
        assert_eq!(r.mip_residency_stats().active_bytes, 64);
        assert_eq!(r.mip_residency_stats().pending_upload_bytes, 0);
    }

    struct Ring;
    impl PersistentImageProducer for Ring {
        fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
            Ok(ImageProducerPlan::outputs(ctx.image, 3))
        }
        fn record(
            &mut self,
            _: &mut ImageProducerContext<'_>,
        ) -> Result<ImageProduction, WgpuRenderError> {
            panic!("over-budget ring reached recording")
        }
        fn clear_caches(&mut self) {}
        fn commit(&mut self, _: &GpuSubmission) {
            unreachable!()
        }
        fn abort(&mut self) {}
    }

    fn reject_before_checkout(producer: bool, bytes: u64) {
        let mut renderer = renderer();
        let mut world = World::new();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(3840, 2160).unwrap(),
        )
        .unwrap();
        if producer {
            renderer
                .passes_mut()
                .register_image_producer(image.image(), Ring)
                .unwrap();
        }
        let views = ExtractedViews::default();
        let mut frame = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        frame.add_image(image);
        world.insert_resource(RenderMemoryBudget {
            max_active_texture_bytes: Some(bytes - 1),
            ..Default::default()
        });
        let before = renderer.texture_cache_stats();
        let result = renderer.render_frame(&world, &frame.build().unwrap(), &[]);
        assert!(
            matches!(result, Err(WgpuRenderError::ByteBudget { requested, limit, .. }) if requested == bytes && limit == bytes - 1),
            "{:?}",
            result.err()
        );
        assert_eq!(renderer.texture_cache_stats(), before);
    }

    #[test]
    fn offscreen_output_is_admitted_before_checkout() {
        reject_before_checkout(false, 3840 * 2160 * 4);
    }

    #[test]
    fn producer_ring_is_admitted_before_recording() {
        reject_before_checkout(true, 3 * 3840 * 2160 * 4);
    }

    #[test]
    fn explicit_zero_idle_survives_world_budget_refreshes() {
        let mut renderer = renderer();
        let mut world = World::new();
        world.insert_resource(RenderMemoryBudget::desktop());
        renderer.set_idle_texture_budget_bytes(0);
        let slot = PooledTextureDescriptor::target(
            Extent2d::new(8, 8).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        for _ in 0..2 {
            renderer.refresh_memory_budget(world.get_resource());
            drop(
                renderer
                    .resources
                    .textures
                    .acquire(renderer.context(), slot, &mut Default::default())
                    .unwrap(),
            );
            assert_eq!(renderer.estimated_idle_texture_bytes(), 0);
        }
    }
}
