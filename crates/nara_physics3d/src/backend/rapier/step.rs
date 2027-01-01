use super::*;

impl RapierWorld3d {
    pub(crate) fn sync_static_queries(
        &mut self,
        entities: &[Entity],
        bodies: &Query<BodyInput, BodyFilter>,
        ancestors: &SpatialAncestors,
    ) {
        let mut visited = EntityHashSet::default();
        let mut changed = Vec::with_capacity(entities.len());
        for &entity in entities {
            if self
                .body_handle(entity)
                .is_some_and(|h| !self.native.bodies[h].is_fixed())
            {
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                self.retire(entity);
                continue;
            };
            match self.synchronize(
                input,
                ancestors,
                &mut visited,
                crate::PhysicsInterpolation::None,
            ) {
                Ok(_) => {
                    self.errors.remove(&entity);
                    if let Some(collider) = self
                        .bodies
                        .get(&entity)
                        .and_then(|entry| entry.collider.as_ref())
                    {
                        changed.push(collider.handle);
                    }
                }
                Err(error) => {
                    self.retire(entity);
                    self.errors.insert(entity, error);
                }
            }
        }
        refresh_vehicle_queries(&mut self.native, changed);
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
        events: &mut RapierEvents,
        visited: &mut EntityHashSet,
        vehicles: &mut VehicleStep,
    ) {
        for entity in self.written.drain(..) {
            if let Some(entry) = self.bodies.get_mut(&entity) {
                entry.transform_written = None;
                entry.velocity_written = None;
                entry.sleeping_written = None;
            }
        }
        self.initialized = true;
        #[cfg(test)]
        {
            self.bodies_synced_last_tick = 0;
            self.body_rows_scanned_last_tick = dirty.scanned_rows;
        }
        for &entity in &dirty.ordered {
            if dirty.disabled.contains(&entity) || !bodies.contains(entity) {
                self.retire(entity);
            }
        }
        for &entity in &dirty.ordered {
            if dirty.disabled.contains(&entity) {
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            let teleport = input.teleport;
            #[cfg(test)]
            {
                self.bodies_synced_last_tick += 1;
            }
            match self.synchronize(input, ancestors, visited, settings.default_mode) {
                Ok(consumed) => {
                    self.errors.remove(&entity);
                    if self
                        .body_handle(entity)
                        .is_some_and(|handle| !self.native.bodies[handle].is_fixed())
                    {
                        self.writeback.push(entity);
                    }
                    outputs.record(entity, teleport, consumed);
                }
                Err(error) => {
                    self.retire(entity);
                    self.errors.insert(entity, error);
                }
            }
        }
        self.apply_character_pushes();
        self.reconcile_ecs = false;
        let entries = &self.bodies;
        self.joints.synchronize(&mut self.native, joints, |entity| {
            entries.get(&entity).map(|entry| entry.handle)
        });

        let areas = self.active_areas(area_inputs);
        let dt = time.delta().as_secs_f32();
        self.native.integration_parameters.dt = dt;
        self.apply_areas(&areas, area_inputs.origin_y(), &mut messages.areas);
        if vehicles.collect(self, vehicle_inputs) {
            let changed = dirty
                .ordered
                .iter()
                .filter_map(|entity| Some(self.bodies.get(entity)?.collider.as_ref()?.handle));
            refresh_vehicle_queries(&mut self.native, changed);
            vehicles.apply(self, vehicle_inputs, dt);
        }
        // The hook cannot borrow the mutable joint sets during the step.
        self.seam_scratch
            .refresh(&self.native, &self.active_contacts);
        self.native.step_with_events(
            &seams::CompoundSeams {
                scratch: &self.seam_scratch,
                bodies: &self.bodies,
            },
            events.handler(),
        );
        vehicles.restore(self);
        vehicles.publish(vehicle_inputs);
        self.areas.restore_authored(&mut self.native);
        if !areas.is_empty() {
            self.finish_areas(&areas, &mut messages.areas);
        }
        events.publish(self, messages);
        self.forget_removed_colliders();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<BodyOutput, With<RigidBody3d>>,
    ) {
        let Self {
            native,
            bodies,
            awake,
            writeback,
            written: pending_stamps,
            velocity_kinematics,
            moving_bodies,
            ..
        } = self;
        for entity in moving_bodies.drain(..) {
            if let Some(entry) = bodies.get_mut(&entity) {
                entry.pose.previous = entry.pose.current;
                entry.pose.tick = 0;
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
                    .map_or(EntityOrderKey::Runtime(entity), |entry| entry.order);
                registration_order(order)
            },
        );
        #[cfg(test)]
        let mut written = 0;
        for entity in writeback.drain(..) {
            let Some(entry) = bodies.get_mut(&entity) else {
                continue;
            };
            let body = &native.bodies[entry.handle];
            let Ok(mut output) = state.get_mut(entity) else {
                continue;
            };
            let local = PhysicsPose3d::from_transform(&output.transform);
            if body.body_type() == RigidBodyType::KinematicPositionBased {
                if entry.pose.commit(local, time.tick()) {
                    moving_bodies.push(entity);
                }
            } else if !body.is_fixed() {
                #[cfg(test)]
                {
                    written += 1;
                }
                let pose = PhysicsPose3d::from_native(body.position());
                if entry.pose.commit(pose, time.tick()) {
                    moving_bodies.push(entity);
                }
                let dynamics = body
                    .is_dynamic()
                    .then(|| (Velocity3d::from_native(body), body.is_sleeping()));
                let mirror = crate::simulation::BodyMirror {
                    transform_written: &mut entry.transform_written,
                    velocity_written: &mut entry.velocity_written,
                    sleeping_written: &mut entry.sleeping_written,
                    last_velocity: &mut entry.last_velocity,
                    sleeping: &mut entry.sleeping,
                };
                if output.publish(mirror, pose, dynamics, None) {
                    pending_stamps.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.bodies_written_back_last_tick = written;
        }
    }
}
