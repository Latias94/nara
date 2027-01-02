//! Encode validated jobs, submit queue work and commit or roll back GPU resources.

use super::*;

impl Renderer {
    pub(super) fn encode_extracted_submission<I: record::RecordingInputs>(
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
        self.resources.images.staging_budget_deferred = false;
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
            for ((frame, target), planned) in active_jobs.iter().zip(&active_plans) {
                let plan = &planned.plan;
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
                    frame.packet.reuse_image_production(packet);
                    self.resources.journal.reuse_production(&frame.packet);
                }
                if target.is_none()
                    && let Some((image, output)) = recorded_outputs.images.last()
                {
                    recorded_outputs
                        .bindings
                        .insert(image.image(), output.clone());
                    recorded_outputs.allocations.insert(output.allocation_id());
                }
                let pixels = match frame.packet.target() {
                    RenderFrameTarget::Window(window) => {
                        u64::from(window.resolution.physical_width)
                            * u64::from(window.resolution.physical_height)
                    }
                    RenderFrameTarget::Image(_) => 0,
                };
                self.resources.stage_target(
                    frame.packet.temporal_target(),
                    planned.working_set_bytes,
                    pixels,
                );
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
                    || self.resources.uploads.has_recording_ranges()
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
            self.resources.journal.recorded();
            let (ticket, submission, staging_maps) = {
                nara_app::profile_scope!("nara.render.queue_submit");
                context.submit_owned_with_staging(
                    owner,
                    commands,
                    retained,
                    self.resources.uploads.recording_staging(),
                )?
            };
            for (frame, _) in &active_jobs {
                for view in &frame.explicit_plans {
                    if let Some(handle) = frame.plans[view].transaction {
                        crate::gpu::HistoryHook::submitted(
                            &mut self.passes,
                            handle.id(),
                            ticket.ticket(),
                        );
                    }
                }
            }
            self.resources.journal.submitted(
                &ticket,
                targets.iter().map(|t| t.packet.temporal_target()),
                &mut self.passes,
            );
            retired_submission = Some(ticket.clone());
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
        let peak = context.callbacks().peak_residency();
        for report in &mut self.resources.journal.reports {
            report.resident_peak_bytes = report.resident_peak_bytes.max(peak);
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
            if let Some(ticket) = retired_submission.as_ref() {
                self.resources.journal.reject_submission(ticket);
            }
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
