use super::*;
use std::collections::HashSet;

impl DeviceParticles {
    pub(super) fn available(&self) -> u64 {
        self.budget.limit().saturating_sub(self.budget.used())
    }

    // Only locally owned allocations participate in retention. The queue can still
    // hold charges for retired pools, which affect admission but cannot be evicted.
    fn resident_bytes(&self) -> u64 {
        let mut bytes = self
            .fields
            .as_ref()
            .map_or(0, interactions::FieldsGpu::resident_bytes);
        bytes = bytes.saturating_add(self.collision.resident_bytes());
        for copy in self.compact_indices.values() {
            bytes = bytes.saturating_add(copy.allocation.bytes());
        }
        for queue in self.events.values() {
            bytes = bytes.saturating_add(EventQueue::bytes(queue.capacity));
        }
        for pool in self.emitters.values() {
            bytes = bytes.saturating_add(pool.resident_bytes().unwrap_or(u64::MAX));
        }
        bytes
    }

    pub(super) fn retain_pools(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        layers: &HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
        budget: &RenderMemoryBudget,
        capture: u64,
        visible_streams: &mut HashSet<Entity>,
    ) {
        self.scratch.remaining_base = None;
        let limit = self.budget.limit();
        if limit < interactions::FieldsGpu::MIN_BYTES {
            self.fields = None;
            self.emitters.clear();
            self.events.clear();
            self.collision = CollisionDepths::default();
            self.compact_indices.clear();
            self.hidden.clear();
            return;
        }
        self.hidden.clear();
        let stream = |id| {
            world
                .get::<crate::effect::Family>(id)
                .map_or(id, |f| f.stream)
        };
        let referenced = &mut self.scratch.referenced;
        referenced.clone_from(visible_streams);
        self.emitters.retain(|&entity, state| {
            let age = capture.wrapping_sub(state.last_used);
            let Some(keep_trail) = pool_policy(world, entity, age) else {
                return false;
            };
            state.clock.pending = None;
            if !keep_trail && state.trail.take().is_some() {
                state.previous_trail = None;
                state.views.clear();
            }
            referenced.insert(stream(entity));
            true
        });
        self.events.retain(|id, _| referenced.contains(id));
        let pressure = !fits(&self.budget, 0) && self.resident_bytes() > limit;
        if pressure {
            self.compact_indices.clear();
            self.collision = CollisionDepths::default();
            if let Some(fields) = &mut self.fields {
                fields.discard_sdf();
            }
        }
        let visible = &mut self.scratch.visible;
        visible.clear();
        self.scratch.stream_refs.clear();
        for (&entity, state) in &mut self.emitters {
            let stream = stream(entity);
            let mask = world
                .get::<RenderLayers>(entity)
                .copied()
                .unwrap_or_default();
            let seen = |id: &RenderViewId| {
                layers
                    .get(id)
                    .is_some_and(|layers| layers.sees(entity, mask))
            };
            let shown = world
                .get::<InheritedVisibility>(entity)
                .is_none_or(|v| v.get())
                && layers.keys().any(seen);
            if pressure {
                state.trail = None;
                state.previous_trail = None;
            }
            state.views.retain(|id, view| {
                if pressure {
                    view.bindings.clear();
                    view.collision_uniform = None;
                    if shown && !seen(id) {
                        return false;
                    }
                }
                view.bindings.begin_frame();
                capture.wrapping_sub(view.used) <= 120
            });
            let pool = HiddenPool {
                entity,
                stream,
                age: capture.wrapping_sub(state.last_used),
                bytes: state.resident_bytes().unwrap_or(u64::MAX),
                events: self
                    .events
                    .get(&stream)
                    .map_or(0, |q| EventQueue::bytes(q.capacity)),
            };
            if shown {
                visible_streams.insert(stream);
                if pressure {
                    let position = world.get::<GlobalTransform>(entity).unwrap().translation();
                    let distance = frames
                        .iter()
                        .flat_map(|frame| frame.views())
                        .filter(|view| seen(&view.id))
                        .filter_map(|view| view.mapping_3d()?.camera_world_position())
                        .map(|eye| position.distance_squared(eye))
                        .fold(f32::INFINITY, f32::min);
                    visible.push((distance, pool));
                }
            } else {
                *self.scratch.stream_refs.entry(stream).or_default() += 1;
                self.hidden.push(pool);
            }
        }
        if pressure {
            visible.sort_unstable_by(|(da, a), (db, b)| {
                da.total_cmp(db)
                    .then(a.entity.to_bits().cmp(&b.entity.to_bits()))
            });
            visible_streams.clear();
            let mut room = limit - interactions::FieldsGpu::MIN_BYTES;
            for (_, pool) in visible.drain(..) {
                let events = if visible_streams.contains(&pool.stream) {
                    0
                } else {
                    pool.events
                };
                if let Some(left) = room
                    .checked_sub(pool.bytes)
                    .and_then(|n| n.checked_sub(events))
                {
                    room = left;
                    visible_streams.insert(pool.stream);
                } else {
                    self.emitters.remove(&pool.entity);
                }
            }
            self.events.retain(|stream, _| {
                visible_streams.contains(stream) || self.scratch.stream_refs.contains_key(stream)
            });
        }
        let used = self.resident_bytes();
        let retained = &mut self.scratch.referenced;
        retained.clone_from(visible_streams);
        retain_hidden(&mut self.hidden, retained, budget, used, |entity| {
            self.emitters.remove(&entity);
        });
        self.hidden
            .retain(|pool| self.emitters.contains_key(&pool.entity));
        self.events.retain(|stream, _| retained.contains(stream));
        self.scratch.stream_refs.clear();
        for pool in &self.hidden {
            *self.scratch.stream_refs.entry(pool.stream).or_default() += 1;
        }
    }

    pub(super) fn make_room(&mut self, base: u64, visible_streams: &HashSet<Entity>, capture: u64) {
        if fits(&self.budget, base) {
            return;
        }
        // Retire optional allocations before sacrificing a required view or simulation.
        self.compact_indices.retain(|_, copy| copy.used == capture);
        if !fits(&self.budget, base) {
            self.collision.release_idle();
        }
        if !fits(&self.budget, base) {
            for state in self.emitters.values_mut() {
                if state.clock.pending.is_some() || state.last_used == capture {
                    continue;
                }
                if state.previous_trail.is_none() {
                    state.trail = None;
                }
                for v in state.views.values_mut() {
                    v.collision_uniform = None;
                    v.bindings.clear();
                }
            }
        }
        if !fits(&self.budget, base)
            && let Some(fields) = &mut self.fields
        {
            fields.discard_sdf();
        }
        while base > self.available() {
            let Some(pool) = self.hidden.pop() else { break };
            self.emitters.remove(&pool.entity);
            if let Some(count) = self.scratch.stream_refs.get_mut(&pool.stream) {
                *count -= 1;
                if *count == 0 && !visible_streams.contains(&pool.stream) {
                    self.events.remove(&pool.stream);
                }
            }
        }
    }
}
#[derive(Clone, Copy)]
pub(super) struct HiddenPool {
    pub(super) entity: Entity,
    pub(super) stream: Entity,
    pub(super) age: u64,
    pub(super) bytes: u64,
    pub(super) events: u64,
}
pub(super) fn retain_hidden(
    hidden: &mut [HiddenPool],
    streams: &mut std::collections::HashSet<Entity>,
    budget: &RenderMemoryBudget,
    used: u64,
    mut evict: impl FnMut(Entity),
) {
    hidden.sort_unstable_by_key(|pool| (pool.age, pool.entity.to_bits()));
    let total = budget.resolved_vfx_gpu_budget_bytes();
    let mut remaining = budget.resolved_vfx_hidden_pool_budget_bytes().min(total);
    let excess = used.saturating_sub(total);
    // Leave room for visible residents after a total cap cut.
    // An event queue shared with a visible emitter is already charged outside this pool.
    if excess > 0 {
        let mut counted = std::collections::HashSet::new();
        let mut bytes = 0_u64;
        for pool in hidden.iter() {
            bytes = bytes.saturating_add(pool.bytes);
            if !streams.contains(&pool.stream) && counted.insert(pool.stream) {
                bytes = bytes.saturating_add(pool.events);
            }
        }
        remaining = remaining.min(bytes.saturating_sub(excess));
    }
    for pool in hidden {
        let events = if streams.contains(&pool.stream) {
            0
        } else {
            pool.events
        };
        if let Some(next) = pool
            .bytes
            .checked_add(events)
            .and_then(|bytes| remaining.checked_sub(bytes))
        {
            remaining = next;
            streams.insert(pool.stream);
        } else {
            evict(pool.entity);
        }
    }
}

#[derive(Default)]
pub(super) struct Scratch {
    pub(super) remaining_base: Option<u64>,
    visible: Vec<(f32, HiddenPool)>,
    referenced: HashSet<Entity>,
    stream_refs: HashMap<Entity, usize>,
}

pub(super) fn fits(budget: &GpuByteBudget, needed: u64) -> bool {
    budget
        .used()
        .checked_add(needed)
        .is_some_and(|peak| peak <= budget.limit())
}
impl DeviceParticles {
    // Count each shared event pair once, leaving room for every base draw before
    // any optional SDF, trail, collision uniform or compact index allocation.
    pub(super) fn base_demand(
        &mut self,
        emitters: &[Emitter],
        layers: &HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    ) -> Result<u64, WgpuRenderError> {
        if let Some(remaining) = self.scratch.remaining_base {
            return Ok(remaining);
        }
        self.scratch.referenced.clear();
        let mut total = 0u64;
        for e in emitters {
            let mut views = layers
                .iter()
                .filter_map(|(&id, visibility)| visibility.sees(e.entity, e.layers).then_some(id))
                .peekable();
            if views.peek().is_none() {
                continue;
            }
            let first = self.scratch.referenced.insert(e.options.stream(e.entity));
            total = total.saturating_add(self.incremental_bytes(e, views, first)?);
        }
        Ok(total)
    }
    pub(super) fn incremental_bytes(
        &self,
        e: &Emitter,
        views: impl IntoIterator<Item = RenderViewId>,
        include_queue: bool,
    ) -> Result<u64, WgpuRenderError> {
        let capacity = e.settings.capacity();
        let current = self
            .emitters
            .get(&e.entity)
            .filter(|p| p.capacity == capacity);
        let mut bytes = if current.is_some() {
            0
        } else {
            EmitterGpu::storage_bytes(capacity)
                .ok_or(WgpuRenderError::Capacity("particle storage"))?
        };
        for view in views {
            if current.and_then(|p| p.views.recording(&view)).is_none() {
                bytes = bytes.saturating_add(size_of::<Params>() as u64);
            }
        }
        let events = e.options.event_capacity();
        if include_queue
            && self
                .events
                .get(&e.options.stream(e.entity))
                .is_none_or(|q| q.capacity != events)
        {
            bytes = bytes.saturating_add(EventQueue::bytes(events));
        }
        Ok(bytes)
    }
    pub(super) fn retire_for_retry(
        &mut self,
        e: &Emitter,
        plan: &EmitterPlan,
        target: RenderTarget,
    ) {
        if let Some(pool) = self.emitters.get_mut(&e.entity)
            && pool.capacity != e.settings.capacity()
        {
            pool.lifetime.retire_for.get_or_insert(target);
        }
        let stream = e.options.stream(e.entity);
        if let Some(queue) = self.events.get_mut(&stream)
            && queue.capacity != plan.events
            && queue.resizable_by(target)
        {
            queue.lifetime.retire_for.get_or_insert(target);
        }
    }
}
