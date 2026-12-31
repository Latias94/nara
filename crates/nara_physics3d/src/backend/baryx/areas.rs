use super::*;

#[derive(Clone, Default)]
pub(super) struct BaryxAreaState {
    pub(super) overlaps: AreaOverlaps,
    pub(super) errors: BTreeMap<Entity, PhysicsError3d>,
}

impl BaryxWorld3d {
    pub(super) fn collect_active_areas<'a>(
        &mut self,
        inputs: &'a AreaInputs,
    ) -> Vec<(Entity, &'a PhysicsArea3d)> {
        self.state.areas.errors.clear();
        let mut active = Vec::new();
        for (entity, settings) in &inputs.areas {
            if !settings.is_valid() {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidPhysicsArea);
                continue;
            }
            if !self.is_sensor_entity(entity) {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError3d::AreaRequiresSensor);
                continue;
            }
            if settings.enabled {
                active.push((entity, settings));
            }
        }
        active.sort_unstable_by_key(|&(entity, settings)| {
            (Reverse(settings.priority), self.entity_order(entity))
        });
        active
    }

    pub(super) fn entity_world_aabb(&self, entity: Entity) -> Option<Aabb3> {
        let entry = self.state.bodies.get(&entity)?;
        let col = entry.collider.as_ref()?;
        let body_pose = self.storage.world().body_transform(entry.body_id)?;
        let body_tf = Transform3 {
            p: body_pose.p,
            q: body_pose.q,
        };
        // Even zero-mask colliders keep their native shapes. Only the broad phase skips them.
        let world = self.storage.world();
        let bounds = |sid: &ShapeId| {
            let desc = world.shape(*sid)?;
            Some(
                desc.shape
                    .world_aabb(compose_tf3(body_tf, desc.local_transform)),
            )
        };
        let Some((first, rest)) = col.shapes.split_first() else {
            if !self.state.zero_mask_entities.contains(&entity) {
                return None;
            }
            let tf = compose_tf3(body_tf, compose_tf3(col.offset, col.base_offset));
            return match &col.spec {
                ColliderSpec::Primitive(p) => Some(
                    col.unmounted_shape
                        .get_or_init(|| {
                            BaryxShape3d::from_collider_for_static(p).ok().map(Box::new)
                        })
                        .as_ref()?
                        .compute_aabb(tf),
                ),
                ColliderSpec::Compound(c) => {
                    Some(c.inner.baryx_compound(c.parts()).ok()?.compute_aabb(tf))
                }
            };
        };
        let mut result = bounds(first)?;
        for sid in rest {
            let part = bounds(sid)?;
            result.min = result.min.min(part.min);
            result.max = result.max.max(part.max);
        }
        Some(result)
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn sample_areas<'a>(
        &mut self,
        active: &[(Entity, &'a PhysicsArea3d)],
        messages: &mut Vec<PhysicsAreaEvent3d>,
        mut overlapping: Option<
            &mut BTreeMap<(EntityOrderKey, Entity), Vec<(Entity, &'a PhysicsArea3d)>>,
        >,
    ) {
        let dyn_filter = QueryFilter3d {
            body_types: 1 << (BodyType::Dynamic as u8),
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter3d::ALL
        };
        for &(area_entity, settings) in active {
            let Some(area_entry) = self.state.bodies.get(&area_entity) else {
                continue;
            };
            let Some(area_col) = area_entry.collider.as_ref() else {
                continue;
            };
            let Some(area_pose) = self.storage.world().body_transform(area_entry.body_id) else {
                continue;
            };
            let area_body_tf = Transform3 {
                p: area_pose.p,
                q: area_pose.q,
            };
            let qf = QueryFilter3d {
                collision: to_bx_filter(area_col.groups),
                exclude_body: Some(area_entry.body_id),
                ..dyn_filter
            };
            let mut candidates = Vec::new();
            let mut needs_exact_check = false;
            for &sid in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(area_body_tf, desc.local_transform);
                if desc.shape.is_concave() {
                    needs_exact_check = true;
                    let bounds = desc.shape.world_aabb(world_tf);
                    let mut part_hits = Vec::new();
                    checked_native!(
                        self,
                        self.storage.world().query_aabb(bounds, qf, &mut part_hits)
                    );
                    candidates.extend(part_hits);
                } else {
                    let mut part_hits = Vec::new();
                    checked_native!(
                        self,
                        self.storage.world().overlap_shape(
                            &desc.shape,
                            BodyPose3d::new(world_tf.p, world_tf.q),
                            qf,
                            &mut part_hits,
                        )
                    );
                    candidates.extend(part_hits);
                }
            }
            let mut visited = EntityHashSet::default();
            for sid in candidates {
                let Some(&body_entity) = self.state.shape_entities.get(&sid) else {
                    continue;
                };
                if body_entity == area_entity || !visited.insert(body_entity) {
                    continue;
                }
                let Some(body_entry) = self.state.bodies.get(&body_entity) else {
                    continue;
                };
                if body_entry.motion != RigidBodyMode::Dynamic {
                    continue;
                }
                let Some(body_col) = body_entry.collider.as_ref() else {
                    continue;
                };
                if body_col.groups.memberships.0 & settings.affected_layers.0 == 0 {
                    continue;
                }
                if needs_exact_check
                    && self
                        .state
                        .collide_entity_pair(self.storage.world(), area_entity, body_entity)
                        .is_none()
                {
                    continue;
                }
                self.state.areas.overlaps.sample(area_entity, body_entity);
                if let Some(map) = overlapping.as_deref_mut() {
                    map.entry((self.entity_order(body_entity), body_entity))
                        .or_default()
                        .push((area_entity, settings));
                }
            }
        }
        let bodies = &self.state.bodies;
        let retired = &self.state.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or(EntityOrderKey::Runtime(e))
        };
        self.state.areas.overlaps.finish_sample(
            |area, body| (order(area), order(body)),
            |area, body, entered| {
                messages.push(if entered {
                    PhysicsAreaEvent3d::Entered { area, body }
                } else {
                    PhysicsAreaEvent3d::Exited { area, body }
                });
            },
        );
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn apply_areas(
        &mut self,
        active: &[(Entity, &PhysicsArea3d)],
        origin_y: f64,
        messages: &mut Vec<PhysicsAreaEvent3d>,
    ) -> (EntityHashMap<(f32, f32, f32)>, EntityHashMap<Vec3>) {
        if active.is_empty() {
            if self.state.areas.overlaps.pairs().next().is_some() {
                self.sample_areas(active, messages, None);
            }
            return Default::default();
        }
        let mut overlapping = BTreeMap::new();
        self.sample_areas(active, messages, Some(&mut overlapping));
        let mut area_overrides: EntityHashMap<(f32, f32, f32)> = EntityHashMap::default();
        let mut area_forces: EntityHashMap<Vec3> = EntityHashMap::default();
        for ((_, entity), areas) in overlapping {
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            let body_id = entry.body_id;
            let mass = entry.cached_mass;
            let orig_grav = entry.gravity_scale;
            let (orig_lin, orig_ang) = entry.damping;
            let body_pose = self
                .storage
                .world()
                .body_transform(body_id)
                .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
            let world_com =
                from_bx_vec3(body_pose.p + body_pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
            let body_bounds = self
                .entity_world_aabb(entity)
                .unwrap_or(Aabb3::new(body_pose.p, body_pose.p));

            let mut gravity = AreaProperty::default();
            let mut lin_damp = AreaProperty::default();
            let mut ang_damp = AreaProperty::default();
            let mut wind = Vec3::ZERO.as_dvec3();
            let mut fluid = FluidEffects::default();

            for &(area_entity, settings) in &areas {
                if gravity.accepts(settings.gravity_mode)
                    && (settings.gravity.is_some() || settings.point_gravity.is_some())
                {
                    let mut accel = settings.gravity.unwrap_or_default().as_dvec3();
                    if let Some(pg) = settings.point_gravity {
                        let area_pose = self
                            .state
                            .bodies
                            .get(&area_entity)
                            .and_then(|e| self.storage.world().body_transform(e.body_id))
                            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                        let radial_center = from_bx_vec3(area_pose.p).as_dvec3()
                            + from_bx_quat(area_pose.q).as_dquat() * pg.center_offset.as_dvec3();
                        let delta = radial_center - world_com.as_dvec3();
                        let dist = delta.length();
                        if dist > 0.0 {
                            accel += delta / dist
                                * point_acceleration(
                                    pg.strength,
                                    pg.unit_distance,
                                    pg.min_distance,
                                    dist,
                                );
                        }
                    }
                    gravity.contribute(settings.gravity_mode, accel);
                }
                if let Some(d) = settings.linear_damping {
                    lin_damp.contribute(settings.linear_damping_mode, f64::from(d));
                }
                if let Some(d) = settings.angular_damping {
                    ang_damp.contribute(settings.angular_damping_mode, f64::from(d));
                }
                wind += settings.wind_acceleration.as_dvec3();
                if let Some(b) = settings.buoyancy {
                    let area_bounds = self.entity_world_aabb(area_entity);
                    let surface_y = b.surface_y.map_or_else(
                        || area_bounds.map_or(0.0, |a| a.max.y),
                        |abs_y| (f64::from(abs_y) - origin_y) as f32,
                    );
                    let frac = submerged_fraction(body_bounds.min.y, body_bounds.max.y, surface_y);
                    fluid.contribute(frac, b.fluid_density, b.linear_drag, b.angular_drag);
                }
            }

            let baseline = self.state.gravity.as_dvec3() * f64::from(orig_grav);
            let resolved = gravity.resolve(baseline);
            let mut extra_force = (resolved.unwrap_or_default() + wind) * f64::from(mass);
            extra_force = fluid.apply_buoyancy(extra_force, resolved.unwrap_or(baseline), || {
                entry
                    .collider
                    .as_ref()
                    .map_or(0.0, |col| f64::from(col.unit_mass))
            });
            let [new_lin, new_ang] =
                fluid.resolve_damping(lin_damp, ang_damp, [orig_lin, orig_ang]);
            let new_grav = if resolved.is_some() { 0.0 } else { orig_grav };
            let force_vec = extra_force.as_vec3();
            if !force_vec.is_finite() || !new_lin.is_finite() || !new_ang.is_finite() {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidAreaEffect);
                continue;
            }
            if force_vec != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_force(body_id, to_bx_vec3(force_vec))
                );
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, false)
                );
                area_forces.insert(entity, force_vec);
            }
            if new_grav != orig_grav || new_lin != orig_lin || new_ang != orig_ang {
                area_overrides.insert(entity, (new_grav, new_lin, new_ang));
            }
        }
        (area_overrides, area_forces)
    }
}
