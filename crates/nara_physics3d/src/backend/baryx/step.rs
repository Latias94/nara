use super::*;

impl BaryxWorld3d {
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
        commands: &mut Commands,
        visited: &mut EntityHashSet,
        vehicles: &mut VehicleStep,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(time.tick(), time.delta().as_secs_f32()) {
            Ok(b) => b,
            Err(e) => {
                self.failure.get_or_insert(e);
                return;
            }
        };
        self.scratch.consumed_inputs.clear();
        self.scratch.area_events.clear();
        let dt = time.delta().as_secs_f32();
        let mut advance = || {
            self.sync_dirty_bodies(settings, bodies, dirty, ancestors, joints, visited);
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.apply_persistent_forces();
            let active_areas = self.sync_areas_and_effective_damping(dt, area_inputs);
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.prepare_and_step_native_world(dt, vehicles, vehicle_inputs);
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.post_step_reconcile(dt, &active_areas, messages);
        };
        advance();
        #[cfg(feature = "reelback")]
        {
            self.finish_step(backup);
            if self.failure.is_some() {
                return;
            }
        }
        self.publish_step_outputs(vehicles, vehicle_inputs, messages, commands);
    }

    fn sync_dirty_bodies(
        &mut self,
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
            if !bodies.contains(entity) && self.state.bodies.contains_key(&entity) {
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
                if !self.network.ecs_parked.contains(&entity) || !bodies.contains(entity) {
                    continue;
                }
                if let Err(err) = self.reenter(entity) {
                    self.failure.get_or_insert(err);
                    return;
                }
                self.state.reconcile_ecs = true;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            let teleport = input.teleport;
            #[cfg(test)]
            {
                self.scratch.bodies_synced_last_tick += 1;
            }
            match self.synchronize_body(input, ancestors, visited, settings.default_mode) {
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
        ordered.extend(
            self.state
                .bodies
                .iter()
                .filter_map(|(&e, b)| (b.motion == RigidBodyMode::Dynamic).then_some(e)),
        );
        ordered.sort_unstable_by_key(|&e| (self.state.bodies[&e].order, e));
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
        let mut contacts = std::mem::take(&mut self.scratch.kin_contacts);
        self.collect_kinematic_solid_contacts(&mut contacts);
        self.scratch.kin_contacts = contacts;
        self.scratch.pre_kinematic_poses.clear();
        for &entity in &self.state.kinematics {
            let entry = &self.state.bodies[&entity];
            if entry.motion == RigidBodyMode::KinematicPosition
                && let Some(pose) = self.storage.world().body_transform(entry.body_id)
            {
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
        let (area_overrides, area_forces) =
            self.apply_areas(&active_areas, area_inputs.origin_y(), &mut area_events);

        // Reconcile cached effective damping and gravity scale ONLY when authored values,
        // area overrides, or step size actually differ, so natural sleep timers are never
        // reset and parked sleeping bodies stay asleep.
        let substeps = self.storage.world().config().substeps.max(1);
        if dt > 0.0 && dt.is_finite() {
            let dt_changed = self.state.last_step_dt != dt;
            self.state.last_step_dt = dt;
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
                if (entry.applied_damping.0 != eff_lin || entry.applied_damping.1 != eff_ang)
                    && (in_area || awake || !dt_changed)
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
    ) {
        self.scratch.vehicle_wrenched_this_step.clear();
        self.scratch.vehicle_woken_this_step.clear();
        for body in std::mem::take(&mut self.state.pending_wakes) {
            self.wake_dynamic_body(body);
        }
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
                return;
            }
        }
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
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
        if dt > 0.0 && dt.is_finite() {
            match &mut self.storage {
                BaryxStorage::Standalone(w) => {
                    let _ = w.step(dt);
                }
                #[cfg(feature = "reelback")]
                BaryxStorage::Networked(h) => {
                    use reelback_core::{BeforeFrame, RollbackBackend};

                    if let Err(e) = h.step(BeforeFrame(h.world().step_index()), &[]) {
                        self.failure.get_or_insert(network::network_error(e));
                        return;
                    }
                }
            }
        }
        for entry in self.state.bodies.values_mut() {
            entry.step_force = StepForce3d::default();
        }
        vehicles.restore(self);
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
        commands: &mut Commands,
    ) {
        vehicles.publish(vehicle_inputs);
        messages
            .areas
            .write_batch(self.scratch.area_events.drain(..));
        for (entity, teleport, consumed) in self.scratch.consumed_inputs.drain(..) {
            if teleport {
                commands.entity(entity).queue_handled(
                    |mut body: EntityWorldMut| {
                        body.entry::<SpatialDiscontinuity>()
                            .and_modify(|mut discontinuity| discontinuity.bump())
                            .or_insert_with(|| {
                                let mut discontinuity = SpatialDiscontinuity::default();
                                discontinuity.bump();
                                discontinuity
                            });
                        body.remove::<Teleport3d>();
                    },
                    warn,
                );
            }
            if consumed.center {
                commands.entity(entity).insert(ExternalImpulse3d::default());
            }
            if consumed.at_point {
                commands
                    .entity(entity)
                    .insert(ExternalImpulseAtPoint3d::default());
            }
            if consumed.step_force {
                commands.entity(entity).insert(StepForce3d::default());
            }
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
        let mut candidates: Vec<Entity> = std::mem::take(&mut self.state.writeback);
        for rec in self.storage.world().moved_bodies() {
            if let Some(&entity) = self.state.body_entities.get(&rec.body_id) {
                candidates.push(entity);
            }
        }
        for (&entity, entry) in &mut self.state.bodies {
            if entry.motion == RigidBodyMode::Dynamic {
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                let fell_asleep = entry.was_awake && !awake;
                entry.was_awake = awake;
                if !awake {
                    entry.vehicle_quiet_time = 0.0;
                }
                if awake
                    || fell_asleep
                    || entry.pose.snap
                    || entry.sleeping.is_some_and(|s| s.sleeping != !awake)
                {
                    candidates.push(entity);
                }
            }
        }
        candidates.extend(self.state.velocity_kinematics.iter().copied());
        candidates.sort_unstable_by_key(|&e| registration_order(self.entity_order(e)));
        candidates.dedup();

        #[cfg(test)]
        let mut written = 0;
        for entity in candidates {
            if self.state.errors.contains_key(&entity) {
                continue;
            }
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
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
                let pose = from_bx_pose3(bx_pose);
                if entry.pose.commit(pose, time.tick()) {
                    self.state.moving_bodies.push(entity);
                }
                let pose_changed = local != pose;
                if pose_changed {
                    pose.write_transform(&mut output.transform);
                    entry.transform_written = Some(output.transform.last_changed());
                }
                let mut velocity_changed = false;
                entry.last_velocity = None;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some(mut velocity) = output.velocity
                {
                    let (lin, ang) = self
                        .storage
                        .world()
                        .body_velocity(entry.body_id)
                        .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                    let result = Velocity3d {
                        linear: from_bx_vec3(lin),
                        angular: from_bx_vec3(ang),
                    };
                    entry.last_velocity = Some(result);
                    if *velocity != result {
                        *velocity = result;
                        entry.velocity_written = Some(velocity.last_changed());
                        velocity_changed = true;
                    }
                }
                let mut sleep_changed = false;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some(ref mut sleep_state) = output.sleeping
                {
                    let sleeping = !self
                        .storage
                        .world()
                        .is_body_awake(entry.body_id)
                        .unwrap_or(false);
                    if sleep_state.sleeping != sleeping {
                        sleep_state.sleeping = sleeping;
                        entry.sleeping_written = Some(sleep_state.last_changed());
                        sleep_changed = true;
                    }
                    entry.sleeping = Some(**sleep_state);
                }
                if pose_changed || velocity_changed || sleep_changed {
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
