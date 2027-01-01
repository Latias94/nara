use super::*;

impl FoliageTrailShared {
    pub(in crate::foliage::feature) fn record_pending(
        &mut self,
        target: &mut impl TrailEncodeTarget,
        recorded_by_view: Option<RenderViewId>,
    ) -> Result<(), WgpuRenderError> {
        if self.storage_unavailable
            || !target
                .gpu_context()
                .capabilities()
                .supports_compute_storage_textures()
            || self.ring_keys.is_empty()
        {
            return Ok(());
        }
        let epoch = target.gpu_context().epoch();
        if self
            .device
            .gpu
            .as_ref()
            .is_none_or(|gpu| gpu.epoch != epoch)
        {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                target.gpu_context(),
                "foliage trail",
                &[&trail_compute_layout_entries()],
                crate::shader::builtin::FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                0,
            )?;
            let state = TrailGpuState::new(
                target,
                self.previous_budget.resume(epoch, self.budget_limit),
            );
            self.device.gpu = Some(state);
        }
        let submission = self.submission;
        let gpu = self
            .device
            .gpu
            .as_mut()
            .ok_or(WgpuRenderError::DeviceLost)?;
        gpu.dispatches.clear();
        for index in 0..self.ring_keys.len() {
            let key = self.ring_keys[index];
            let plan = &self.plans[&key];
            let stamp = plan
                .stamp
                .ok_or(WgpuRenderError::InvalidTarget("missing trail stamp"))?;
            let ring = gpu.rings.try_prepare(
                key,
                stamp,
                |_| true,
                || TrailRing::new(target, &gpu.budget, &gpu.compute_layout, plan),
            )?;
            for texture in &ring.textures {
                target.uploads().retain_charge(texture);
            }

            if ring.recording(submission).is_some() {
                continue;
            }

            // Use the single extraction-plan decision so contact Y encoding and GPU sampling
            // share one vertical reference frame. Only force reset if an epoch loss recreated
            // the ring mid-frame, while keeping `plan.next_ref_y` aligned with `plan.interactors`.
            let epoch_recreated = ring.committed.stamp.is_none() && !plan.effective_reset;
            let effective_reset = plan.effective_reset || epoch_recreated;
            let shift = if effective_reset { [0, 0] } else { plan.shift };
            let decay = if epoch_recreated { 1.0 } else { plan.decay };
            let next_pending_decay_dt = if epoch_recreated {
                0.0
            } else {
                plan.next_pending_decay_dt
            };
            let next_ref_y = plan.next_ref_y;
            let remaining_active_seconds = remaining_history(
                ring.committed.remaining_active_seconds / ring.committed.recovery_seconds,
                plan.recovery_seconds,
                decay,
                effective_reset,
                !plan.interactors.is_empty(),
            );

            let mut staged = TrailRingState {
                target: plan.target,
                stamp: plan.stamp,
                elapsed: Some(plan.elapsed),
                pending_decay_dt: next_pending_decay_dt,
                recovery_seconds: plan.recovery_seconds,
                remaining_active_seconds,
                submission,
                recorded_by_view,
                ..ring.committed
            };
            ring.usage.staged_camera = plan.camera;
            // Paused or sub-threshold decay with zero camera shift and no history reset: preserve
            // committed texels verbatim without running a compute pass or flipping parity.
            if !effective_reset && decay == 1.0 && shift == [0, 0] && plan.interactors.is_empty() {
                ring.staged = Some(staged);
                continue;
            }

            let write_slot = 1 - ring.committed.slot;
            let uniform = TrailUniform {
                grid: [
                    shift[0],
                    shift[1],
                    plan.interactors.len() as i32,
                    i32::from(effective_reset),
                ],
                params: [plan.texel_size, decay, plan.extent_m, next_ref_y as f32],
            };
            let uniform_upload = target.upload_buffer(
                "nara_foliage3d_trail_uniform_upload",
                wgpu::BufferUsages::COPY_SRC,
                bytemuck::bytes_of(&uniform),
            )?;
            target.encoder().copy_buffer_to_buffer(
                &uniform_upload,
                0,
                &ring.uniform_buffer,
                0,
                size_of::<TrailUniform>() as u64,
            );
            if !plan.interactors.is_empty() {
                let bytes = bytemuck::cast_slice(&self.interactors[plan.interactors.clone()]);
                let interactor_upload = target.upload_buffer(
                    "nara_foliage3d_trail_interactors_upload",
                    wgpu::BufferUsages::COPY_SRC,
                    bytes,
                )?;
                target.encoder().copy_buffer_to_buffer(
                    &interactor_upload,
                    0,
                    &ring.interactor_buffer,
                    0,
                    bytes.len() as u64,
                );
            }
            gpu.dispatches.push(ring.compute_groups[write_slot].clone());
            staged.slot = write_slot;
            staged.cell = plan.curr_cell;
            staged.origin_world_xz = plan.origin_world_xz;
            staged.extent = plan.extent_m;
            staged.ref_y = next_ref_y;
            ring.staged = Some(staged);
        }
        if !gpu.dispatches.is_empty() {
            target.record_trail(|target| {
                let mut pass = target.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_foliage3d_trail"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&gpu.pipeline);
                let [x, y, z] = dispatch::dispatch_workgroups_2d(
                    [TRAIL_RESOLUTION, TRAIL_RESOLUTION],
                    FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                );
                for group in gpu.dispatches.drain(..) {
                    pass.set_bind_group(0, &group, &[]);
                    pass.dispatch_workgroups(x, y, z);
                }
            });
        }
        Ok(())
    }
}
/// Private submission-level `PreVisibility` producer for the persistent foliage trail ring buffer.
/// Ensures CSM Shadow, Depth Prepass, and Color all sample the exact same trail generation.
pub(in crate::foliage::feature) struct FoliageTrailPreVisibility {
    shared: Arc<crate::gpu::CacheSlot<FoliageTrailShared>>,
}

impl FoliageTrailPreVisibility {
    pub(in crate::foliage::feature) fn new(
        shared: Arc<crate::gpu::CacheSlot<FoliageTrailShared>>,
    ) -> Self {
        Self { shared }
    }
}

impl RenderFeature3d for FoliageTrailPreVisibility {
    fn name(&self) -> &'static str {
        "world.foliage.trail"
    }

    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.shared.checkout().prepare_device(capabilities);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.shared
            .checkout()
            .begin_frame_extraction(world, frames, complete);
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.shared.checkout().finish_target(frame, submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.shared.checkout().retire_targets(retired);
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn plan_pre_visibility(
        &self,
        _pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.shared.checkout().record_pending(gpu, None)
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.shared.checkout().finish_submission(submitted);
    }

    fn clear_caches(&mut self) {
        self.shared.checkout().clear_caches();
    }
}
