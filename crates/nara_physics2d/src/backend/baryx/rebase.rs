use super::*;

type Overlap = (ContactPair<Vec2>, Vec<ShapePairKey2d>);
#[derive(Default)]
pub(super) struct RefreshScratch {
    adjusted: EntityHashSet,
    probes: EntityHashSet,
    stale: Vec<ContactPair<Vec2>>,
    updated: Vec<Overlap>,
    discovered: HashMap<(Entity, Entity, bool), Overlap>,
    candidates: Vec<ShapeId>,
    visited: EntityHashSet,
}

#[derive(Default)]
pub(super) struct RebaseScratch {
    corrections: Vec<(Entity, Transform2)>,
    adjusted: Vec<Entity>,
    sleepers: Vec<Entity>,
}

impl BaryxWorld2d {
    pub(crate) fn rebase_physics(
        &mut self,
        context: &RebaseContext,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) -> Result<(), PhysicsError2d> {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_rebase() {
            Ok(slot) => slot,
            Err(e) => {
                self.failure = Some(e);
                return Err(e);
            }
        };
        let standalone_backup = self.capture_standalone_backup();
        let result = self.apply_rebase(context, roots, inputs);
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
        context.translate_outputs(inputs, contacts, impacts);
        Ok(())
    }

    fn apply_rebase(
        &mut self,
        context: &RebaseContext,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
    ) -> Result<(), PhysicsError2d> {
        let event = context.event;
        let native_delta = self.to_world_vec(event.delta.truncate());
        if !event.delta.is_finite() || !native_delta.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        let mut scratch = std::mem::take(&mut self.scratch.rebase);
        let result = self.apply_rebase_inner(context, roots, inputs, &mut scratch, native_delta);
        self.scratch.rebase = scratch;
        result
    }

    fn apply_rebase_inner(
        &mut self,
        context: &RebaseContext,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        scratch: &mut RebaseScratch,
        native_delta: BxVec2,
    ) -> Result<(), PhysicsError2d> {
        let event = context.event;
        scratch.corrections.clear();
        scratch.adjusted.clear();
        scratch.sleepers.clear();
        let entries = self.state.bodies.iter();
        #[cfg(feature = "reelback")]
        let entries = entries.chain(&self.network.parked);
        for (&entity, entry) in entries {
            let mut tf = self
                .storage
                .world()
                .body_transform(entry.body_id)
                .ok_or(PhysicsError2d::InvalidPose)?;
            #[cfg(feature = "reelback")]
            if let Some(p) = entry.deferred_position {
                tf.p = to_bx_vec2(p);
            }
            let scene = self.from_world_vec(tf.p);
            let desired = context.translate(entity, scene);
            let target = context.translate(entity, entry.world_target.translation);
            if !scene.is_finite()
                || !desired.is_finite()
                || !tf.q.is_finite()
                || !(tf.p - native_delta).is_finite()
                || !self.to_world_vec(desired).is_finite()
                || !self.to_world_vec(target).is_finite()
                || [
                    entry.pose.previous.translation,
                    entry.pose.current.translation,
                    entry.local_target.translation,
                ]
                .into_iter()
                .any(|p| !context.translate(entity, p).is_finite())
            {
                return Err(PhysicsError2d::InvalidPose);
            }
            if roots.contains(entity) {
                let valid = |snapshot: &Transform| {
                    context
                        .poses
                        .translate_position(entity, snapshot.translation, -event.delta)
                        .is_finite()
                };
                if !valid(&entry.accepted)
                    || entry.written.as_ref().is_some_and(|w| !valid(&w.snapshot))
                    || entry.pose.visual.as_ref().is_some_and(|s| !valid(s))
                    || entry.pose.character_target.as_ref().is_some_and(|m| {
                        !valid(&m.before)
                            || !valid(&m.written)
                            || m.posture.is_some_and(|pose| {
                                !context.translate(entity, pose.translation).is_finite()
                            })
                            || !context.translate(entity, m.target.translation).is_finite()
                    })
                {
                    return Err(PhysicsError2d::InvalidPose);
                }
            }
            if let Some(col) = &entry.collider {
                let pose = Transform2 {
                    p: to_bx_vec2(desired),
                    ..tf
                };
                match &col.spec {
                    ColliderSpec::Primitive(_) => col
                        .primitive
                        .as_ref()
                        .ok_or(PhysicsError2d::InvalidCollider)?
                        .validate_pose(pose)?,
                    ColliderSpec::Compound(spec) => spec
                        .inner
                        .baryx_compound(spec.parts())?
                        .validate_pose(pose)?,
                }
            }
            // Validate the query bounds of corrections as well as the uniform shift
            // checked by the native solver. A finite centre can still collapse a shape.
            if let Some(col) = &entry.collider
                && desired != scene - event.delta.truncate()
            {
                let correction = Transform2 {
                    p: if desired == scene {
                        tf.p
                    } else {
                        self.to_world_vec(desired)
                    },
                    ..tf
                };
                for mounted in &col.shapes {
                    let desc = self
                        .storage
                        .world()
                        .shape(mounted.id)
                        .ok_or(PhysicsError2d::InvalidCollider)?;
                    shapes::checked_bounds(std::iter::once((
                        compose_tf2(correction, desc.local_transform),
                        &desc.shape,
                    )))?;
                }
            }
            // Keep the native uniform shift bit-exact, including its warm starts.
            if desired != scene - event.delta.truncate() {
                if desired != scene {
                    tf.p = self.to_world_vec(desired);
                }
                scratch.corrections.push((entity, tf));
            }
            #[cfg(feature = "reelback")]
            if entry.deferred_position.is_some() && desired == scene - event.delta.truncate() {
                // A later uniform shift must also move an earlier deferred correction.
                tf.p -= native_delta;
                scratch.corrections.push((entity, tf));
            }
            if self.state.dynamic_bodies.contains(&entity)
                && self.storage.world().is_body_awake(entry.body_id) == Some(false)
            {
                scratch.sleepers.push(entity);
            }
        }
        match &mut self.storage {
            BaryxStorage::Standalone(w) => w
                .shift_origin(native_delta)
                .map_err(PhysicsError2d::SimulationFailed)?,
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => {
                h.shift_origin(native_delta)
                    .map_err(network::network_error)?;
            }
        }
        self.state
            .one_way_passages
            .retain(|&e, _| inputs.entities.contains_spawned(e));

        // Quarantined bodies share the native origin, never the active query index.
        let bodies = self.state.bodies.iter_mut();
        #[cfg(feature = "reelback")]
        let bodies = bodies.chain(&mut self.network.parked);
        for (&entity, entry) in bodies {
            context.translate_body_entry(
                entity,
                entry,
                roots,
                inputs,
                self.state.posture_residuals.get_mut(&entity),
            );
            entry.world_target.translation =
                context.translate(entity, entry.world_target.translation);
        }
        scratch
            .corrections
            .sort_unstable_by_key(|&(e, _)| (self.body_order_key(e), e));
        self.adjust_native_poses(scratch);
        scratch
            .sleepers
            .sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        self.restore_rebase_sleep(&scratch.sleepers);
        self.sync_native_queries()?;
        for pair in self.state.active_contacts.values_mut() {
            pair.point = context.translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in &mut self.state.pending_rebase_contacts {
            pair.point = context.translate_contact(pair.a, pair.b, pair.point);
        }
        // Refresh can fail on a stale query epoch. Keep it inside the rollback boundary.
        self.refresh_contacts(Some(&scratch.adjusted), |mover, platform| {
            inputs
                .passes
                .get(mover)
                .is_ok_and(|pass| pass.ignores(platform))
        });
        Ok(())
    }

    fn adjust_native_poses(&mut self, scratch: &mut RebaseScratch) {
        for &(entity, target) in &scratch.corrections {
            #[cfg(feature = "reelback")]
            if let Some(entry) = self.network.parked.get_mut(&entity) {
                entry.deferred_position = Some(from_bx_vec2(target.p));
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            if !entry.parked {
                scratch.adjusted.push(entity);
            }
            if self
                .storage
                .world()
                .body_transform(entry.body_id)
                .is_some_and(|tf| tf.p != target.p)
            {
                let inv_ppm = self.inv_ppm();
                checked_native!(
                    self,
                    Self::correct_rebase_pose(self.storage.world_mut(), entry, target, inv_ppm)
                );
            }
        }
    }

    pub(super) fn correct_rebase_pose(
        world: &mut World2d,
        entry: &BaryxBodyEntry,
        target: Transform2,
        inv_ppm: f32,
    ) -> Result<(), baryx_2d::PhysicsError> {
        world.set_body_transform(entry.body_id, target)?;
        if entry.motion == RigidBodyMode::KinematicPosition {
            let p = to_bx_vec2(entry.world_target.translation * inv_ppm);
            let q = to_bx_rot2(entry.world_target.rotation);
            if p != target.p || q != target.q {
                world.set_kinematic_target(entry.body_id, p, q)?;
            }
        }
        Ok(())
    }

    fn restore_rebase_sleep(&mut self, entities: &[Entity]) {
        // Restore pre-rebase sleep state AFTER all `set_body_transform` calls finish so later
        // adjustments cannot re-wake earlier sleeping neighbors.
        for &entity in entities {
            if let Some(entry) = self.state.bodies.get(&entity)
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
        self.state.pending_rebase_contacts.sort_by_key(|(pair, _)| {
            let (a, b) = (order(pair.a), order(pair.b));
            (a.min(b), a.max(b), pair.is_sensor)
        });
    }

    pub(super) fn refresh_contacts(
        &mut self,
        rebase: Option<&[Entity]>,
        ignored: impl Fn(Entity, Entity) -> bool,
    ) {
        if rebase.is_none() && self.state.kinematic_bodies.is_empty() {
            return;
        }
        let mut scratch = std::mem::take(&mut self.scratch.refresh);
        let RefreshScratch {
            adjusted: adjusted_set,
            probes: probe_entities,
            stale,
            updated: updated_active,
            discovered,
            candidates,
            visited,
        } = &mut scratch;
        adjusted_set.clear();
        adjusted_set.extend(rebase.unwrap_or_default().iter().copied());
        probe_entities.clear();
        probe_entities.extend(
            self.state
                .kinematic_bodies
                .iter()
                .copied()
                .filter(|e| rebase.is_some() || !self.is_sensor_entity(*e)),
        );
        if rebase.is_some() {
            probe_entities.extend(adjusted_set.iter().copied());
            probe_entities.extend(self.state.sensor_bodies.iter().copied());
        }
        // Recheck kinematic solids each step. A rebase also invalidates sensor and
        // cross-domain contacts, but uniformly shifted solids retain their resting state.

        for &pair in self.state.active_contacts.values() {
            if rebase.is_none() {
                if pair.is_sensor || !self.state.kinematic_solid_pair(pair.a, pair.b) {
                    continue;
                }
            } else if !pair.is_sensor
                && !self.state.solver_passages.contains(&(pair.a, pair.b))
                && !self.state.solver_passages.contains(&(pair.b, pair.a))
                && !(self.is_one_way_entity(pair.b) && ignored(pair.a, pair.b))
                && !(self.is_one_way_entity(pair.a) && ignored(pair.b, pair.a))
                && !adjusted_set.contains(&pair.a)
                && !adjusted_set.contains(&pair.b)
            {
                continue;
            }
            let still_allowed = self.pair_groups_and_joints_allow(pair.a, pair.b);
            if let Some(contact) = still_allowed
                .then(|| self.collide_entity_pair(pair.a, pair.b, pair.is_sensor, &ignored))
                .flatten()
            {
                updated_active.push(contact);
            } else {
                stale.push(pair);
            }
        }
        for (pair, shape_pairs) in updated_active.drain(..) {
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
        stale.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for pair in stale.drain(..) {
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

        for entity in probe_entities.drain() {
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
            candidates.clear();
            checked_native!(
                self,
                self.storage.world().query_aabb(bounds, qf, candidates)
            );
            visited.clear();
            for &sid in candidates.iter() {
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
                let (a, b) = nara_physics::canonical_entity_pair(entity, other);
                let is_sensor = self.is_sensor_entity(a) || self.is_sensor_entity(b);
                if rebase.is_none()
                    && (is_sensor
                        || !self.state.kinematic_solid_pair(a, b)
                        || self.state.active_shape_pairs.is_active(a, b, false))
                {
                    continue;
                }
                if discovered.contains_key(&(a, b, is_sensor))
                    || !self.pair_groups_and_joints_allow(a, b)
                {
                    continue;
                }
                // Only the solver may establish a new dynamic one-way latch.
                if !is_sensor
                    && !self.state.kinematic_solid_pair(a, b)
                    && (self.is_one_way_entity(a) || self.is_one_way_entity(b))
                {
                    continue;
                }
                if let Some(contact) = self.collide_entity_pair(a, b, is_sensor, &ignored) {
                    discovered.insert((a, b, is_sensor), contact);
                }
            }
        }
        let ordered_new = updated_active;
        ordered_new.extend(discovered.drain().map(|(_, v)| v));
        ordered_new.sort_unstable_by_key(|(pair, _)| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_new.drain(..) {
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
        self.scratch.refresh = scratch;
        self.sort_pending_rebase_contacts();
    }
}
