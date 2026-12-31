use super::*;

type GroundHit = (Entity, Vec3, f32, Vec3);
struct CharacterSweep<'a> {
    bx_char: &'a BaryxCharacter3d,
    query_view: baryx_3d::QueryView3d<'a>,
    qf: QueryFilter3d<'a>,
    seconds: f32,
    dt: f32,
    push: Option<CharacterPush>,
    movement: CharacterMovement3d,
    pushes: Vec<PendingCharacterPush<Vec3>>,
    pushed_entities: EntityHashSet,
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
        shape: &BaryxShape3d,
        pose: PhysicsPose3d,
        up: Vec3,
        config: CharacterConfig3d,
        qf: QueryFilter3d,
        include: &impl Fn(Entity) -> bool,
        only_entity: Option<Entity>,
    ) -> Result<Option<GroundHit>, PhysicsError3d> {
        let tf = to_bx_tf3(pose)?;
        let query_tf = compose_tf3(tf, shape.local_offset);
        let prediction = config.margin + GROUND_PREDICTION;
        let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
        view.collide_shape(
            &shape.shape,
            BodyPose3d::new(query_tf.p, query_tf.q),
            prediction,
            qf,
            &mut hits,
        )
        .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut best: Option<(GroundHit, HitRank<EntityOrderKey>)> = None;
        for h in hits {
            if h.separation > prediction || !h.separation.is_finite() {
                continue;
            }
            let Some(&entity) = self.state.body_entities.get(&h.body) else {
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
                part: self.shape_part_index(entity, h.shape),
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

    // CharacterVirtual always excludes native sensors from its solid pass, and
    // zero-mask shapes have no broad-phase proxy. Only exceptional filters need
    // a private query world. A read-only snapshot preserves body and part IDs.
    fn character_query_world(
        &self,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<World3d>, PhysicsError3d> {
        if !filter.include_sensors
            && (filter.groups.is_some() || self.state.zero_mask_entities.is_empty())
        {
            return Ok(None);
        }
        let mut overrides = self
            .state
            .bodies
            .iter()
            .filter_map(|(&e, entry)| {
                let c = entry.collider.as_ref()?;
                let mask = filter.groups.is_none() && self.state.zero_mask_entities.contains(&e);
                if filter.exclude == Some(e)
                    || filter.exclude_entities.contains(&Some(e))
                    || (c.sensor && !filter.include_sensors)
                    || !(c.sensor || mask)
                {
                    return None;
                }
                Some((c, mask))
            })
            .peekable();
        if overrides.peek().is_none() {
            return Ok(None);
        }
        let unavailable = |_| PhysicsError3d::QueryUnavailable;
        let mut snapshot = baryx_3d::World3dSnapshot::default();
        self.storage
            .world()
            .capture_snapshot_read_only(&mut snapshot)
            .map_err(unavailable)?;
        let mut world = World3d::new();
        world.restore_snapshot(&snapshot).map_err(unavailable)?;
        for (c, mask) in overrides {
            for &id in &c.shapes {
                if mask {
                    world
                        .set_shape_filter(id, CollisionFilter::ALL)
                        .map_err(unavailable)?;
                }
                if c.sensor {
                    world.set_shape_sensor(id, false).map_err(unavailable)?;
                }
            }
        }
        world.sync_queries().map_err(unavailable)?;
        Ok(Some(world))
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
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let filtered = self.character_query_world(filter)?;
        let view = filtered
            .as_ref()
            .unwrap_or(self.storage.world())
            .query_view()
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut sweep = self.validate_character_sweep(
            character,
            pose,
            displacement,
            delta,
            (qf, view),
            settings,
        )?;
        let primary = self.sweep_primary_motion(&mut sweep, pose, displacement, &include)?;
        self.apply_moving_platform_carry(&mut sweep, primary, &include)?;
        Ok((sweep.movement, sweep.pushes))
    }

    fn validate_character_sweep<'a>(
        &'a self,
        character: &'a crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        (qf, query_view): (QueryFilter3d<'a>, baryx_3d::QueryView3d<'a>),
        settings: Option<CharacterPush>,
    ) -> Result<CharacterSweep<'a>, PhysicsError3d> {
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
        Ok(CharacterSweep {
            bx_char,
            query_view,
            qf,
            seconds,
            dt,
            push,
            movement: Default::default(),
            pushes: Vec::new(),
            pushed_entities: EntityHashSet::default(),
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
        let up = bx_char.up;
        let config = bx_char.config;
        let dt = sweep.dt;
        let push = sweep.push;
        let movement = &mut sweep.movement;
        let pushes = &mut sweep.pushes;
        let pushed_entities = &mut sweep.pushed_entities;
        let allow_autostep = matches!(segment, Segment::Full | Segment::Horizontal);
        let allow_stick = matches!(segment, Segment::Full | Segment::Vertical);
        struct EntityFilterListener<'a, F: Fn(Entity) -> bool> {
            body_entities: &'a HashMap<BodyId, Entity>,
            include: &'a F,
            incident: HashMap<ShapeId, Vec3>,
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
                self.body_entities
                    .get(&contact.body)
                    .is_some_and(|&entity| (self.include)(entity))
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

        let exec_virtual = |walk_stairs: bool| -> Result<
            (CharacterVirtual3d, HashMap<ShapeId, Vec3>),
            PhysicsError3d,
        > {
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
            // Character settings outlive a query. Enforce the borrowed exclusions in the listener.
            char_settings.filter = QueryFilter3d {
                excluded_bodies: &[],
                ..seg_qf
            };

            let mut virtual_char = CharacterVirtual3d::new(char_settings, seg_tf.p)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            virtual_char
                .set_rotation(seg_tf.q)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            virtual_char
                .set_relative_velocity(to_bx_vec3(desired_vel))
                .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

            let mut listener = EntityFilterListener {
                body_entities: &self.state.body_entities,
                incident: HashMap::new(),
                up,
                slide_cos: config.min_slope_slide_angle.cos(),
                capture: push.is_some(),
                include: &|entity| {
                    seg_include(entity)
                        && self
                            .state
                            .bodies
                            .get(&entity)
                            .is_none_or(|b| !seg_qf.excluded_bodies.contains(&b.body_id))
                },
            };
            let mut commands = CommandBuffer3d::default();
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
                    &mut commands,
                )
                .map_err(|_| PhysicsError3d::InvalidDisplacement)?;
            Ok((virtual_char, listener.incident))
        };

        let want_autostep = allow_autostep && config.autostep.is_some();
        let exclude_dynamic_autostep =
            want_autostep && config.autostep.is_some_and(|s| !s.include_dynamic_bodies);

        let (virtual_char, incident) = if exclude_dynamic_autostep {
            let no_step = exec_virtual(false)?;
            let has_non_dynamic_block = no_step.0.active_contacts().iter().any(|c| {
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
                self.state
                    .body_entities
                    .get(&c.body)
                    .and_then(|e| self.state.bodies.get(e))
                    .is_some_and(|entry| entry.motion != RigidBodyMode::Dynamic)
            });
            if has_non_dynamic_block {
                let stepped = exec_virtual(true)?;
                let no_step_end = from_bx_vec3(no_step.0.position());
                let step_end = from_bx_vec3(stepped.0.position());
                let climbed = (step_end - no_step_end).dot(up) > 1.0e-3;
                if climbed {
                    let landing_pose = PhysicsPose3d::new(step_end, seg_pose.rotation);
                    let landed_on_dynamic = self
                        .probe_character_ground(
                            &sweep.query_view,
                            &bx_char.shape,
                            landing_pose,
                            up,
                            config,
                            seg_qf,
                            &seg_include,
                            None,
                        )?
                        .and_then(|(e, ..)| self.state.bodies.get(&e))
                        .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                        || stepped.0.active_contacts().iter().any(|c| {
                            !c.is_sensor
                                && c.had_collision
                                && from_bx_vec3(c.surface_normal).normalize_or_zero().dot(up)
                                    >= GROUND_DOT
                                && self
                                    .state
                                    .body_entities
                                    .get(&c.body)
                                    .and_then(|e| self.state.bodies.get(e))
                                    .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                        });
                    if landed_on_dynamic { no_step } else { stepped }
                } else {
                    stepped
                }
            } else {
                no_step
            }
        } else {
            exec_virtual(want_autostep)?
        };

        let end_pos = from_bx_vec3(virtual_char.position());
        let mut contacts: Vec<_> = virtual_char
            .active_contacts()
            .iter()
            .filter(|c| c.had_collision && !c.is_sensor)
            .collect();
        contacts.sort_unstable_by(HitRank::by(|c: &&CharacterContact<BxVec3, BxVec3>| {
            let entity = self.state.body_entities.get(&c.body).copied();
            HitRank {
                distance: c.separation,
                quality: from_bx_vec3(c.surface_normal).dot(up),
                order: entity.map(|e| (self.entity_order(e), e)),
                part: entity.map_or(c.subshape, |e| self.shape_part_index(e, c.shape)),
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
        for c in contacts {
            movement.collision_count += 1;
            let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
            let entity = self.state.body_entities.get(&c.body).copied();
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
        let up = bx_char.up;
        let config = bx_char.config;
        let qf = sweep.qf;
        let starting_ground = self.probe_character_ground(
            &sweep.query_view,
            &bx_char.shape,
            pose,
            up,
            config,
            qf,
            include,
            None,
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
                &bx_char.shape,
                end,
                up,
                config,
                qf,
                include,
                None,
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
                if let Some(support_entry) = self.state.bodies.get(&support_entity) {
                    let n = qf.excluded_bodies.len();
                    obstacles[..n].copy_from_slice(qf.excluded_bodies);
                    obstacles[n] = support_entry.body_id;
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
                    &bx_char.shape,
                    carried_end,
                    up,
                    config,
                    obstacles_qf,
                    &obstacles_include,
                    None,
                )?;
                if !taking_off {
                    let relative_end =
                        PhysicsPose3d::new(end.translation + carry - carry_disp, end.rotation);
                    if let Some(hit) = self.probe_character_ground(
                        &sweep.query_view,
                        &bx_char.shape,
                        relative_end,
                        up,
                        config,
                        qf,
                        include,
                        Some(support_entity),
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
