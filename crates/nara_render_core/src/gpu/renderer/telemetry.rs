//! Submission feedback, profiling, memory ledger and telemetry publication.

use super::*;

impl Renderer {
    #[cfg(feature = "gpu-resource-stats")]
    pub fn gpu_work_health(&self) -> GpuWorkHealth {
        let (submissions, maps, completed_serial) = self.context.callbacks().work_counts();
        GpuWorkHealth {
            pressure: self.effective_memory_pressure(),
            epoch: self.context.epoch().get(),
            submissions,
            maps,
            completed_serial,
        }
    }
    /// Read one ticket without consuming the timing export stream. Never substitute
    /// a queue estimate for a pending, dropped or failed timestamp query.
    pub fn submission_feedback(&self, submission: &GpuSubmission) -> SubmissionFeedback {
        use SubmissionFeedback::*;
        use nara_render_settings::ResolutionTimingSource;
        if self.context.is_lost() || submission.ticket().epoch != self.context.epoch() {
            return Unavailable;
        }
        match submission.status() {
            crate::gpu::GpuWorkStatus::Pending => return Pending,
            crate::gpu::GpuWorkStatus::Complete => {}
            _ => return Unavailable,
        }
        #[cfg(feature = "timestamp-support")]
        if let Some(profiler) = &self.timing {
            let ticket = submission.ticket();
            if let Some((sample, _)) = profiler.for_submission(ticket) {
                return Ready(ResolutionTimingSource::GpuTimestamp, sample.duration);
            }
            return if profiler.is_pending(ticket) {
                Pending
            } else {
                Unavailable
            };
        }
        submission
            .completion_latency()
            .filter(|t| !t.is_zero() && *t < std::time::Duration::from_millis(100))
            .map_or(Unavailable, |t| {
                Ready(ResolutionTimingSource::CompletionEstimate, t)
            })
    }
    /// Number of shader counter words shared by passes in one submission.
    #[cfg(feature = "timestamp-support")]
    pub const GPU_COUNTER_COUNT: usize = timing::GPU_COUNTER_COUNT;

    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_timing(&self) -> Option<crate::gpu::GpuFrameTiming> {
        self.timing.as_ref()?.latest()
    }

    /// Returns completed graph pass timings when render diagnostics requested a sample.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_pass_timings(&self) -> Option<&crate::gpu::GpuPassTimings> {
        self.timing.as_ref()?.latest_passes()
    }

    /// The full scope tree of the latest completed sample, when requested.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_scope_timings(&self) -> Option<&GpuScopeTimings> {
        Some(self.latest_gpu_pass_timings()?.scopes())
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub fn vram_ledger(&self) -> nara_telemetry::VramLedgerSnapshot {
        self.vram_ledger_with_residency(self.residency_snapshot(), 0)
    }

    /// Reuse a throttled allocator report while updating the pool totals every frame.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn vram_ledger_with_residency(
        &self,
        residency: Option<crate::gpu::GpuResidencySnapshot>,
        sample_age_frames: u32,
    ) -> nara_telemetry::VramLedgerSnapshot {
        use nara_telemetry::{Measurement::Measured, VramLedgerSnapshot};
        let (active, idle) = self.resources.textures.tracked_bytes();
        let images = self.resources.images.mip_residency_stats();
        let sampled = images
            .active_bytes
            .saturating_add(images.pending_upload_bytes)
            .saturating_add(images.pending_migration_bytes)
            .saturating_add(images.unretired_bytes);
        let ring = self.resources.uploads.active_bytes();
        // The device-wide mesh pool is repeated per view. Query one submitted
        // view, excluding old snapshots retained for other targets.
        let mesh = self
            .passes
            .view_renderer(crate::ViewPipelineId::RENDER_3D)
            .map_or(Some(0), |pass| {
                let key = self.mesh_view?;
                let mut telemetry = GpuTelemetry::default();
                pass.collect_telemetry(&mut telemetry, &mut RenderShaderErrors::default());
                telemetry
                    .gpu_driven_stats
                    .get(&key)
                    .map(|stats| stats.pool_bytes)
            });
        let total = [active, idle, sampled, ring, mesh.unwrap_or(0)]
            .into_iter()
            .fold(0u64, u64::saturating_add);
        let mut v = VramLedgerSnapshot {
            transient_targets: Measured(active),
            idle_pool: Measured(idle),
            sampled_images: Measured(sampled),
            mesh_pool: mesh.map(Measured).unwrap_or_default(),
            frame_ring: Measured(ring),
            nara_tracked_bytes: Measured(total),
            coverage: if mesh.is_some() {
                nara_telemetry::TrackingCoverage::Complete
            } else {
                nara_telemetry::TrackingCoverage::Partial
            },
            sample_age_frames,
            ..Default::default()
        };
        if let Some(r) = residency {
            v.allocator_active = Measured(r.active_bytes);
            v.allocator_reserved = Measured(r.reserved_bytes);
        }
        v
    }
    /// Register a read-only lookup on the host's concrete 3D view pass.
    /// Hosts with mesh rendering should install this before submitting profiled frames.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn set_material_stats_provider(&mut self, provider: MaterialStatsProvider) {
        self.material_provider = Some(provider);
    }

    /// Capture CPU and resource state before another submission can replace it.
    /// The caller supplies its frame interval, excluding readback waits.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn record_profile(
        &self,
        telemetry: &mut GpuTelemetry,
        report: &RenderReport,
        cpu_elapsed: std::time::Duration,
        label: Option<String>,
    ) -> Result<(), WgpuRenderError> {
        use nara_telemetry::{Measurement, ProfileSnapshotV1, SubmissionTicket};
        let raw = report.ticket.ticket();
        if report.telemetry_owner != self.telemetry_owner
            || self.native_work.map(|(id, _)| id) != Some(raw)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "profile requires the renderer's current submission",
            ));
        }
        if telemetry.profile_owner != Some(self.telemetry_owner) {
            if telemetry.profile_owner.is_some() {
                telemetry.profiles = Default::default();
            }
            telemetry.profile_owner = Some(self.telemetry_owner);
        }
        telemetry.threading_status = self.threading_status;
        telemetry.material_submission = self.material_submission;
        let ticket = SubmissionTicket {
            epoch: raw.epoch.get(),
            serial: raw.serial,
        };
        let mut snapshot = ProfileSnapshotV1::new(ticket);
        snapshot.label = label;
        snapshot.cpu_total_ns =
            Measurement::Measured(cpu_elapsed.as_nanos().try_into().unwrap_or(u64::MAX));
        snapshot.threading = profile::threading(self.threading_status);
        snapshot.submission = profile::submission(self.material_submission);
        snapshot.vram = self.vram_ledger();
        telemetry.profiles.record_cpu(ticket, snapshot);
        self.resolve_profiles(telemetry);
        Ok(())
    }

    /// Check every pending ticket, including completions skipped by latest-only polling.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn resolve_profiles(&self, telemetry: &mut GpuTelemetry) {
        if telemetry.profile_owner != Some(self.telemetry_owner) {
            return;
        }
        let history = &mut telemetry.profiles;
        for ticket in history.pending_tickets().collect::<Vec<_>>() {
            let raw = crate::gpu::SubmissionTicket {
                epoch: self.context.epoch(),
                serial: ticket.serial,
            };
            let status = if raw.epoch.get() == ticket.epoch {
                self.timing_status(raw)
            } else {
                nara_telemetry::Measurement::Expired(nara_telemetry::ReasonCode::EpochReplaced)
            };
            if status.is_pending() {
                continue;
            }
            #[cfg(feature = "timestamp-support")]
            let passes = self
                .gpu_timings_for_submission(raw)
                .and_then(|(_, passes)| passes)
                .map(profile::passes)
                .unwrap_or_default();
            #[cfg(not(feature = "timestamp-support"))]
            let passes = Vec::new();
            history.record_gpu_status(ticket, status, passes);
        }
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub fn timing_status(
        &self,
        ticket: crate::gpu::SubmissionTicket,
    ) -> nara_telemetry::Measurement<u64> {
        #[cfg(feature = "timestamp-support")]
        {
            use nara_telemetry::{Measurement, ReasonCode};
            if let Some(error) = self.timing_error {
                error.measurement()
            } else if ticket.epoch != self.context.epoch() {
                Measurement::Expired(ReasonCode::EpochReplaced)
            } else if self.context.is_lost() {
                Measurement::Expired(ReasonCode::DeviceLost)
            } else {
                self.timing
                    .as_ref()
                    .map_or(Measurement::Expired(ReasonCode::DeviceLost), |p| {
                        p.status(ticket)
                    })
            }
        }
        #[cfg(not(feature = "timestamp-support"))]
        {
            let _ = ticket;
            nara_telemetry::Measurement::Disabled
        }
    }
    #[cfg(feature = "gpu-resource-stats")]
    pub fn publish_submission(&self, _world: &mut World, _report: &RenderReport, _capture: bool) {
        nara_app::with_telemetry!({
            use nara_telemetry::{Measurement::Measured, SubmissionTicket};
            if _report.telemetry_owner != self.telemetry_owner {
                return;
            }
            let Some(key) = _report.frame_key else { return };
            let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() else {
                return;
            };
            let id = _report.ticket.ticket();
            let ticket = SubmissionTicket {
                epoch: id.epoch.get(),
                serial: id.serial,
            };
            if !t.register_gpu(self.telemetry_owner, key, ticket) {
                return;
            }
            let (residency, age) = if !_capture
                && !t.capture_mode
                && let Some(sample) = t.allocator
                && let Some(age) = sample.age(ticket.epoch, key.sequence)
            {
                (
                    sample.bytes.map(|(active_bytes, reserved_bytes)| {
                        crate::gpu::GpuResidencySnapshot {
                            active_bytes,
                            reserved_bytes,
                        }
                    }),
                    age,
                )
            } else {
                let residency = self.residency_snapshot();
                t.allocator = Some(nara_telemetry::AllocatorSample {
                    epoch: ticket.epoch,
                    sequence: key.sequence,
                    bytes: residency.map(|r| (r.active_bytes, r.reserved_bytes)),
                });
                (residency, 0)
            };
            let v = self.vram_ledger_with_residency(residency, age);
            let Some(f) = t.history.iter_mut().find(|f| f.key == key) else {
                return;
            };
            f.vram = v;
            let work = _report.work;
            let add = |m: &mut nara_telemetry::Measurement<u64>, n: u64| {
                *m = Measured(m.value().copied().unwrap_or_default().saturating_add(n))
            };
            add(
                &mut f.allocations,
                work.created_texture_calls
                    .saturating_add(work.created_buffer_calls),
            );
            add(&mut f.uploaded_bytes, work.total_uploaded_bytes);
            add(
                &mut f.draw_calls,
                _report
                    .targets
                    .iter()
                    .map(|r| _report.draw_calls(r.packet.target()) as u64)
                    .sum(),
            );
        });
    }
    /// Unique query pool owner even when multiple renderers share a device.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn telemetry_owner(&self) -> u64 {
        self.telemetry_owner
    }

    /// Call on explicit device replacement, before dropping this renderer.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn retire_telemetry(&self, _world: &mut World) {
        nara_app::with_telemetry!({
            if let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() {
                t.resolve_gpu(self.telemetry_owner, self.context.epoch().get(), |_, _| {
                    nara_telemetry::Measurement::Expired(nara_telemetry::ReasonCode::EpochReplaced)
                });
            }
        });
    }
    #[cfg(feature = "gpu-resource-stats")]
    fn publish_completions(&self, _world: &mut World) {
        nara_app::with_telemetry!({
            let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() else {
                return;
            };
            let epoch = self.context.epoch();
            #[cfg(feature = "timestamp-support")]
            let mut details = std::mem::take(&mut t.gpu_details);
            t.resolve_gpu(self.telemetry_owner, epoch.get(), |_key, ticket| {
                let raw = crate::gpu::SubmissionTicket {
                    epoch,
                    serial: ticket.serial,
                };
                let state = self.timing_status(raw);
                #[cfg(feature = "timestamp-support")]
                if let Some((_, Some(passes))) = self.gpu_timings_for_submission(raw) {
                    if details.len() >= 32 {
                        details.pop_front();
                    }
                    details.push_back(passes.scopes().pass_tree(_key, ticket, state));
                }
                state
            });
            #[cfg(feature = "timestamp-support")]
            {
                t.gpu_details = details;
            }
        });
    }
    /// Publishes the same ECS snapshot for window and offscreen hosts. A manual host can
    /// call this after a submission attempt and after servicing GPU completion callbacks.
    pub fn publish_telemetry(&self, world: &mut World) {
        #[cfg(feature = "gpu-resource-stats")]
        self.publish_completions(world);
        world.init_resource::<GpuTelemetry>();
        world.resource_scope(|world, mut telemetry: nara_ecs::Mut<GpuTelemetry>| {
            telemetry.native_work = self.native_work;
            #[cfg(feature = "gpu-resource-stats")]
            {
                telemetry.threading_status = self.threading_status;
                telemetry.material_submission = self.material_submission;
                self.resolve_profiles(&mut telemetry);
            }
            #[cfg(feature = "timestamp-support")]
            {
                telemetry.publish_completed(
                    self.timing.as_ref().and_then(|p| p.latest_submission()),
                    self.counters.as_ref().and_then(GpuCounterPool::latest),
                );
            }
            let mut errors = world.get_resource_or_init::<RenderShaderErrors>();
            self.passes.collect_telemetry(&mut telemetry, &mut errors);
        });
    }

    /// Returns a completed counter sample after polling. The slot retains its values until
    /// its next successful readback. An unused bank produces no sample for that submission.
    #[cfg(feature = "timestamp-support")]
    pub fn gpu_counters_for_submission(
        &self,
        ticket: crate::gpu::SubmissionTicket,
    ) -> Option<&[u32]> {
        self.counters.as_ref()?.for_submission(ticket)
    }

    /// Returns the retained frame and optional graph timings after polling the renderer.
    #[cfg(feature = "timestamp-support")]
    pub fn gpu_timings_for_submission(
        &self,
        ticket: crate::gpu::SubmissionTicket,
    ) -> Option<(
        crate::gpu::GpuFrameTiming,
        Option<&crate::gpu::GpuPassTimings>,
    )> {
        self.timing.as_ref()?.for_submission(ticket)
    }

    /// Drains retained timing samples for export after polling the renderer.
    #[cfg(feature = "timestamp-support")]
    pub fn drain_gpu_timings(
        &mut self,
    ) -> impl Iterator<
        Item = (
            crate::gpu::SubmissionTicket,
            crate::gpu::GpuFrameTiming,
            Option<crate::gpu::GpuPassTimings>,
        ),
    > + '_ {
        self.timing
            .iter_mut()
            .flat_map(crate::gpu::GpuTimestampProfiler::drain_completed)
    }

    /// Converts the latest completed pass timings to this recorder's timeline. Enable render
    /// diagnostics when submitting frames to request per-pass timestamp queries.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_trace_spans(
        &self,
        recorder: &nara_app::profiling::ChromeTraceRecorder,
    ) -> Vec<nara_app::profiling::GpuTraceSpan> {
        self.latest_gpu_pass_timings()
            .map_or_else(Vec::new, |timings| timings.to_trace_spans(recorder))
    }

    /// Adds this report's allocations and the current transient and history pool residency.
    /// Includes GPU time when the retained timing matches the report and snapshot.
    /// Without resource statistics, returns NotCompiled. Pool residency is still live,
    /// and independent timestamp samples remain accessible through GpuTelemetry.
    pub fn populate_gpu_budget(
        &self,
        snapshot: &mut nara_app::profiling::RuntimeBudgetSnapshot,
        report: &RenderReport,
    ) -> GpuTimingState {
        let work = report.resource_work();
        snapshot.gpu_created_buffers = work.map_or(0, |w| w.created_buffer_calls);
        snapshot.gpu_created_textures = work.map_or(0, |w| w.created_texture_calls);
        let (idle_bytes, active) = self.resources.texture_residency();
        snapshot.gpu_idle_texture_bytes = idle_bytes;
        snapshot.gpu_active_textures = active as u64;
        snapshot.gpu_frame_ms = None;
        if work.is_none() {
            return GpuTimingState::NotCompiled;
        }
        #[cfg(feature = "timestamp-support")]
        {
            let Some(profiler) = &self.timing else {
                return GpuTimingState::Unsupported;
            };
            if let Some((frame, _)) = profiler.for_submission(report.ticket.ticket())
                && frame.frame_index == snapshot.frame_index
            {
                snapshot.gpu_frame_ms = Some(frame.duration.as_secs_f64() * 1_000.0);
                GpuTimingState::Collected
            } else {
                GpuTimingState::Pending
            }
        }
        #[cfg(not(feature = "timestamp-support"))]
        GpuTimingState::NotCompiled
    }
}

#[cfg(all(test, feature = "gpu-resource-stats", not(target_family = "wasm")))]
#[test]
fn profile_rejects_stale_cpu_reports_and_preserves_unavailable_gpu_status() {
    use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};
    use nara_render_settings::{RenderThreadingConfig, RenderThreadingMode};
    use nara_telemetry::{Measurement::Measured, ProfileTicketAlignment, TrackingCoverage};
    use std::time::Duration;
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    let context = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let mut renderer = Renderer::new(context);
    let mut world = World::new();
    world.insert_resource(RenderThreadingConfig::new(RenderThreadingMode::Pipelined));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let frame = |index| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image(target);
        builder.build().unwrap()
    };
    let mut telemetry = GpuTelemetry::default();
    let first = renderer.render_frame(&world, &frame(1), &[]).unwrap();
    let elapsed = Duration::from_nanos(123);
    renderer
        .record_profile(&mut telemetry, &first.report, elapsed, None)
        .unwrap();
    renderer.render_frame(&world, &frame(2), &[]).unwrap();
    assert!(
        renderer
            .record_profile(&mut telemetry, &first.report, elapsed, None)
            .is_err()
    );
    renderer.resolve_profiles(&mut telemetry);
    let sample = telemetry.latest_profile().unwrap();
    assert_eq!(
        sample.cpu_ticket.serial,
        first.report.ticket.ticket().serial
    );
    assert_eq!(sample.gpu_ticket, None);
    assert_eq!(sample.alignment, ProfileTicketAlignment::Unavailable);
    assert_eq!(sample.cpu_total_ns, Measured(123));
    assert_eq!(
        sample.gpu_total_ns,
        renderer.timing_status(first.report.ticket.ticket())
    );
    assert_eq!(sample.threading.effective, "SingleThreaded");
    assert_eq!(
        sample.threading.fallback_reason.as_deref(),
        Some("RenderThreadUnavailable")
    );
    assert!(sample.passes.is_empty());
    let graph = first
        .report
        .graph_inspection(RenderFrameTarget::Image(target))
        .unwrap();
    assert_eq!(
        graph.scheduling_layers().iter().flatten().count(),
        graph.passes.len()
    );
    let v = sample.vram;
    assert_eq!(v.coverage, TrackingCoverage::Complete);
    let total = [
        v.transient_targets,
        v.idle_pool,
        v.sampled_images,
        v.mesh_pool,
        v.frame_ring,
    ]
    .into_iter()
    .map(|m| *m.value().unwrap())
    .sum();
    assert_eq!(v.nara_tracked_bytes, Measured(total));
}
