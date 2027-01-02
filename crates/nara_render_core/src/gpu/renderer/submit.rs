mod admission;
mod encode;
mod plan;

use super::*;

use crate::gpu::cache::AttachmentBudget;

type OwnedAttachment = (wgpu::TextureView, wgpu::TextureFormat, Extent2d);

struct PlannedTarget {
    plan: TargetPlan,
    working_set_bytes: u64,
}

/// All data and attachment views needed to encode one validated submission.
pub struct ExtractedPipelinedFrame {
    renderer: Arc<()>,
    epoch: crate::gpu::GpuEpoch,
    pass_revision: u64,
    extraction: NonZeroU64,
    jobs: Vec<(RenderInput, Option<OwnedAttachment>)>,
    active_plans: Vec<PlannedTarget>,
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
        for ((input, _), PlannedTarget { plan, .. }) in job.jobs.iter().zip(&job.active_plans) {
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
                    if owns {
                        self.resources.journal.publish(&target.packet, false);
                    }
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

                target.publication = Publication::Rejected;
                if !packet.has_settlements() {
                    self.resources
                        .retire_history(|target| target == packet.temporal_target());
                }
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

        for target in &output.report.targets {
            self.resources
                .journal
                .publish(&target.packet, target.publication != Publication::Rejected);
        }
        self.resources.settle_views(&mut self.passes, false, false);
        self.passes.begin_publication(&published);
        for target in output
            .report
            .targets
            .iter()
            .filter(|target| target.publication != Publication::Rejected)
        {
            let image = target.image_output.map(|index| &bindings[index].1);
            let packet = &target.packet;
            let retired = |v: crate::gpu::TemporalViewId| {
                v.target == packet.temporal_target()
                    && (v.source != packet.source_generation()
                        || !packet.views().iter().any(|view| view.id == v.view_id))
            };
            self.resources.journal.retire_views(&retired);
            crate::gpu::HistoryHook::retire_views(&mut self.passes, &retired);
            self.passes.on_submitted(world, packet, image);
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
        self.update_memory_pressure(world);
        let _pressure = PressureScope::enter(world, self.effective_memory_pressure());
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
        if !matches!(encoded, Ok((Some(Ok(_)), _))) {
            self.resources.settle_views(&mut self.passes, true, false);
        }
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
            crate::gpu::HistoryHook::retire_views(&mut self.passes, &|v| {
                retired.contains(&v.target)
            });
            self.resources
                .retire_history(|target| retired.contains(&target));
        }
    }

    /// Cancel the current frozen or recorded transaction on its owning renderer.
    /// Called automatically before extracting again or mutating the pass registry.
    pub fn cancel_extraction(&mut self) {
        if let Some((_, packets)) = self.unpublished.take() {
            for packet in packets {
                self.resources.journal.publish(&packet, false);
                self.passes.finish_unpresented_target(&packet, true);
            }
            self.passes.abort_frame();
        }
        self.resources.settle_views(&mut self.passes, true, false);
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
        self.resources.settle_views(&mut self.passes, true, false);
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

#[cfg(all(test, not(target_family = "wasm")))]
mod admission_tests;
#[cfg(all(test, not(target_family = "wasm")))]
mod temporal_tests;
