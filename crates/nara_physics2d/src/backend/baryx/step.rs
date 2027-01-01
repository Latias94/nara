use super::*;

type ConsumedInputs = Vec<(Entity, bool, crate::dynamics::ConsumedImpulses)>;
#[derive(Default)]
pub(super) struct StepPoses {
    kinematics: Vec<(Entity, BodyId, Transform2)>,
    rotated: Vec<(Entity, BodyId, Transform2)>,
    explicit: Vec<(Entity, Entity, Transform2)>,
    drop_throughs: Vec<Entity>,
    rider_contacts: Vec<WorldShapeCastHit2d>,
}

impl BaryxWorld2d {
    pub(crate) fn step_physics(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        (bodies, disabled, area_inputs, mut drop_throughs): crate::simulation::StepQueries,
        joints: &JointInputs,
        (messages, commands, warnings, entities): (
            &mut PhysicsMessages2d<'_>,
            &mut Commands,
            &mut RejectionWarnings,
            &nara_ecs::bevy_ecs::entity::Entities,
        ),
        (default_mode, dt): (PhysicsInterpolation, f32),
        #[cfg(feature = "reelback")] tick: u64,
    ) -> Result<(), PhysicsError2d> {
        self.scratch.writeback_ready = false;
        #[cfg(test)]
        {
            self.synced_last_tick = 0;
            self.writeback_candidates_last_tick = 0;
            self.written_back_last_tick = 0;
        }
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(tick, dt) {
            Ok(b) => b,
            Err(e) => {
                self.failure = Some(e);
                return Err(e);
            }
        };
        if self.storage.standalone().is_some() {
            if !dt.is_finite() {
                return Err(PhysicsError2d::SimulationFailed(
                    baryx_2d::PhysicsError::NonFinite,
                ));
            }
            if !(1.0e-8..=1.0e3).contains(&dt) {
                return Err(PhysicsError2d::SimulationFailed(
                    baryx_2d::PhysicsError::InvalidParameter,
                ));
            }
        }
        let standalone_backup = self.capture_standalone_backup();

        self.state
            .one_way_passages
            .retain(|&e, _| entities.contains_spawned(e));
        let mut consumed_inputs = std::mem::take(&mut self.scratch.consumed);
        let mut area_events = std::mem::take(&mut self.scratch.area_events);
        let mut poses = std::mem::take(&mut self.scratch.poses);
        consumed_inputs.clear();
        area_events.clear();
        self.sync_dirty_bodies(
            changes,
            &bodies,
            &disabled,
            joints,
            default_mode,
            &mut consumed_inputs,
        );
        self.flush_contact_retirements();
        let result = (|| {
            #[cfg(feature = "reelback")]
            if let Some(error) = self.failure {
                return Err(error);
            }
            self.apply_persistent_forces();
            self.sync_native_queries()?;
            let active_areas =
                self.sync_areas_and_effective_damping(&area_inputs, dt, &mut area_events);
            let result = self.prepare_and_step_native_world(dt, &drop_throughs, &mut poses);
            if result.is_ok() {
                self.post_step_reconcile(dt, &mut poses, &active_areas, &mut area_events);
                self.publish_step_outputs(dt, &mut poses, &mut drop_throughs, warnings, messages);
            }
            self.scratch.areas.active = active_areas;
            result
        })();
        self.scratch.poses = poses;
        self.scratch.consumed = consumed_inputs;
        self.scratch.area_events = area_events;
        #[cfg(feature = "reelback")]
        {
            if let Err(error) = result
                && backup.is_some()
            {
                self.failure.get_or_insert(error);
            }
            self.finish_step(backup);
            if let Some(error) = self.failure {
                return Err(error);
            }
        }
        self.restore_standalone_backup(standalone_backup, result.is_err());
        result?;
        messages
            .areas
            .write_batch(self.scratch.area_events.drain(..));
        // The simulation phases are complete. Reuse their ordering buffer for writeback.
        // Include newly created and edited dynamics even if they started asleep.
        self.scratch.ordered.clear();
        for (entity, teleport, consumed) in self.scratch.consumed.drain(..) {
            if self.state.dynamic_bodies.contains(&entity) {
                self.scratch.ordered.push(entity);
            }
            if teleport {
                self.state.posture_residuals.remove(&entity);
                commands.entity(entity).remove::<Teleport2d>();
            }
            if consumed.center {
                commands.entity(entity).insert(ExternalImpulse2d::default());
            }
            if consumed.at_point {
                commands
                    .entity(entity)
                    .insert(ExternalImpulseAtPoint2d::default());
            }
        }
        self.scratch.writeback_ready = true;
        Ok(())
    }

    fn sync_dirty_bodies(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        bodies: &Query<BodyInput, BodyFilter>,
        disabled: &DisabledBodies,
        joints: &JointInputs,
        default_mode: PhysicsInterpolation,
        consumed_inputs: &mut ConsumedInputs,
    ) {
        self.state.synchronized = true;
        self.state.errors.clear();
        for (present, entity) in changes {
            #[cfg(feature = "reelback")]
            if self.network.parked.contains_key(&entity) {
                if !present || !self.network.ecs_parked.contains(&entity) {
                    continue;
                }
                if let Err(err) = self.reenter(entity) {
                    self.failure = Some(err);
                    return;
                }
            }
            if !present {
                let entry = &self.state.bodies[&entity];
                let park = crate::simulation::should_park(
                    disabled,
                    entity,
                    entry.explicit_body,
                    entry.collider.as_ref().map(|c| &c.spec),
                );
                if !park {
                    self.retire_body(entity);
                } else if !entry.parked {
                    self.park_body(entity);
                }
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            if let Some(entry) = self.state.bodies.get_mut(&entity) {
                entry.sync_rolled_back = false;
            }
            #[cfg(test)]
            {
                self.synced_last_tick += 1;
            }
            let teleport = input.teleport;
            match self.synchronize_body(input, default_mode) {
                Ok(consumed) => {
                    consumed_inputs.push((entity, teleport, consumed));
                }
                Err(BodySyncError::Invalid(error)) => {
                    #[cfg(feature = "reelback")]
                    if self.storage.host().is_some() {
                        self.failure = Some(error);
                        return;
                    }
                    self.retire_body(entity);
                    self.state.errors.insert(entity, error);
                }
                Err(BodySyncError::RolledBack(error)) => {
                    #[cfg(feature = "reelback")]
                    if self.storage.host().is_some() {
                        self.failure = Some(error);
                        return;
                    }
                    if let Some(entry) = self.state.bodies.get_mut(&entity) {
                        entry.sync_rolled_back = true;
                    }
                    self.state.errors.insert(entity, error);
                }
            }
        }

        // Apply character pushes before stepping.
        self.apply_character_pushes();

        // Synchronize joints.
        self.synchronize_joints(joints);
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            if let Some((_, &e)) = self
                .state
                .joint_errors
                .iter()
                .min_by_key(|&(&e, _)| (self.body_order_key(e), e))
            {
                self.failure = Some(e);
            }
            if self.failure.is_some() {
                return;
            }
        }

        let ordered = &mut self.scratch.ordered;
        ordered.clear();
        ordered.extend(
            self.state
                .dynamic_bodies
                .iter()
                .chain(&self.state.kinematic_bodies)
                .copied(),
        );
        ordered.sort_unstable_by_key(|&e| (self.state.body_order_key(e), e));
    }

    fn apply_persistent_forces(&mut self) {
        // Apply persistent user forces/torques each tick (Baryx clears them at end of step).
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;
        for entity in &self.scratch.ordered {
            let entry = &self.state.bodies[entity];
            if !entry.parked && entry.motion == RigidBodyMode::Dynamic {
                if entry.user_force != Vec2::ZERO {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .apply_force(entry.body_id, to_bx_vec2(entry.user_force * inv_ppm))
                    );
                }
                if entry.user_torque != 0.0 {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .apply_torque(entry.body_id, entry.user_torque * inv_ppm2)
                    );
                }
            }
        }
    }

    fn sync_areas_and_effective_damping(
        &mut self,
        area_inputs: &crate::simulation::AreaInputs,
        dt: f32,
        area_events: &mut Vec<PhysicsAreaEvent2d>,
    ) -> Vec<(Entity, PhysicsArea2d)> {
        // Apply physics areas and sync substep-equivalent damping/gravity only when changed
        // (avoids calling `set_body_damping` every tick, which would reset Baryx sleep timers).
        let substeps = self.storage.world().config().substeps.max(1);
        #[cfg(feature = "reelback")]
        area_events.extend(
            self.network
                .area_exits
                .drain(..)
                .map(|(area, body)| PhysicsAreaEvent2d::Exited { area, body }),
        );
        let active_areas = self.collect_active_areas(area_inputs);
        self.apply_areas(&active_areas, area_events);
        let area_overrides = &self.scratch.areas.overrides;
        for &entity in &self.scratch.ordered {
            let entry = self.state.bodies.get_mut(&entity).unwrap();
            if entry.parked || entry.motion != RigidBodyMode::Dynamic {
                continue;
            }
            let (target_grav, target_lin, target_ang) = area_overrides
                .get(&entity)
                .copied()
                .unwrap_or((entry.gravity_scale, entry.damping.0, entry.damping.1));
            let target_eq_lin = baryx_equivalent_damping(target_lin, dt, substeps);
            let target_eq_ang = baryx_equivalent_damping(target_ang, dt, substeps);
            if entry.active_gravity_scale != target_grav {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_gravity_scale(entry.body_id, target_grav)
                );
                entry.active_gravity_scale = target_grav;
            }
            if entry.active_damping != (target_eq_lin, target_eq_ang) {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_damping(
                        entry.body_id,
                        target_eq_lin,
                        target_eq_ang
                    )
                );
                entry.active_damping = (target_eq_lin, target_eq_ang);
            }
        }

        active_areas
    }

    fn prepare_and_step_native_world(
        &mut self,
        dt: f32,
        drop_throughs: &DropThroughs,
        poses: &mut StepPoses,
    ) -> Result<(), PhysicsError2d> {
        #[cfg(feature = "reelback")]
        if let Some(error) = self.failure {
            return Err(error);
        }
        let inv_ppm = self.inv_ppm();
        poses.explicit.clear();
        poses.drop_throughs.clear();
        poses.kinematics.clear();
        poses.rotated.clear();
        for &entity in &self.scratch.ordered {
            let entry = &self.state.bodies[&entity];
            if entry.motion == RigidBodyMode::KinematicPosition
                && let Some(tf) = self.storage.world().body_transform(entry.body_id)
            {
                poses.kinematics.push((entity, entry.body_id, tf));
            }
        }
        let mut hooks = std::mem::take(&mut self.scratch.hooks);
        hooks.shapes.clear();
        hooks.body_vels.clear();
        hooks.inv_ppm = inv_ppm;
        hooks.ignored.reset(&self.state.solver_passages);
        poses
            .drop_throughs
            .extend(drop_throughs.iter().map(|(entity, _)| entity));
        poses
            .drop_throughs
            .sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        for &entity in &poses.drop_throughs {
            let Ok((_, pass)) = drop_throughs.get(entity) else {
                continue;
            };
            if !pass.requested() {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            if entry.parked {
                continue;
            }
            checked_native!(self, self.storage.world_mut().wake_body(entry.body_id));
            let pre_tf = self
                .storage
                .world()
                .body_transform(entry.body_id)
                .unwrap_or_default();
            hooks.ignored.register(entity, pass);
            for &platform in &pass.ignored_platforms {
                if self.state.bodies.contains_key(&platform) {
                    poses.explicit.push((entity, platform, pre_tf));
                    if self.entities_overlap_2d(entity, platform) {
                        self.state.solver_passages.insert((entity, platform));
                    }
                }
            }
        }

        let use_hooks = self.has_one_way_surfaces();
        if use_hooks {
            // The hook needs both fixtures. Only a dynamic one-way collider
            // can have an ordinary static counterpart in the native solver.
            let dynamic_surface = self
                .state
                .one_way_platforms
                .iter()
                .any(|e| self.state.dynamic_bodies.contains(e));
            if dynamic_surface {
                self.prepare_hook_bodies(&mut hooks, dt, self.state.bodies.keys().copied());
            } else {
                let statics = self
                    .state
                    .one_way_platforms
                    .iter()
                    .copied()
                    .filter(|e| self.state.bodies[e].motion == RigidBodyMode::Static);
                self.prepare_hook_bodies(
                    &mut hooks,
                    dt,
                    self.scratch.ordered.iter().copied().chain(statics),
                );
            }
        }
        let result = match &mut self.storage {
            BaryxStorage::Standalone(w) => if use_hooks {
                w.step_with_hooks(dt, &InlineScheduler, &hooks)
            } else {
                w.step(dt)
            }
            .map_err(PhysicsError2d::SimulationFailed),
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => {
                h.driver_mut().hooks = use_hooks.then(|| std::mem::take(&mut hooks));
                let result = network::step_host(h);
                if let Some(used) = h.driver_mut().hooks.take() {
                    hooks = used;
                }
                result.map_err(network::network_error)
            }
        };
        self.scratch.hooks = hooks;
        result?;
        self.sync_native_queries()
    }

    fn prepare_hook_bodies(
        &self,
        hooks: &mut BaryxOneWayHooks,
        dt: f32,
        entities: impl Iterator<Item = Entity>,
    ) {
        let inv_ppm = hooks.inv_ppm;
        for ent in entities {
            let entry = &self.state.bodies[&ent];
            if entry.parked {
                continue;
            }
            let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let (lin, ang, ref_pos) = if entry.motion == RigidBodyMode::KinematicPosition {
                let target = self.to_world_tf(entry.world_target).unwrap_or(tf);
                (
                    from_bx_vec2(target.p - tf.p) / dt,
                    shortest_angle_diff(tf.q, target.q) / dt,
                    from_bx_vec2(tf.p),
                )
            } else {
                let (l, a) = self
                    .storage
                    .world()
                    .body_velocity(entry.body_id)
                    .map_or((Vec2::ZERO, 0.0), |(l, a)| (from_bx_vec2(l), a));
                let com = if entry.motion == RigidBodyMode::Dynamic {
                    from_bx_vec2(tf.p + tf.q.rotate(to_bx_vec2(entry.cached_local_com * inv_ppm)))
                } else {
                    from_bx_vec2(tf.p)
                };
                (l, a, com)
            };
            hooks.body_vels.insert(entry.body_id, (lin, ang, ref_pos));
            if let Some(col) = &entry.collider {
                for mounted in &col.shapes {
                    if let Some(desc) = self.storage.world().shape(mounted.id) {
                        hooks.shapes.insert(
                            mounted.id,
                            (
                                ent,
                                tf,
                                compose_tf2(tf, desc.local_transform),
                                desc.shape,
                                col.one_way,
                            ),
                        );
                    }
                }
            }
        }
    }

    fn post_step_reconcile(
        &mut self,
        dt: f32,
        poses: &mut StepPoses,
        active_areas: &[(Entity, PhysicsArea2d)],
        area_events: &mut Vec<PhysicsAreaEvent2d>,
    ) {
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        let inv_ppm = self.inv_ppm();
        let explicit_ignored = &self.scratch.hooks.ignored;
        // Compute post-step KinematicPosition finite-difference velocity for character platform carry,
        // and project closing normal velocity for dynamic riders carried by rotating kinematic supports
        // (baryx-2d's post-substep `limit_carried_pairs` corrects position without updating velocity).

        for (ent, body_id, pre_tf) in poses.kinematics.drain(..) {
            if let Some(post_tf) = self.storage.world().body_transform(body_id)
                && let Some(entry) = self.state.bodies.get_mut(&ent)
            {
                let lin = from_bx_vec2(post_tf.p - pre_tf.p) / dt;
                let ang = shortest_angle_diff(pre_tf.q, post_tf.q) / dt;
                entry.kinematic_vel = (lin, ang);
                if ang.abs() > 1.0e-4 {
                    poses.rotated.push((ent, body_id, post_tf));
                }
            }
        }
        if !poses.rotated.is_empty() {
            let slop = self.storage.world().config().linear_slop;
            for (plat_ent, plat_body, plat_tf) in poses.rotated.drain(..) {
                let Some(plat_entry) = self.state.bodies.get(&plat_ent) else {
                    continue;
                };
                let Some(plat_col) = &plat_entry.collider else {
                    continue;
                };
                if plat_col.sensor {
                    continue;
                }
                let one_way_outward = plat_col
                    .one_way
                    .map(|ow| one_way_world_outward(plat_tf, ow));
                let (plat_lin, plat_ang) = plat_entry.kinematic_vel;
                let plat_pos = from_bx_vec2(plat_tf.p);
                let qf = QueryFilter2d {
                    collision: to_bx_filter(plat_col.groups),
                    exclude_body: Some(plat_body),
                    sensor_mode: SensorMode::Exclude,
                    body_types: 1 << (BodyType::Dynamic as u8),
                    ..QueryFilter2d::ALL
                };
                let contacts = &mut poses.rider_contacts;
                for mounted in &plat_col.shapes {
                    let Some(desc) = self.storage.world().shape(mounted.id) else {
                        continue;
                    };
                    let world_tf = compose_tf2(plat_tf, desc.local_transform);
                    contacts.clear();
                    let query = self.storage.world().collide_shape(
                        &desc.shape,
                        world_tf,
                        slop,
                        qf,
                        contacts,
                    );
                    checked_native!(self, query);
                    if query.is_err() {
                        continue;
                    }
                    contacts.sort_unstable_by_key(|hit| {
                        let entity = self.state.body_entities.get(&hit.body).copied();
                        (
                            entity.map(|e| (self.body_order_key(e), e)),
                            self.state.shape_part_index(hit.shape),
                            hit.subshape,
                            hit.feature.0,
                            hit.witness_target.x.to_bits(),
                            hit.witness_target.y.to_bits(),
                            hit.contact_normal.x.to_bits(),
                            hit.contact_normal.y.to_bits(),
                        )
                    });
                    for hit in contacts.iter() {
                        if hit.separation > slop {
                            continue;
                        }
                        let Some(&dyn_ent) = self.state.body_entities.get(&hit.body) else {
                            continue;
                        };
                        if (one_way_outward.is_some()
                            && explicit_ignored.ignores(dyn_ent, plat_ent))
                            || !self.pair_groups_and_joints_allow(dyn_ent, plat_ent)
                        {
                            continue;
                        }
                        let normal = (-from_bx_vec2(hit.contact_normal)).normalize_or_zero();
                        if normal == Vec2::ZERO {
                            continue;
                        }
                        if let Some(outward) = one_way_outward
                            && (outward == Vec2::ZERO || normal.dot(outward) < FRAC_1_SQRT_2)
                        {
                            continue;
                        }
                        let Some(dyn_entry) = self.state.bodies.get(&dyn_ent) else {
                            continue;
                        };
                        if let (Some(dyn_tf), Some((lin, ang))) = (
                            self.storage.world().body_transform(hit.body),
                            self.storage.world().body_velocity(hit.body),
                        ) {
                            let contact_pt = from_bx_vec2(hit.witness_target);
                            let r_plat = contact_pt - plat_pos;
                            let plat_vel_at_pt =
                                plat_lin + Vec2::new(-plat_ang * r_plat.y, plat_ang * r_plat.x);
                            let dyn_com = from_bx_vec2(
                                dyn_tf.p
                                    + dyn_tf
                                        .q
                                        .rotate(to_bx_vec2(dyn_entry.cached_local_com * inv_ppm)),
                            );
                            let r_dyn = contact_pt - dyn_com;
                            let dyn_lin = from_bx_vec2(lin);
                            let rider_vel_at_pt =
                                dyn_lin + Vec2::new(-ang * r_dyn.y, ang * r_dyn.x);
                            let rel_vn = (rider_vel_at_pt - plat_vel_at_pt).dot(normal);
                            if rel_vn < 0.0 {
                                let mut v = dyn_lin - normal * rel_vn;
                                if dyn_entry.locked_axes.lock_translation_x {
                                    v.x = 0.0;
                                }
                                if dyn_entry.locked_axes.lock_translation_y {
                                    v.y = 0.0;
                                }
                                checked_native!(
                                    self,
                                    self.storage.world_mut().set_body_velocity(
                                        hit.body,
                                        to_bx_vec2(v),
                                        ang
                                    )
                                );
                            }
                        }
                    }
                }
            }
        }

        // Native mobility locks already constrain the solver and integrator.
        // Rider corrections only write velocities, so query poses remain current.
        if !active_areas.is_empty() {
            self.sample_areas(active_areas, area_events, None);
        }
    }

    fn publish_step_outputs(
        &mut self,
        dt: f32,
        poses: &mut StepPoses,
        drop_throughs: &mut DropThroughs,
        warnings: &mut RejectionWarnings,
        messages: &mut PhysicsMessages2d<'_>,
    ) {
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        let ignored = std::mem::take(&mut self.scratch.hooks.ignored);
        self.refresh_contacts(None, |a, b| ignored.ignores(a, b));
        self.scratch.hooks.ignored = ignored;
        // No more fallible native writes before ECS publication.
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        // Track solver drop-through passage exits and decrement timers.
        let mut exited_passages = std::mem::take(&mut self.state.one_way_exits);
        let mut active_passages = BTreeSet::new();
        let prev_solver = std::mem::take(&mut self.state.solver_passages);
        for (entity, platform) in prev_solver {
            if self.entities_overlap_2d(entity, platform) {
                self.state.solver_passages.insert((entity, platform));
                active_passages.insert((entity, platform));
            } else {
                exited_passages.insert((entity, platform));
            }
        }
        for (entity, platform, pre_tf) in poses.explicit.drain(..) {
            if self.entities_overlap_2d(entity, platform) {
                self.state.solver_passages.insert((entity, platform));
                active_passages.insert((entity, platform));
            } else if !self.state.solver_passages.contains(&(entity, platform))
                && self.entity_crossed_platform_2d(entity, platform, pre_tf)
            {
                exited_passages.insert((entity, platform));
            }
        }
        for (&entity, platforms) in &self.state.one_way_passages {
            for (&platform, passage) in platforms {
                if passage.explicit {
                    active_passages.insert((entity, platform));
                }
            }
        }
        for entity in poses.drop_throughs.drain(..) {
            let Ok((_, mut pass)) = drop_throughs.get_mut(entity) else {
                continue;
            };
            if !pass.remaining_seconds.is_finite() {
                self.state
                    .errors
                    .entry(entity)
                    .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
                pass.remaining_seconds = 0.0;
            }
            let remaining = (pass.remaining_seconds - dt).max(0.0);
            if pass.remaining_seconds != remaining {
                pass.remaining_seconds = remaining;
            }
            if !pass.ignored_platforms.is_empty() {
                let any_ended = pass.ignored_platforms.iter().any(|&platform| {
                    exited_passages.contains(&(entity, platform))
                        && !active_passages.contains(&(entity, platform))
                });
                if any_ended {
                    pass.ignored_platforms.retain(|&platform| {
                        !(exited_passages.contains(&(entity, platform))
                            && !active_passages.contains(&(entity, platform)))
                    });
                }
            }
        }

        warnings
            .0
            .retain(|entity| self.body_error(*entity).is_some());
        let ordered = &mut poses.drop_throughs;
        ordered.extend(
            self.state
                .errors
                .keys()
                .chain(self.state.areas.errors.keys())
                .copied(),
        );
        ordered.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        ordered.dedup();
        for entity in ordered.drain(..) {
            if let Some(&error) = self.state.errors.get(&entity) {
                warnings.report(entity, "body input", error);
            } else if let Some(&error) = self.state.areas.errors.get(&entity) {
                warnings.report(entity, "area input", error);
            }
        }
        self.publish_events(dt, messages);
        self.state.retired_order.clear();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<
            (&mut Transform, Option<&mut Velocity2d>),
            nara_ecs::With<crate::RigidBody2d>,
        >,
    ) {
        if !std::mem::take(&mut self.scratch.writeback_ready) {
            return;
        }
        self.state.committed_tick = time.tick();
        for entity in self.state.moving_bodies.drain(..) {
            if let Some(entry) = self.state.bodies.get_mut(&entity)
                && !entry.parked
                && entry.motion != RigidBodyMode::Static
            {
                entry.pose.previous = entry.pose.current;
            }
        }

        // Baryx publishes each active dynamic (even at rest) and a final record on
        // the transition to sleep. Unchanged sleepers do not appear on subsequent ticks.
        let candidates = &mut self.scratch.ordered;
        candidates.extend(
            self.storage
                .world()
                .moved_bodies()
                .iter()
                .filter_map(|record| {
                    let &entity = self.state.body_entities.get(&record.body_id)?;
                    self.state
                        .dynamic_bodies
                        .contains(&entity)
                        .then_some(entity)
                }),
        );
        candidates.extend(self.state.kinematic_bodies.iter().copied());
        candidates.sort_unstable_by_key(|&entity| (self.state.body_order_key(entity), entity));
        candidates.dedup();
        #[cfg(test)]
        {
            self.writeback_candidates_last_tick = candidates.len();
        }
        let ppm = self.state.pixels_per_meter;
        for entity in candidates.drain(..) {
            let Some(entry) = self
                .state
                .bodies
                .get_mut(&entity)
                .filter(|e| !e.sync_rolled_back)
            else {
                continue;
            };
            let Ok((mut transform, velocity)) = state.get_mut(entity) else {
                continue;
            };
            let pose = if entry.motion != RigidBodyMode::KinematicPosition {
                let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let pose = PhysicsPose2d::new(from_bx_vec2(tf.p) * ppm, from_bx_rot2(tf.q));
                if entry.pose.snap
                    || pose != entry.pose.current
                    || !same_planar_pose(&transform, &entry.accepted)
                {
                    let mut snapshot = *transform;
                    pose.write_transform(&mut snapshot);
                    if transform.set_if_neq(snapshot) {
                        entry.written = Some(TransformWrite {
                            snapshot,
                            tick: transform.last_changed(),
                        });
                    }
                }
                entry.accepted = *transform;
                entry.local_target = pose;
                entry.world_target = pose;
                entry.last_velocity = None;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some((lin, ang)) = self.storage.world().body_velocity(entry.body_id)
                {
                    let result = Velocity2d {
                        linear: from_bx_vec2(lin) * ppm,
                        angular: ang,
                    };
                    entry.last_velocity = Some(result);
                    if let Some(mut vel_comp) = velocity
                        && *vel_comp != result
                    {
                        *vel_comp = result;
                    }
                }
                pose
            } else {
                entry.local_target
            };
            #[cfg(test)]
            {
                self.written_back_last_tick += 1;
            }
            if entry.pose.commit(pose, time.tick()) {
                self.state.moving_bodies.push(entity);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, PhysicsWorld2d, RigidBody2d};
    use nara_app::App;

    fn backend(app: &App) -> &BaryxWorld2d {
        app.world()
            .resource::<PhysicsWorld2d>()
            .inner
            .as_baryx()
            .expect("expected Baryx")
    }

    #[test]
    fn rejected_native_step_keeps_teleport_and_committed_tick() {
        for hooks in [false, true] {
            let impulse = ExternalImpulse2d {
                impulse: Vec2::X,
                ..Default::default()
            };
            let pass = OneWayPassThrough2d {
                remaining_seconds: 1.,
                ..Default::default()
            };
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::baryx()).unwrap();
            let id = app
                .world_mut()
                .unwrap()
                .spawn((
                    RigidBody2d::Dynamic,
                    Collider2d::circle(0.5),
                    Transform::IDENTITY,
                    Velocity2d::default(),
                    Teleport2d,
                    impulse,
                    pass.clone(),
                ))
                .id();
            if hooks {
                app.world_mut().unwrap().spawn((
                    Collider2d::circle(0.5),
                    OneWayCollider2d::default(),
                    Transform::from_xy(0., -1.),
                ));
            }
            let before = backend(&app).state.committed_tick;
            use nara_ecs::bevy_ecs::system::RunSystemOnce;
            let mut clock = App::new();
            clock.step_fixed(Duration::from_nanos(1)).unwrap();
            let world = app.world_mut().unwrap();
            world.insert_resource(*clock.world().resource::<FixedTime>());
            let result: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
            let error = result.unwrap_err();
            assert!(
                matches!(&error, nara_ecs::bevy_ecs::system::RunSystemError::Failed(err) if matches!(err.downcast_ref::<PhysicsError2d>(), Some(PhysicsError2d::SimulationFailed(_)))),
                "{error:?}"
            );
            world
                .run_system_once(crate::simulation::write_back_dynamic_state)
                .unwrap();
            assert!(app.world().get::<Teleport2d>(id).is_some());
            assert_eq!(backend(&app).state.committed_tick, before);
            assert!(!backend(&app).scratch.writeback_ready);
            assert_eq!(app.world().get::<OneWayPassThrough2d>(id), Some(&pass));
            assert_eq!(app.world().get::<ExternalImpulse2d>(id), Some(&impulse));
            assert!(
                app.world()
                    .resource::<Messages<PhysicsAreaEvent2d>>()
                    .is_empty()
            );
            assert!(
                app.world()
                    .resource::<Messages<ContactEvent2d>>()
                    .is_empty()
            );
            assert!(app.world().resource::<Messages<ImpactEvent2d>>().is_empty());
            // A subsequent valid step must apply the unconsumed impulse exactly once (never 2x).
            let mut valid_clock = App::new();
            valid_clock.step_fixed(Duration::from_millis(16)).unwrap();
            let world = app.world_mut().unwrap();
            world.insert_resource(*valid_clock.world().resource::<FixedTime>());
            let step_ok: Result<(), _> = world.run_system_once(crate::simulation::step_physics);
            step_ok.unwrap();
            world
                .run_system_once(crate::simulation::write_back_dynamic_state)
                .unwrap();
            let vx_after_retry = app.world().get::<Velocity2d>(id).unwrap().linear.x;
            assert_eq!(
                app.world().get::<ExternalImpulse2d>(id),
                Some(&ExternalImpulse2d::default())
            );

            let mut baseline = App::new();
            baseline.add_plugin(Physics2dPlugin::baryx()).unwrap();
            let base_id = baseline
                .world_mut()
                .unwrap()
                .spawn((
                    RigidBody2d::Dynamic,
                    Collider2d::circle(0.5),
                    Transform::IDENTITY,
                    Velocity2d::default(),
                    Teleport2d,
                    impulse,
                    pass.clone(),
                ))
                .id();
            if hooks {
                baseline.world_mut().unwrap().spawn((
                    Collider2d::circle(0.5),
                    OneWayCollider2d::default(),
                    Transform::from_xy(0., -1.),
                ));
            }
            let base_world = baseline.world_mut().unwrap();
            base_world.insert_resource(*valid_clock.world().resource::<FixedTime>());
            let base_ok: Result<(), _> =
                base_world.run_system_once(crate::simulation::step_physics);
            base_ok.unwrap();
            base_world
                .run_system_once(crate::simulation::write_back_dynamic_state)
                .unwrap();
            let vx_baseline = baseline
                .world()
                .get::<Velocity2d>(base_id)
                .unwrap()
                .linear
                .x;
            assert!(
                (vx_after_retry - vx_baseline).abs() < 1e-5,
                "{vx_after_retry} vs {vx_baseline}"
            );
        }
    }

    #[test]
    fn live_body_edits_keep_native_identity_and_only_index_active_bodies() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let dt = Duration::from_millis(16);
        let body = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
                crate::Ccd2d,
                PhysicsDisablePolicy2d::Sleep,
                OneWayCollider2d::default(),
            ))
            .id();
        app.step_fixed(dt).unwrap();
        let initial = &backend(&app).state.bodies[&body];
        assert!(initial.ccd);
        let id = initial.body_id;
        let version = initial.mass_version;
        let locks = LockedAxes2d {
            lock_translation_x: true,
            ..LockedAxes2d::ROTATION_LOCKED
        };
        app.world_mut().unwrap().entity_mut(body).insert((
            locks,
            Teleport2d,
            Transform::from_xy(4., 7.),
        ));
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.state.bodies[&body].body_id, id);
        assert_eq!(physics.state.bodies[&body].mass_version, version);
        assert_eq!(
            physics.storage.world().body_locked_axes(id),
            Some(baryx_2d::LockedAxes2d::LOCK_LIN_X | baryx_2d::LockedAxes2d::LOCK_ROT)
        );
        assert!(physics.state.dynamic_bodies.contains(&body));
        assert!(physics.state.one_way_platforms.contains(&body));
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .insert(RigidBody2d::KinematicPosition);
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.state.bodies[&body].body_id, id);
        assert!(!physics.state.bodies[&body].ccd);
        assert_eq!(
            physics.storage.world().body_locked_axes(id),
            Some(baryx_2d::LockedAxes2d::NONE)
        );
        assert!(!physics.state.dynamic_bodies.contains(&body));
        assert!(physics.state.kinematic_bodies.contains(&body));
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .insert(nara_ecs::Disabled);
        app.step_fixed(dt).unwrap();
        let state = &backend(&app).state;
        assert!(state.bodies[&body].parked);
        assert!(!state.kinematic_bodies.contains(&body));
        assert!(!state.one_way_platforms.contains(&body));
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .remove::<nara_ecs::Disabled>();
        app.step_fixed(dt).unwrap();
        let state = &backend(&app).state;
        assert_eq!(state.bodies[&body].body_id, id);
        assert!(state.kinematic_bodies.contains(&body));
        assert!(state.one_way_platforms.contains(&body));
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .remove::<OneWayCollider2d>()
            .insert(RigidBody2d::Dynamic);
        app.step_fixed(dt).unwrap();
        let state = &backend(&app).state;
        assert!(state.bodies[&body].ccd);
        assert!(state.dynamic_bodies.contains(&body));
        assert!(!state.kinematic_bodies.contains(&body));
        assert!(!state.one_way_platforms.contains(&body));
    }

    #[test]
    fn motor_edits_keep_joint_identity_and_count_each_contact_veto() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let dt = Duration::from_millis(16);
        let world = app.world_mut().unwrap();
        let a = world.spawn((RigidBody2d::Static, Transform::IDENTITY)).id();
        let b = world
            .spawn((
                RigidBody2d::Dynamic,
                Transform::IDENTITY,
                Collider2d::circle(0.5),
            ))
            .id();
        let first = world.spawn(Joint2d::revolute(a, b)).id();
        let second = world.spawn(Joint2d::revolute(b, a)).id();
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        let id = physics.state.joints[&first].joint_id;
        let key = (a.min(b), a.max(b));
        assert_eq!(physics.state.disabled_contact_joint_count[&key], 2);
        for speed in [1., -2.] {
            let motor = JointMotor2d {
                target_vel: speed,
                damping: 2.,
                max_force: 10.,
                ..Default::default()
            };
            app.world_mut().unwrap().entity_mut(first).insert(motor);
            app.step_fixed(dt).unwrap();
            let physics = backend(&app);
            assert_eq!(physics.state.joints[&first].joint_id, id);
            assert_eq!(physics.state.joints[&first].motor, Some(motor));
            assert!(
                matches!(physics.storage.world().joint_desc(id).unwrap().kind,
                BxJointKind2d::Revolute { enable_motor:true,motor_speed,.. } if motor_speed == speed)
            );
        }
        let world = app.world_mut().unwrap();
        world.entity_mut(first).remove::<JointMotor2d>();
        world.get_mut::<Joint2d>(first).unwrap().contacts_enabled = true;
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.state.joints[&first].joint_id, id);
        assert!(matches!(
            physics.storage.world().joint_desc(id).unwrap().kind,
            BxJointKind2d::Revolute {
                enable_motor: false,
                ..
            }
        ));
        assert_eq!(physics.state.disabled_contact_joint_count[&key], 1);
        assert!(physics.state.joint_disables_contacts(b, a));
        app.world_mut()
            .unwrap()
            .entity_mut(second)
            .remove::<Joint2d>();
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert!(!physics.state.joint_disables_contacts(a, b));
        assert!(physics.state.disabled_contact_joint_count.is_empty());
    }

    #[test]
    fn writeback_includes_sleep_transition_once_and_resumes_on_wake() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let body = world
            .spawn((
                RigidBody2d::Dynamic,
                Transform::default(),
                Collider2d::Circle { radius: 0.5 },
                Velocity2d::default(),
            ))
            .id();
        let dt = Duration::from_millis(50);
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.synced_last_tick, 1);
        assert_eq!(physics.writeback_candidates_last_tick, 1);
        assert_eq!(physics.written_back_last_tick, 1);
        let id = physics.state.bodies[&body].body_id;
        for _ in 0..30 {
            app.step_fixed(dt).unwrap();
            if backend(&app).storage.world().is_body_awake(id) == Some(false) {
                break;
            }
        }
        let physics = backend(&app);
        assert_eq!(physics.storage.world().is_body_awake(id), Some(false));
        assert_eq!(physics.writeback_candidates_last_tick, 1);
        assert_eq!(physics.written_back_last_tick, 1);
        let last = physics.state.bodies[&body].pose.tick;
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.synced_last_tick, 0);
        assert_eq!(physics.writeback_candidates_last_tick, 0);
        assert_eq!(physics.written_back_last_tick, 0);
        assert_eq!(physics.state.bodies[&body].pose.tick, last);
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .insert(Velocity2d::linear(Vec2::X));
        app.step_fixed(dt).unwrap();
        let physics = backend(&app);
        assert_eq!(physics.storage.world().is_body_awake(id), Some(true));
        assert_eq!(physics.synced_last_tick, 1);
        assert_eq!(physics.writeback_candidates_last_tick, 1);
        assert_eq!(physics.written_back_last_tick, 1);
        assert!(physics.state.bodies[&body].pose.tick > last);
    }
}
