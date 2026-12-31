use super::*;

#[derive(Clone, Default)]
pub(super) struct BaryxAreaState {
    pub(super) overlaps: AreaOverlaps,
    pub(super) applied: BTreeMap<Entity, (f32, f32, f32, Vec2)>,
    pub(super) errors: BTreeMap<Entity, PhysicsError2d>,
}

impl BaryxWorld2d {
    pub(super) fn collect_active_areas(
        &mut self,
        inputs: &Query<(Entity, &PhysicsArea2d)>,
    ) -> Vec<(Entity, PhysicsArea2d)> {
        self.state.areas.errors.clear();
        let mut active = Vec::new();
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
            (Reverse(settings.priority), self.body_order_key(*entity))
        });
        active
    }

    pub(super) fn apply_areas(
        &mut self,
        active: &[(Entity, PhysicsArea2d)],
        messages: &mut Vec<PhysicsAreaEvent2d>,
    ) -> EntityHashMap<(f32, f32, f32)> {
        if active.is_empty() {
            self.wake_departed_bodies(|_| false);
            self.state.areas.applied.clear();
            if self.state.areas.overlaps.pairs().next().is_some() {
                self.sample_areas(active, messages, None);
            }
            return EntityHashMap::default();
        }
        let mut hits: Vec<(Entity, usize)> = Vec::new();
        self.sample_areas(active, messages, Some(&mut hits));
        hits.sort_unstable_by_key(|&(body, area_idx)| (self.body_order_key(body), body, area_idx));

        let mut overrides = EntityHashMap::default();
        let mut next_applied = BTreeMap::new();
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
            let world_com = (self.from_world_vec(body_tf.p)
                + from_bx_vec2(body_tf.q.rotate(to_bx_vec2(entry.cached_local_com))))
            .as_dvec2();
            let body_bounds = self.body_world_aabb(entry, body_tf);
            let unit_area = entry.collider.as_ref().map_or(0., |c| c.unit_mass);
            let mut gravity = AreaProperty::default();
            let mut linear = AreaProperty::default();
            let mut angular = AreaProperty::default();
            let mut wind = Vec2::ZERO.as_dvec2();
            let mut fluid_effects = FluidEffects::default();

            for &(_, area_idx) in group {
                let (area_entity, settings) = active[area_idx];
                let Some(area_entry) = self.state.bodies.get(&area_entity) else {
                    continue;
                };
                let Some(area_tf) = self.storage.world().body_transform(area_entry.body_id) else {
                    continue;
                };
                if gravity.accepts(settings.gravity_mode)
                    && (settings.gravity.is_some() || settings.point_gravity.is_some())
                {
                    let mut accel = settings.gravity.unwrap_or_default().as_dvec2();
                    if let Some(point) = settings.point_gravity {
                        let right = from_bx_vec2(area_tf.q.rotate(BxVec2::X)).as_dvec2();
                        let offset = point.center_offset.as_dvec2();
                        let center = self.from_world_vec(area_tf.p).as_dvec2()
                            + right * offset.x
                            + right.perp() * offset.y;
                        let dir = center - world_com;
                        let dist = dir.length();
                        if dist > 0.0 {
                            accel += dir / dist
                                * point_acceleration(
                                    point.strength,
                                    point.unit_distance,
                                    point.min_distance,
                                    dist,
                                );
                        }
                    }
                    gravity.contribute(settings.gravity_mode, accel);
                }
                if let Some(d) = settings.linear_damping {
                    linear.contribute(settings.linear_damping_mode, f64::from(d));
                }
                if let Some(d) = settings.angular_damping {
                    angular.contribute(settings.angular_damping_mode, f64::from(d));
                }
                wind += settings.wind_acceleration.as_dvec2();
                if let Some(fluid) = settings.buoyancy {
                    let surface = fluid
                        .surface_y
                        .unwrap_or_else(|| self.body_world_aabb(area_entry, area_tf).max.y);
                    let fraction =
                        submerged_fraction(body_bounds.min.y, body_bounds.max.y, surface);
                    fluid_effects.contribute(
                        fraction,
                        fluid.fluid_density,
                        fluid.linear_drag,
                        fluid.angular_drag,
                    );
                }
            }

            let authored_scale = entry.gravity_scale;
            let (authored_lin, authored_ang) = entry.damping;
            let baseline = self.state.gravity.as_dvec2() * f64::from(authored_scale);
            let resolved = gravity.resolve(baseline);
            let body_mass = f64::from(entry.cached_mass);
            let mut extra_force = (resolved.unwrap_or_default() + wind) * body_mass;
            extra_force =
                fluid_effects.apply_buoyancy(extra_force, resolved.unwrap_or(baseline), || {
                    f64::from(unit_area)
                });
            let [lin_damp, ang_damp] =
                fluid_effects.resolve_damping(linear, angular, [authored_lin, authored_ang]);
            let next_scale = if resolved.is_some() {
                0.0
            } else {
                authored_scale
            };
            let force_vec = extra_force.as_vec2();
            if !force_vec.is_finite() || !lin_damp.is_finite() || !ang_damp.is_finite() {
                self.state
                    .areas
                    .errors
                    .insert(body_entity, PhysicsError2d::InvalidAreaEffect);
                continue;
            }
            let effect = (next_scale, lin_damp, ang_damp, force_vec);
            if next_scale != authored_scale
                || lin_damp != authored_lin
                || ang_damp != authored_ang
                || force_vec != Vec2::ZERO
            {
                if force_vec != Vec2::ZERO {
                    checked_native!(
                        self,
                        self.storage.world_mut().apply_force(
                            body_id,
                            to_bx_vec2(force_vec * self.state.pixels_per_meter.recip())
                        )
                    );
                }
                overrides.insert(body_entity, (next_scale, lin_damp, ang_damp));
                next_applied.insert(body_entity, effect);
            }
        }

        self.wake_departed_bodies(|e| next_applied.contains_key(e));
        self.state.areas.applied = next_applied;
        overrides
    }

    fn wake_departed_bodies(&mut self, still_active: impl Fn(&Entity) -> bool) {
        if self.state.areas.applied.is_empty() {
            return;
        }
        for entity in &self.scratch.ordered {
            if self.state.areas.applied.contains_key(entity)
                && !still_active(entity)
                && let Some(entry) = self.state.bodies.get(entity)
                && !entry.parked
                && entry.motion == RigidBodyMode::Dynamic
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
        let mut overlap_buf = Vec::new();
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
                sensor_mode: SensorMode::Exclude,
                body_types: 1 << (BodyType::Dynamic as u8),
                ..QueryFilter2d::ALL
            };
            let mut seen_bodies = EntityHashSet::default();
            for mounted in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(mounted.id) else {
                    continue;
                };
                let tf = compose_tf2(area_tf, desc.local_transform);
                overlap_buf.clear();
                let query =
                    self.storage
                        .world()
                        .overlap_shape(&desc.shape, tf, filter, &mut overlap_buf);
                checked_native!(self, query);
                if query.is_ok() {
                    for &hit_sid in &overlap_buf {
                        let Some(&body_entity) = self.state.shape_entities.get(&hit_sid) else {
                            continue;
                        };
                        let Some(body_entry) = self.state.bodies.get(&body_entity) else {
                            continue;
                        };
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
