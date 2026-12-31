use super::*;

#[derive(Clone, Default)]
pub(super) struct BaryxAreaState {
    pub(super) overlaps: AreaOverlaps,
    pub(super) effects: AreaEffectTracker,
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
        self.collider_bounds_at(col, body_pose)
    }

    pub(super) fn collider_bounds_at(
        &self,
        col: &BaryxBodyCollider,
        body_pose: BodyPose3d,
    ) -> Option<Aabb3> {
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
        let (first, rest) = col.shapes.split_first()?;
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
            sensor_mode: SensorMode::Include,
            ..QueryFilter3d::ALL
        };
        let mut query = std::mem::take(&mut self.scratch.overlaps);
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
            query.candidates.clear();
            let mut needs_exact_check = false;
            for &sid in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(area_body_tf, desc.local_transform);
                if desc.shape.is_concave() {
                    needs_exact_check = true;
                    let bounds = desc.shape.world_aabb(world_tf);
                    checked_native!(
                        self,
                        self.storage
                            .world()
                            .query_aabb(bounds, qf, &mut query.part_hits)
                    );
                } else {
                    checked_native!(
                        self,
                        self.storage.world().overlap_shape(
                            &desc.shape,
                            BodyPose3d::new(world_tf.p, world_tf.q),
                            qf,
                            &mut query.part_hits,
                        )
                    );
                }
                query.candidates.append(&mut query.part_hits);
            }
            query.visited.clear();
            for sid in query.candidates.drain(..) {
                let Some(&body_entity) = self.state.shape_entities.get(&sid) else {
                    continue;
                };
                if body_entity == area_entity || !query.visited.insert(body_entity) {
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
        self.scratch.overlaps = query;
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

            let authored = BodyForces {
                gravity_scale: orig_grav,
                linear_damping: orig_lin,
                angular_damping: orig_ang,
                force: entry.user_force + entry.step_force.force,
            };
            let resolver = AreaEffectResolver {
                center: world_com,
                bounds: [body_bounds.min.y, body_bounds.max.y],
                gravity: self.state.gravity,
                mass,
                origin_y,
                authored,
            };
            let samples = areas.into_iter().filter_map(|(e, settings)| {
                let body = self.state.bodies.get(&e)?;
                let pose = self.collider_world_pose(body, body.collider.as_ref()?);
                Some((settings, pose, self.entity_world_aabb(e)?.max.y))
            });
            let Some(effect) = resolver.resolve(samples, || {
                entry.collider.as_ref().map_or(0., |c| c.unit_mass)
            }) else {
                self.state
                    .areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidAreaEffect);
                continue;
            };
            if effect == authored {
                continue;
            }
            let changed = self.state.areas.effects.record(entity, effect);
            let awake = self.storage.world().is_body_awake(body_id) == Some(true);
            if changed && let Some(b) = self.state.bodies.get_mut(&entity) {
                b.vehicle_quiet_time = 0.;
            }
            if changed && !awake {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, false)
                );
            }
            let force = effect.force - authored.force;
            if force != Vec3::ZERO && (changed || awake) {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_force(body_id, to_bx_vec3(force))
                );
                area_forces.insert(entity, force);
            }
            area_overrides.insert(
                entity,
                (
                    effect.gravity_scale,
                    effect.linear_damping,
                    effect.angular_damping,
                ),
            );
        }
        let bodies = &self.state.bodies;
        for e in self
            .state
            .areas
            .effects
            .finish(|e| bodies.get(&e).map(|b| b.order))
        {
            if let Some(body) = bodies.get(&e)
                && body.motion == RigidBodyMode::Dynamic
                && self.storage.world().is_body_awake(body.body_id) == Some(false)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_sleeping(body.body_id, false)
                );
            }
        }
        (area_overrides, area_forces)
    }
}
