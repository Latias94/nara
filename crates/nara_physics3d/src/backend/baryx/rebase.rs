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
        self.state
            .pending_rebase_contacts
            .sort_by_key(|(pair, _)| (order(pair.a), order(pair.b), pair.is_sensor));
    }

    fn refresh_rebase_contacts(&mut self) {
        let mut current_kinematic = std::mem::take(&mut self.scratch.kin_contacts);
        self.collect_kinematic_solid_contacts(&mut current_kinematic);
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
                    !current_sensors.contains_key(&(pair.a, pair.b))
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
                    !a_dyn && !b_dyn && !current_kinematic.contains_key(&(pair.a, pair.b))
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
    }

    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.state.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
        entities
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent3d>,
        impacts: &mut Messages<ImpactEvent3d>,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_rebase() {
            Ok(slot) => slot,
            Err(e) => {
                self.failure.get_or_insert(e);
                return;
            }
        };
        let pre_poses = self.snapshot_rebase_poses();
        if self.shift_native_origin(event) {
            self.reconcile_rebased_bodies(event, rebased, roots, inputs, &pre_poses);
        }
        #[cfg(feature = "reelback")]
        {
            self.finish_rebase(backup);
            if self.failure.is_some() {
                return;
            }
        }
        self.translate_rebase_outputs(event, rebased, inputs, contacts, impacts);
        self.refresh_rebase_contacts();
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

    fn shift_native_origin(&mut self, event: &WorldOriginRebaseEvent) -> bool {
        // Shift the Baryx world by event.delta (preserves sleeping islands and contact warm starts).
        let native_delta = to_bx_vec3(event.delta);
        match &mut self.storage {
            BaryxStorage::Standalone(w) => {
                let _ = w.shift_origin(native_delta);
            }
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => {
                if let Err(e) = h.shift_origin(native_delta) {
                    self.failure.get_or_insert(network::network_error(e));
                    return false;
                }
            }
        }

        true
    }

    fn reconcile_rebased_bodies(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        pre_poses: &EntityHashMap<(BodyPose3d, bool)>,
    ) {
        let delta = -event.delta;
        let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
        // Restore origin-exempt bodies and exact parented sub-ULP recomposed translations.
        for entity in self.rebase_order() {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            if roots.contains(entity) {
                entry.pose.translate(delta);
                if let Some(residual) = self.state.posture_residuals.get_mut(&entity) {
                    let rounding = rebased.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().zip(rounding.to_array()) {
                        *axis -= f64::from(error);
                    }
                }
            }
            let authored = entry.parented_position.as_mut().map(|position| {
                let previous = position.rounded();
                let recomposed =
                    inputs
                        .ancestors
                        .get(entity)
                        .ok()
                        .and_then(|(local, parent, _)| {
                            composed_pose(
                                entity,
                                local?,
                                Some(parent?),
                                &inputs.ancestors,
                                &mut inputs.visited,
                            )
                            .ok()
                            .map(|(_, committed)| committed)
                        });
                let shift = if let Some(root) = position.translation_root
                    && let Some(committed) = recomposed
                    && committed.translation_root == Some(root)
                {
                    if !roots.contains(root) {
                        Vec3::ZERO.as_dvec3()
                    } else if committed.root_has_exact_override {
                        delta.as_dvec3()
                    } else {
                        delta.as_dvec3()
                            + rebased
                                .root_translation_rounding(root, event.delta)
                                .as_dvec3()
                    }
                } else {
                    let global_shift =
                        translate_point(entity, previous).as_dvec3() - previous.as_dvec3();
                    if global_shift == Vec3::ZERO.as_dvec3() {
                        global_shift
                    } else if let Some(committed) = recomposed {
                        let exact_shift = [
                            committed.translation[0] - position.translation[0],
                            committed.translation[1] - position.translation[1],
                            committed.translation[2] - position.translation[2],
                        ];
                        let margin = f64::from(previous.abs().max_element().max(1.0)) * 1.0e-5;
                        if (exact_shift[0] - global_shift.x).abs() <= margin
                            && (exact_shift[1] - global_shift.y).abs() <= margin
                            && (exact_shift[2] - global_shift.z).abs() <= margin
                        {
                            Vec3::ZERO.as_dvec3()
                                + nara_core::Vec3::X.as_dvec3() * exact_shift[0]
                                + nara_core::Vec3::Y.as_dvec3() * exact_shift[1]
                                + nara_core::Vec3::Z.as_dvec3() * exact_shift[2]
                        } else {
                            global_shift
                        }
                    } else {
                        global_shift
                    }
                };
                for (axis, d) in position.translation.iter_mut().zip(shift.to_array()) {
                    *axis += d;
                }
                (previous.as_dvec3(), position.rounded().as_dvec3())
            });
            let translate = |position: Vec3| {
                authored.map_or_else(
                    || translate_point(entity, position),
                    |(previous, current)| (position.as_dvec3() - previous + current).as_vec3(),
                )
            };
            if let Some(target) = entry.pending_kinematic_target.as_mut() {
                target.translation = translate(target.translation);
            }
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
        for entity in self.rebase_order() {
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

    fn translate_rebase_outputs(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent3d>,
        impacts: &mut Messages<ImpactEvent3d>,
    ) {
        let delta = -event.delta;
        let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
        let translate_contact = |first, second, point| {
            let first = translate_point(first, point);
            let second = translate_point(second, point);
            if first == second {
                first
            } else {
                first * 0.5 + second * 0.5
            }
        };

        for pair in self.state.active_contacts.values_mut() {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in &mut self.state.pending_rebase_contacts {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for contact in MessageCursor::default().read_mut(contacts) {
            contact.point = translate_contact(contact.a, contact.b, contact.point);
        }
        for impact in MessageCursor::default().read_mut(impacts) {
            impact.point = translate_contact(impact.a, impact.b, impact.point);
        }
        for (entity, mut wheel) in &mut inputs.wheels {
            if let Some(mut contact) = wheel.contact {
                let point = translate_point(contact.entity, contact.point);
                if point != translate_point(entity, contact.point)
                    || translate_point(contact.entity, Vec3::ZERO)
                        != translate_point(entity, Vec3::ZERO)
                {
                    wheel.contact = None;
                    wheel.normal_load = 0.0;
                } else if point != contact.point {
                    contact.point = point;
                    wheel.contact = Some(contact);
                }
            }
        }
        for (entity, mut force) in &mut inputs.forces {
            let point = translate_point(entity, force.point);
            if point != force.point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate_point(entity, impulse.point);
            if point != impulse.point {
                impulse.point = point;
            }
        }
    }
}
