use super::*;

impl BaryxWorld3d {
    // Removing cached supports before vehicle collection would hide a lost
    // ground contact. Wake the remaining bodies after all dirty edits commit.
    pub(super) fn retire_vehicle_supports(&mut self, entity: Entity) {
        let state = &mut self.state;
        state.pending_wakes.retain(|&e| e != entity);
        state.vehicle_supports.retain(|&wheel, support| {
            if wheel != entity && support.chassis != entity && support.ground != Some(entity) {
                return true;
            }
            if let Some(ground) = support.ground {
                for e in [support.chassis, ground] {
                    if e != entity
                        && state
                            .bodies
                            .get(&e)
                            .is_some_and(|body| body.motion == RigidBodyMode::Dynamic)
                    {
                        state.pending_wakes.push(e);
                    }
                }
            }
            false
        });
        let mut pending = std::mem::take(&mut state.pending_wakes);
        pending.sort_unstable_by_key(|&id| (state.entity_order(id), id));
        pending.dedup();
        state.pending_wakes = pending;
    }

    fn connected_dynamic_island(
        &self,
        seed: Entity,
        contact_adj: &EntityHashMap<Vec<Entity>>,
    ) -> Vec<Entity> {
        let mut visited = EntityHashSet::default();
        let mut stack = Vec::new();
        let mut island = Vec::new();
        if self
            .state
            .bodies
            .get(&seed)
            .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
        {
            visited.insert(seed);
            stack.push(seed);
        }
        while let Some(cur) = stack.pop() {
            island.push(cur);
            for j in self.state.joints.values() {
                let other = if j.spec.first == cur {
                    Some(j.spec.second)
                } else if j.spec.second == cur {
                    Some(j.spec.first)
                } else {
                    None
                };
                if let Some(next) = other
                    && self
                        .state
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    && visited.insert(next)
                {
                    stack.push(next);
                }
            }
            if let Some(neighbors) = contact_adj.get(&cur) {
                for &next in neighbors {
                    if self
                        .state
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                        && visited.insert(next)
                    {
                        stack.push(next);
                    }
                }
            }
            for support in self.state.vehicle_supports.values() {
                let Some((chassis, ground)) = support.coupled_bodies() else {
                    continue;
                };
                let other = if chassis == cur {
                    Some(ground)
                } else if ground == cur {
                    Some(chassis)
                } else {
                    None
                };
                if let Some(next) = other
                    && self
                        .state
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    && visited.insert(next)
                {
                    stack.push(next);
                }
            }
        }
        island
    }
}

impl VehiclePhysicsBackend for BaryxWorld3d {
    fn vehicle_entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.entity_order(entity)
    }

    fn vehicle_gravity(&self) -> Vec3 {
        self.state.gravity
    }

    fn vehicle_supports_mut(&mut self) -> &mut EntityHashMap<Support> {
        &mut self.state.vehicle_supports
    }

    fn dynamic_chassis_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let entry = self.state.bodies.get(&entity)?;
        (entry.motion == RigidBodyMode::Dynamic
            && entry.cached_mass.is_finite()
            && entry.cached_mass > 0.0)
            .then(|| self.make_vehicle_snapshot(entity, entry))
            .flatten()
    }

    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let entry = self.state.bodies.get(&entity)?;
        self.make_vehicle_snapshot(entity, entry)
    }

    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3 {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
            return Vec3::ZERO;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        if entry.motion == RigidBodyMode::KinematicPosition {
            if let Some(target) = entry.pending_kinematic_target
                && dt > 0.0
            {
                let inv_dt = dt.recip();
                let cur_pose = from_bx_pose3(pose);
                let target_com = target.translation + target.rotation * entry.cached_local_com;
                let lin = (target_com - world_com) * inv_dt;
                let delta_q = (target.rotation * cur_pose.rotation.conjugate()).normalize();
                let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                let ang = delta_q.to_scaled_axis() * inv_dt;
                return lin + ang.cross(point - world_com);
            }
            Vec3::ZERO
        } else {
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            from_bx_vec3(lin) + from_bx_vec3(ang).cross(point - world_com)
        }
    }

    fn vehicle_cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    fn vehicle_cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        self.cast_ray_all(origin, direction, max_distance, filter)
    }

    fn wake_dynamic_body(&mut self, entity: Entity) {
        self.scratch.vehicle_woken_this_step.insert(entity);
        let Some(entry) = self.state.bodies.get_mut(&entity) else {
            return;
        };
        entry.vehicle_quiet_time = 0.0;
        if entry.motion == RigidBodyMode::Dynamic
            && !self
                .storage
                .world()
                .is_body_awake(entry.body_id)
                .unwrap_or(true)
        {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_sleeping(entry.body_id, false)
            );
        }
    }

    fn apply_vehicle_wrench(
        &mut self,
        entity: Entity,
        force: Vec3,
        torque: Vec3,
    ) -> Option<(Vec3, Vec3)> {
        let entry = self.state.bodies.get(&entity)?;
        if entry.motion != RigidBodyMode::Dynamic {
            return None;
        }
        if !(entry.user_force + entry.step_force.force + force).is_finite()
            || !(entry.user_torque + entry.step_force.torque + torque).is_finite()
        {
            return None;
        }
        // Keep sleeping parked bodies asleep unless `wake_dynamic_body` explicitly woke them.
        if self
            .storage
            .world()
            .is_body_awake(entry.body_id)
            .unwrap_or(false)
        {
            self.scratch.vehicle_wrenched_this_step.insert(entity);
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .apply_force(entry.body_id, to_bx_vec3(force))
            );
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .apply_torque(entry.body_id, to_bx_vec3(torque))
            );
        }
        Some((entry.user_force, entry.user_torque))
    }

    fn restore_vehicle_wrench(
        &mut self,
        _entity: Entity,
        _original_force: Vec3,
        _original_torque: Vec3,
    ) {
        // Baryx clears transient forces on step; `entry.user_force`/`user_torque` remain unchanged.
    }
}

impl BaryxWorld3d {
    fn make_vehicle_snapshot(
        &self,
        entity: Entity,
        entry: &BaryxBodyEntry,
    ) -> Option<VehicleBodySnapshot> {
        let bx_pose = self.storage.world().body_transform(entry.body_id)?;
        let pose = from_bx_pose3(bx_pose);
        let is_dynamic = entry.motion == RigidBodyMode::Dynamic;
        let is_sleeping = is_dynamic
            && !self
                .storage
                .world()
                .is_body_awake(entry.body_id)
                .unwrap_or(false);
        let center_of_mass = pose.translation + pose.rotation * entry.cached_local_com;
        let (lin, ang) = self
            .storage
            .world()
            .body_velocity(entry.body_id)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let inv_m = if is_dynamic && entry.cached_mass > 0.0 {
            1.0 / entry.cached_mass
        } else {
            0.0
        };
        let locks = entry.locked_axes;
        let effective_inv_mass = Vec3::new(
            if locks.lock_translation_x { 0.0 } else { inv_m },
            if locks.lock_translation_y { 0.0 } else { inv_m },
            if locks.lock_translation_z { 0.0 } else { inv_m },
        );
        let effective_world_inv_inertia = if is_dynamic {
            if let Some(local_inv) = invert_spd_sym_mat3_scale_aware(entry.cached_local_inertia) {
                let r = Mat3::from_quat(pose.rotation);
                let world_inv = r * local_inv * r.transpose();
                let rot_mask = Vec3::new(
                    if locks.lock_rotation_x { 0.0 } else { 1.0 },
                    if locks.lock_rotation_y { 0.0 } else { 1.0 },
                    if locks.lock_rotation_z { 0.0 } else { 1.0 },
                );
                Mat3::from_cols(
                    world_inv.x_axis * rot_mask * rot_mask.x,
                    world_inv.y_axis * rot_mask * rot_mask.y,
                    world_inv.z_axis * rot_mask * rot_mask.z,
                )
            } else {
                Mat3::ZERO
            }
        } else {
            Mat3::ZERO
        };
        let gravity_scale = self
            .storage
            .world()
            .body_gravity_scale(entry.body_id)
            .unwrap_or(entry.gravity_scale);
        let area_force = self
            .scratch
            .step_area_forces
            .get(&entity)
            .copied()
            .unwrap_or(Vec3::ZERO);
        Some(VehicleBodySnapshot {
            pose,
            is_dynamic,
            is_sleeping,
            center_of_mass,
            linear_velocity: from_bx_vec3(lin),
            angular_velocity: from_bx_vec3(ang),
            effective_inv_mass,
            effective_world_inv_inertia,
            user_force: entry.user_force + entry.step_force.force + area_force,
            user_torque: entry.user_torque + entry.step_force.torque,
            gravity_scale,
        })
    }
}

impl BaryxWorld3d {
    pub(super) fn update_vehicle_sleep_islands(&mut self, dt: f32) {
        // `apply_force` in baryx-3d resets `sim.sleep = 0` each tick, so track parked vehicle
        // quiet time here and ONLY sleep when EVERY member of the connected dynamic island is
        // quiet, sleepable, force-free, and un-woken (never freeze a coupled moving body!).
        if dt > 0.0 && dt.is_finite() && !self.scratch.vehicle_wrenched_this_step.is_empty() {
            let mut contact_adj: EntityHashMap<Vec<Entity>> = EntityHashMap::default();
            self.storage.world().visit_contact_manifolds(|sa, sb, _| {
                let (Some(&ea), Some(&eb)) = (
                    self.state.shape_entities.get(&sa),
                    self.state.shape_entities.get(&sb),
                ) else {
                    return;
                };
                if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                    return;
                }
                if self
                    .state
                    .bodies
                    .get(&ea)
                    .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    && self
                        .state
                        .bodies
                        .get(&eb)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                {
                    contact_adj.entry(ea).or_default().push(eb);
                    contact_adj.entry(eb).or_default().push(ea);
                }
            });
            let mut wrenched: Vec<Entity> =
                self.scratch.vehicle_wrenched_this_step.drain().collect();
            wrenched.sort_unstable_by_key(|&e| self.entity_order(e));
            for entity in wrenched {
                let island = self.connected_dynamic_island(entity, &contact_adj);
                let island_ready = !island.is_empty()
                    && island.iter().all(|&member| {
                        if self.scratch.vehicle_woken_this_step.contains(&member)
                            || self
                                .scratch
                                .step_area_forces
                                .get(&member)
                                .is_some_and(|f| *f != Vec3::ZERO)
                        {
                            return false;
                        }
                        let Some(entry) = self.state.bodies.get(&member) else {
                            return false;
                        };
                        let can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
                        if !can_sleep
                            || entry.user_force != Vec3::ZERO
                            || entry.user_torque != Vec3::ZERO
                        {
                            return false;
                        }
                        if !self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(false)
                        {
                            return true;
                        }
                        self.storage
                            .world()
                            .body_velocity(entry.body_id)
                            .is_some_and(|(lin, ang)| lin.length() <= 0.05 && ang.length() <= 0.05)
                    });
                let awake = self.state.bodies.get(&entity).is_some_and(|e| {
                    self.storage
                        .world()
                        .is_body_awake(e.body_id)
                        .unwrap_or(false)
                });
                if island_ready && awake {
                    let should_sleep = if let Some(entry) = self.state.bodies.get_mut(&entity) {
                        entry.vehicle_quiet_time += dt;
                        entry.vehicle_quiet_time >= 0.5
                    } else {
                        false
                    };
                    if should_sleep {
                        let body_id = self.state.bodies[&entity].body_id;
                        let sleep = self.storage.world_mut().set_body_sleeping(body_id, true);
                        checked_native!(self, sleep);
                        if sleep.is_ok() {
                            for member in island {
                                if let Some(entry) = self.state.bodies.get_mut(&member) {
                                    entry.vehicle_quiet_time = 0.0;
                                }
                            }
                        }
                    }
                } else if let Some(entry) = self.state.bodies.get_mut(&entity) {
                    entry.vehicle_quiet_time = 0.0;
                }
            }
            self.scratch.vehicle_woken_this_step.clear();
        }
    }
}
