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
    fn withdraw_body(&mut self, entity: Entity, disabled: &DisabledBodies) {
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
    }

    pub(crate) fn sync_static_queries(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        bodies: &Query<crate::simulation::BodyInput, crate::simulation::BodyFilter>,
        disabled: &crate::simulation::DisabledBodies,
    ) -> Result<(), PhysicsError2d> {
        let mut changed = false;
        for (present, entity) in changes {
            if self
                .state
                .bodies
                .get(&entity)
                .is_some_and(|b| b.motion != RigidBodyMode::Static)
            {
                continue;
            }
            if !changed && self.scratch.static_sync_backup.is_none() {
                self.scratch.static_sync_backup = self.capture_standalone_backup();
            }
            changed = true;
            self.state.errors.remove(&entity);
            if !present {
                self.withdraw_body(entity, disabled);
                continue;
            }
            if let Ok(input) = bodies.get(entity) {
                match self.synchronize_body(input, PhysicsInterpolation::None) {
                    Ok(_) => {}
                    Err(BodySyncError::Invalid(error)) => {
                        self.retire_body(entity);
                        self.state.errors.insert(entity, error);
                    }
                    Err(BodySyncError::RolledBack(error)) => {
                        self.state.errors.insert(entity, error);
                    }
                }
            }
        }
        if changed && let Err(error) = self.sync_native_queries() {
            let backup = self.scratch.static_sync_backup.take();
            self.finish_standalone_backup(backup, true);
            return Err(error);
        }
        Ok(())
    }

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
        if let Some(w) = self.storage.standalone() {
            let invalid = if !dt.is_finite() || !w.gravity().is_finite() {
                Some(baryx_2d::PhysicsError::NonFinite)
            } else if !(1.0e-8..=1.0e3).contains(&dt) || w.step_index().checked_add(1).is_none() {
                Some(baryx_2d::PhysicsError::InvalidParameter)
            } else {
                w.config().validate().err()
            };
            if let Some(err) = invalid {
                let backup = self.scratch.static_sync_backup.take();
                self.finish_standalone_backup(backup, true);
                return Err(PhysicsError2d::SimulationFailed(err));
            }
        }
        let mut dirty_changes = std::mem::take(&mut self.scratch.dirty_changes);
        dirty_changes.clear();
        dirty_changes.extend(changes);
        let standalone_backup = self.scratch.static_sync_backup.take().or_else(|| {
            // Only capture a rollback snapshot + state clone when a post-mutation native error
            // is reachable (one-way hooks or kinematic targets whose velocity can overflow `dt`).
            let may_fail_post_mutation = self.storage.standalone().is_some()
                && (self.has_one_way_surfaces()
                    || !self.state.kinematic_bodies.is_empty()
                    || dirty_changes.iter().any(|&(present, entity)| {
                        present
                            && bodies.get(entity).is_ok_and(|input| {
                                input.one_way.is_some()
                                    || input
                                        .kind
                                        .is_some_and(|k| k.mode == RigidBodyMode::KinematicPosition)
                            })
                    }));
            may_fail_post_mutation
                .then(|| self.capture_standalone_backup())
                .flatten()
        });
        if standalone_backup.is_none() {
            self.reclaim_standalone_snapshot();
        }

        self.state
            .one_way_passages
            .retain(|&e, _| entities.contains_spawned(e));
        let mut consumed_inputs = std::mem::take(&mut self.scratch.consumed);
        let mut area_events = std::mem::take(&mut self.scratch.area_events);
        let mut poses = std::mem::take(&mut self.scratch.poses);
        consumed_inputs.clear();
        area_events.clear();
        self.sync_dirty_bodies(
            dirty_changes.drain(..),
            &bodies,
            &disabled,
            joints,
            default_mode,
            &mut consumed_inputs,
        );
        self.scratch.dirty_changes = dirty_changes;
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
        self.finish_standalone_backup(standalone_backup, result.is_err());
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
                self.withdraw_body(entity, disabled);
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
        let standalone = self.storage.standalone().is_some();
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
            // Defer only when the mismatch is purely clock-induced (a sleeping body whose
            // active damping already matches the target under its recorded `damping_dt`).
            // Area exits and explicit `Damping2d` edits mismatch under `entry.damping_dt`
            // as well and must apply immediately.
            let clock_only_change = standalone
                && entry.damping_dt > 0.0
                && entry.damping_dt != dt
                && entry.active_damping
                    == (
                        baryx_equivalent_damping(target_lin, entry.damping_dt, substeps),
                        baryx_equivalent_damping(target_ang, entry.damping_dt, substeps),
                    );
            if entry.active_damping != (target_eq_lin, target_eq_ang)
                && (area_overrides.contains_key(&entity)
                    || self.storage.world().is_body_awake(entry.body_id) == Some(true)
                    || !clock_only_change)
            {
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
            if standalone && entry.active_damping == (target_eq_lin, target_eq_ang) {
                entry.damping_dt = dt;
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

        let ppm = self.state.pixels_per_meter;
        for (ent, body_id, pre_tf) in poses.kinematics.drain(..) {
            if let Some(post_tf) = self.storage.world().body_transform(body_id)
                && let Some(entry) = self.state.bodies.get_mut(&ent)
            {
                entry.kinematic_vel = kinematic_velocity(pre_tf, post_tf, dt, ppm);
                if entry.kinematic_vel.1.abs() > 1.0e-4 {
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
                            nara_physics::canon_f32_bits(hit.witness_target.x),
                            nara_physics::canon_f32_bits(hit.witness_target.y),
                            nara_physics::canon_f32_bits(hit.contact_normal.x),
                            nara_physics::canon_f32_bits(hit.contact_normal.y),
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
}

#[cfg(test)]
mod tests;
fn kinematic_velocity(before: Transform2, after: Transform2, dt: f32, ppm: f32) -> (Vec2, f32) {
    let linear = from_bx_vec2(after.p - before.p) / dt;
    let angular = shortest_angle_diff(before.q, after.q) / dt;
    if linear.is_finite() && (linear * ppm).is_finite() && angular.is_finite() {
        (linear, angular)
    } else {
        (Vec2::ZERO, 0.0)
    }
}

mod writeback;
