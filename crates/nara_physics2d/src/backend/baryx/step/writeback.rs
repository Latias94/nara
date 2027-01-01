use super::*;

impl BaryxWorld2d {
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
