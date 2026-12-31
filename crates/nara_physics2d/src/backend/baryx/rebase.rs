use super::*;

impl BaryxWorld2d {
    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        poses: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_rebase() {
            Ok(slot) => slot,
            Err(e) => {
                self.failure = Some(e);
                return;
            }
        };
        let pre_poses = self.capture_rebase_poses();
        let native_delta = self.to_world_vec(event.delta.truncate());
        match &mut self.storage {
            BaryxStorage::Standalone(w) => {
                let _ = w.shift_origin(native_delta);
            }
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => {
                if let Err(e) = h.shift_origin(native_delta) {
                    self.failure = Some(network::network_error(e));
                    self.finish_rebase(backup);
                    return;
                }
            }
        }

        let entities = self.body_entities();
        let adjusted =
            self.translate_rebased_bodies(event, poses, roots, inputs, &entities, &pre_poses);
        self.restore_rebase_sleep(&entities, &pre_poses);
        #[cfg(feature = "reelback")]
        {
            self.finish_rebase(backup);
            if self.failure.is_some() {
                return;
            }
        }
        self.translate_rebase_outputs(event, poses, inputs, contacts, impacts);
        self.refresh_rebase_contacts(&adjusted);
    }

    fn capture_rebase_poses(&self) -> EntityHashMap<(Transform2, bool)> {
        // Save exact pre-rebase poses and sleep state BEFORE `shift_origin` so origin-exempt
        // entities keep bit-exact positions and sleeping bodies stay asleep across rounding.
        self.state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let tf = self.storage.world().body_transform(entry.body_id)?;
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some((entity, (tf, awake)))
            })
            .collect()
    }

    fn translate_rebased_bodies(
        &mut self,
        event: &WorldOriginRebaseEvent,
        poses: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &RebaseInputs,
        entities: &[Entity],
        pre_poses: &EntityHashMap<(Transform2, bool)>,
    ) -> Vec<Entity> {
        let delta = -event.delta;
        let translate = |entity, point: Vec2| {
            poses
                .translate_position(entity, point.extend(0.0), delta)
                .truncate()
        };
        let translate_snapshot = |entity, snapshot: &mut Transform| {
            snapshot.set_xy(translate(entity, snapshot.xy()));
            snapshot.translation.z += delta.z;
        };
        let ppm = self.state.pixels_per_meter;
        let inv_ppm = self.inv_ppm();
        let mut adjusted = Vec::new();
        for &entity in entities {
            let Some(entry) = self.state.bodies.get_mut(&entity) else {
                continue;
            };
            if roots.contains(entity) {
                translate_snapshot(entity, &mut entry.accepted);
                if let Some(write) = &mut entry.written {
                    translate_snapshot(entity, &mut write.snapshot);
                    if let Ok(local) = inputs.transforms.get(entity)
                        && *local == write.snapshot
                    {
                        write.tick = local.last_changed();
                    }
                }
                entry.pose.previous.translation =
                    translate(entity, entry.pose.previous.translation);
                entry.pose.current.translation = translate(entity, entry.pose.current.translation);
                entry.local_target.translation = translate(entity, entry.local_target.translation);
                if let Some(visual) = &mut entry.pose.visual {
                    translate_snapshot(entity, visual);
                }
                if let Some(motor) = &mut entry.pose.character_target {
                    translate_snapshot(entity, &mut motor.before);
                    translate_snapshot(entity, &mut motor.written);
                    motor.target.translation = translate(entity, motor.target.translation);
                }
                if let Some(residual) = self.state.posture_residuals.get_mut(&entity) {
                    let rounding = poses.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().enumerate() {
                        *error -= f64::from(rounding[axis]);
                    }
                }
            }
            entry.world_target.translation = translate(entity, entry.world_target.translation);
            if let Some(axes) = &mut entry.parent_axes {
                axes.translation = translate(entity, axes.translation);
            }
            // Restore exact pre-rebase pose ONLY for bodies whose rebase differs from uniform
            // `shift_origin` (origin-exempt or custom-translated bodies), avoiding 1-ULP `ppm`
            // round-trip teleports on shifted bodies that would drop warm-starts and wake sleepers.
            if let Some(&(old_tf, _was_awake)) = pre_poses.get(&entity) {
                let old_scene = from_bx_vec2(old_tf.p) * ppm;
                let desired_scene = translate(entity, old_scene);
                let expected_shifted = old_scene - event.delta.truncate();
                if desired_scene != expected_shifted {
                    let target_p = if desired_scene == old_scene {
                        old_tf.p
                    } else {
                        to_bx_vec2(desired_scene * inv_ppm)
                    };
                    if self
                        .storage
                        .world()
                        .body_transform(entry.body_id)
                        .is_some_and(|cur_tf| target_p != cur_tf.p)
                    {
                        adjusted.push(entity);
                        checked_native!(
                            self,
                            self.storage.world_mut().set_body_transform(
                                entry.body_id,
                                Transform2 {
                                    p: target_p,
                                    q: old_tf.q,
                                },
                            )
                        );
                        if entry.motion == RigidBodyMode::KinematicPosition {
                            let target_p_kin = to_bx_vec2(entry.world_target.translation * inv_ppm);
                            let target_q_kin = to_bx_rot2(entry.world_target.rotation);
                            if target_p_kin != target_p || target_q_kin != old_tf.q {
                                checked_native!(
                                    self,
                                    self.storage.world_mut().set_kinematic_target(
                                        entry.body_id,
                                        target_p_kin,
                                        target_q_kin,
                                    )
                                );
                            }
                        }
                    }
                }
            }
        }
        adjusted
    }

    fn restore_rebase_sleep(
        &mut self,
        entities: &[Entity],
        pre_poses: &EntityHashMap<(Transform2, bool)>,
    ) {
        // Restore pre-rebase sleep state AFTER all `set_body_transform` calls finish so later
        // adjustments cannot re-wake earlier sleeping neighbors.
        for &entity in entities {
            let Some(&(_, was_awake)) = pre_poses.get(&entity) else {
                continue;
            };
            if !was_awake
                && let Some(entry) = self.state.bodies.get(&entity)
                && entry.motion == RigidBodyMode::Dynamic
                // Disabled bodies are already asleep and reject sleep edits.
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
        self.storage.world_mut().sync_queries();
    }

    fn translate_rebase_outputs(
        &mut self,
        event: &WorldOriginRebaseEvent,
        poses: &WorldOriginRebasePoses3d,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) {
        let delta = -event.delta;
        let translate = |entity, point: Vec2| {
            poses
                .translate_position(entity, point.extend(0.0), delta)
                .truncate()
        };
        let translate_contact = |first_entity, second_entity, point: Vec2| {
            let first = translate(first_entity, point);
            let second = translate(second_entity, point);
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
        for (entity, mut force) in &mut inputs.forces {
            let point = translate(entity, force.point);
            if force.point != point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate(entity, impulse.point);
            if impulse.point != point {
                impulse.point = point;
            }
        }
    }

    pub(super) fn body_native_aabb(&self, entry: &BaryxBodyEntry) -> Option<Aabb2> {
        let tf = self.storage.world().body_transform(entry.body_id)?;
        let col = entry.collider.as_ref()?;
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for mounted in &col.shapes {
            if let Some(desc) = self.storage.world().shape(mounted.id) {
                let b = desc
                    .shape
                    .compute_aabb(compose_tf2(tf, desc.local_transform));
                min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
                max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
            }
        }
        min.is_finite().then_some(Aabb2 { min, max })
    }

    pub(super) fn sort_pending_rebase_contacts(&mut self) {
        let bodies = &self.state.bodies;
        let retired = &self.state.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or((EntityOrderKey::Runtime(e), None))
        };
        // Stable sort preserves per-(a, b, is_sensor) chronological enter/exit sequence.
        self.state
            .pending_rebase_contacts
            .sort_by_key(|(pair, _)| (order(pair.a), order(pair.b), pair.is_sensor));
    }

    pub(super) fn refresh_rebase_contacts(&mut self, adjusted: &[Entity]) {
        let adjusted_set: EntityHashSet = adjusted.iter().copied().collect();
        let solid_slop = self.storage.world().config().linear_slop;

        // 1. Re-validate active contacts that changed relative domain (adjusted/exempt <-> shifted)
        // or involve sensors. Uniformly shifted solid pairs keep their solver-managed resting state.
        let active_snapshot: Vec<ContactPair<Vec2>> =
            self.state.active_contacts.values().copied().collect();
        let mut stale = Vec::new();
        for pair in active_snapshot {
            if !pair.is_sensor && !adjusted_set.contains(&pair.a) && !adjusted_set.contains(&pair.b)
            {
                continue;
            }
            let still_allowed = self.pair_groups_and_joints_allow(pair.a, pair.b);
            let slop = if pair.is_sensor { 0.0 } else { solid_slop };
            let still_overlapping = still_allowed
                .then(|| self.collide_entity_pair(pair.a, pair.b, slop))
                .flatten();
            if let Some((_, _, _, shape_pairs)) = still_overlapping {
                self.state.active_shape_pairs.replace_pairs(
                    pair.a,
                    pair.b,
                    pair.is_sensor,
                    shape_pairs.into_iter().collect(),
                );
            } else {
                stale.push(pair);
            }
        }
        stale.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for pair in stale {
            self.state.active_shape_pairs.replace_pairs(
                pair.a,
                pair.b,
                pair.is_sensor,
                BTreeSet::new(),
            );
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, false));
        }

        // 2. Discover newly formed overlaps involving adjusted/exempt bodies, sensors, or kinematics.
        let mut probe_entities: EntityHashSet = adjusted.iter().copied().collect();
        for (&entity, entry) in &self.state.bodies {
            if entry.parked {
                continue;
            }
            if entry.collider.as_ref().is_some_and(|c| c.sensor)
                || matches!(
                    entry.motion,
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity
                )
            {
                probe_entities.insert(entity);
            }
        }
        type RebaseOverlapMap =
            HashMap<(Entity, Entity, bool), (ContactPair<Vec2>, Vec<ShapePairKey2d>)>;
        let mut discovered: RebaseOverlapMap = HashMap::new();
        for entity in probe_entities {
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            if entry.parked {
                continue;
            }
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(bounds) = self.body_native_aabb(entry) else {
                continue;
            };
            let qf = QueryFilter2d {
                collision: to_bx_filter(col.groups),
                exclude_body: Some(entry.body_id),
                sensor_mode: SensorMode::Include,
                ..QueryFilter2d::ALL
            };
            let mut candidates = Vec::new();
            self.storage.world().query_aabb(bounds, qf, &mut candidates);
            let mut visited = EntityHashSet::default();
            for sid in candidates {
                let Some(&other) = self.state.shape_entities.get(&sid) else {
                    continue;
                };
                if other == entity || !visited.insert(other) {
                    continue;
                }
                let Some(other_entry) = self.state.bodies.get(&other) else {
                    continue;
                };
                if other_entry.parked {
                    continue;
                }
                // Static-static pairs do not emit contact or sensor events.
                if entry.motion == RigidBodyMode::Static
                    && other_entry.motion == RigidBodyMode::Static
                {
                    continue;
                }
                let (a, b) = if self.body_order_key(entity) <= self.body_order_key(other) {
                    (entity, other)
                } else {
                    (other, entity)
                };
                let is_sensor = self.is_sensor_entity(a) || self.is_sensor_entity(b);
                if discovered.contains_key(&(a, b, is_sensor))
                    || !self.pair_groups_and_joints_allow(a, b)
                {
                    continue;
                }
                // Do not fabricate solid contacts against one-way platforms (their pass-through
                // side depends on motion/approach direction tracked during stepping).
                if !is_sensor
                    && (self
                        .state
                        .bodies
                        .get(&a)
                        .and_then(|e| e.collider.as_ref())
                        .is_some_and(|c| c.one_way.is_some())
                        || self
                            .state
                            .bodies
                            .get(&b)
                            .and_then(|e| e.collider.as_ref())
                            .is_some_and(|c| c.one_way.is_some()))
                {
                    continue;
                }
                let slop = if is_sensor { 0.0 } else { solid_slop };
                if let Some((point, normal, penetration, shape_pairs)) =
                    self.collide_entity_pair(a, b, slop)
                {
                    discovered.insert(
                        (a, b, is_sensor),
                        (
                            ContactPair {
                                a,
                                b,
                                point,
                                normal,
                                penetration,
                                is_sensor,
                            },
                            shape_pairs,
                        ),
                    );
                }
            }
        }
        let mut ordered_new: Vec<_> = discovered.into_values().collect();
        ordered_new.sort_unstable_by_key(|(pair, _)| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_new {
            self.state.active_shape_pairs.replace_pairs(
                pair.a,
                pair.b,
                pair.is_sensor,
                shape_pairs.into_iter().collect(),
            );
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, true));
        }
        self.sort_pending_rebase_contacts();
    }
}
