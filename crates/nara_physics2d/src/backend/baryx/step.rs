use super::*;

type ConsumedInputs = Vec<(Entity, bool, crate::dynamics::ConsumedImpulses)>;
#[derive(Default)]
pub(super) struct StepPoses {
    kinematics: Vec<(Entity, BodyId, Transform2)>,
    rotated: Vec<(Entity, BodyId, Transform2)>,
    explicit: Vec<(Entity, Entity, Transform2)>,
    locked: Vec<(BodyId, LockedAxes2d, BxVec2)>,
}

impl BaryxWorld2d {
    pub(crate) fn step_physics(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        (bodies, disabled, area_inputs, mut drop_throughs): crate::simulation::StepQueries,
        joints: &JointInputs,
        (messages, commands, warnings): (
            &mut PhysicsMessages2d<'_>,
            &mut Commands,
            &mut RejectionWarnings,
        ),
        (default_mode, dt): (PhysicsInterpolation, f32),
        #[cfg(feature = "reelback")] tick: u64,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(tick, dt) {
            Ok(b) => b,
            Err(e) => {
                self.failure = Some(e);
                return;
            }
        };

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
        #[cfg(feature = "reelback")]
        let proceed = self.failure.is_none();
        #[cfg(not(feature = "reelback"))]
        let proceed = true;
        if proceed {
            self.apply_persistent_forces();
            let active_areas =
                self.sync_areas_and_effective_damping(&area_inputs, dt, &mut area_events);
            #[cfg(feature = "reelback")]
            let step_ok = self.failure.is_none();
            #[cfg(not(feature = "reelback"))]
            let step_ok = true;
            if step_ok {
                self.prepare_and_step_native_world(dt, &drop_throughs, &mut poses);
                self.post_step_reconcile(dt, &mut poses, &active_areas, &mut area_events);
                self.publish_step_outputs(dt, &mut poses, &mut drop_throughs, warnings, messages);
            }
        }
        self.scratch.poses = poses;
        self.scratch.consumed = consumed_inputs;
        self.scratch.area_events = area_events;
        #[cfg(feature = "reelback")]
        {
            self.finish_step(backup);
            if self.failure.is_some() {
                return;
            }
        }
        messages
            .areas
            .write_batch(self.scratch.area_events.drain(..));
        for (entity, teleport, consumed) in self.scratch.consumed.drain(..) {
            if teleport {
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
                let park = disabled
                    .get(entity)
                    .is_ok_and(|(policy, kind, shape, compound)| {
                        *policy == PhysicsDisablePolicy2d::Sleep
                            && (!entry.explicit_body || kind)
                            && entry
                                .collider
                                .as_ref()
                                .is_none_or(|collider| match &collider.spec {
                                    ColliderSpec::Primitive(_) => shape,
                                    ColliderSpec::Compound(_) => compound,
                                })
                    });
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
        ordered.extend(self.state.bodies.keys().copied());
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
        // Ensure query BVH is synced before areas & drop-throughs.
        checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));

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
        let area_overrides = self.apply_areas(&active_areas, area_events);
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
    ) {
        let inv_ppm = self.inv_ppm();
        poses.explicit.clear();
        poses.locked.clear();
        poses.kinematics.clear();
        poses.rotated.clear();
        // Both reconciliation passes inherit the same canonical body order.
        for &entity in &self.scratch.ordered {
            let entry = &self.state.bodies[&entity];
            if entry.parked {
                continue;
            }
            let kinematic = entry.motion == RigidBodyMode::KinematicPosition;
            let locked = entry.motion == RigidBodyMode::Dynamic
                && (entry.locked_axes.lock_translation_x || entry.locked_axes.lock_translation_y);
            if (kinematic || locked)
                && let Some(tf) = self.storage.world().body_transform(entry.body_id)
            {
                if kinematic {
                    poses.kinematics.push((entity, entry.body_id, tf));
                } else {
                    poses.locked.push((entry.body_id, entry.locked_axes, tf.p));
                }
            }
        }
        let mut hooks = std::mem::take(&mut self.scratch.hooks);
        hooks.shapes.clear();
        hooks.body_vels.clear();
        hooks.inv_ppm = inv_ppm;
        hooks
            .explicit_ignored
            .clone_from(&self.state.solver_passages);
        for (entity, pass) in drop_throughs.iter() {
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
            for &plat_entity in &self.scratch.ordered {
                let plat_entry = &self.state.bodies[&plat_entity];
                if !plat_entry.parked
                    && plat_entry
                        .collider
                        .as_ref()
                        .is_some_and(|c| c.one_way.is_some())
                    && pass.ignores(plat_entity)
                {
                    hooks.explicit_ignored.insert((entity, plat_entity));
                }
            }
            for &platform in &pass.ignored_platforms {
                if self.state.bodies.contains_key(&platform) {
                    poses.explicit.push((entity, platform, pre_tf));
                    if self.entities_overlap_2d(entity, platform) {
                        self.state.solver_passages.insert((entity, platform));
                    }
                }
            }
        }

        if dt > 0.0 && dt.is_finite() {
            let use_hooks = self.has_one_way_surfaces();
            if use_hooks {
                for &ent in &self.scratch.ordered {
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
                            from_bx_vec2(
                                tf.p + tf.q.rotate(to_bx_vec2(entry.cached_local_com * inv_ppm)),
                            )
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
            match &mut self.storage {
                BaryxStorage::Standalone(w) => {
                    let _ = if use_hooks {
                        w.step_with_hooks(dt, &InlineScheduler, &hooks)
                    } else {
                        w.step(dt)
                    };
                }
                #[cfg(feature = "reelback")]
                BaryxStorage::Networked(h) => {
                    h.driver_mut().hooks = use_hooks.then(|| std::mem::take(&mut hooks));
                    let result = network::step_host(h);
                    if let Some(used) = h.driver_mut().hooks.take() {
                        hooks = used;
                    }
                    if let Err(e) = result {
                        self.failure.get_or_insert(network::network_error(e));
                    }
                }
            }
        }
        self.scratch.hooks = hooks;
        checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));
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
        let explicit_ignored = &self.scratch.hooks.explicit_ignored;
        // Compute post-step KinematicPosition finite-difference velocity for character platform carry,
        // and project closing normal velocity for dynamic riders carried by rotating kinematic supports
        // (baryx-2d's post-substep `limit_carried_pairs` corrects position without updating velocity).

        if dt > 0.0 && dt.is_finite() {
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
                let mut contacts = Vec::new();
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
                        &mut contacts,
                    );
                    checked_native!(self, query);
                    if query.is_err() {
                        continue;
                    }
                    for hit in &contacts {
                        if hit.separation > slop {
                            continue;
                        }
                        let Some(&dyn_ent) = self.state.body_entities.get(&hit.body) else {
                            continue;
                        };
                        if explicit_ignored.contains(&(dyn_ent, plat_ent)) {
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

        // Enforce locked translation axes post-step without waking sleeping bodies unnecessarily.
        for (body_id, locks, prev_p) in poses.locked.drain(..) {
            if let (Some(mut tf), Some((mut lin, ang))) = (
                self.storage.world().body_transform(body_id),
                self.storage.world().body_velocity(body_id),
            ) {
                let orig_p = tf.p;
                let orig_lin = lin;
                if locks.lock_translation_x {
                    tf.p.x = prev_p.x;
                    lin.x = 0.0;
                }
                if locks.lock_translation_y {
                    tf.p.y = prev_p.y;
                    lin.y = 0.0;
                }
                if tf.p != orig_p {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_body_transform(body_id, tf)
                    );
                }
                if lin != orig_lin {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_velocity(body_id, lin, ang)
                    );
                }
            }
        }
        if !self.state.bodies.is_empty() {
            checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));
        }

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
        let ignored = std::mem::take(&mut self.scratch.hooks.explicit_ignored);
        self.refresh_contacts(None, &ignored);
        self.scratch.hooks.explicit_ignored = ignored;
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
        for (entity, mut pass) in drop_throughs.iter_mut() {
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
        for (&entity, &error) in &self.state.errors {
            warnings.report(entity, "body input", error);
        }
        for (&entity, &error) in &self.state.areas.errors {
            if !self.state.errors.contains_key(&entity) {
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
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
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

        let mut candidates: Vec<Entity> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                (!entry.parked && !entry.sync_rolled_back && entry.motion != RigidBodyMode::Static)
                    .then_some(entity)
            })
            .collect();
        candidates.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));

        let ppm = self.state.pixels_per_meter;
        for entity in candidates {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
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
            if entry.pose.commit(pose, time.tick()) {
                self.state.moving_bodies.push(entity);
            }
        }
    }

    pub(crate) fn restore_physics_transforms(&mut self, world: &mut World) {
        if self.state.visual_bodies.is_empty() {
            return;
        }
        for entity in self.state.visual_bodies.drain(..) {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            let (Some(visual), Ok(mut actor)) =
                (entry.pose.visual.take(), world.get_entity_mut(entity))
            else {
                continue;
            };
            if actor.contains::<Teleport2d>() {
                continue;
            }
            let Some(mut transform) = actor.get_mut::<Transform>() else {
                continue;
            };
            let mut restored = *transform;
            if restored.translation.x == visual.translation.x {
                restored.translation.x = entry.accepted.translation.x;
            }
            if restored.translation.y == visual.translation.y {
                restored.translation.y = entry.accepted.translation.y;
            }
            if same_rotation(restored.rotation, visual.rotation) {
                restored.rotation = entry.accepted.rotation;
            }
            let wrote = transform.set_if_neq(restored);
            if same_planar_pose(&restored, &entry.accepted) {
                entry.accepted = restored;
                if wrote {
                    entry.written = Some(TransformWrite {
                        snapshot: restored,
                        tick: transform.last_changed(),
                    });
                }
            }
        }
    }

    pub(crate) fn interpolate_physics_transforms(
        &mut self,
        time: &RenderTime,
        fixed: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        transforms: &mut Query<(
            &mut Transform,
            Option<&PhysicsInterpolation>,
            nara_ecs::Has<Teleport2d>,
        )>,
    ) {
        self.state.visual_bodies.clear();
        for &entity in &self.state.moving_bodies {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
                let last = entry.pose.visual.unwrap_or(entry.accepted);
                if teleported {
                    entry.pose.visual = None;
                } else if same_planar_pose(&transform, &last) {
                    let mode = mode.copied().unwrap_or(settings.default_mode);
                    let visual = entry
                        .pose
                        .sample(mode, time.interpolation_alpha(), fixed.tick());
                    let mut snapshot = *transform;
                    visual.write_transform(&mut snapshot);
                    if visual.rotation == entry.pose.current.rotation {
                        snapshot.rotation = entry.accepted.rotation;
                    }
                    if visual.translation == entry.pose.current.translation {
                        snapshot.set_xy(entry.accepted.xy());
                    }
                    transform.set_if_neq(snapshot);
                    entry.pose.visual =
                        (!same_planar_pose(&snapshot, &entry.accepted)).then_some(snapshot);
                }
            }
            if entry.pose.visual.is_some() {
                self.state.visual_bodies.push(entity);
            }
        }
    }
}
