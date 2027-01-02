use super::*;
use crate::{
    ImageRegion, RenderViewId, ViewResolutionRequest, ViewTargetRole,
    gpu::{
        AdmissionChange, AdmissionOutcome, AdmissionStep, FallbackReason as Reason,
        HistoryVersionPoolConfig as Pool, ReconstructionMode as Mode, RenderBudgetPreset,
        ResolvedAdmissionReport, ResolvedViewPlan, TemporalViewId, ViewTemporalCamera,
        ViewTemporalCuts,
        pass::resources::journal::{AdmittedCapacity, Sample},
    },
};
use nara_render_settings::{
    AdmissionPolicy, TemporalCameraRequest, UpscalerPreference, UpscalerRequest,
};

pub(super) struct Choice {
    #[cfg(not(target_family = "wasm"))]
    external: Option<crate::gpu::external_upscaler::ExternalUpscalerPlan>,
    budget: RenderMemoryBudget,
    density: ViewResolutionRequest,
    min: f32,
    reduce_bloom: Option<bool>,
    strict: bool,
    builtin_available: bool,
    requested: AdmissionOutcome,
    current: AdmissionOutcome,
    reason: Option<Reason>,
    steps: Vec<AdmissionStep>,
    bloom_radius: f32,
}
impl Choice {
    fn fallback(
        &mut self,
        view: RenderViewId,
        reason: Reason,
        mode: Mode,
    ) -> Result<(), WgpuRenderError> {
        if self.strict {
            return Err(WgpuRenderError::Admission { view, reason });
        }
        self.reason.get_or_insert(reason);
        self.steps.push(AdmissionStep {
            reason,
            change: if reason == Reason::UnsupportedMsaa {
                AdmissionChange::Samples {
                    from: self.current.sample_count,
                    to: 1,
                }
            } else {
                AdmissionChange::Reconstruction {
                    from: self.current.reconstruction,
                    to: mode,
                }
            },
        });
        self.current.reconstruction = mode;
        Ok(())
    }
    fn inspect(
        world: &World,
        input: &RenderInput,
        view: &crate::ExtractedView,
        budget: RenderMemoryBudget,
        gpu: &GpuContext,
        passes: &RenderPassRegistry,
    ) -> Result<Self, WgpuRenderError> {
        let preset = budget.preset;
        let packet = input.packet();
        let id = view.id;
        let camera = packet
            .view_override::<TemporalCameraRequest>(id)
            .copied()
            .or_else(|| {
                passes
                    .view_renderer(view.pipeline(world))?
                    .camera_request(world, view)
            });
        let request = packet.view_override::<UpscalerRequest>(id);
        let mut density = input.resolution_request;
        let manual = density.role == ViewTargetRole::ManualCanvas;
        if request.is_none() && camera.is_some_and(|c| c.taa == Some(true)) {
            density.requested_scale = 1.;
            density.maximum_scale = 1.;
        }
        let mut min = density.maximum_scale;
        if let Some(r) = request.filter(|_| !manual) {
            (min, density.maximum_scale) = r.scale().bounds();
            density.requested_scale = density.requested_scale.clamp(min, density.maximum_scale);
        }
        let native = crate::gpu::native_view_plan(packet, id)
            .ok_or(WgpuRenderError::InvalidTarget("invalid display rectangle"))?;
        let size = view.viewport.extent();
        let samples = camera.map_or(1, |c| c.samples);
        let spatial = if density.requested_scale == 1. {
            Mode::Identity
        } else {
            Mode::Spatial
        };
        let temporal = if preset == RenderBudgetPreset::Desktop {
            Mode::BuiltinTier1
        } else {
            Mode::BuiltinTier0
        };
        let mode = match request.map(|r| r.backend) {
            Some(UpscalerPreference::External(key)) => Mode::External(key),
            Some(UpscalerPreference::Builtin) => temporal,
            None if camera.is_some_and(|c| c.taa == Some(true)) => temporal,
            _ => spatial,
        };
        let requested = AdmissionOutcome {
            reconstruction: mode,
            sample_count: samples,
            render_allocation: if mode == Mode::Identity {
                native.resolution.display_allocation
            } else {
                crate::quantize_render_extent(size, density.maximum_scale)
            },
            history: Pool::for_preset(preset),
        };
        let bloom = packet
            .views()
            .iter()
            .position(|v| v.id == id)
            .and_then(|i| input.cameras.get(i)?.bloom);
        let mut c = Self {
            budget,
            #[cfg(not(target_family = "wasm"))]
            external: None,
            builtin_available: passes.reconstruction().is_some(),
            strict: request.is_some_and(|r| r.admission == AdmissionPolicy::Strict),
            min,
            reduce_bloom: bloom
                .filter(|b| b.mode == crate::gpu::BloomMode::MipChain && b.radius > 2.)
                .map(|_| false),
            density,
            requested,
            current: requested,
            reason: None,
            steps: Vec::new(),
            bloom_radius: bloom.map_or(0., |b| b.radius),
        };
        if manual && mode != Mode::Identity {
            c.fallback(id, Reason::IncompatiblePass, Mode::Identity)?;
        }
        if !matches!(mode, Mode::Identity | Mode::Spatial)
            && let Some(camera) = camera
        {
            let reason = if camera.taa == Some(false) {
                Some(Reason::TemporalDisabled)
            } else if !camera.motion {
                Some(Reason::MotionDisabled)
            } else if !camera.jitter {
                Some(Reason::JitterDisabled)
            } else {
                None
            };
            if let Some(reason) = reason {
                c.fallback(id, reason, spatial)?;
            }
        }
        if cfg!(target_family = "wasm") && matches!(c.current.reconstruction, Mode::External(_)) {
            c.fallback(id, Reason::BackendUnavailable, temporal)?;
        }
        if c.current.reconstruction != Mode::Identity
            && ((passes.reconstruction().is_none()
                && !matches!(c.current.reconstruction, Mode::External(_)))
                || packet.post_process_mode() == PostProcessMode::Disabled)
        {
            c.fallback(id, Reason::IncompatiblePass, Mode::Identity)?;
        }
        use wgpu::TextureFormat::*;
        if samples == 4 && !gpu.supports_msaa_4x(&[Rgba16Float, Depth32Float]) {
            c.fallback(id, Reason::UnsupportedMsaa, c.current.reconstruction)?;
            c.current.sample_count = 1;
        }
        let temporal_formats = [Rgba16Float, Depth32Float, R16Float, R8Unorm];
        if !matches!(c.current.reconstruction, Mode::Identity | Mode::Spatial) {
            let limits = gpu.device().limits();
            let fallback = if passes.reconstruction().is_some() {
                spatial
            } else {
                Mode::Identity
            };
            if limits.max_color_attachments < 2
                || limits.max_color_attachment_bytes_per_sample < 10
                || limits.max_sampled_textures_per_shader_stage < 7
            {
                c.fallback(id, Reason::UnsupportedDevice, fallback)?;
            } else if gpu.linear_scene_format() != Some(Rgba16Float)
                || temporal_formats.iter().any(|&format| {
                    let features = crate::gpu::texture_cache::device_format_features(
                        gpu.adapter(),
                        gpu.device().features(),
                        format,
                    );
                    !features.allowed_usages.contains(
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                    ) || (format == R8Unorm
                        && !features
                            .flags
                            .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE))
                })
            {
                c.fallback(id, Reason::UnsupportedFormat, fallback)?;
            }
        }
        if c.current.reconstruction == Mode::BuiltinTier1
            && (gpu.device().limits().max_color_attachments < 3
                || gpu.device().limits().max_color_attachment_bytes_per_sample < 18
                || gpu.device().limits().max_sampled_textures_per_shader_stage < 8)
        {
            c.fallback(id, Reason::UnsupportedDevice, Mode::BuiltinTier0)?;
        }
        if c.current.reconstruction == Mode::Identity {
            c.current.render_allocation = native.resolution.display_allocation;
        }
        Ok(c)
    }
    fn reuse_capacity(&mut self, previous: Sample, view: &crate::ExtractedView, display: Extent2d) {
        if let Some(cap) = previous.capacity
            && !self.strict
            && self.reason.is_none()
            && previous.camera.viewport == view.viewport
            && previous.camera.extent == display
            && cap.budget == self.budget
            && cap.requested == self.requested
            && cap.min_scale == self.min
            && cap.max_scale <= self.density.maximum_scale
            && cap.bloom.is_some() == self.reduce_bloom.is_some()
        {
            // Replay only the rungs actually retained by the previous admission.
            if self.current.history != cap.resolved.history {
                self.degrade(0);
            }
            if self.current.reconstruction != cap.resolved.reconstruction {
                self.degrade(1);
            }
            if self.current.sample_count != cap.resolved.sample_count {
                self.degrade(2);
            }
            if self.reduce_bloom != cap.bloom {
                self.degrade(3);
            }
            while self.density.maximum_scale > cap.max_scale && self.degrade(4) {}
            if self.current.reconstruction != cap.resolved.reconstruction {
                self.degrade(5);
            }
            self.current = cap.resolved;
            self.density.maximum_scale = cap.max_scale;
            self.density.requested_scale = self.density.requested_scale.min(cap.max_scale);
            self.reduce_bloom = cap.bloom;
            self.reason = Some(Reason::ByteBudget);
        }
    }
    fn degrade(&mut self, step: u8) -> bool {
        if self.strict {
            return false;
        }
        let before = self.current;
        let scale = self.density.maximum_scale;
        let c = &mut self.current;
        match step {
            0 if c.history.max_in_flight > 1 => c.history.max_in_flight = 1,
            1 if matches!(c.reconstruction, Mode::External(_)) => {
                c.reconstruction = if self.builtin_available {
                    Mode::BuiltinTier0
                } else {
                    Mode::Identity
                }
            }
            1 if c.reconstruction == Mode::BuiltinTier1 => c.reconstruction = Mode::BuiltinTier0,
            2 if c.sample_count == 4 => c.sample_count = 1,
            3 if self.reduce_bloom == Some(false) => self.reduce_bloom = Some(true),
            4 if self.density.maximum_scale > self.min && c.reconstruction != Mode::Identity => {
                self.density.maximum_scale = (self.density.maximum_scale - 0.125).max(self.min);
                self.density.requested_scale =
                    self.density.requested_scale.min(self.density.maximum_scale);
            }
            5 if !matches!(c.reconstruction, Mode::Identity | Mode::Spatial) => {
                c.reconstruction = Mode::Spatial
            }
            _ => return false,
        }
        let change = match step {
            0 => AdmissionChange::InFlight {
                from: before.history.max_in_flight,
                to: c.history.max_in_flight,
            },
            2 => AdmissionChange::Samples {
                from: before.sample_count,
                to: c.sample_count,
            },
            3 => AdmissionChange::BloomRadius {
                from: self.bloom_radius,
                to: 2.,
            },
            4 => AdmissionChange::MaximumScale {
                from: scale,
                to: self.density.maximum_scale,
            },
            _ => AdmissionChange::Reconstruction {
                from: before.reconstruction,
                to: c.reconstruction,
            },
        };
        self.steps.push(AdmissionStep {
            reason: Reason::ByteBudget,
            change,
        });
        self.reason.get_or_insert(Reason::ByteBudget);
        true
    }
}
#[derive(Default)]
pub(super) struct Batch {
    switching_world: bool,
    choices: HashMap<RenderViewId, Choice>,
}
impl Batch {
    pub fn inspect(
        renderer: &Renderer,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
    ) -> Result<Self, WgpuRenderError> {
        let mut seen = HashSet::new();
        let mut batch = Self {
            switching_world: renderer.resources.switching_world(world.id()),
            ..Default::default()
        };
        let budget = renderer.effective_memory_budget(world);
        for (input, _) in jobs {
            for view in input.packet.views() {
                if !seen.insert(view.id) {
                    return Err(WgpuRenderError::DuplicateView(view.id));
                }
                if view.dimension() == crate::ViewDimension::ThreeD
                    && !input.plans.contains_key(&view.id)
                {
                    let mut choice = Choice::inspect(
                        world,
                        input,
                        view,
                        budget,
                        &renderer.context,
                        &renderer.passes,
                    )?;
                    let mut key = identity(input.packet(), renderer.context.epoch(), view.id);
                    if let Some(window) = input.packet.presentation_window()
                        && input.packet.image_registration().is_none()
                        && let Some(lifecycle) =
                            world.get_resource::<nara_window::LifecycleStateMachine>()
                        && let Some(state) = lifecycle.window(window.id)
                    {
                        key.registration_generation = state.generation.get();
                    }
                    if !batch.switching_world
                        && let Some(previous) = renderer.resources.journal.previous(key)
                    {
                        choice.reuse_capacity(previous, view, input.packet.target().extent());
                    }
                    batch.choices.insert(view.id, choice);
                }
            }
        }
        Ok(batch)
    }
    pub fn common_grid(
        &mut self,
        input: &RenderInput,
        req: &crate::gpu::frame_graph::FrameRequirements,
    ) -> Result<bool, WgpuRenderError> {
        let mut changed = false;
        for (index, view) in input.packet.views().iter().enumerate() {
            if !req.common_grid(index) {
                continue;
            }
            if input.explicit_plans.contains(&view.id)
                && input.plans[&view.id].reconstruction != Mode::Identity
            {
                return Err(WgpuRenderError::Admission {
                    view: view.id,
                    reason: Reason::IncompatiblePass,
                });
            }
            if let Some(c) = self.choices.get_mut(&view.id)
                && c.current.reconstruction != Mode::Identity
            {
                c.fallback(view.id, Reason::IncompatiblePass, Mode::Identity)?;
                changed = true;
            }
        }
        Ok(changed)
    }
    pub fn degrade(&mut self) -> bool {
        for step in 0..=5 {
            let mut changed = false;
            for c in self.choices.values_mut() {
                changed |= c.degrade(step);
            }
            if changed {
                return true;
            }
        }
        false
    }
    pub fn resolve(&mut self, input: &mut RenderInput) -> Result<(), WgpuRenderError> {
        for (index, view) in input.packet.views().iter().enumerate() {
            let Some(c) = self.choices.get_mut(&view.id) else {
                continue;
            };
            let mut plan = crate::gpu::native_view_plan(&input.packet, view.id)
                .ok_or(WgpuRenderError::InvalidTarget("invalid display view"))?;
            if c.current.reconstruction != Mode::Identity {
                let display = ImageRegion {
                    active: view.viewport,
                    allocation: plan.resolution.display_allocation,
                };
                plan = ResolvedViewPlan::native(
                    c.density
                        .resolve(display)
                        .ok_or(WgpuRenderError::InvalidTarget("invalid render density"))?,
                );
            }
            c.current.render_allocation = plan.resolution.render_allocation;
            if c.reduce_bloom == Some(true)
                && let Some(bloom) = input
                    .cameras
                    .get_mut(index)
                    .and_then(|camera| camera.bloom.as_mut())
            {
                bloom.radius = 2.;
                input.compact_bloom.insert(index);
            }
            plan.sample_count = c.current.sample_count;
            plan.reconstruction = c.current.reconstruction;
            input.plans.insert(view.id, plan);
        }
        Ok(())
    }
    pub fn filter_busy(
        &self,
        resources: &GpuFrameResources,
        epoch: crate::gpu::GpuEpoch,
        jobs: &mut Vec<(RenderInput, Option<JobTarget<'_>>)>,
        retry: &mut HashSet<RenderTarget>,
    ) -> bool {
        let mut blocked = HashSet::new();
        let total = jobs.len();
        jobs.retain(|(input, _)| {
            let packet = &input.packet;
            let busy = packet.image_inputs().iter().any(|i| blocked.contains(i))
                || packet.views().iter().any(|v| {
                    self.choices.get(&v.id).is_some_and(|c| {
                        resources
                            .journal
                            .transactions
                            .saturated(identity(packet, epoch, v.id), c.current.history)
                    })
                });
            if busy {
                retry.insert(packet.target().logical_id());
                if let RenderFrameTarget::Image(i) = packet.target() {
                    blocked.insert(i.image());
                }
            }
            !busy
        });
        total == 0 || !jobs.is_empty()
    }
    pub fn reserve(
        &self,
        resources: &mut GpuFrameResources,
        epoch: crate::gpu::GpuEpoch,
        jobs: &mut [(RenderInput, Option<JobTarget<'_>>)],
    ) -> Result<(), WgpuRenderError> {
        let j = &mut resources.journal;
        j.pools.clear();
        let mut images: HashMap<Handle<RenderImage2d>, Vec<crate::gpu::HistoryTransactionId>> =
            HashMap::new();
        let consumed: HashSet<_> = jobs
            .iter()
            .flat_map(|(i, _)| i.packet.image_inputs().iter().copied())
            .collect();
        for (input, _) in jobs {
            let packet = &input.packet;
            let dependencies: Vec<_> = packet
                .image_inputs()
                .iter()
                .filter_map(|i| images.get(i))
                .flatten()
                .copied()
                .collect();
            let mut ids = Vec::new();
            let mut signals = Vec::new();
            for view in packet.views() {
                let id = view.id;
                let Some(c) = self.choices.get(&id) else {
                    continue;
                };
                let crate::ViewMapping::ThreeD(m) = view.mapping else {
                    continue;
                };
                let key = identity(packet, epoch, id);
                let plan = input
                    .plans
                    .get_mut(&id)
                    .ok_or(WgpuRenderError::InvalidTarget("missing checked plan"))?;
                let prev = j.previous(key).filter(|_| !self.switching_world);
                let ordinal = prev.map_or(0, |s| s.ordinal.saturating_add(1));
                let inverse = m.clip_to_world_matrix();
                let ray = m
                    .ray(nara_core::Vec2::ZERO)
                    .ok_or(WgpuRenderError::InvalidTarget("invalid center ray"))?;
                let camera = ViewTemporalCamera {
                    world_to_clip: m.world_to_clip_matrix(),
                    relative_world_to_clip: m
                        .relative_world_to_clip_matrix()
                        .unwrap_or(m.world_to_clip_matrix()),
                    projection: m.view_to_clip_matrix(),
                    position: m.camera_world_position().unwrap_or(ray.origin()),
                    forward: ray.direction(),
                    right: inverse.x_axis.truncate().normalize_or_zero(),
                    extent: plan.resolution.display_allocation,
                    viewport: view.viewport,
                };
                if !matches!(plan.reconstruction, Mode::Identity | Mode::Spatial) {
                    plan.sampling.current =
                        nara_render_frame::temporal_sampling_point(plan.resolution, ordinal);
                }
                let sample = Sample {
                    capacity: (c.reason == Some(Reason::ByteBudget)).then_some(AdmittedCapacity {
                        requested: c.requested,
                        resolved: c.current,
                        budget: c.budget,
                        max_scale: c.density.maximum_scale,
                        min_scale: c.min,
                        bloom: c.reduce_bloom,
                    }),
                    camera,
                    origin: packet.world_origin_offset(),
                    camera_origin_exempt: packet
                        .view_override::<nara_render_settings::CameraOriginExempt>(id)
                        .is_some_and(|v| v.0),
                    entity: view.camera_entity,
                    layers: view.view_layers,
                    point: plan.sampling.current,
                    mode: plan.reconstruction,
                    ordinal,
                    cuts: packet
                        .view_override::<ViewTemporalCuts>(id)
                        .copied()
                        .unwrap_or_default(),
                };
                plan.reset = sample.reset(prev);
                plan.sampling.previous = prev.filter(|_| !plan.reset.geometry).map(|p| p.point);
                let tx = j
                    .transactions
                    .reserve(key, c.current.history, dependencies.clone())?;
                let signal = Arc::new(std::sync::atomic::AtomicU8::new(0));
                j.stage(tx, key, Some(sample), plan.reset, packet, signal.clone());
                signals.push((id, signal));
                j.pools.insert(id, c.current.history);
                plan.transaction = j.transactions.handle(tx);
                ids.push(tx);
            }
            if let RenderFrameTarget::Image(image) = packet.target() {
                // A producer without a temporal camera still owns a publication receipt.
                if ids.is_empty() && consumed.contains(&image.image()) {
                    let id = RenderViewId::try_acquire()
                        .ok_or(WgpuRenderError::Capacity("image publication receipts"))?;
                    let key = identity(packet, epoch, id);
                    let tx =
                        j.transactions
                            .reserve(key, Pool { max_in_flight: 1 }, dependencies)?;
                    let signal = Arc::new(std::sync::atomic::AtomicU8::new(0));
                    j.stage(
                        tx,
                        key,
                        None,
                        crate::gpu::TemporalReset::NONE,
                        packet,
                        signal.clone(),
                    );
                    signals.push((id, signal));
                    ids.push(tx);
                }
                images.insert(image.image(), ids);
            }
            for (id, signal) in signals {
                input.packet.bind_settlement(id, signal);
            }
        }
        Ok(())
    }
    pub fn report(
        &self,
        resources: &mut GpuFrameResources,
        gpu: &GpuContext,
        bytes: u64,
        jobs: &[(RenderInput, Option<JobTarget<'_>>)],
    ) {
        let bytes = resources.history_charges(bytes);
        let resident_peak_bytes = gpu.callbacks().peak_residency().max(bytes);
        resources.journal.steps.extend(
            self.choices
                .iter()
                .filter(|(id, _)| resources.journal.pools.contains_key(id))
                .map(|(&id, c)| (id, c.steps.clone())),
        );
        let reports = &mut resources.journal.reports;
        reports.clear();
        for (input, _) in jobs {
            for (&view_id, plan) in &input.plans {
                if let Some(c) = self.choices.get(&view_id)
                    && resources.journal.pools.contains_key(&view_id)
                {
                    reports.push(ResolvedAdmissionReport {
                        target: input.packet.temporal_target(),
                        resolution: plan.resolution,
                        view_id,
                        requested: c.requested,
                        resolved: c.current,
                        reason: c.reason,
                        bytes,
                        resident_peak_bytes,
                    });
                }
            }
        }
        reports.sort_by_key(|r| r.view_id);
    }
}
impl Renderer {
    pub fn admission_steps(&self, view: RenderViewId) -> &[AdmissionStep] {
        self.resources
            .journal
            .steps
            .get(&view)
            .map_or(&[], Vec::as_slice)
    }
    pub fn admission_reports(&self) -> &[ResolvedAdmissionReport] {
        &self.resources.journal.reports
    }
}

fn identity(
    packet: &RenderFramePacket,
    epoch: crate::gpu::GpuEpoch,
    view_id: RenderViewId,
) -> TemporalViewId {
    TemporalViewId {
        epoch,
        source: packet.source_generation(),
        target: packet.temporal_target(),
        registration_generation: packet.image_registration().map_or_else(
            || packet.window_generation().map_or(0, |w| w.0),
            |r| r.generation(),
        ),
        view_id,
    }
}
#[cfg(not(target_family = "wasm"))]
impl Batch {
    pub fn probe(
        &mut self,
        gpu: &GpuContext,
        passes: &mut RenderPassRegistry,
        jobs: &[(RenderInput, Option<JobTarget<'_>>)],
        plans: &[PlannedTarget],
    ) -> Result<Option<u64>, WgpuRenderError> {
        use crate::gpu::external_upscaler::*;
        let mut private = 0u64;
        let mut serial = HashSet::new();
        // Fixed plans cannot be degraded. Reserve them first, then strict requests,
        // then optional requests in stable packet order.
        let mut requests = Vec::new();
        for ((frame, _), target) in jobs.iter().zip(plans) {
            for (index, view) in frame.packet.views().iter().enumerate() {
                let id = view.id;
                let Some(plan) = frame.plans.get(&id) else {
                    continue;
                };
                let Mode::External(key) = plan.reconstruction else {
                    continue;
                };
                if let Some(choice) = self.choices.get(&id) {
                    requests.push((!choice.strict, frame, target, index, id, plan, key));
                } else {
                    let identity = plan
                        .transaction
                        .ok_or(WgpuRenderError::StaleSubmission)?
                        .view();
                    let recovery = passes
                        .native_reconstruction_mut()
                        .and_then(|d| d.explicit_recovery(identity, key));
                    if recovery == Some(UpscalerRecovery::SerialReset)
                        && (!serial.insert(key) || passes.serial_pending(key))
                    {
                        return Err(WgpuRenderError::GpuBoundaryBusy);
                    }
                }
            }
        }
        requests.sort_by_key(|r| r.0);
        for (_, frame, target, index, id, plan, key) in requests {
            let c = self.choices.get_mut(&id).unwrap();
            let r = plan.resolution;
            let fallback = if passes.reconstruction().is_some() {
                Mode::BuiltinTier0
            } else {
                Mode::Identity
            };
            let Some(resources) = target
                .plan
                .graph()
                .and_then(|graph| graph.adapter_resources(index))
            else {
                c.fallback(id, Reason::UnsupportedFormat, fallback)?;
                return Ok(None);
            };
            let identity = identity(&frame.packet, gpu.epoch(), id);
            if frame.external_retry.failure(identity, key, key).is_some() {
                c.fallback(id, Reason::BackendUnavailable, fallback)?;
                return Ok(None);
            }
            if let Some(external) = &c.external
                && external.admitted.resources == resources
                && external.admitted.scale == (c.min..=c.density.maximum_scale)
                && external.admitted.max_render == r.render_allocation
                && external.max_in_flight == c.current.history.max_in_flight
            {
                if external.recovery == UpscalerRecovery::SerialReset
                    && (!serial.insert(key) || passes.serial_pending(key))
                {
                    c.fallback(id, Reason::BackendUnavailable, fallback)?;
                    return Ok(None);
                }
                if !passes.has_native(external) {
                    private = private.saturating_add(external.private_bytes);
                }
                continue;
            }
            let request = ExternalUpscalerRequest {
                adapter: gpu.adapter_facts(),
                epoch: gpu.epoch(),
                display: r.display_rect.extent(),
                max_render: r.render_allocation,
                scale: c.min..=c.density.maximum_scale,
                resources,
                motion: MotionVectorConvention::CurrentMinusPreviousUv,
                hdr: UpscalerHdrDomain::SceneLinearPremultiplied,
            };
            let within = |v: Extent2d, min: Extent2d, max: Extent2d| {
                (min.width..=max.width).contains(&v.width)
                    && (min.height..=max.height).contains(&v.height)
            };
            let support = passes
                .native_reconstruction_mut()
                .and_then(|d| d.backend(key))
                .filter(|b| b.id() == key)
                .map(|b| b.probe(&request));
            let support = match support {
                Some(Err(ExternalUpscalerError::DeviceLost)) => {
                    return Err(WgpuRenderError::DeviceLost);
                }
                Some(Ok(s)) => Some(s),
                _ => None,
            }
            .filter(|s| {
                let u = s.required_usage;
                within(request.display, s.min_display, s.max_display)
                    && within(request.max_render, s.min_render, s.max_render)
                    && within(
                        crate::quantize_render_extent(request.display, c.min),
                        s.min_render,
                        s.max_render,
                    )
                    && s.scale.contains(request.scale.start())
                    && s.scale.contains(request.scale.end())
                    && s.max_in_flight > 0
                    && resources.supports(u)
            });
            let Some(s) = support else {
                c.fallback(id, Reason::BackendUnavailable, fallback)?;
                return Ok(None);
            };
            let k = if s.recovery == UpscalerRecovery::SerialReset {
                if !serial.insert(key) || passes.serial_pending(key) {
                    c.fallback(id, Reason::BackendUnavailable, fallback)?;
                    return Ok(None);
                }
                1
            } else {
                s.max_in_flight
            };
            let replan = c.current.history.max_in_flight > k;
            if replan {
                c.steps.push(AdmissionStep {
                    reason: Reason::UnsupportedDevice,
                    change: AdmissionChange::InFlight {
                        from: c.current.history.max_in_flight,
                        to: k,
                    },
                });
            }
            c.current.history.max_in_flight = c.current.history.max_in_flight.min(k);
            c.external = Some(ExternalUpscalerPlan {
                view: identity,
                backend_generation: key,
                quality_mode: 0,
                admitted: request,
                private_bytes: s.max_private_bytes,
                max_in_flight: c.current.history.max_in_flight,
                recovery: s.recovery,
            });
            if replan {
                return Ok(None);
            }
            if !passes.has_native(c.external.as_ref().unwrap()) {
                private = private.saturating_add(s.max_private_bytes);
            }
        }
        Ok(Some(private))
    }
    pub fn prepare(
        &mut self,
        gpu: &GpuContext,
        passes: &mut RenderPassRegistry,
        jobs: &mut [(RenderInput, Option<JobTarget<'_>>)],
    ) -> Result<bool, WgpuRenderError> {
        for (frame, _) in jobs {
            for (&id, plan) in &mut frame.plans {
                let Some(c) = self.choices.get_mut(&id) else {
                    continue;
                };
                let Mode::External(key) = plan.reconstruction else {
                    passes.retire_native(|v| {
                        v.view_id == id && v.target == frame.packet.temporal_target()
                    });
                    continue;
                };
                let external = c
                    .external
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget("missing adapter probe"))?;
                match passes.prepare_native(gpu, key, external) {
                    Ok(fresh) => plan.reset.upscaler |= fresh,
                    Err(crate::gpu::external_upscaler::ExternalUpscalerError::DeviceLost) => {
                        return Err(WgpuRenderError::DeviceLost);
                    }
                    Err(_) => {
                        let fallback = if passes.reconstruction().is_some() {
                            Mode::BuiltinTier0
                        } else {
                            Mode::Identity
                        };
                        c.fallback(id, Reason::PrepareFailed, fallback)?;
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

#[test]
fn e17_joint_preference_ladder_preserves_coverage_until_tier_zero() {
    let requested = AdmissionOutcome {
        reconstruction: Mode::BuiltinTier1,
        sample_count: 4,
        render_allocation: Extent2d::new(1280, 720).unwrap(),
        history: Pool { max_in_flight: 2 },
    };
    let mut c = Choice {
        budget: RenderMemoryBudget::desktop(),
        #[cfg(not(target_family = "wasm"))]
        external: None,
        density: ViewResolutionRequest {
            role: ViewTargetRole::PrimaryWindow,
            requested_scale: 1.,
            maximum_scale: 1.,
        },
        min: 0.75,
        reduce_bloom: Some(false),
        strict: true,
        builtin_available: true,
        requested,
        current: requested,
        reason: None,
        steps: Vec::new(),
        bloom_radius: 8.,
    };
    assert!(!(0..=5).any(|step| c.degrade(step)));
    c.strict = false;
    let key = RenderViewId::try_acquire().unwrap();
    let mut batch = Batch {
        switching_world: false,
        choices: HashMap::from([(key, c)]),
    };
    let mut next = || {
        assert!(batch.degrade());
        let c = &batch.choices[&key];
        (
            c.current.reconstruction,
            c.current.history.max_in_flight,
            c.current.sample_count,
            c.reduce_bloom,
            c.density.maximum_scale,
        )
    };
    assert_eq!(next(), (Mode::BuiltinTier1, 1, 4, Some(false), 1.));
    assert_eq!(next(), (Mode::BuiltinTier0, 1, 4, Some(false), 1.));
    assert_eq!(next(), (Mode::BuiltinTier0, 1, 1, Some(false), 1.));
    assert_eq!(next(), (Mode::BuiltinTier0, 1, 1, Some(true), 1.));
    assert_eq!(next(), (Mode::BuiltinTier0, 1, 1, Some(true), 0.875));
    assert_eq!(next(), (Mode::BuiltinTier0, 1, 1, Some(true), 0.75));
    assert_eq!(next(), (Mode::Spatial, 1, 1, Some(true), 0.75));
    assert!(!batch.degrade());
    assert_eq!(
        batch.choices[&key].steps[3].change,
        AdmissionChange::BloomRadius { from: 8., to: 2. }
    );
}
