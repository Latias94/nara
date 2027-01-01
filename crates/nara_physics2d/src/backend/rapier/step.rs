use super::*;

impl RapierWorld2d {
    fn withdraw_body(
        &mut self,
        entity: Entity,
        disabled: &crate::simulation::DisabledBodies,
    ) -> Option<RigidBodyHandle> {
        let entry = &self.bodies[&entity];
        let park = crate::simulation::should_park(
            disabled,
            entity,
            entry.explicit_body,
            entry.collider.as_ref().map(|c| &c.spec),
        );
        if !park {
            self.retire_body(entity);
        } else if !entry.parked {
            let handle = entry.handle;
            self.park_body(entity);
            return Some(handle);
        }
        None
    }

    pub(crate) fn sync_static_queries(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        bodies: &Query<crate::simulation::BodyInput, crate::simulation::BodyFilter>,
        disabled: &crate::simulation::DisabledBodies,
    ) {
        for (present, entity) in changes {
            if self
                .body_handle(entity)
                .is_some_and(|h| !self.native.bodies[h].is_fixed())
            {
                continue;
            }
            self.errors.remove(&entity);
            if !present {
                self.withdraw_body(entity, disabled);
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            if let Err(error) = self.synchronize(input, PhysicsInterpolation::None) {
                self.retire_body(entity);
                self.errors.insert(entity, error);
                continue;
            }
            let entry = &self.bodies[&entity];
            let Some(handle) = entry.collider.as_ref().map(|c| c.handle) else {
                continue;
            };
            let collider = &mut self.native.colliders[handle];
            let pose = collider
                .position_wrt_parent()
                .map_or(*collider.position(), |local| {
                    *self.native.bodies[entry.handle].position() * *local
                });
            let bounds = collider.shape().compute_aabb(&pose);
            if bounds.mins.is_finite() && bounds.maxs.is_finite() {
                if pose != *collider.position() {
                    collider.set_position(pose);
                }
                self.native.broad_phase.set_aabb(
                    &self.native.integration_parameters,
                    handle,
                    bounds,
                );
            }
        }
    }

    pub(crate) fn step_physics(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        (bodies, disabled, area_inputs, mut drop_throughs): crate::simulation::StepQueries,
        joints: &JointInputs,
        (messages, commands): (&mut PhysicsMessages2d<'_>, &mut Commands),
        scratch: &mut crate::simulation::BackendStepScratch,
        (default_mode, dt): (PhysicsInterpolation, f32),
    ) {
        let events = &mut *scratch.events;
        let areas = &mut *scratch.areas;
        let ordered = &mut *scratch.ordered;
        let parked = &mut *scratch.parked;
        let warnings = &mut *scratch.warnings;
        let entities = scratch.entities;
        #[cfg(test)]
        {
            self.synced_last_tick = 0;
        }
        self.synchronized = true;
        self.errors.clear();
        for (present, entity) in changes {
            if !present {
                if let Some(handle) = self.withdraw_body(entity, &disabled) {
                    parked.push(handle);
                }
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            #[cfg(test)]
            {
                self.synced_last_tick += 1;
            }
            let teleport = input.teleport;
            match self.synchronize(input, default_mode) {
                Ok(consumed) => {
                    if self
                        .body_handle(entity)
                        .is_some_and(|handle| !self.native.bodies[handle].is_fixed())
                    {
                        self.writeback.push(entity);
                    }
                    if teleport {
                        self.remove_posture_residual(entity);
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
                Err(error) => {
                    self.retire_body(entity);
                    self.errors.insert(entity, error);
                }
            }
        }

        self.apply_character_pushes();
        self.synchronize_joints(joints, ordered);
        ordered.extend(drop_throughs.iter().map(|(entity, _)| entity));
        ordered.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        if self.one_way.has_surfaces() {
            for &entity in ordered.iter() {
                if drop_throughs
                    .get(entity)
                    .is_ok_and(|(_, pass)| pass.requested())
                    && let Some(handle) = self.body_handle(entity)
                {
                    let body = &mut self.native.bodies[handle];
                    if body.is_dynamic() && body.is_sleeping() {
                        body.wake_up(true);
                    }
                }
            }
        }
        self.active_areas(&area_inputs, &mut areas.active);
        self.apply_areas(areas, &mut messages.areas);
        self.step_native(
            dt,
            &|body| drop_throughs.get(body).ok().map(|(_, pass)| pass),
            events.handler(),
        );
        for handle in parked.drain(..) {
            if !self.native.bodies[handle].is_sleeping() {
                self.native.bodies[handle].sleep();
            }
        }
        self.areas.restore_authored(&mut self.native);
        if !areas.active.is_empty() {
            self.finish_areas(&areas.active, &mut messages.areas);
        }
        let passages = self.one_way.finish_step(&self.native, entities);
        for entity in ordered.drain(..) {
            let Ok((_, mut pass)) = drop_throughs.get_mut(entity) else {
                continue;
            };
            if !pass.remaining_seconds.is_finite() {
                self.errors
                    .entry(entity)
                    .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
                pass.remaining_seconds = 0.0;
            }
            let remaining = (pass.remaining_seconds - dt).max(0.0);
            if pass.remaining_seconds != remaining {
                pass.remaining_seconds = remaining;
            }
            if pass
                .ignored_platforms
                .iter()
                .any(|&platform| passages.ended(entity, platform))
            {
                pass.ignored_platforms
                    .retain(|&platform| !passages.ended(entity, platform));
            }
        }
        warnings
            .0
            .retain(|entity| self.body_error(*entity).is_some());
        ordered.extend(self.errors.keys().copied());
        ordered.extend(
            self.areas
                .errors
                .keys()
                .filter(|e| !self.errors.contains_key(*e))
                .copied(),
        );
        ordered.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        for entity in ordered.drain(..) {
            if let Some(&error) = self.errors.get(&entity) {
                warnings.report(entity, "body input", error);
            } else if let Some(&error) = self.areas.errors.get(&entity) {
                warnings.report(entity, "area input", error);
            }
        }
        events.publish(self, messages);
        self.forget_removed_colliders();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        tick: u64,
        state: &mut Query<(&mut Transform, Option<&mut Velocity2d>), nara_ecs::With<RigidBody2d>>,
    ) {
        let Self {
            native,
            bodies,
            awake,
            writeback,
            velocity_kinematics,
            moving_bodies,
            committed_tick,
            ..
        } = self;
        *committed_tick = tick;
        for entity in moving_bodies.drain(..) {
            if let Some(entry) = bodies.get_mut(&entity)
                && !entry.parked
                && !native.bodies[entry.handle].is_fixed()
            {
                entry.pose.previous = entry.pose.current;
            }
        }
        let active = native.islands.active_bodies().filter_map(|handle| {
            let body = native.bodies.get(handle)?;
            (body.is_dynamic() && !body.is_sleeping())
                .then(|| Entity::from_bits(body.user_data as u64))
        });
        nara_physics::collect_writeback_candidates(
            writeback,
            awake,
            active,
            velocity_kinematics,
            |entity| {
                let order = bodies
                    .get(&entity)
                    .map_or((EntityOrderKey::Runtime(entity), None), |entry| entry.order);
                (registration_order(order), entity)
            },
        );
        #[cfg(test)]
        let (mut written, candidates) = (0, writeback.len());
        for entity in writeback.drain(..) {
            let Some(entry) = bodies.get_mut(&entity) else {
                continue;
            };
            let body = &native.bodies[entry.handle];
            if !entry.parked
                && !body.is_fixed()
                && let Ok((mut transform, velocity)) = state.get_mut(entity)
            {
                #[cfg(test)]
                {
                    written += 1;
                }
                let pose = if body.body_type() != RigidBodyType::KinematicPositionBased {
                    let pose = PhysicsPose2d::from_native(body.position());
                    if pose != entry.pose.current || !same_planar_pose(&transform, &entry.accepted)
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
                    if body.is_dynamic()
                        && let Some(mut velocity) = velocity
                    {
                        let result = Velocity2d::from_native(body);
                        if *velocity != result {
                            *velocity = result;
                        }
                    }
                    pose
                } else {
                    entry.local_target
                };
                if entry.pose.commit(pose, tick) {
                    moving_bodies.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.written_back_last_tick = written;
            self.writeback_candidates_last_tick = candidates;
        }
    }

    fn step_native<'a>(
        &'a mut self,
        dt: f32,
        passes: &'a (dyn Fn(Entity) -> Option<&'a OneWayPassThrough2d> + Send + Sync),
        events: &impl rapier2d::pipeline::EventHandler,
    ) {
        let hooks = OneWayPhysicsHooks {
            state: &self.one_way,
            passes,
            dt,
        };
        self.native.integration_parameters.dt = dt;
        self.native.step_with_events(&hooks, events);
    }
}
