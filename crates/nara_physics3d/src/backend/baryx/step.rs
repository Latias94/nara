use super::*;

impl BaryxWorld3d {
    pub(crate) fn sync_static_queries(
        &mut self,
        entities: &[Entity],
        bodies: &Query<BodyInput, BodyFilter>,
        ancestors: &SpatialAncestors,
    ) -> Result<(), PhysicsError3d> {
        // Never mutate a host outside the begin_step/finish_step transaction.
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return self.failure.map_or(Ok(()), Err);
        }
        let mut visited = EntityHashSet::default();
        for &entity in entities {
            if self
                .state
                .bodies
                .get(&entity)
                .is_some_and(|b| b.motion != RigidBodyMode::Static)
            {
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                if self.state.bodies.contains_key(&entity) {
                    self.retire_body(entity);
                }
                self.state.errors.remove(&entity);
                continue;
            };
            match self.synchronize_body(
                input,
                ancestors,
                &mut visited,
                PhysicsInterpolation::None,
                None,
            ) {
                Ok(_) => {
                    self.state.errors.remove(&entity);
                }
                Err(BodySyncError::Invalid(error)) => {
                    self.retire_body(entity);
                    self.state.errors.insert(entity, error);
                }
                Err(BodySyncError::RolledBack(error)) => {
                    self.state.errors.insert(entity, error);
                }
            }
        }
        self.storage
            .world_mut()
            .sync_queries()
            .map(|_| ())
            .map_err(PhysicsError3d::SimulationFailed)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_physics(
        &mut self,
        time: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        bodies: &Query<BodyInput, BodyFilter>,
        dirty: &DirtyBodies,
        area_inputs: &AreaInputs,
        vehicle_inputs: &mut VehicleInputs,
        ancestors: &SpatialAncestors,
        joints: &JointInputs,
        messages: &mut PhysicsMessages3d<'_>,
        outputs: &mut crate::simulation::ConsumedInputs,
        visited: &mut EntityHashSet,
        vehicles: &mut VehicleStep,
    ) -> Result<(), PhysicsError3d> {
        let dt = time.delta().as_secs_f32();
        if !dt.is_finite() || dt <= 0.0 {
            return Ok(());
        }
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(time.tick(), dt) {
            Ok(b) => b,
            Err(e) => {
                self.failure.get_or_insert(e);
                return Ok(());
            }
        };
        #[cfg(feature = "baryx-afterpose")]
        self.scratch.afterpose_exclusions.clear();
        self.scratch.consumed_inputs.clear();
        self.scratch.area_events.clear();
        let mut advance = || {
            self.sync_dirty_bodies(dt, settings, bodies, dirty, ancestors, joints, visited);
            self.flush_contact_retirements();
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return Ok(());
            }
            self.apply_persistent_forces();
            self.scratch.vehicle_wrenched_this_step.clear();
            self.scratch.vehicle_woken_this_step.clear();
            for body in std::mem::take(&mut self.state.pending_wakes) {
                self.wake_dynamic_body(body);
            }
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return Ok(());
            }
            let active_areas = self.sync_areas_and_effective_damping(dt, area_inputs);
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return Ok(());
            }
            self.prepare_and_step_native_world(dt, vehicles, vehicle_inputs)?;
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return Ok(());
            }
            self.post_step_reconcile(dt, &active_areas, messages);
            Ok(())
        };
        advance()?;
        #[cfg(feature = "reelback")]
        {
            self.finish_step(backup);
            if self.failure.is_some() {
                return Ok(());
            }
        }
        self.publish_step_outputs(vehicles, vehicle_inputs, messages, outputs);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_dirty_bodies(
        &mut self,
        dt: f32,
        settings: &PhysicsInterpolationSettings,
        bodies: &Query<BodyInput, BodyFilter>,
        dirty: &DirtyBodies,
        ancestors: &SpatialAncestors,
        joints: &JointInputs,
        visited: &mut EntityHashSet,
    ) {
        for entity in self.state.written.drain(..) {
            if let Some(entry) = self.state.bodies.get_mut(&entity) {
                entry.transform_written = None;
                entry.velocity_written = None;
                entry.sleeping_written = None;
            }
        }
        self.state.initialized = true;
        #[cfg(test)]
        {
            self.scratch.bodies_synced_last_tick = 0;
            self.scratch.body_rows_scanned_last_tick = dirty.scanned_rows;
        }
        for &entity in &dirty.ordered {
            #[cfg(feature = "reelback")]
            if self.network.parked.contains_key(&entity) {
                continue;
            }
            if (dirty.disabled.contains(&entity) || !bodies.contains(entity))
                && self.state.bodies.contains_key(&entity)
            {
                self.retire_body(entity);
                #[cfg(feature = "reelback")]
                if self.failure.is_some() {
                    return;
                }
            }
        }
        for &entity in &dirty.ordered {
            #[cfg(feature = "reelback")]
            if self.network.parked.contains_key(&entity) {
                if dirty.disabled.contains(&entity)
                    || !self.network.ecs_parked.contains(&entity)
                    || !bodies.contains(entity)
                {
                    continue;
                }
                if let Err(err) = self.reenter(entity) {
                    self.failure.get_or_insert(err);
                    return;
                }
                self.state.reconcile_ecs = true;
            }
            if dirty.disabled.contains(&entity) {
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            let teleport = input.teleport;
            #[cfg(test)]
            {
                self.scratch.bodies_synced_last_tick += 1;
            }
            match self.synchronize_body(input, ancestors, visited, settings.default_mode, Some(dt))
            {
                Ok(consumed) => {
                    self.state.errors.remove(&entity);
                    if self
                        .state
                        .bodies
                        .get(&entity)
                        .is_some_and(|e| e.motion != RigidBodyMode::Static)
                    {
                        self.state.writeback.push(entity);
                    }
                    self.scratch
                        .consumed_inputs
                        .push((entity, teleport, consumed));
                }
                Err(BodySyncError::Invalid(error)) => {
                    #[cfg(feature = "reelback")]
                    if self.storage.host().is_some() {
                        self.failure.get_or_insert(error);
                        return;
                    }
                    self.retire_body(entity);
                    self.state.errors.insert(entity, error);
                }
                Err(BodySyncError::RolledBack(error)) => {
                    #[cfg(feature = "reelback")]
                    if self.storage.host().is_some() {
                        self.failure.get_or_insert(error);
                        return;
                    }
                    self.state.errors.insert(entity, error);
                }
            }
        }
        self.apply_character_pushes();
        self.state.reconcile_ecs = false;
        self.synchronize_joints(joints);
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some()
            && let Some((_, &e)) = self
                .state
                .joint_errors
                .iter()
                .min_by_key(|&(&id, _)| (self.network.order(id, self.entity_order(id)), id))
        {
            self.failure.get_or_insert(e);
        }
    }

    fn apply_persistent_forces(&mut self) {
        let ordered = &mut self.scratch.ordered_dynamic;
        ordered.clear();
        let bodies = &self.state.bodies;
        ordered.extend(self.state.persistent_loads.iter().copied());
        ordered.extend(
            self.scratch
                .consumed_inputs
                .iter()
                .filter_map(|&(e, _, ref input)| {
                    (input.step_force && bodies[&e].motion == RigidBodyMode::Dynamic).then_some(e)
                }),
        );
        ordered.sort_unstable_by_key(|&e| (bodies[&e].order, e));
        ordered.dedup();
        for &e in ordered.iter() {
            let entry = &self.state.bodies[&e];
            if entry.user_force + entry.step_force.force != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage.world_mut().apply_force(
                        entry.body_id,
                        to_bx_vec3(entry.user_force + entry.step_force.force),
                    )
                );
            }
            if entry.user_torque + entry.step_force.torque != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage.world_mut().apply_torque(
                        entry.body_id,
                        to_bx_vec3(entry.user_torque + entry.step_force.torque),
                    )
                );
            }
        }
    }

    fn sync_areas_and_effective_damping<'a>(
        &mut self,
        dt: f32,
        area_inputs: &'a AreaInputs,
    ) -> Vec<(Entity, &'a PhysicsArea3d)> {
        checked_native!(self, self.storage.world_mut().sync_queries());
        self.scratch.pre_kinematic_poses.clear();
        self.scratch.velocity_start.clear();
        for &entity in &self.state.kinematics {
            let entry = &self.state.bodies[&entity];
            let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            if entry.motion == RigidBodyMode::KinematicVelocity {
                self.scratch.velocity_start.insert(entity, pose);
            } else {
                self.scratch.pre_kinematic_poses.push((
                    entity,
                    from_bx_pose3(pose),
                    entry.cached_local_com,
                ));
            }
        }
        let mut area_events = std::mem::take(&mut self.scratch.area_events);
        #[cfg(feature = "reelback")]
        area_events.extend(
            self.network
                .area_exits
                .drain(..)
                .map(|(area, body)| PhysicsAreaEvent3d::Exited { area, body }),
        );
        let active_areas = self.collect_active_areas(area_inputs);
        // Include exits as well as entries when restoring the authored settings.
        self.scratch
            .ordered_dynamic
            .extend(self.state.areas.effects.applied.keys().copied());
        let (area_overrides, area_forces) =
            self.apply_areas(&active_areas, area_inputs.origin_y(), &mut area_events);

        // Reconcile cached effective damping and gravity scale ONLY when authored values,
        // area overrides, or step size actually differ, so natural sleep timers are never
        // reset and parked sleeping bodies stay asleep.
        let substeps = self.storage.world().config().substeps.max(1);
        let standalone = self.storage.standalone().is_some();
        if dt > 0.0 && dt.is_finite() {
            self.state.last_step_dt = dt;
            let ordered = &mut self.scratch.ordered_dynamic;
            let bodies = &self.state.bodies;
            // An external wake and sleep can cancel in the native count. Verify
            // membership too, keeping the steady-state cost proportional to awake bodies.
            let world = self.storage.world();
            let awake = |e: &Entity| {
                bodies.get(e).is_some_and(|b| {
                    b.motion == RigidBodyMode::Dynamic
                        && world.is_body_awake(b.body_id) == Some(true)
                })
            };
            if self.state.awake_dynamic.len() != world.awake_dynamic_body_count()
                || !self.state.awake_dynamic.iter().all(awake)
            {
                self.state.writeback.append(&mut self.state.awake_dynamic);
                self.state
                    .awake_dynamic
                    .extend(bodies.keys().copied().filter(awake));
            }
            ordered.extend_from_slice(&self.state.awake_dynamic);
            ordered.extend_from_slice(&self.state.writeback);
            ordered.extend(area_overrides.keys().copied());
            ordered.retain(|e| {
                bodies
                    .get(e)
                    .is_some_and(|b| b.motion == RigidBodyMode::Dynamic)
            });
            ordered.sort_unstable_by_key(|&e| (bodies[&e].order, e));
            ordered.dedup();
            for &entity in &self.scratch.ordered_dynamic {
                let entry = self.state.bodies.get_mut(&entity).unwrap();
                let in_area = area_overrides.contains_key(&entity);
                let (desired_grav, desired_lin, desired_ang) = area_overrides
                    .get(&entity)
                    .copied()
                    .unwrap_or((entry.gravity_scale, entry.damping.0, entry.damping.1));
                let eff_lin = baryx_equivalent_damping(desired_lin, dt, substeps);
                let eff_ang = baryx_equivalent_damping(desired_ang, dt, substeps);
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                if entry.applied_gravity_scale != desired_grav {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_gravity_scale(entry.body_id, desired_grav)
                    );
                    entry.applied_gravity_scale = desired_grav;
                    entry.vehicle_quiet_time = 0.0;
                }
                // Defer only when the mismatch is purely clock-induced (a sleeping body whose
                // active damping already matches the target under its recorded `damping_dt`).
                // Area exits and explicit `Damping3d` edits mismatch under `entry.damping_dt`
                // as well and must apply immediately.
                let clock_only_change = standalone
                    && entry.damping_dt > 0.0
                    && entry.damping_dt != dt
                    && entry.applied_damping
                        == (
                            baryx_equivalent_damping(desired_lin, entry.damping_dt, substeps),
                            baryx_equivalent_damping(desired_ang, entry.damping_dt, substeps),
                        );
                if (entry.applied_damping.0 != eff_lin || entry.applied_damping.1 != eff_ang)
                    && (in_area || awake || !clock_only_change)
                {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_damping(entry.body_id, eff_lin, eff_ang)
                    );
                    entry.applied_damping = (eff_lin, eff_ang);
                    if in_area {
                        entry.vehicle_quiet_time = 0.0;
                    }
                }
                if standalone && entry.applied_damping == (eff_lin, eff_ang) {
                    entry.damping_dt = dt;
                }
            }
        }

        self.scratch.step_area_forces = area_forces;
        self.scratch.area_events = area_events;
        active_areas
    }

    fn prepare_and_step_native_world(
        &mut self,
        dt: f32,
        vehicles: &mut VehicleStep,
        vehicle_inputs: &mut VehicleInputs,
    ) -> Result<(), PhysicsError3d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            self.network.wheel_ids.clear();
            for wheel in &vehicle_inputs.wheels {
                if let Some(identity) = wheel.identity {
                    self.network.wheel_ids.insert(wheel.entity, identity.0);
                }
            }
        }
        if dt > 0.0 && dt.is_finite() && vehicles.collect(self, vehicle_inputs) {
            vehicles.apply(self, vehicle_inputs, dt);
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some()
                && let Err(e) = self.ordered_supports()
            {
                self.failure.get_or_insert(e);
                return Ok(());
            }
        }
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return Ok(());
        }

        self.scratch.pre_step_awake.clear();
        self.scratch
            .pre_step_awake
            .extend(self.scratch.ordered_dynamic.iter().filter_map(|e| {
                let id = self.state.bodies[e].body_id;
                self.storage
                    .world()
                    .is_body_awake(id)
                    .unwrap_or(false)
                    .then_some(id)
            }));
        // Pending support wakes and vehicle wrenches may wake an entire island
        // after damping sync. Every collected ID is live and awake, so equality
        // of the set size now proves completeness.
        let world = self.storage.world();
        if self.scratch.pre_step_awake.len() != world.awake_dynamic_body_count() {
            for (&e, b) in &self.state.bodies {
                if b.motion == RigidBodyMode::Dynamic
                    && world.is_body_awake(b.body_id) == Some(true)
                    && self.scratch.pre_step_awake.insert(b.body_id)
                {
                    self.state.writeback.push(e);
                }
            }
        }
        if dt > 0.0 && dt.is_finite() {
            match &mut self.storage {
                BaryxStorage::Standalone(w) => {
                    w.step(dt).map_err(PhysicsError3d::SimulationFailed)?;
                }
                #[cfg(feature = "reelback")]
                BaryxStorage::Networked(h) => {
                    if let Err(e) = network::step_host(h) {
                        self.failure.get_or_insert(network::network_error(e));
                        return Ok(());
                    }
                }
            }
        }
        for &(entity, _, ref consumed) in &self.scratch.consumed_inputs {
            if consumed.step_force
                && let Some(entry) = self.state.bodies.get_mut(&entity)
            {
                entry.step_force = StepForce3d::default();
            }
        }
        vehicles.restore(self);
        Ok(())
    }

    fn post_step_reconcile(
        &mut self,
        dt: f32,
        active_areas: &[(Entity, &PhysicsArea3d)],
        messages: &mut PhysicsMessages3d<'_>,
    ) {
        self.update_vehicle_sleep_islands(dt);
        self.scratch.step_area_forces.clear();
        checked_native!(self, self.storage.world_mut().sync_queries());

        let mut contacts = std::mem::take(&mut self.scratch.kin_contacts);
        self.collect_solid_contacts(&mut contacts, None);
        self.scratch.kin_contacts = contacts;
        if dt > 0.0 && dt.is_finite() {
            let inv_dt = dt.recip();
            for (entity, old_pose, local_com) in self.scratch.pre_kinematic_poses.drain(..) {
                if let Some(entry) = self.state.bodies.get_mut(&entity) {
                    entry.pending_kinematic_target = None;
                    if let Some(new_pose) = self
                        .storage
                        .world()
                        .body_transform(entry.body_id)
                        .map(from_bx_pose3)
                    {
                        let old_com = old_pose.translation + old_pose.rotation * local_com;
                        let new_com = new_pose.translation + new_pose.rotation * local_com;
                        let lin = (new_com - old_com) * inv_dt;
                        let delta_q =
                            (new_pose.rotation * old_pose.rotation.conjugate()).normalize();
                        let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                        let ang = delta_q.to_scaled_axis() * inv_dt;
                        entry.kinematic_vel = if lin.is_finite() && ang.is_finite() {
                            (lin, ang)
                        } else {
                            (Vec3::ZERO, Vec3::ZERO)
                        };
                    }
                }
            }
        }
        if !active_areas.is_empty() {
            let mut events = std::mem::take(&mut self.scratch.area_events);
            self.sample_areas(active_areas, &mut events, None);
            self.scratch.area_events = events;
        }
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        self.publish_events(dt, messages);
        self.state.retired_order.clear();
    }

    fn publish_step_outputs(
        &mut self,
        vehicles: &mut VehicleStep,
        vehicle_inputs: &mut VehicleInputs,
        messages: &mut PhysicsMessages3d<'_>,
        outputs: &mut crate::simulation::ConsumedInputs,
    ) {
        vehicles.publish(vehicle_inputs);
        messages
            .areas
            .write_batch(self.scratch.area_events.drain(..));
        for (entity, teleport, consumed) in self.scratch.consumed_inputs.drain(..) {
            outputs.record(entity, teleport, consumed);
        }
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<BodyOutput, With<RigidBody3d>>,
    ) {
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        for entity in self.state.moving_bodies.drain(..) {
            if let Some(entry) = self.state.bodies.get_mut(&entity) {
                entry.pose.previous = entry.pose.current;
                entry.pose.tick = 0;
            }
        }
        let candidates = &mut self.state.writeback;
        candidates.append(&mut self.state.awake_dynamic);
        let world = self.storage.world();
        for rec in world.moved_bodies() {
            if let Some(&entity) = self.state.body_entities.get(&rec.body_id) {
                candidates.push(entity);
            }
        }
        // A native wake without motion (including an island wake) has no move record.
        let bodies = &self.state.bodies;
        let awake = |e: &Entity| {
            bodies.get(e).is_some_and(|b| {
                b.motion == RigidBodyMode::Dynamic && world.is_body_awake(b.body_id) == Some(true)
            })
        };
        self.state
            .awake_dynamic
            .extend(candidates.iter().copied().filter(awake));
        self.state.awake_dynamic.sort_unstable();
        self.state.awake_dynamic.dedup();
        if self.state.awake_dynamic.len() != world.awake_dynamic_body_count() {
            self.state.awake_dynamic.clear();
            self.state
                .awake_dynamic
                .extend(bodies.keys().copied().filter(awake));
            candidates.extend_from_slice(&self.state.awake_dynamic);
        }
        candidates.extend(self.state.velocity_kinematics.iter().copied());
        candidates.sort_unstable_by_key(|&e| {
            (
                registration_order(
                    bodies
                        .get(&e)
                        .map_or(EntityOrderKey::Runtime(e), |b| b.order),
                ),
                e,
            )
        });
        candidates.dedup();

        #[cfg(test)]
        let mut written = 0;
        for entity in candidates.drain(..) {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            if entry.motion == RigidBodyMode::Dynamic {
                entry.was_awake = world.is_body_awake(entry.body_id) == Some(true);
                if !entry.was_awake {
                    entry.vehicle_quiet_time = 0.0;
                }
            }
            let Ok(mut output) = state.get_mut(entity) else {
                continue;
            };
            let local = PhysicsPose3d::from_transform(&output.transform);
            if entry.motion == RigidBodyMode::KinematicPosition {
                if entry.pose.commit(local, time.tick()) {
                    self.state.moving_bodies.push(entity);
                }
            } else if entry.motion != RigidBodyMode::Static {
                #[cfg(test)]
                {
                    written += 1;
                }
                let Some(bx_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let retry = self
                    .state
                    .errors
                    .contains_key(&entity)
                    .then_some(entry.pose.current);
                let pose = from_bx_pose3(bx_pose);
                if entry.pose.commit(pose, time.tick()) {
                    self.state.moving_bodies.push(entity);
                }
                let dynamics = (entry.motion == RigidBodyMode::Dynamic).then(|| {
                    let w = self.storage.world();
                    let (l, a) = w
                        .body_velocity(entry.body_id)
                        .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                    (
                        Velocity3d {
                            linear: from_bx_vec3(l),
                            angular: from_bx_vec3(a),
                        },
                        !entry.was_awake,
                    )
                });
                let mirror = crate::simulation::BodyMirror {
                    transform_written: &mut entry.transform_written,
                    velocity_written: &mut entry.velocity_written,
                    sleeping_written: &mut entry.sleeping_written,
                    last_velocity: &mut entry.last_velocity,
                    sleeping: &mut entry.sleeping,
                };
                if output.publish(mirror, pose, dynamics, retry) {
                    self.state.written.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.scratch.bodies_written_back_last_tick = written;
        }
    }
}
