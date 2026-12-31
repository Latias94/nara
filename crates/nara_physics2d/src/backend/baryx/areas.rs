use super::*;
use crate::area::effects::{AreaEffect, AreaEffectResolver, AreaSample};

#[derive(Default)]
pub(super) struct AreaScratch {
    pub(super) active: Vec<(Entity, PhysicsArea2d)>,
    pub(super) overrides: EntityHashMap<(f32, f32, f32)>,
    hits: Vec<(Entity, usize)>,
    overlaps: Vec<ShapeId>,
    seen: EntityHashSet,
    departed: Vec<Entity>,
}

#[derive(Clone, Copy)]
pub(super) struct AppliedArea {
    pub(super) effect: AreaEffect,
    pub(super) resting: f32,
}

#[derive(Clone, Default)]
pub(super) struct BaryxAreaState {
    pub(super) overlaps: AreaOverlaps,
    pub(super) applied: BTreeMap<Entity, AppliedArea>,
    pub(super) errors: BTreeMap<Entity, PhysicsError2d>,
}

impl BaryxWorld2d {
    pub(super) fn collect_active_areas(
        &mut self,
        inputs: &Query<(Entity, &PhysicsArea2d)>,
    ) -> Vec<(Entity, PhysicsArea2d)> {
        self.state.areas.errors.clear();
        let mut active = std::mem::take(&mut self.scratch.areas.active);
        active.clear();
        for (entity, settings) in inputs.iter() {
            if !settings.is_valid() {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError2d::InvalidPhysicsArea);
                continue;
            }
            let has_sensor = self
                .state
                .bodies
                .get(&entity)
                .and_then(|b| b.collider.as_ref())
                .is_some_and(|c| c.sensor);
            if !has_sensor {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError2d::AreaRequiresSensor);
                continue;
            }
            if settings.enabled {
                active.push((entity, *settings));
            }
        }
        active.sort_unstable_by_key(|(entity, settings)| {
            (
                Reverse(settings.priority),
                self.body_order_key(*entity),
                *entity,
            )
        });
        active
    }

    pub(super) fn apply_areas(
        &mut self,
        active: &[(Entity, PhysicsArea2d)],
        messages: &mut Vec<PhysicsAreaEvent2d>,
    ) {
        self.scratch.areas.overrides.clear();
        let mut hits = std::mem::take(&mut self.scratch.areas.hits);
        hits.clear();
        if !active.is_empty() || self.state.areas.overlaps.pairs().next().is_some() {
            self.sample_areas(active, messages, Some(&mut hits));
        }
        hits.sort_unstable_by_key(|&(body, area_idx)| (self.body_order_key(body), body, area_idx));
        for group in hits.chunk_by(|a, b| a.0 == b.0) {
            let body_entity = group[0].0;
            let Some(entry) = self.state.bodies.get(&body_entity) else {
                continue;
            };
            if entry.parked || entry.motion != RigidBodyMode::Dynamic {
                continue;
            }
            let body_id = entry.body_id;
            let Some(body_tf) = self.storage.world().body_transform(body_id) else {
                continue;
            };
            let bounds = self.body_world_aabb(entry, body_tf);
            let resolver = AreaEffectResolver {
                center: self.from_world_vec(body_tf.p)
                    + from_bx_vec2(body_tf.q.rotate(to_bx_vec2(entry.cached_local_com))),
                vertical_bounds: [bounds.min.y, bounds.max.y],
                mass: entry.cached_mass,
                gravity: self.state.gravity,
                gravity_scale: entry.gravity_scale,
                damping: [entry.damping.0, entry.damping.1],
                authored_force: entry.user_force,
            };
            let samples = group.iter().filter_map(|&(_, area_idx)| {
                let (entity, settings) = &active[area_idx];
                let area = self.state.bodies.get(entity)?;
                let tf = self.storage.world().body_transform(area.body_id)?;
                Some(AreaSample::new(
                    settings,
                    self.from_world_vec(tf.p),
                    from_bx_vec2(tf.q.rotate(BxVec2::X)),
                    || self.body_world_aabb(area, tf).max.y,
                ))
            });
            let Some(effect) = resolver.resolve(samples, || {
                entry.collider.as_ref().map_or(0.0, |c| c.unit_mass)
            }) else {
                self.state
                    .areas
                    .errors
                    .insert(body_entity, PhysicsError2d::InvalidAreaEffect);
                continue;
            };
            let [linear, angular] = effect.damping;
            let force = effect.extra_force;
            if effect.gravity_scale == entry.gravity_scale
                && (linear, angular) == entry.damping
                && force == Vec2::ZERO
            {
                continue;
            }
            let previous = self.state.areas.applied.get(&body_entity);
            let changed = previous.is_none_or(|applied| applied.effect != effect);
            let world = self.storage.world();
            let mut awake = world.is_body_awake(body_id) == Some(true);
            let mut resting = 0.;
            if force != Vec2::ZERO && awake && !changed {
                // Baryx 0.7 resets the sleep timer even on an awake body. Accumulate
                // only intervals the solver itself qualified as resting, and bound
                // slow drift across the full sleep window.
                let config = world.config();
                let elapsed = world.body_sleep_time(body_id).unwrap_or_default();
                if elapsed > 0.
                    && world.body_velocity(body_id).is_some_and(|(v, w)| {
                        let extent = (bounds.max - bounds.min).length() * self.inv_ppm();
                        (v.length() + w.abs() * extent) * config.sleep_time_threshold
                            <= config.linear_slop
                    })
                {
                    resting = previous.map_or(0., |p| p.resting) + elapsed;
                    if resting >= config.sleep_time_threshold {
                        resting = 0.;
                        if self.only_static_support(body_entity) {
                            checked_native!(
                                self,
                                self.storage.world_mut().set_body_sleeping(body_id, true)
                            );
                            awake = self.storage.world().is_body_awake(body_id) == Some(true);
                        }
                    }
                }
            }
            if force != Vec2::ZERO && (changed || awake) {
                // Native forces accumulate in meters. Check for overflow again after scaling.
                let native_force = self.to_world_vec(force);
                if !(self.to_world_vec(entry.user_force) + native_force).is_finite() {
                    self.state
                        .areas
                        .errors
                        .insert(body_entity, PhysicsError2d::InvalidAreaEffect);
                    continue;
                }
                checked_native!(
                    self,
                    self.storage.world_mut().apply_force(body_id, native_force)
                );
            } else if changed && !awake {
                checked_native!(self, self.storage.world_mut().wake_body(body_id));
            }
            self.scratch
                .areas
                .overrides
                .insert(body_entity, (effect.gravity_scale, linear, angular));
            self.state
                .areas
                .applied
                .insert(body_entity, AppliedArea { effect, resting });
        }
        self.scratch.areas.hits = hits;
        self.wake_departed_bodies();
    }

    // Manual sleep parks a whole native island. Never park a moving neighbor.
    fn only_static_support(&self, body: Entity) -> bool {
        if self
            .state
            .joints
            .values()
            .any(|j| j.spec.first == body || j.spec.second == body)
        {
            return false;
        }
        let mut supported = false;
        for pair in self.state.active_contacts.values() {
            if pair.is_sensor || (pair.a != body && pair.b != body) {
                continue;
            }
            let other = if pair.a == body { pair.b } else { pair.a };
            if self
                .state
                .bodies
                .get(&other)
                .is_none_or(|b| b.motion != RigidBodyMode::Static)
            {
                return false;
            }
            supported = true;
        }
        supported
    }

    fn wake_departed_bodies(&mut self) {
        let scratch = &mut self.scratch.areas;
        scratch.departed.clear();
        self.state.areas.applied.retain(|&entity, _| {
            let keep = scratch.overrides.contains_key(&entity);
            if !keep {
                scratch.departed.push(entity);
            }
            keep
        });
        scratch
            .departed
            .sort_unstable_by_key(|&entity| (self.state.body_order_key(entity), entity));
        for entity in scratch.departed.drain(..) {
            if let Some(entry) = self.state.bodies.get(&entity)
                && !entry.parked
                && entry.motion == RigidBodyMode::Dynamic
                && self.storage.world().is_body_awake(entry.body_id) == Some(false)
            {
                checked_native!(self, self.storage.world_mut().wake_body(entry.body_id));
            }
        }
    }

    pub(super) fn sample_areas(
        &mut self,
        areas: &[(Entity, PhysicsArea2d)],
        messages: &mut Vec<PhysicsAreaEvent2d>,
        mut hits: Option<&mut Vec<(Entity, usize)>>,
    ) {
        let overlap_buf = &mut self.scratch.areas.overlaps;
        let seen_bodies = &mut self.scratch.areas.seen;
        for (idx, &(area_entity, settings)) in areas.iter().enumerate() {
            let Some(area_entry) = self.state.bodies.get(&area_entity) else {
                continue;
            };
            if area_entry.parked {
                continue;
            }
            let Some(area_col) = &area_entry.collider else {
                continue;
            };
            let Some(area_tf) = self.storage.world().body_transform(area_entry.body_id) else {
                continue;
            };
            let filter = QueryFilter2d {
                collision: to_bx_filter(area_col.groups),
                exclude_body: Some(area_entry.body_id),
                sensor_mode: SensorMode::Include,
                body_types: 1 << (BodyType::Dynamic as u8),
                ..QueryFilter2d::ALL
            };
            seen_bodies.clear();
            for mounted in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(mounted.id) else {
                    continue;
                };
                let tf = compose_tf2(area_tf, desc.local_transform);
                overlap_buf.clear();
                let query =
                    self.storage
                        .world()
                        .overlap_shape(&desc.shape, tf, filter, overlap_buf);
                checked_native!(self, query);
                if query.is_ok() {
                    for &hit_sid in overlap_buf.iter() {
                        let Some(&body_entity) = self.state.shape_entities.get(&hit_sid) else {
                            continue;
                        };
                        let Some(body_entry) = self.state.bodies.get(&body_entity) else {
                            continue;
                        };
                        if body_entry.parked || body_entry.motion != RigidBodyMode::Dynamic {
                            continue;
                        }
                        let body_layers = body_entry
                            .collider
                            .as_ref()
                            .map_or(CollisionGroups2d::default(), |c| c.groups);
                        if body_layers.memberships.0 & settings.affected_layers.0 == 0 {
                            continue;
                        }
                        if seen_bodies.insert(body_entity) {
                            self.state.areas.overlaps.sample(area_entity, body_entity);
                            if let Some(out) = hits.as_deref_mut() {
                                out.push((body_entity, idx));
                            }
                        }
                    }
                }
            }
        }
        let bodies = &self.state.bodies;
        let retired = &self.state.retired_order;
        let order = |entity| {
            bodies
                .get(&entity)
                .map(|entry| entry.order)
                .or_else(|| retired.get(&entity).copied())
                .unwrap_or((EntityOrderKey::Runtime(entity), None))
        };
        self.state.areas.overlaps.finish_sample(
            |area, body| (order(area), order(body)),
            |area, body, entered| {
                messages.push(if entered {
                    PhysicsAreaEvent2d::Entered { area, body }
                } else {
                    PhysicsAreaEvent2d::Exited { area, body }
                });
            },
        );
    }

    pub(super) fn body_world_aabb(&self, entry: &BaryxBodyEntry, tf: Transform2) -> Aabb2 {
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        if let Some(col) = &entry.collider {
            for mounted in &col.shapes {
                if let Some(desc) = self.storage.world().shape(mounted.id) {
                    let b = desc
                        .shape
                        .compute_aabb(compose_tf2(tf, desc.local_transform));
                    min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
                    max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
                }
            }
        }
        let ppm = self.state.pixels_per_meter;
        if !min.is_finite() {
            Aabb2 {
                min: tf.p * ppm,
                max: tf.p * ppm,
            }
        } else {
            Aabb2 {
                min: min * ppm,
                max: max * ppm,
            }
        }
    }
}
