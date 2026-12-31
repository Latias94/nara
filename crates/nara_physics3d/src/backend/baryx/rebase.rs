use super::*;

impl BaryxWorld3d {
    pub(super) fn sort_pending_rebase_contacts(&mut self) {
        let bodies = &self.state.bodies;
        let retired = &self.state.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or(EntityOrderKey::Runtime(e))
        };
        // Stable sort preserves per-(a, b, is_sensor) chronological enter/exit sequence.
        self.state.pending_rebase_contacts.sort_by_key(|(pair, _)| {
            let (a, b) = (order(pair.a), order(pair.b));
            (a.min(b), a.max(b), pair.is_sensor)
        });
    }

    fn refresh_rebase_contacts(&mut self, rebased: &WorldOriginRebasePoses3d, delta: Vec3) {
        let mut current_kinematic = std::mem::take(&mut self.scratch.kin_contacts);
        let exempt: EntityHashSet = self
            .state
            .bodies
            .keys()
            .copied()
            .filter(|&e| rebased.translate_position(e, Vec3::ZERO, delta) == Vec3::ZERO)
            .collect();
        self.collect_solid_contacts(&mut current_kinematic, Some(&exempt));
        let current_sensors = self.collect_sensor_overlaps();
        let mut ordered_kin: Vec<_> = current_kinematic.values().cloned().collect();
        ordered_kin.sort_unstable_by_key(|(pair, _)| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_kin {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.state.active_shape_pairs.replace_pairs(
                ca,
                cb,
                false,
                shape_pairs.into_iter().collect(),
            );
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, true));
        }
        let mut ordered_sensors: Vec<_> = current_sensors.values().cloned().collect();
        ordered_sensors.sort_unstable_by_key(|(pair, _)| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_sensors {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.state.active_shape_pairs.replace_pairs(
                ca,
                cb,
                true,
                shape_pairs.into_iter().collect(),
            );
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, true));
        }
        let mut stale: Vec<ContactPair<Vec3>> = self
            .state
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                if pair.is_sensor {
                    !current_sensors.contains_key(&canonical_entity_pair(pair.a, pair.b))
                } else {
                    let a_dyn = self
                        .state
                        .bodies
                        .get(&pair.a)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                    let b_dyn = self
                        .state
                        .bodies
                        .get(&pair.b)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                    ((!a_dyn && !b_dyn) || exempt.contains(&pair.a) != exempt.contains(&pair.b))
                        && !current_kinematic.contains_key(&canonical_entity_pair(pair.a, pair.b))
                }
            })
            .collect();
        stale.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for pair in stale {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.state
                .active_shape_pairs
                .replace_pairs(ca, cb, pair.is_sensor, BTreeSet::new());
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, false));
        }
        self.scratch.kin_contacts = current_kinematic;
        self.sort_pending_rebase_contacts();
        #[cfg(all(test, feature = "reelback"))]
        if self.fail_refresh {
            self.failure.get_or_insert(PhysicsError3d::CheckpointFailed);
        }
    }

    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.state.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
        entities
    }

    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
    ) -> Result<(), PhysicsError3d> {
        #[cfg(feature = "reelback")]
        let backup = self.begin_rebase().inspect_err(|&err| {
            self.failure.get_or_insert(err);
        })?;
        let pre_poses = self.snapshot_rebase_poses();
        let result = self.shift_native_origin(event);
        if result.is_ok() {
            self.reconcile_rebased_bodies(event, rebased, roots, inputs, &pre_poses);
            crate::simulation::OriginShift { event, rebased }.contacts(
                &mut self.state.active_contacts,
                &mut self.state.pending_rebase_contacts,
            );
            self.refresh_rebase_contacts(rebased, -event.delta);
        }
        #[cfg(feature = "reelback")]
        if backup.is_some() {
            if let Err(err) = result {
                self.failure.get_or_insert(err);
            }
            self.finish_step(backup);
            if let Some(err) = self.failure {
                return Err(err);
            }
        }
        result
    }

    fn snapshot_rebase_poses(&self) -> EntityHashMap<(BodyPose3d, bool)> {
        // Snapshot pre-shift poses for exact authored parented recomposition and exempt checks.
        let pre_poses: EntityHashMap<(BodyPose3d, bool)> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = self.storage.world().body_transform(entry.body_id)?;
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some((entity, (pose, awake)))
            })
            .collect();
        pre_poses
    }

    fn shift_native_origin(
        &mut self,
        event: &WorldOriginRebaseEvent,
    ) -> Result<(), PhysicsError3d> {
        let delta = to_bx_vec3(event.delta);
        match &mut self.storage {
            BaryxStorage::Standalone(w) => w
                .shift_origin(delta)
                .map_err(PhysicsError3d::SimulationFailed),
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => h
                .shift_origin(delta)
                .map(|_| ())
                .map_err(network::network_error),
        }
    }

    fn reconcile_rebased_bodies(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        pre_poses: &EntityHashMap<(BodyPose3d, bool)>,
    ) {
        let order = self.rebase_order();
        let shift = crate::simulation::OriginShift { event, rebased };
        let residuals = &mut self.state.posture_residuals;
        let mut translate_entry = |entity, entry: &mut BaryxBodyEntry| {
            let translate = shift.body(
                entity,
                roots,
                inputs,
                &mut entry.pose,
                residuals.get_mut(&entity),
                entry.parented_position.as_mut(),
            );
            if let Some(target) = entry.pending_kinematic_target.as_mut() {
                target.translation = translate(target.translation);
            }
            translate
        };
        #[cfg(feature = "reelback")]
        for (&entity, entry) in &mut self.network.parked {
            let previous = entry.pose.current.translation;
            let translate = translate_entry(entity, entry);
            if entry.parented_position.is_none() {
                entry.pose.current.translation = translate(previous);
            }
        }
        for &entity in &order {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            let translate = translate_entry(entity, entry);
            if let Some(&(old_pose, _)) = pre_poses.get(&entity) {
                let desired_p = to_bx_vec3(translate(from_bx_vec3(old_pose.p)));
                let current_pose = self.storage.world().body_transform(entry.body_id);
                if current_pose.is_none_or(|p| p.p != desired_p || p.q != old_pose.q) {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_body_transform(
                            entry.body_id,
                            desired_p,
                            old_pose.q
                        )
                    );
                    if entry.motion == RigidBodyMode::KinematicPosition
                        && let Some(target) = entry.pending_kinematic_target
                    {
                        let target_p = to_bx_vec3(target.translation);
                        let target_q = to_bx_quat(target.rotation);
                        if target_p != desired_p || target_q != old_pose.q {
                            checked_native!(
                                self,
                                self.storage.world_mut().set_kinematic_target(
                                    entry.body_id,
                                    target_p,
                                    target_q
                                )
                            );
                        }
                    }
                }
            }
        }
        // A later pose adjustment can wake an earlier neighbour.
        for entity in order {
            let entry = &self.state.bodies[&entity];
            if entry.motion == RigidBodyMode::Dynamic
                && pre_poses.get(&entity).is_some_and(|&(_, awake)| !awake)
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
                && self.storage.world().is_body_awake(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_sleeping(entry.body_id, true)
                );
            }
        }
        checked_native!(self, self.storage.world_mut().sync_queries());
    }
}
