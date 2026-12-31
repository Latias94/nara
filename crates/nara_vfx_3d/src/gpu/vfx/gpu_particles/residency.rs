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
        let mut referenced = visible_streams.clone();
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
        let pressure = self.budget.used() > limit && self.resident_bytes() > limit;
        if pressure {
            self.compact_indices.clear();
            self.collision = CollisionDepths::default();
            if let Some(fields) = &mut self.fields {
                fields.discard_sdf();
            }
        }
        let mut visible = Vec::new();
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
            for (_, pool) in visible {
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
                visible_streams.contains(stream) || self.hidden.iter().any(|p| p.stream == *stream)
            });
        }
        let used = self.resident_bytes();
        let mut retained = visible_streams.clone();
        retain_hidden(&mut self.hidden, &mut retained, budget, used, |entity| {
            self.emitters.remove(&entity);
        });
        self.hidden
            .retain(|pool| self.emitters.contains_key(&pool.entity));
        self.events.retain(|stream, _| retained.contains(stream));
    }

    pub(super) fn make_room(&mut self, base: u64, visible_streams: &HashSet<Entity>) {
        if base
            > self
                .budget
                .limit()
                .saturating_sub(interactions::FieldsGpu::MIN_BYTES)
        {
            return;
        }
        // retain_hidden leaves the least recently used candidates at the back.
        while base > self.available() {
            let Some(pool) = self.hidden.pop() else { break };
            self.emitters.remove(&pool.entity);
            if !visible_streams.contains(&pool.stream)
                && !self.hidden.iter().any(|p| p.stream == pool.stream)
            {
                self.events.remove(&pool.stream);
            }
        }
    }
}
