use super::*;
// All views share one particle pool. Only its submitting target advances the clock.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum SimulationCommit {
    Noop,
    ResetOnly,
    Step,
    ResetAndStep,
}
impl SimulationCommit {
    pub(super) fn from_actions(reset: bool, step: bool) -> Self {
        match (reset, step) {
            (true, true) => Self::ResetAndStep,
            (true, false) => Self::ResetOnly,
            (false, true) => Self::Step,
            _ => Self::Noop,
        }
    }
    pub(super) fn reset(self) -> bool {
        matches!(self, Self::ResetOnly | Self::ResetAndStep)
    }
    pub(super) fn stepped(self) -> bool {
        matches!(self, Self::Step | Self::ResetAndStep)
    }
}
#[derive(Default)]
pub(super) struct SimulationClock {
    pub(super) committed: Option<(u32, f64)>,
    pub(super) pending: Option<(RenderTarget, u32, f64)>,
}

impl SimulationClock {
    pub(super) fn stage(
        &mut self,
        clock: &GpuParticleSpawnClock,
        frame: u32,
        target: RenderTarget,
        playing: bool,
        reset: bool,
    ) -> f32 {
        if self.pending.is_some() || !playing || clock.delta_seconds <= 0.0 {
            return 0.0;
        }
        let dt = match self.committed.filter(|_| !reset) {
            // Match the shader's frame guard on a second submission of the same extraction.
            Some((last, _)) if last == frame => 0.0,
            Some((_, elapsed)) => (clock.elapsed_seconds - elapsed).clamp(0.0, 0.5) as f32,
            // Fresh, resized and restarted pools have no surviving particles to catch up.
            None => clock.delta_seconds.min(0.25),
        };
        if dt > 0.0 {
            self.pending = Some((target, frame, clock.elapsed_seconds));
        }
        dt
    }

    // A paused restart can clear the pool without dispatching a simulation.
    pub(super) fn finish(
        &mut self,
        target: Option<RenderTarget>,
        submitted: bool,
        reset: bool,
    ) -> SimulationCommit {
        let pending = self
            .pending
            .take_if(|(owner, ..)| target.is_none_or(|target| target == *owner));
        if !submitted || (!reset && pending.is_none()) {
            return SimulationCommit::Noop;
        }
        self.committed = pending.map(|(_, frame, elapsed)| (frame, elapsed));
        SimulationCommit::from_actions(reset, pending.is_some())
    }
}

/// New allocations publish on commit. Displaced allocations retire on commit.
#[derive(Default)]
pub(super) struct PoolLifetime {
    pub(super) created_for: Option<RenderTarget>,
    pub(super) retire_for: Option<RenderTarget>,
}
impl PoolLifetime {
    pub(super) fn settle(&mut self, target: Option<RenderTarget>, submitted: bool) -> bool {
        let matches = |owner: &mut RenderTarget| target.is_none_or(|target| *owner == target);
        let created = self.created_for.take_if(matches).is_some();
        let retired = self.retire_for.take_if(matches).is_some();
        if submitted { !retired } else { !created }
    }
}

/// Shared double-buffered event stream across a particle family.
/// The first target to clear in a submission owns `owner`; sibling targets in the same
/// submission may also step and append events before `finish_submission` advances parity once.
pub(super) struct EventQueue {
    pub(super) lifetime: PoolLifetime,
    pub(super) previous: Option<Box<EventQueue>>,
    pub(super) buffers: [PoolBuffer; 2],
    pub(super) parity: usize,
    pub(super) generation: u32,
    pub(super) step: u32,
    pub(super) owner: Option<RenderTarget>,
    pub(super) reset_by: Option<RenderTarget>,
    pub(super) stepped_targets: Vec<RenderTarget>,
    pub(super) reset: bool,
    pub(super) stepped: bool,
    pub(super) capacity: u32,
}
impl EventQueue {
    pub(super) fn resizable_by(&self, target: RenderTarget) -> bool {
        self.owner
            .or(self.lifetime.created_for)
            .is_none_or(|owner| owner == target)
            && self.stepped_targets.iter().all(|&t| t == target)
    }
    pub(super) fn buffer_bytes(capacity: u32) -> u64 {
        16 + u64::from(capacity.max(1)) * 64
    }

    pub(super) fn bytes(capacity: u32) -> u64 {
        2 * Self::buffer_bytes(capacity)
    }
    pub(super) fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        capacity: u32,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let capacity = capacity.min(4096);
        let mut make = || {
            PoolBuffer::new(
                ctx,
                Self::buffer_bytes(capacity),
                wgpu::BufferUsages::STORAGE,
                budget,
            )
        };
        let buffers = [make()?, make()?];
        Ok(Self::unpublished(
            buffers,
            capacity,
            ctx.frame_packet().temporal_target(),
        ))
    }
    pub(super) fn unpublished(
        buffers: [PoolBuffer; 2],
        capacity: u32,
        target: RenderTarget,
    ) -> Self {
        Self {
            lifetime: PoolLifetime {
                created_for: Some(target),
                ..Default::default()
            },
            previous: None,
            buffers,
            parity: 0,
            generation: 1,
            step: 0,
            owner: None,
            reset_by: None,
            stepped_targets: Vec::new(),
            reset: false,
            stepped: false,
            capacity,
        }
    }
    pub(super) fn settle_target(&mut self, target: RenderTarget, submitted: bool) -> bool {
        if !submitted {
            if self.lifetime.created_for == Some(target)
                && let Some(old) = self.previous.take()
            {
                *self = *old;
                return true;
            }
            if self.owner == Some(target) {
                self.owner = None;
            }
            if self.reset_by == Some(target) {
                self.reset = false;
                self.reset_by = None;
            }
            self.stepped_targets.retain(|&t| t != target);
            self.stepped = !self.stepped_targets.is_empty();
            return self.lifetime.settle(Some(target), false);
        }
        if self.lifetime.created_for == Some(target) {
            self.previous = None;
        }
        self.lifetime.settle(Some(target), true)
    }
    pub(super) fn finish_submission(&mut self, submitted: bool) -> bool {
        if !submitted {
            if let Some(old) = self.previous.take() {
                *self = *old;
                return true;
            }
            self.owner = None;
            self.reset = false;
            self.reset_by = None;
            self.stepped = false;
            self.stepped_targets.clear();
            return self.lifetime.settle(None, false);
        }
        self.previous = None;
        let commit = SimulationCommit::from_actions(self.reset, self.stepped);
        if commit.reset() {
            self.generation = self.stream(0)[0];
            self.step = 0;
        }
        if commit.stepped() {
            self.step = self.step.wrapping_add(1);
            self.parity ^= 1;
        }
        self.owner = None;
        self.reset = false;
        self.reset_by = None;
        self.stepped = false;
        self.stepped_targets.clear();
        self.lifetime.settle(None, true)
    }
    pub(super) fn stage(
        &mut self,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        target: RenderTarget,
        reset: bool,
        step: bool,
    ) {
        if !step && !reset {
            return;
        }
        if self.owner.is_none() {
            self.owner = Some(target);
            self.reset = reset;
            self.reset_by = reset.then_some(target);
            if reset {
                for queue in &self.buffers {
                    ctx.encoder().clear_buffer(queue, 0, None);
                }
            } else {
                ctx.encoder()
                    .clear_buffer(&self.buffers[1 - self.parity], 0, Some(16));
            }
        } else if reset && !self.reset {
            // Defend against a late reset after an earlier target already staged this queue.
            self.reset = true;
            self.reset_by = Some(target);
            for queue in &self.buffers {
                ctx.encoder().clear_buffer(queue, 0, None);
            }
        }
        if step && !self.stepped_targets.contains(&target) {
            self.stepped_targets.push(target);
        }
        self.stepped |= step;
    }
    pub(super) fn stream(&self, index: u32) -> [u32; 4] {
        [
            if self.reset {
                self.generation.wrapping_add(1).max(1)
            } else {
                self.generation
            },
            if self.reset { 0 } else { self.step },
            index,
            self.capacity,
        ]
    }
}
pub(super) struct EmitterGpu {
    pub(super) pending_total: u32,
    pub(super) committed_total: Option<u32>,
    pub(super) rewind_reset: bool,
    pub(super) last_primitive_count: Option<u32>,
    pub(super) lifetime: PoolLifetime,
    pub(super) clock: SimulationClock,
    pub(super) previous: Option<(RenderTarget, Box<EmitterGpu>)>,
    pub(super) last_used: u64,
    pub(super) capacity: u32,
    pub(super) identity: Arc<()>,
    pub(super) pending_reset: Option<(RenderTarget, Arc<()>)>,
    pub(super) storage: Storage,
    pub(super) trail: Option<TrailPool>,
    pub(super) previous_trail: Option<(RenderTarget, Option<TrailPool>)>,
    // Keep the last submitted emission count until the new pool submits a simulation.
    pub(super) previous_indirect: Option<Arc<PoolBuffer>>,
    pub(super) views: ViewResourceMap<RenderViewId, EmitterViewState>,
}

pub(super) type BindingKey = (bool, [wgpu::TextureView; 8], usize);
pub(super) struct EmitterViewState {
    pub(super) uniform: PoolBuffer,
    pub(super) collision_uniform: Option<PoolBuffer>,
    pub(super) used: u64,
    pub(super) bindings: ResidencyBindGroupCache<BindingKey, ViewBinding>,
}

pub(super) struct Storage {
    pub(super) particles: PoolBuffer,
    pub(super) alive: PoolBuffer,
    pub(super) indirect: Arc<PoolBuffer>,
    pub(super) ranks: PoolBuffer,
}

// Maintenance runs even for emitters excluded from all view demands.
pub(super) fn pool_policy(world: &World, entity: Entity, age: u64) -> Option<bool> {
    if world.get::<GpuParticleEmitter3d>(entity)?.capacity() == 0
        || world.get::<GpuParticlePlayback>(entity)?.mode() == GpuParticlePlaybackMode::Stopped
        || age > 120
    {
        return None;
    }
    world.get::<GpuParticleSpawnClock>(entity)?;
    world.get::<GlobalTransform>(entity)?;
    Some(world.get::<crate::GpuParticleTrail3d>(entity).is_some())
}
pub(super) struct PoolBuffer(pub(super) ResidentBuffer);
impl std::ops::Deref for PoolBuffer {
    type Target = wgpu::Buffer;
    fn deref(&self) -> &Self::Target {
        self.0.buffer().expect("committed particle buffer")
    }
}
impl PoolBuffer {
    pub(super) fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        size: u64,
        usage: wgpu::BufferUsages,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        if usage.contains(wgpu::BufferUsages::STORAGE) {
            check_storage_size(size, &ctx.device().limits())?;
        }
        let mut buffer = ResidentBuffer::new(LABEL, usage)?.with_growth(BufferGrowth::Exact);
        let stamp = ctx.frame_packet().presentation_stamp();
        buffer.stage_capacity(&mut ctx.uploads(), stamp, size, Some(budget))?;
        // The complete pool is staged as a unit until the owning target settles.
        buffer.finish_staged(stamp, true, None, |_| {});
        Ok(Self(buffer))
    }
    pub(super) fn retain(&self, ctx: &mut RenderFeature3dPrepare<'_, '_>) {
        if let Some(a) = self.0.recording() {
            ctx.uploads().retain_charge(a);
        }
    }
}
impl EmitterGpu {
    pub(super) fn storage_sizes(capacity: u32) -> [u64; 4] {
        let n = u64::from(capacity);
        let groups = u64::from(capacity.div_ceil(GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE[0]));
        [
            n * PARTICLE_STRIDE,
            n * 4,
            INDIRECT_BYTES,
            (n + groups + 4096) * 4,
        ]
    }

    pub(super) fn checked_storage_sizes(
        capacity: u32,
        limits: &wgpu::Limits,
    ) -> Result<[u64; 4], WgpuRenderError> {
        let sizes = Self::storage_sizes(capacity);
        for bytes in sizes {
            check_storage_size(bytes, limits)?;
        }
        Ok(sizes)
    }
    pub(super) fn storage_bytes(capacity: u32) -> Option<u64> {
        Self::storage_sizes(capacity)
            .into_iter()
            .try_fold(0u64, u64::checked_add)
    }
    pub(super) fn resident_bytes(&self) -> Option<u64> {
        let base = Self::storage_bytes(self.capacity)?
            .checked_add(self.previous_indirect.as_ref().map_or(0, |b| b.size()))?
            .checked_add(match &self.trail {
                Some(t) => t.size.resident_bytes()?,
                None => 0,
            })?;
        self.views.values().try_fold(base, |total, v| {
            total.checked_add(
                v.uniform.size() + v.collision_uniform.as_ref().map_or(0, |b| b.size()),
            )
        })
    }
    pub(super) fn new(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        capacity: u32,
        identity: Arc<()>,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let storage = wgpu::BufferUsages::STORAGE;
        let [particles, alive, indirect, ranks] =
            Self::checked_storage_sizes(capacity, &context.device().limits())?;
        Ok(Self {
            capacity,
            identity,
            clock: SimulationClock::default(),
            pending_total: 0,
            committed_total: None,
            rewind_reset: false,
            last_primitive_count: None,
            previous: None,
            lifetime: PoolLifetime::default(),
            last_used: 0,
            pending_reset: None,
            views: Default::default(),
            previous_indirect: None,
            trail: None,
            previous_trail: None,
            storage: Storage {
                particles: PoolBuffer::new(context, particles, storage, budget)?,
                alive: PoolBuffer::new(context, alive, storage, budget)?,
                indirect: Arc::new(PoolBuffer::new(
                    context,
                    indirect,
                    storage | wgpu::BufferUsages::INDIRECT | wgpu::BufferUsages::COPY_SRC,
                    budget,
                )?),
                ranks: PoolBuffer::new(context, ranks, storage, budget)?,
            },
        })
    }
}

/// Playback owns consumption even while GPU pools are absent. Weak generations
/// let despawned emitters and abandoned worlds retire without retaining either.
#[derive(Default)]
pub(super) struct EmissionCursors(HashMap<(WorldId, Entity), (std::sync::Weak<()>, u32)>);
impl EmissionCursors {
    pub(super) fn baseline(&self, world: WorldId, entity: Entity, generation: &Arc<()>) -> u32 {
        self.0
            .get(&(world, entity))
            .filter(|(id, _)| id.as_ptr() == Arc::as_ptr(generation))
            .map_or(0, |(_, total)| *total)
    }
    pub(super) fn set(&mut self, world: WorldId, entity: Entity, generation: &Arc<()>, total: u32) {
        self.0
            .insert((world, entity), (Arc::downgrade(generation), total));
    }
    pub(super) fn commit(
        &mut self,
        world: WorldId,
        entity: Entity,
        generation: &Arc<()>,
        total: u32,
        action: SimulationCommit,
    ) {
        if action.stepped() {
            self.set(world, entity, generation, total);
        } else if action.reset() {
            self.0.remove(&(world, entity));
        }
    }
    pub(super) fn prune(&mut self) {
        self.0
            .retain(|_, (generation, _)| generation.strong_count() != 0);
    }
}

impl EmitterGpu {
    pub(super) fn needs_rewind_reset(&self, clock: &GpuParticleSpawnClock) -> bool {
        self.clock
            .committed
            .is_some_and(|(_, elapsed)| clock.elapsed_seconds < elapsed)
            || self
                .committed_total
                .is_some_and(|total| clock.total.wrapping_sub(total) > u32::MAX / 2)
    }

    pub(super) fn stage_storage<'a>(
        entry: std::collections::hash_map::Entry<'a, Entity, Self>,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        emitter: &Emitter,
        trail_size: Option<TrailSize>,
        budget: &GpuByteBudget,
        capture: u64,
    ) -> Result<&'a mut Self, WgpuRenderError> {
        let target = context.frame_packet().temporal_target();
        let capacity = emitter.settings.capacity();
        let state = match entry {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut state =
                    EmitterGpu::new(context, capacity, Arc::clone(&emitter.identity), budget)?;
                state.lifetime.created_for = Some(target);
                v.insert(state)
            }
        };
        if state.capacity != capacity {
            let same_identity = Arc::ptr_eq(&state.identity, &emitter.identity);
            let rewind = same_identity && state.needs_rewind_reset(&emitter.clock);
            let previous = (same_identity && state.pending_reset.is_none() && !rewind)
                .then(|| {
                    state.previous_indirect.clone().or_else(|| {
                        state
                            .clock
                            .committed
                            .is_some()
                            .then(|| state.storage.indirect.clone())
                    })
                })
                .flatten();
            let preserved_total = (same_identity && !rewind)
                .then_some(state.committed_total)
                .flatten();
            let new = EmitterGpu::new(context, capacity, Arc::clone(&emitter.identity), budget)?;
            let old = std::mem::replace(state, new);
            state.previous = Some((target, Box::new(old)));
            state.previous_indirect = previous;
            state.committed_total = preserved_total;
            if rewind {
                state.rewind_reset = true;
                state.pending_reset = Some((target, Arc::clone(&emitter.identity)));
            }
        } else {
            let identity_changed = !Arc::ptr_eq(&state.identity, &emitter.identity)
                && !state
                    .pending_reset
                    .as_ref()
                    .is_some_and(|(_, id)| Arc::ptr_eq(id, &emitter.identity));
            let rewind = state.pending_reset.is_none() && state.needs_rewind_reset(&emitter.clock);
            if identity_changed || rewind {
                // Restart in-place without reallocating GPU storage or view bindings.
                // Keep indirect[0..4] (primitive_count written via queue.write_buffer) intact
                // while clearing live counts, initialization state, and all particle slots.
                context
                    .encoder()
                    .clear_buffer(&state.storage.particles, 0, None);
                context.encoder().clear_buffer(
                    &state.storage.indirect,
                    size_of::<u32>() as u64,
                    None,
                );
                if let Some(t) = &state.trail {
                    t.clear(context.encoder());
                }
                state.rewind_reset = rewind && !identity_changed;
                state.pending_reset = Some((target, Arc::clone(&emitter.identity)));
            }
        }
        if state.trail.as_ref().map(|t| t.size) != trail_size {
            let next = trail_size
                .map(|size| TrailPool::new(context, size, budget))
                .transpose()?;
            state.previous_trail = Some((target, state.trail.take()));
            // A disabled pool must not remain resident through stale bind groups.
            for v in state.views.values_mut() {
                v.bindings.clear();
            }
            state.trail = next;
        }
        state.lifetime.retire_for = None;
        state.last_used = capture;
        for b in [
            &state.storage.particles,
            &state.storage.alive,
            &state.storage.indirect,
            &state.storage.ranks,
        ] {
            b.retain(context);
        }
        if let Some(t) = &state.trail {
            t.retain(context);
        }
        Ok(state)
    }
}
impl EventQueue {
    pub(super) fn stage_storage<'a>(
        entry: std::collections::hash_map::Entry<'a, Entity, Self>,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        capacity_events: u32,
        budget: &GpuByteBudget,
    ) -> Result<&'a mut Self, WgpuRenderError> {
        let queue = match entry {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(EventQueue::new(context, capacity_events, budget)?)
            }
        };
        if queue.capacity != capacity_events {
            let old = std::mem::replace(queue, EventQueue::new(context, capacity_events, budget)?);
            queue.generation = old.generation;
            queue.previous = Some(Box::new(old));
        }
        for buffer in &queue.buffers {
            buffer.retain(context);
        }
        if queue.resizable_by(context.frame_packet().temporal_target()) {
            queue.lifetime.retire_for = None;
        }
        Ok(queue)
    }
}
impl GpuParticles {
    pub(super) fn finish_submission(&mut self, submitted: bool) {
        if !submitted {
            self.finish_recording(None, false);
            return;
        }
        self.device.draws.clear();
        self.device.dispatches.clear();
        self.device.resolved_meshes.clear();
        if let Some(gpu) = &mut self.device.gpu {
            gpu.events.retain(|_, queue| queue.finish_submission(true));
        }
    }

    pub(super) fn finish_recording(&mut self, target: Option<RenderTarget>, submitted: bool) {
        if target.is_none() && !submitted {
            self.device.draws.clear();
            self.device.dispatches.clear();
            self.device.resolved_meshes.clear();
            self.masks.clear();
        }
        let matches = |candidate| target.is_none_or(|target| candidate == target);
        if let Some(gpu) = &mut self.device.gpu {
            if !submitted {
                gpu.scratch.remaining_base = None;
            }
            gpu.events.retain(|_, queue| match target {
                Some(target) => queue.settle_target(target, submitted),
                None => queue.finish_submission(submitted),
            });
            for (entity, view, stamp, _) in
                gpu.pending_views.extract_if(.., |entry| matches(entry.3))
            {
                if let Some(state) = gpu.emitters.get_mut(&entity) {
                    state.views.finish(view, stamp, submitted);
                }
            }
            gpu.emitters
                .retain(|_, state| state.lifetime.settle(target, submitted));
            for (&entity, state) in &mut gpu.emitters {
                if !submitted {
                    state.last_primitive_count = None;
                }
                if let Some((_, old)) = state.previous.take_if(|(owner, _)| matches(*owner))
                    && !submitted
                {
                    *state = *old;
                    continue;
                }
                if let Some((_, old)) = state.previous_trail.take_if(|(owner, _)| matches(*owner))
                    && !submitted
                {
                    state.trail = old;
                    state.views.clear();
                }
                let reset = state
                    .pending_reset
                    .as_ref()
                    .is_some_and(|(target, _)| matches(*target));
                let was_rewind = reset && state.rewind_reset;
                if reset {
                    state.rewind_reset = false;
                    if let Some((_, identity)) = state.pending_reset.take()
                        && submitted
                    {
                        state.identity = identity;
                    }
                }
                let commit = state.clock.finish(target, submitted, reset);
                if commit.stepped() {
                    state.committed_total = Some(state.pending_total);
                    if let Some(world) = self.world {
                        self.cursors.commit(
                            world,
                            entity,
                            &state.identity,
                            state.pending_total,
                            commit,
                        );
                    }
                } else if was_rewind && commit == SimulationCommit::ResetOnly {
                    state.committed_total = Some(state.pending_total);
                    if let Some(world) = self.world {
                        self.cursors
                            .set(world, entity, &state.identity, state.pending_total);
                    }
                } else if commit.reset() {
                    state.committed_total = None;
                    if let Some(world) = self.world {
                        self.cursors.commit(
                            world,
                            entity,
                            &state.identity,
                            state.pending_total,
                            commit,
                        );
                    }
                }
                if commit.stepped() || commit.reset() {
                    state.previous_indirect = None;
                }
            }
            gpu.collision.finish(target, submitted);
        }
    }
}
