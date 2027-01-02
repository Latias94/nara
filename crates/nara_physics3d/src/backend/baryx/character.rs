use super::*;

type GroundHit = (Entity, Vec3, f32, Vec3);

pub(super) struct LocalSweepWorld {
    pub(super) world: World3d,
    pub(super) body_to_entity: HashMap<BodyId, Entity>,
    pub(super) entity_to_body: EntityHashMap<BodyId>,
    pub(super) shape_to_part: HashMap<ShapeId, u32>,
}

#[derive(Clone, Copy)]
enum SweepEntityMap<'a> {
    Live(&'a BaryxWorldState3d),
    Local {
        body_to_entity: &'a HashMap<BodyId, Entity>,
        entity_to_body: &'a EntityHashMap<BodyId>,
        shape_to_part: &'a HashMap<ShapeId, u32>,
    },
}

impl<'a> SweepEntityMap<'a> {
    fn entity_for_body(self, body: BodyId) -> Option<Entity> {
        match self {
            Self::Live(state) => state.body_entities.get(&body).copied(),
            Self::Local { body_to_entity, .. } => body_to_entity.get(&body).copied(),
        }
    }

    fn body_for_entity(self, entity: Entity) -> Option<BodyId> {
        match self {
            Self::Live(state) => state.bodies.get(&entity).map(|b| b.body_id),
            Self::Local { entity_to_body, .. } => entity_to_body.get(&entity).copied(),
        }
    }

    fn shape_part_index(self, entity: Entity, shape: ShapeId) -> u32 {
        match self {
            Self::Live(state) => state.shape_part_index(entity, shape),
            Self::Local { shape_to_part, .. } => {
                shape_to_part.get(&shape).copied().unwrap_or(u32::MAX)
            }
        }
    }

    fn query_filter<'b>(
        self,
        filter: PhysicsQueryFilter3d,
        excluded: &'b mut [BodyId; 4],
    ) -> QueryFilter3d<'b> {
        let mut count = 0;
        for entity in filter.exclude_entities.into_iter().flatten() {
            if let Some(body_id) = self.body_for_entity(entity) {
                excluded[count] = body_id;
                count += 1;
            }
        }
        QueryFilter3d {
            collision: filter.groups.map_or(CollisionFilter::ALL, to_bx_filter),
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            exclude_body: filter.exclude.and_then(|e| self.body_for_entity(e)),
            ..QueryFilter3d::ALL
        }
        .exclude_bodies(&excluded[..count])
    }
}

fn union_aabb3(a: Aabb3, b: Aabb3) -> Aabb3 {
    Aabb3::new(a.min.min(b.min), a.max.max(b.max))
}

fn expand_aabb3(a: Aabb3, pad: f32) -> Aabb3 {
    if !pad.is_finite() {
        return Aabb3::new(BxVec3::splat(-f32::MAX), BxVec3::splat(f32::MAX));
    }
    let delta = BxVec3::splat(pad.max(0.0));
    Aabb3::new(
        (a.min - delta).max(BxVec3::splat(-f32::MAX)),
        (a.max + delta).min(BxVec3::splat(f32::MAX)),
    )
}

fn scaled_reach(speed: f32, time: f32) -> f32 {
    if !speed.is_finite() || !time.is_finite() {
        f32::INFINITY
    } else if speed <= 0.0 || time <= 0.0 {
        0.0
    } else {
        let reach = speed * time;
        if reach.is_finite() {
            reach
        } else {
            f32::INFINITY
        }
    }
}

fn aabb3_intersects(a: Aabb3, b: Aabb3) -> bool {
    a.min.x <= b.max.x
        && a.max.x >= b.min.x
        && a.min.y <= b.max.y
        && a.max.y >= b.min.y
        && a.min.z <= b.max.z
        && a.max.z >= b.min.z
}

pub(super) struct ValidatedSweep<'a> {
    bx_char: &'a BaryxCharacter3d,
    tf: Transform3,
    destination: Vec3,
    seconds: f32,
    dt: f32,
    push: Option<CharacterPush>,
}

struct CharacterSweep<'a> {
    bx_char: &'a BaryxCharacter3d,
    query_view: baryx_3d::QueryView3d<'a>,
    entity_map: SweepEntityMap<'a>,
    qf: QueryFilter3d<'a>,
    seconds: f32,
    dt: f32,
    push: Option<CharacterPush>,
    movement: CharacterMovement3d,
    pushes: Vec<PendingCharacterPush<Vec3>>,
    pushed_entities: EntityHashSet,
    probe_hits: Vec<WorldShapeCastHit3d>,
    contacts: Vec<CharacterContact<BxVec3, BxVec3>>,
    commands: CommandBuffer3d,
    incident: HashMap<ShapeId, Vec3>,
    alt_incident: HashMap<ShapeId, Vec3>,
}
struct PrimaryMotion {
    taking_off: bool,
    starting_ground: Option<GroundHit>,
    ground: Option<GroundHit>,
    translation: Vec3,
    end: PhysicsPose3d,
    sliding: bool,
}

#[derive(Clone, Copy)]
enum Segment {
    Full,
    Horizontal,
    Vertical,
    Carry,
}

impl BaryxWorld3d {
    pub(crate) fn move_character(
        &self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        let (movement, _) =
            self.sweep_character_3d(character, pose, displacement, delta, (filter, None), |_| {
                true
            })?;
        Ok(movement)
    }

    pub(crate) fn move_character_and_push_matching(
        &mut self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        (filter, settings): (PhysicsQueryFilter3d, Option<CharacterPush>),
        include: impl Fn(Entity) -> bool,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        let (movement, pushes) = self.sweep_character_3d(
            character,
            pose,
            displacement,
            delta,
            (filter, settings),
            include,
        )?;
        self.state.pending_pushes.extend(pushes);
        Ok(movement)
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_character_ground(
        &self,
        view: &baryx_3d::QueryView3d,
        entity_map: SweepEntityMap<'_>,
        shape: &BaryxShape3d,
        pose: PhysicsPose3d,
        up: Vec3,
        config: CharacterConfig3d,
        qf: QueryFilter3d,
        include: &impl Fn(Entity) -> bool,
        only_entity: Option<Entity>,
        hits: &mut Vec<WorldShapeCastHit3d>,
    ) -> Result<Option<GroundHit>, PhysicsError3d> {
        let tf = to_bx_tf3(pose)?;
        let query_tf = compose_tf3(tf, shape.local_offset);
        let prediction = config.margin + GROUND_PREDICTION;
        hits.clear();
        view.collide_shape(
            &shape.shape,
            BodyPose3d::new(query_tf.p, query_tf.q),
            prediction,
            qf,
            hits,
        )
        .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut best: Option<(GroundHit, HitRank<EntityOrderKey>)> = None;
        for h in hits.iter() {
            if h.separation > prediction || !h.separation.is_finite() {
                continue;
            }
            let Some(entity) = entity_map.entity_for_body(h.body) else {
                continue;
            };
            if only_entity.is_some_and(|only| only != entity) || !include(entity) {
                continue;
            }
            let surf = from_bx_vec3(h.surface_normal).normalize_or_zero();
            let cont = from_bx_vec3(h.contact_normal).normalize_or_zero();
            let normal = if surf.dot(up) >= GROUND_DOT {
                surf
            } else if cont.dot(up) >= GROUND_DOT {
                cont
            } else {
                continue;
            };
            let point = from_bx_vec3(h.witness_target);
            let cand = (entity, normal, h.separation, point);
            let rank = HitRank {
                distance: h.separation,
                quality: normal.dot(up),
                order: self.entity_order(entity),
                part: entity_map.shape_part_index(entity, h.shape),
            };
            if best
                .as_ref()
                .is_none_or(|(_, prev)| rank.compare(prev).is_lt())
            {
                best = Some((cand, rank));
            }
        }
        Ok(best.map(|(hit, _)| hit))
    }

    fn platform_velocity_at(&self, entity: Entity, point: Vec3) -> Vec3 {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        if entry.motion == RigidBodyMode::Static {
            return Vec3::ZERO;
        }
        let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
            return Vec3::ZERO;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        if entry.motion == RigidBodyMode::KinematicPosition {
            entry.kinematic_vel.0 + entry.kinematic_vel.1.cross(point - world_com)
        } else {
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            from_bx_vec3(lin) + from_bx_vec3(ang).cross(point - world_com)
        }
    }

    fn max_platform_speed_within(&self, entity: Entity, point: Vec3, radius: f32) -> f32 {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return 0.0;
        };
        if entry.motion == RigidBodyMode::Static {
            return 0.0;
        }
        let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
            return 0.0;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        let (lin, ang) = if entry.motion == RigidBodyMode::KinematicPosition {
            entry.kinematic_vel
        } else {
            let (l, a) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            (from_bx_vec3(l), from_bx_vec3(a))
        };
        let lever = point.distance(world_com) + radius.max(0.0);
        let speed = lin.length() + ang.length() * lever;
        if speed.is_finite() {
            speed
        } else {
            f32::INFINITY
        }
    }

    fn native_body_speed_within(&self, entry: &BaryxBodyEntry, point: Vec3, radius: f32) -> f32 {
        if entry.motion == RigidBodyMode::Static {
            return 0.0;
        }
        let live_world = self.storage.world();
        if live_world.is_body_enabled(entry.body_id) != Some(true) {
            return 0.0;
        }
        let Some(pose) = live_world.body_transform(entry.body_id) else {
            return 0.0;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        let (l, a) = live_world
            .body_velocity(entry.body_id)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let lever = point.distance(world_com) + radius.max(0.0);
        let speed = from_bx_vec3(l).length() + from_bx_vec3(a).length() * lever;
        if speed.is_finite() {
            speed
        } else {
            f32::INFINITY
        }
    }

    fn predicted_body_displacement_within(
        &self,
        entry: &BaryxBodyEntry,
        ref_point: Vec3,
        radius: f32,
        dt: f32,
    ) -> (Option<Vec3>, f32) {
        if entry.motion == RigidBodyMode::Static {
            return (Some(Vec3::ZERO), 0.0);
        }
        let live_world = self.storage.world();
        if live_world.is_body_enabled(entry.body_id) != Some(true) {
            return (Some(Vec3::ZERO), 0.0);
        }
        let Some(start_pose) = live_world.body_transform(entry.body_id) else {
            return (Some(Vec3::ZERO), 0.0);
        };
        let end_pose = match live_world.predicted_step_pose(entry.body_id, dt) {
            Ok(pose) => pose,
            Err(baryx_3d::PhysicsError::NonFinite) => return (None, f32::INFINITY),
            Err(_) => {
                if entry.motion == RigidBodyMode::KinematicPosition
                    && let Some(target) = entry.pending_kinematic_target
                {
                    BodyPose3d::new(to_bx_vec3(target.translation), to_bx_quat(target.rotation))
                } else {
                    return (Some(Vec3::ZERO), 0.0);
                }
            }
        };
        let start_p = from_bx_vec3(start_pose.p);
        let end_p = from_bx_vec3(end_pose.p);
        let trans = end_p - start_p;
        let q_start = from_bx_quat(start_pose.q);
        let q_end = from_bx_quat(end_pose.q);
        let delta_q = (q_end * q_start.conjugate()).normalize();
        let r_center = ref_point - start_p;
        let rot_chord = (delta_q * r_center) - r_center;
        let exact = trans + rot_chord;
        let sin_half = Vec3::new(delta_q.x, delta_q.y, delta_q.z).length();
        let max_reach = trans.length() + rot_chord.length() + 2.0 * radius.max(0.0) * sin_half;
        if !exact.is_finite() || !max_reach.is_finite() {
            return (None, f32::INFINITY);
        }
        (Some(exact), max_reach)
    }

    fn entity_intersects_aabb(&self, entity: Entity, bounds: Aabb3) -> bool {
        let Some(entry) = self.state.bodies.get(&entity) else {
            return false;
        };
        let Some(col) = entry.collider.as_ref() else {
            return false;
        };
        let world = self.storage.world();
        let Some(body_pose) = world.body_transform(entry.body_id) else {
            return false;
        };
        let body_tf = Transform3 {
            p: body_pose.p,
            q: body_pose.q,
        };
        col.shapes.iter().any(|&sid| {
            let Some(desc) = world.shape(sid) else {
                return false;
            };
            // Unbounded half-spaces report an empty finite AABB by convention; treat them
            // defensively as intersecting every sweep envelope.
            if matches!(desc.shape.baked(), Shape3d::HalfSpace(_)) {
                return true;
            }
            let aabb = desc
                .shape
                .world_aabb(compose_tf3(body_tf, desc.local_transform));
            if aabb.min.x > aabb.max.x || aabb.min.y > aabb.max.y || aabb.min.z > aabb.max.z {
                return false;
            }
            aabb3_intersects(aabb, bounds)
        })
    }

    fn moving_body_carry_reach(
        &self,
        entity: Entity,
        entry: &BaryxBodyEntry,
        ref_point: Vec3,
        radius: f32,
        dt: f32,
        seconds: f32,
    ) -> (Option<Vec3>, f32) {
        let (pred_disp, pred_reach) =
            self.predicted_body_displacement_within(entry, ref_point, radius, dt);
        let native_reach =
            scaled_reach(self.native_body_speed_within(entry, ref_point, radius), dt);
        let nara_reach = if seconds > 0.0 {
            scaled_reach(
                self.max_platform_speed_within(entity, ref_point, radius),
                seconds,
            )
        } else {
            0.0
        };
        let seg_reach = pred_reach.max(native_reach);
        let total = 2.0 * seg_reach + 2.0 * nara_reach;
        (
            pred_disp,
            if total.is_finite() {
                total
            } else {
                f32::INFINITY
            },
        )
    }

    // CharacterVirtual always excludes native sensors from its solid pass, and
    // zero-mask shapes have no broad-phase proxy. Prune overrides against a
    // conservative sweep envelope so distant sensors/zero-mask bodies take the
    // zero-clone live fast path, and build only a sweep-local micro-world when
    // an override actually intersects the envelope.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn character_query_world(
        &self,
        validated: &ValidatedSweep<'_>,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        live_qf: QueryFilter3d<'_>,
        include: &impl Fn(Entity) -> bool,
        probe_hits: &mut Vec<WorldShapeCastHit3d>,
    ) -> Result<Option<LocalSweepWorld>, PhysicsError3d> {
        let need_sensors = filter.include_sensors && !self.state.sensor_entities.is_empty();
        let need_zero_mask = filter.groups.is_none() && !self.state.zero_mask_entities.is_empty();
        if !need_sensors && !need_zero_mask {
            return Ok(None);
        }

        let bx_char = validated.bx_char;
        let start_query_tf = compose_tf3(validated.tf, bx_char.shape.local_offset);
        let end_query_tf = compose_tf3(
            Transform3 {
                p: to_bx_vec3(validated.destination),
                q: validated.tf.q,
            },
            bx_char.shape.local_offset,
        );
        let start_aabb = bx_char.shape.shape.world_aabb(start_query_tf);
        let end_aabb = bx_char.shape.shape.world_aabb(end_query_tf);
        let mut env = union_aabb3(start_aabb, end_aabb);
        let shape_radius = 0.5 * (start_aabb.max - start_aabb.min).length();
        let support_radius = shape_radius
            + bx_char.config.margin
            + GROUND_PREDICTION
            + bx_char.shape.local_offset.p.length();
        let mut carry_reach = 0.0f32;
        let unavailable = |_| PhysicsError3d::QueryUnavailable;
        let live_world = self.storage.world();
        // CharacterVirtual always runs with `validated.dt` (1.0 even for Duration::ZERO),
        // so evaluate moving-support carry unconditionally using `validated.dt` alongside
        // Nara's `validated.seconds` carry.
        let live_view = live_world.query_view().map_err(unavailable)?;
        if let Some((support_entity, _, _, support_point)) = self.probe_character_ground(
            &live_view,
            SweepEntityMap::Live(&self.state),
            &bx_char.shape,
            pose,
            bx_char.up,
            bx_char.config,
            live_qf,
            include,
            None,
            probe_hits,
        )? {
            if validated.seconds > 0.0 {
                let carry_disp =
                    self.platform_velocity_at(support_entity, support_point) * validated.seconds;
                if nara_physics::has_finite_squared_length(carry_disp.to_array())
                    && (validated.destination + carry_disp).is_finite()
                {
                    let shift = to_bx_vec3(carry_disp);
                    env = union_aabb3(env, Aabb3::new(end_aabb.min + shift, end_aabb.max + shift));
                    carry_reach = carry_reach.max(2.0 * carry_disp.length());
                } else {
                    carry_reach = f32::INFINITY;
                }
            }
            if let Some(entry) = self.state.bodies.get(&support_entity)
                && entry.motion != RigidBodyMode::Static
            {
                let (pred_disp, reach) = self.moving_body_carry_reach(
                    support_entity,
                    entry,
                    pose.translation,
                    support_radius,
                    validated.dt,
                    validated.seconds,
                );
                if let Some(disp) = pred_disp
                    && disp != Vec3::ZERO
                    && (pose.translation + disp).is_finite()
                    && (validated.destination + disp).is_finite()
                {
                    let shift = to_bx_vec3(disp);
                    env = union_aabb3(
                        env,
                        Aabb3::new(start_aabb.min + shift, start_aabb.max + shift),
                    );
                    env = union_aabb3(env, Aabb3::new(end_aabb.min + shift, end_aabb.max + shift));
                }
                carry_reach = carry_reach.max(reach);
            }
        }
        let ground_probe_aabb = expand_aabb3(start_aabb, bx_char.config.margin + GROUND_PREDICTION);
        let mut consider_override_support = |entity: Entity| {
            if filter.exclude == Some(entity)
                || filter.exclude_entities.contains(&Some(entity))
                || !include(entity)
            {
                return;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                return;
            };
            if entry.motion == RigidBodyMode::Static
                || live_world.is_body_enabled(entry.body_id) != Some(true)
            {
                return;
            }
            if self.entity_intersects_aabb(entity, ground_probe_aabb) {
                let (pred_disp, reach) = self.moving_body_carry_reach(
                    entity,
                    entry,
                    pose.translation,
                    support_radius,
                    validated.dt,
                    validated.seconds,
                );
                if let Some(disp) = pred_disp
                    && disp != Vec3::ZERO
                    && (pose.translation + disp).is_finite()
                    && (validated.destination + disp).is_finite()
                {
                    let shift = to_bx_vec3(disp);
                    env = union_aabb3(
                        env,
                        Aabb3::new(start_aabb.min + shift, start_aabb.max + shift),
                    );
                    env = union_aabb3(env, Aabb3::new(end_aabb.min + shift, end_aabb.max + shift));
                }
                carry_reach = carry_reach.max(reach);
            }
        };
        if need_sensors {
            for &e in &self.state.sensor_entities {
                consider_override_support(e);
            }
        }
        if need_zero_mask {
            for &e in &self.state.zero_mask_entities {
                consider_override_support(e);
            }
        }

        let disp_reach = displacement.length();
        let query_pad =
            (bx_char.config.margin * 2.0).max(0.05) + bx_char.config.margin + GROUND_PREDICTION;
        let autostep_pad = bx_char
            .config
            .autostep
            .map_or(0.0, |s| s.max_height + s.min_width.max(0.02) + 0.15 + 0.05);
        let snap_pad = bx_char.config.snap_to_ground.unwrap_or(0.0);
        let recovery_pad = 3.0 * shape_radius.max(0.25).max(bx_char.config.margin);
        let pad = disp_reach + carry_reach + query_pad + autostep_pad + snap_pad + recovery_pad;
        let mut sweep_envelope = expand_aabb3(env, pad);

        let mut local_entities = Vec::new();
        let mut seen_overrides = EntityHashSet::default();
        let collect_overrides = |bounds: Aabb3, seen: &mut EntityHashSet, out: &mut Vec<Entity>| {
            let mut check_override = |entity: Entity| {
                if seen.contains(&entity)
                    || filter.exclude == Some(entity)
                    || filter.exclude_entities.contains(&Some(entity))
                    || !include(entity)
                {
                    return;
                }
                let Some(entry) = self.state.bodies.get(&entity) else {
                    return;
                };
                if live_world.is_body_enabled(entry.body_id) != Some(true) {
                    return;
                }
                let Some(col) = entry.collider.as_ref() else {
                    return;
                };
                if col.sensor && !filter.include_sensors {
                    return;
                }
                let mask_override =
                    filter.groups.is_none() && self.state.zero_mask_entities.contains(&entity);
                if !col.sensor && !mask_override {
                    return;
                }
                if col.sensor
                    && !mask_override
                    && let Some(groups) = filter.groups
                    && !groups.interacts_with(col.groups)
                {
                    return;
                }
                if self.entity_intersects_aabb(entity, bounds) {
                    seen.insert(entity);
                    out.push(entity);
                }
            };
            if need_sensors {
                for &e in &self.state.sensor_entities {
                    check_override(e);
                }
            }
            if need_zero_mask {
                for &e in &self.state.zero_mask_entities {
                    check_override(e);
                }
            }
        };
        collect_overrides(sweep_envelope, &mut seen_overrides, &mut local_entities);
        if local_entities.is_empty() {
            return Ok(None);
        }

        #[cfg(test)]
        self.scratch
            .character_micro_worlds_built
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let mut nearby_shapes = Vec::new();
        let live_solid_qf = QueryFilter3d {
            sensor_mode: SensorMode::Exclude,
            ..live_qf
        };
        live_world
            .query_aabb(sweep_envelope, live_solid_qf, &mut nearby_shapes)
            .map_err(unavailable)?;
        for sid in nearby_shapes.drain(..) {
            if let Some(&entity) = self.state.shape_entities.get(&sid)
                && include(entity)
            {
                local_entities.push(entity);
            }
        }
        // If any dynamic/kinematic body discovered inside the initial envelope has a
        // predicted step displacement exceeding the already-budgeted carry margin, expand
        // the envelope once more and re-query both overrides and nearby solids.
        if carry_reach.is_finite() {
            let mut max_body_reach = carry_reach;
            let contact_radius = disp_reach + support_radius;
            for &entity in &local_entities {
                let Some(entry) = self.state.bodies.get(&entity) else {
                    continue;
                };
                if entry.motion == RigidBodyMode::Static {
                    continue;
                }
                let (_, reach) = self.moving_body_carry_reach(
                    entity,
                    entry,
                    pose.translation,
                    contact_radius,
                    validated.dt,
                    validated.seconds,
                );
                max_body_reach = max_body_reach.max(reach);
            }
            if max_body_reach > carry_reach {
                let extra = if max_body_reach.is_finite() {
                    max_body_reach - carry_reach
                } else {
                    f32::INFINITY
                };
                sweep_envelope = expand_aabb3(sweep_envelope, extra);
                collect_overrides(sweep_envelope, &mut seen_overrides, &mut local_entities);
                live_world
                    .query_aabb(sweep_envelope, live_solid_qf, &mut nearby_shapes)
                    .map_err(unavailable)?;
                for sid in nearby_shapes.drain(..) {
                    if let Some(&entity) = self.state.shape_entities.get(&sid)
                        && include(entity)
                    {
                        local_entities.push(entity);
                    }
                }
            }
        }
        local_entities.sort_unstable_by_key(|&e| (self.entity_order(e), e));
        local_entities.dedup();

        let mut world = World3d::try_with_config(live_world.gravity(), *live_world.config())
            .map_err(unavailable)?;
        let mut body_to_entity = HashMap::with_capacity(local_entities.len());
        let mut entity_to_body = EntityHashMap::with_capacity(local_entities.len());
        let mut shape_to_part = HashMap::with_capacity(local_entities.len());

        for entity in local_entities {
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if live_world.is_body_enabled(entry.body_id) != Some(true) {
                continue;
            }
            let Some(live_pose) = live_world.body_transform(entry.body_id) else {
                continue;
            };
            let body_type = live_world
                .body_type(entry.body_id)
                .unwrap_or(match entry.motion {
                    RigidBodyMode::Static => BodyType::Static,
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                        BodyType::Kinematic
                    }
                    RigidBodyMode::Dynamic => BodyType::Dynamic,
                });
            let (lin_vel, ang_vel) = live_world
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            let mut bdesc = BodyDesc3d::default();
            bdesc.body_type = body_type;
            bdesc.position = live_pose.p;
            bdesc.rotation = live_pose.q;
            bdesc.linear_velocity = lin_vel;
            bdesc.angular_velocity = ang_vel;
            bdesc.locked_axes = live_world
                .body_locked_axes(entry.body_id)
                .unwrap_or_else(|| to_bx_locked_axes(entry.locked_axes));
            bdesc.gravity_scale = live_world
                .body_gravity_scale(entry.body_id)
                .unwrap_or(entry.applied_gravity_scale);
            bdesc.is_bullet = body_type == BodyType::Dynamic && entry.ccd;
            if body_type == BodyType::Dynamic {
                bdesc.linear_damping = entry.applied_damping.0;
                bdesc.angular_damping = entry.applied_damping.1;
            }
            let local_body_id = world.create_body(bdesc).map_err(unavailable)?;
            let mask_override =
                filter.groups.is_none() && self.state.zero_mask_entities.contains(&entity);
            for (part_index, &live_sid) in col.shapes.iter().enumerate() {
                let Some(live_sdesc) = live_world.shape(live_sid) else {
                    continue;
                };
                let mut sdesc = live_sdesc.clone();
                if mask_override {
                    sdesc.filter = CollisionFilter::ALL;
                }
                if col.sensor {
                    sdesc.is_sensor = false;
                }
                let local_sid = world
                    .attach_shape(local_body_id, sdesc)
                    .map_err(unavailable)?;
                shape_to_part.insert(local_sid, part_index as u32);
            }
            if entry.motion == RigidBodyMode::KinematicPosition
                && let Some(target) = entry.pending_kinematic_target
            {
                let _ = world.set_kinematic_target(
                    local_body_id,
                    to_bx_vec3(target.translation),
                    to_bx_quat(target.rotation),
                );
            }
            if body_type == BodyType::Dynamic {
                if entry.cached_mass > 0.0 && valid_inertia(entry.cached_local_inertia) {
                    let _ = world.set_body_mass_properties(
                        local_body_id,
                        entry.cached_mass,
                        to_bx_vec3(entry.cached_local_com),
                        entry.cached_local_inertia,
                    );
                }
                if live_world.is_body_awake(entry.body_id) == Some(false) {
                    let _ = world.set_body_sleeping(local_body_id, true);
                }
            }
            body_to_entity.insert(local_body_id, entity);
            entity_to_body.insert(entity, local_body_id);
        }
        world.sync_queries().map_err(unavailable)?;
        Ok(Some(LocalSweepWorld {
            world,
            body_to_entity,
            entity_to_body,
            shape_to_part,
        }))
    }

    fn sweep_character_3d(
        &self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        (filter, settings): (PhysicsQueryFilter3d, Option<CharacterPush>),
        include: impl Fn(Entity) -> bool,
    ) -> Result<(CharacterMovement3d, Vec<PendingCharacterPush<Vec3>>), PhysicsError3d> {
        let validated =
            self.validate_character_sweep(character, pose, displacement, delta, settings)?;
        let mut live_excluded = [BodyId::default(); 4];
        let live_qf = self.query_filter(filter, &mut live_excluded);
        let mut probe_hits = Vec::new();
        let filtered = self.character_query_world(
            &validated,
            pose,
            displacement,
            filter,
            live_qf,
            &include,
            &mut probe_hits,
        )?;
        let entity_map = match filtered.as_ref() {
            Some(local) => SweepEntityMap::Local {
                body_to_entity: &local.body_to_entity,
                entity_to_body: &local.entity_to_body,
                shape_to_part: &local.shape_to_part,
            },
            None => SweepEntityMap::Live(&self.state),
        };
        let mut excluded = [BodyId::default(); 4];
        let qf = entity_map.query_filter(filter, &mut excluded);
        let query_view = filtered
            .as_ref()
            .map_or(self.storage.world(), |local| &local.world)
            .query_view()
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut sweep = CharacterSweep {
            bx_char: validated.bx_char,
            query_view,
            entity_map,
            qf,
            seconds: validated.seconds,
            dt: validated.dt,
            push: validated.push,
            movement: Default::default(),
            pushes: Vec::new(),
            pushed_entities: EntityHashSet::default(),
            probe_hits,
            contacts: Vec::new(),
            commands: CommandBuffer3d::default(),
            incident: HashMap::new(),
            alt_incident: HashMap::new(),
        };
        let primary = self.sweep_primary_motion(&mut sweep, pose, displacement, &include)?;
        self.apply_moving_platform_carry(&mut sweep, primary, &include)?;
        Ok((sweep.movement, sweep.pushes))
    }

    pub(super) fn validate_character_sweep<'a>(
        &self,
        character: &'a crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        settings: Option<CharacterPush>,
    ) -> Result<ValidatedSweep<'a>, PhysicsError3d> {
        let bx_char = character.baryx_controller()?;
        let tf = to_bx_tf3(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError3d::InvalidDisplacement);
        }
        bx_char.shape.validate_pose(tf)?;
        bx_char.shape.validate_pose(Transform3 {
            p: to_bx_vec3(destination),
            q: tf.q,
        })?;
        let seconds = delta.as_secs_f32();
        let push = settings
            .or_else(|| {
                bx_char.push_mass.map(|character_mass| CharacterPush {
                    character_mass,
                    ..Default::default()
                })
            })
            .filter(|p| p.push_dynamic_bodies && !delta.is_zero());
        if push.is_some() && !(displacement / seconds).length_squared().is_finite() {
            return Err(PhysicsError3d::InvalidDisplacement);
        }

        // A zero-duration geometric sweep has no platform carry or impulse.
        let dt = if delta.is_zero() { 1.0 } else { seconds };
        Ok(ValidatedSweep {
            bx_char,
            tf,
            destination,
            seconds,
            dt,
            push,
        })
    }

    fn run_virtual_segment(
        &self,
        sweep: &mut CharacterSweep<'_>,
        seg_pose: PhysicsPose3d,
        seg_disp: Vec3,
        seg_qf: QueryFilter3d,
        seg_include: &dyn Fn(Entity) -> bool,
        segment: Segment,
    ) -> Result<(Vec3, bool), PhysicsError3d> {
        let bx_char = sweep.bx_char;
        let entity_map = sweep.entity_map;
        let up = bx_char.up;
        let config = bx_char.config;
        let dt = sweep.dt;
        let push = sweep.push;
        let allow_autostep = matches!(segment, Segment::Full | Segment::Horizontal);
        let allow_stick = matches!(segment, Segment::Full | Segment::Vertical);
        struct EntityFilterListener<'a, F: Fn(Entity) -> bool> {
            entity_map: SweepEntityMap<'a>,
            include: &'a F,
            incident: &'a mut HashMap<ShapeId, Vec3>,
            up: Vec3,
            slide_cos: f32,
            capture: bool,
        }
        impl<F: Fn(Entity) -> bool> CharacterContactListener<BxVec3, BxVec3>
            for EntityFilterListener<'_, F>
        {
            fn on_contact_solve(
                &mut self,
                contact: &CharacterContact<BxVec3, BxVec3>,
                velocity: BxVec3,
                next: &mut BxVec3,
            ) {
                let normal = from_bx_vec3(contact.surface_normal).normalize_or_zero();
                let incoming = from_bx_vec3(velocity);
                if self.capture && incoming.dot(-normal) > 0.0 {
                    self.incident.entry(contact.shape).or_insert(incoming);
                }
                let facing = normal.dot(self.up);
                if facing > GROUND_DOT
                    && incoming.dot(self.up) < 0.0
                    && (incoming - self.up * incoming.dot(self.up)).length_squared() == 0.0
                {
                    if facing >= self.slide_cos {
                        *next = BxVec3::ZERO;
                    } else if *next == BxVec3::ZERO {
                        // Walkable ground normally cancels a vertical landing. Restore
                        // its tangent when the independent slide threshold allows it.
                        *next = to_bx_vec3(incoming - normal * incoming.dot(normal));
                    }
                }
            }
            fn validate(&mut self, contact: &CharacterContact<BxVec3, BxVec3>) -> bool {
                self.entity_map
                    .entity_for_body(contact.body)
                    .is_some_and(|entity| (self.include)(entity))
            }
        }

        if seg_disp == Vec3::ZERO {
            return Ok((Vec3::ZERO, false));
        }
        let seg_tf = to_bx_tf3(seg_pose)?;
        let desired_vel = seg_disp / dt;
        let sanitized_mass = push
            .and_then(|p| {
                (p.character_mass.is_finite() && p.character_mass > 0.0).then_some(p.character_mass)
            })
            .unwrap_or(70.0)
            .max(1.0e-3);

        let exec_virtual = |walk_stairs: bool,
                            incident: &mut HashMap<ShapeId, Vec3>,
                            commands: &mut CommandBuffer3d|
         -> Result<CharacterVirtual3d, PhysicsError3d> {
            incident.clear();
            commands.clear(0);
            let mut char_settings = CharacterSettings3d::new(bx_char.shape.shape.clone())
                .with_up(to_bx_vec3(up))
                .map_err(|_| PhysicsError3d::InvalidCharacterUp)?;
            char_settings.max_slope_angle = config.max_slope_climb_angle.min(FRAC_PI_2 - 1.0e-4);
            char_settings.mass = sanitized_mass;
            // We compute bounded Nara CharacterPush impulses deterministically after the sweep.
            char_settings.max_strength = 0.0;
            char_settings.character_padding = config.margin;
            char_settings.collision_tolerance = (config.margin * 0.1).max(1.0e-4);
            char_settings.predictive_contact_distance = (config.margin * 2.0).max(0.05);
            char_settings.step_up = config
                .autostep
                .map_or(BxVec3::ZERO, |s| to_bx_vec3(up * s.max_height));
            char_settings.walk_stairs_min_step_forward =
                config.autostep.map_or(0.02, |s| s.min_width.max(0.001));
            char_settings.stick_to_floor_step_down = config
                .snap_to_ground
                .map_or(BxVec3::ZERO, |d| to_bx_vec3(-up * d));
            // Pass runtime exclusions into broadphase before narrowphase and edge welding.
            char_settings.filter = QueryFilter3d {
                excluded_bodies: &[],
                ..seg_qf
            };
            char_settings
                .excluded_bodies
                .extend_from_slice(seg_qf.excluded_bodies);

            let mut virtual_char = CharacterVirtual3d::new(char_settings, seg_tf.p)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            virtual_char
                .set_rotation(seg_tf.q)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            virtual_char
                .set_relative_velocity(to_bx_vec3(desired_vel))
                .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

            let mut listener = EntityFilterListener {
                entity_map,
                incident,
                up,
                slide_cos: config.min_slope_slide_angle.cos(),
                capture: push.is_some(),
                include: &seg_include,
            };
            let update_settings = UpdateSettings {
                walk_stairs,
                stick_to_floor: allow_stick && config.snap_to_ground.is_some(),
            };
            virtual_char
                .extended_update_with(
                    dt,
                    BxVec3::ZERO,
                    update_settings,
                    &sweep.query_view,
                    &[],
                    &mut listener,
                    commands,
                )
                .map_err(|_| PhysicsError3d::InvalidDisplacement)?;
            Ok(virtual_char)
        };

        let want_autostep = allow_autostep && config.autostep.is_some();
        let exclude_dynamic_autostep =
            want_autostep && config.autostep.is_some_and(|s| !s.include_dynamic_bodies);

        let virtual_char = if exclude_dynamic_autostep {
            let no_step = exec_virtual(false, &mut sweep.incident, &mut sweep.commands)?;
            let has_non_dynamic_block = no_step.active_contacts().iter().any(|c| {
                if c.is_sensor || !c.had_collision {
                    return false;
                }
                let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
                let facing = normal.dot(up);
                let is_wall = facing >= -GROUND_DOT
                    && facing.clamp(-1.0, 1.0).acos() >= config.max_slope_climb_angle;
                if !is_wall {
                    return false;
                }
                entity_map
                    .entity_for_body(c.body)
                    .and_then(|e| self.state.bodies.get(&e))
                    .is_some_and(|entry| entry.motion != RigidBodyMode::Dynamic)
            });
            if has_non_dynamic_block {
                let stepped = exec_virtual(true, &mut sweep.alt_incident, &mut sweep.commands)?;
                let no_step_end = from_bx_vec3(no_step.position());
                let step_end = from_bx_vec3(stepped.position());
                let climbed = (step_end - no_step_end).dot(up) > 1.0e-3;
                let use_stepped = if climbed {
                    let landing_pose = PhysicsPose3d::new(step_end, seg_pose.rotation);
                    let landed_on_dynamic = self
                        .probe_character_ground(
                            &sweep.query_view,
                            entity_map,
                            &bx_char.shape,
                            landing_pose,
                            up,
                            config,
                            seg_qf,
                            &seg_include,
                            None,
                            &mut sweep.probe_hits,
                        )?
                        .and_then(|(e, ..)| self.state.bodies.get(&e))
                        .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                        || stepped.active_contacts().iter().any(|c| {
                            !c.is_sensor
                                && c.had_collision
                                && from_bx_vec3(c.surface_normal).normalize_or_zero().dot(up)
                                    >= GROUND_DOT
                                && entity_map
                                    .entity_for_body(c.body)
                                    .and_then(|e| self.state.bodies.get(&e))
                                    .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                        });
                    !landed_on_dynamic
                } else {
                    true
                };
                if use_stepped {
                    std::mem::swap(&mut sweep.incident, &mut sweep.alt_incident);
                    stepped
                } else {
                    no_step
                }
            } else {
                no_step
            }
        } else {
            exec_virtual(want_autostep, &mut sweep.incident, &mut sweep.commands)?
        };

        let end_pos = from_bx_vec3(virtual_char.position());
        let contacts = &mut sweep.contacts;
        contacts.clear();
        contacts.extend(
            virtual_char
                .active_contacts()
                .iter()
                .copied()
                .filter(|c| c.had_collision && !c.is_sensor),
        );
        contacts.sort_unstable_by(HitRank::by(|c: &CharacterContact<BxVec3, BxVec3>| {
            let entity = entity_map.entity_for_body(c.body);
            HitRank {
                distance: c.separation,
                quality: from_bx_vec3(c.surface_normal).dot(up),
                order: entity.map(|e| (self.entity_order(e), e)),
                part: entity.map_or(c.subshape, |e| entity_map.shape_part_index(e, c.shape)),
            }
        }));
        let is_sliding = matches!(
            virtual_char.ground_state(),
            GroundState::OnGround | GroundState::OnSteepGround
        ) && contacts.iter().any(|c| {
            let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
            let facing = normal.dot(up);
            let downhill = normal - up * facing;
            facing > GROUND_DOT
                && facing < config.min_slope_slide_angle.cos()
                && (end_pos - seg_pose.translation).dot(downhill) > 1.0e-6
        });
        let movement = &mut sweep.movement;
        let pushes = &mut sweep.pushes;
        let pushed_entities = &mut sweep.pushed_entities;
        let incident = &sweep.incident;
        for c in contacts.iter() {
            movement.collision_count += 1;
            let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
            let entity = entity_map.entity_for_body(c.body);
            let facing = normal.dot(up);
            if facing < -GROUND_DOT && !movement.hit_ceiling {
                movement.hit_ceiling = true;
                movement.ceiling_normal = Some(normal);
                movement.ceiling_entity = entity;
            } else if facing >= -GROUND_DOT
                && movement.wall_normal.is_none()
                && facing.clamp(-1.0, 1.0).acos() >= config.max_slope_climb_angle
            {
                movement.wall_normal = Some(normal);
                movement.wall_entity = entity;
            }
            if let Some(push_cfg) = push
                && let Some(target_entity) = entity
                && let Some(target_entry) = self.state.bodies.get(&target_entity)
                && target_entry.motion == RigidBodyMode::Dynamic
                && target_entry.collider.as_ref().is_some_and(|c| !c.sensor)
            {
                let push_dir = -normal;
                let incoming = incident.get(&c.shape).copied().unwrap_or(desired_vel);
                if incoming.dot(push_dir) > 0.0 && pushed_entities.insert(target_entity) {
                    let target_pose = self
                        .storage
                        .world()
                        .body_transform(target_entry.body_id)
                        .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                    let local_point =
                        from_bx_vec3(target_pose.q.inv_rotate(c.position - target_pose.p));
                    pushes.push(PendingCharacterPush {
                        target_entity,
                        local_point,
                        direction: push_dir,
                        velocity: incoming,
                        push: push_cfg,
                    });
                }
            }
        }
        Ok((end_pos - seg_pose.translation, is_sliding))
    }

    fn sweep_primary_motion(
        &self,
        sweep: &mut CharacterSweep<'_>,
        pose: PhysicsPose3d,
        displacement: Vec3,
        include: &impl Fn(Entity) -> bool,
    ) -> Result<PrimaryMotion, PhysicsError3d> {
        let bx_char = sweep.bx_char;
        let entity_map = sweep.entity_map;
        let up = bx_char.up;
        let config = bx_char.config;
        let qf = sweep.qf;
        let starting_ground = self.probe_character_ground(
            &sweep.query_view,
            entity_map,
            &bx_char.shape,
            pose,
            up,
            config,
            qf,
            include,
            None,
            &mut sweep.probe_hits,
        )?;
        let vertical = up * displacement.dot(up);
        let horizontal = displacement - vertical;
        let non_slip_ground = starting_ground
            .filter(|&(_, normal, _, _)| normal.dot(up) >= config.min_slope_slide_angle.cos());
        let split_grounded_sweep = non_slip_ground.is_some()
            && displacement.dot(up) < 0.0
            && horizontal.length_squared() > 0.0;

        let (swept_translation, sliding) = if split_grounded_sweep {
            let (first_t, first_s) = self.run_virtual_segment(
                sweep,
                pose,
                horizontal,
                qf,
                include,
                Segment::Horizontal,
            )?;
            let mid = PhysicsPose3d::new(pose.translation + first_t, pose.rotation);
            let (second_t, second_s) =
                self.run_virtual_segment(sweep, mid, vertical, qf, include, Segment::Vertical)?;
            (first_t + second_t, first_s || second_s)
        } else {
            let settled_idle = horizontal.length_squared() == 0.0
                && displacement.dot(up) <= 0.0
                && non_slip_ground
                    .is_some_and(|(_, _, dist, _)| dist >= 0.0 && dist <= config.margin + 1.0e-4);
            if settled_idle {
                (Vec3::ZERO, false)
            } else {
                let (swept_t, swept_s) = self.run_virtual_segment(
                    sweep,
                    pose,
                    displacement,
                    qf,
                    include,
                    Segment::Full,
                )?;
                let still_settled = horizontal.length_squared() == 0.0
                    && displacement.dot(up) < 0.0
                    && !swept_s
                    && non_slip_ground.is_some_and(|(_, _, dist, _)| {
                        dist >= 0.0 && dist <= config.margin + 1.0e-4
                    });
                (if still_settled { Vec3::ZERO } else { swept_t }, swept_s)
            }
        };

        let end = PhysicsPose3d::new(pose.translation + swept_translation, pose.rotation);
        let separation_axis = starting_ground.map_or(up, |(_, n, _, _)| n);
        let taking_off = displacement.dot(separation_axis) > 0.0
            && swept_translation.dot(separation_axis) > config.margin * 0.1;
        let ground = if taking_off {
            None
        } else {
            self.probe_character_ground(
                &sweep.query_view,
                entity_map,
                &bx_char.shape,
                end,
                up,
                config,
                qf,
                include,
                None,
                &mut sweep.probe_hits,
            )?
        };

        Ok(PrimaryMotion {
            taking_off,
            starting_ground,
            ground,
            translation: swept_translation,
            end,
            sliding,
        })
    }

    fn apply_moving_platform_carry(
        &self,
        sweep: &mut CharacterSweep<'_>,
        primary: PrimaryMotion,
        include: &impl Fn(Entity) -> bool,
    ) -> Result<(), PhysicsError3d> {
        let PrimaryMotion {
            taking_off,
            starting_ground,
            mut ground,
            translation: swept_translation,
            end,
            mut sliding,
        } = primary;
        let bx_char = sweep.bx_char;
        let entity_map = sweep.entity_map;
        let up = bx_char.up;
        let config = bx_char.config;
        let qf = sweep.qf;
        let seconds = sweep.seconds;
        let mut carry = Vec3::ZERO;
        if let Some((support_entity, _, _, support_point)) = starting_ground
            && ground.is_none_or(|(g_entity, _, _, _)| g_entity == support_entity)
            && seconds > 0.0
        {
            let carry_disp = self.platform_velocity_at(support_entity, support_point) * seconds;
            if carry_disp != Vec3::ZERO {
                if !nara_physics::has_finite_squared_length(carry_disp.to_array())
                    || !(end.translation + carry_disp).is_finite()
                {
                    return Err(PhysicsError3d::InvalidDisplacement);
                }
                bx_char.shape.validate_pose(Transform3 {
                    p: to_bx_vec3(end.translation + carry_disp),
                    q: to_bx_quat(end.rotation),
                })?;
                let mut obstacles_qf = qf;
                let mut obstacles = [BodyId::default(); 5];
                if let Some(support_body_id) = entity_map.body_for_entity(support_entity) {
                    let n = qf.excluded_bodies.len();
                    obstacles[..n].copy_from_slice(qf.excluded_bodies);
                    obstacles[n] = support_body_id;
                    obstacles_qf = qf.exclude_bodies(&obstacles[..=n]);
                }
                let obstacles_include = |e: Entity| e != support_entity && include(e);
                let (carried_t, carried_s) = self.run_virtual_segment(
                    sweep,
                    end,
                    carry_disp,
                    obstacles_qf,
                    &obstacles_include,
                    Segment::Carry,
                )?;
                carry = carried_t;
                sliding |= carried_s;
                let carried_end = PhysicsPose3d::new(end.translation + carry, end.rotation);
                ground = self.probe_character_ground(
                    &sweep.query_view,
                    entity_map,
                    &bx_char.shape,
                    carried_end,
                    up,
                    config,
                    obstacles_qf,
                    &obstacles_include,
                    None,
                    &mut sweep.probe_hits,
                )?;
                if !taking_off {
                    let relative_end =
                        PhysicsPose3d::new(end.translation + carry - carry_disp, end.rotation);
                    if let Some(hit) = self.probe_character_ground(
                        &sweep.query_view,
                        entity_map,
                        &bx_char.shape,
                        relative_end,
                        up,
                        config,
                        qf,
                        include,
                        Some(support_entity),
                        &mut sweep.probe_hits,
                    )? {
                        ground = Some(match ground {
                            Some(other) => {
                                let rank = |h: GroundHit| HitRank {
                                    distance: h.2,
                                    quality: h.1.dot(up),
                                    order: self.entity_order(h.0),
                                    part: 0,
                                };
                                let better = rank(hit).compare(&rank(other)).is_lt();
                                if better { hit } else { other }
                            }
                            None => hit,
                        });
                    }
                }
            }
        }

        let movement = &mut sweep.movement;
        movement.translation = swept_translation + carry;
        movement.sliding = sliding;
        movement.ground_carry = carry;
        movement.grounded = ground.is_some();
        if let Some((ground_entity, ground_normal, _, _)) = ground {
            movement.ground_normal = Some(ground_normal);
            movement.ground_entity = Some(ground_entity);
            movement.slope_angle = Some(ground_normal.dot(up).clamp(0.0, 1.0).acos());
        }
        Ok(())
    }

    pub(super) fn apply_character_pushes(&mut self) {
        self.state.pending_pushes.sort_unstable_by_key(|p| {
            p.sort_key(
                self.state
                    .bodies
                    .get(&p.target_entity)
                    .map(|body| body.order),
                |v| v.to_array(),
            )
        });
        for push in self.state.pending_pushes.drain(..) {
            let Some(entry) = self.state.bodies.get_mut(&push.target_entity) else {
                continue;
            };
            if entry.motion != RigidBodyMode::Dynamic
                || entry.cached_mass <= 0.0
                || entry.collider.as_ref().is_none_or(|c| c.sensor)
                || self.storage.world().is_body_enabled(entry.body_id) != Some(true)
            {
                continue;
            }
            let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            let world_point = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(push.local_point)));
            let world_com =
                from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
            let r = world_point - world_com;
            let point_vel = from_bx_vec3(lin) + from_bx_vec3(ang).cross(r);
            let rel_speed = (push.velocity - point_vel).dot(push.direction);
            let impulse_mag = push.push.impulse(entry.cached_mass, rel_speed);
            if impulse_mag > 0.0 && impulse_mag.is_finite() {
                let impulse = push.direction * impulse_mag;
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(entry.body_id, to_bx_vec3(impulse))
                );
                entry.vehicle_quiet_time = 0.0;
            }
        }
    }
}
