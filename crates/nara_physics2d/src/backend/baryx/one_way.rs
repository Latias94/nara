use super::*;

pub(super) fn one_way_world_outward(body_tf: Transform2, ow: OneWayCollider2d) -> Vec2 {
    from_bx_vec2(body_tf.q.rotate(to_bx_vec2(ow.normal.normalize_or_zero()))).normalize_or_zero()
}

// Owner, body transform, shape transform, geometry, platform policy.
pub(super) type OneWayShape = (
    Entity,
    Transform2,
    Transform2,
    Shape2d,
    Option<OneWayCollider2d>,
);

#[derive(Default)]
pub(super) struct BaryxOneWayHooks {
    pub(super) shapes: HashMap<ShapeId, OneWayShape>,
    pub(super) body_vels: HashMap<BodyId, (Vec2, f32, Vec2)>,
    pub(super) explicit_ignored: BTreeSet<(Entity, Entity)>,
    pub(super) inv_ppm: f32,
}

impl BaryxOneWayHooks {
    fn velocity_at(&self, body: BodyId, point: Vec2) -> Vec2 {
        let Some(&(lin, ang, pos)) = self.body_vels.get(&body) else {
            return Vec2::ZERO;
        };
        let r = point - pos;
        lin + Vec2::new(-ang * r.y, ang * r.x)
    }

    fn evaluate_pair(
        &self,
        pair: ContactContext2d,
        out: &mut SolverContact2d,
        latch: &mut u64,
        allow_latch: bool,
    ) {
        let (Some(info_a), Some(info_b)) = (self.shapes.get(&pair.a.0), self.shapes.get(&pair.b.0))
        else {
            return;
        };
        if Self::suppresses(
            pair,
            [info_a, info_b],
            latch,
            allow_latch,
            self.inv_ppm,
            &self.explicit_ignored,
            |body, point| self.velocity_at(body, point),
        ) {
            out.enabled = false;
        }
    }

    pub(super) fn suppresses(
        pair: ContactContext2d,
        [info_a, info_b]: [&OneWayShape; 2],
        latch: &mut u64,
        allow_latch: bool,
        inv_ppm: f32,
        ignored: &BTreeSet<(Entity, Entity)>,
        velocity_at: impl Fn(BodyId, Vec2) -> Vec2,
    ) -> bool {
        let mut suppress = false;
        for (plat_info, plat_body, mov_info, mov_body, sign) in [
            (info_a, pair.a.1, info_b, pair.b.1, 1.0_f32),
            (info_b, pair.b.1, info_a, pair.a.1, -1.0_f32),
        ] {
            let Some(ow) = plat_info.4 else {
                continue;
            };
            let plat_ent = plat_info.0;
            let mov_ent = mov_info.0;
            if ignored.contains(&(mov_ent, plat_ent)) || *latch == 2 {
                if allow_latch {
                    *latch = 2;
                }
                suppress = true;
                continue;
            }
            if *latch == 1 {
                suppress = true;
                continue;
            }
            let outward = one_way_world_outward(plat_info.1, ow);
            if outward == Vec2::ZERO {
                continue;
            }
            let contact_n = from_bx_vec2(pair.normal) * sign;
            let faces = contact_n.dot(outward) >= FRAC_1_SQRT_2;

            if pair.continuous {
                if !faces {
                    suppress = true;
                }
                continue;
            }

            let m = collide_shapes_2d(&plat_info.3, plat_info.2, &mov_info.3, mov_info.2, 0.1);
            let touching = m.points().iter().any(|p| p.separation <= 0.0);

            if *latch == 3 {
                // Already supported from above on a prior tick; preserve support through
                // platform rotations unless actively separating upward.
                let pt = m
                    .points()
                    .first()
                    .map_or(from_bx_vec2(mov_info.2.p), |p| from_bx_vec2(p.point));
                let rel_speed =
                    (velocity_at(mov_body, pt) - velocity_at(plat_body, pt)).dot(outward);
                if rel_speed > 1.0e-5 {
                    if allow_latch {
                        *latch = 0;
                    }
                    suppress = true;
                }
                continue;
            }

            let mov_bounds = mov_info.3.compute_aabb(mov_info.2);
            let mov_center = from_bx_vec2((mov_bounds.min + mov_bounds.max) * 0.5);
            let surf_tol = ow.surface_tolerance * inv_ppm;
            let mut front = false;
            let mut approaching = false;
            if faces {
                if m.points().is_empty() {
                    let plat_top = shape_support_point_2d(&plat_info.3, plat_info.2, outward);
                    if (mov_center - plat_top).dot(outward) >= -surf_tol {
                        front = true;
                        let rel_speed = (velocity_at(mov_body, plat_top)
                            - velocity_at(plat_body, plat_top))
                        .dot(outward);
                        approaching = rel_speed <= 1.0e-5;
                    }
                } else {
                    for p in m.points() {
                        let plat_pt =
                            from_bx_vec2(plat_info.2.p + plat_info.2.q.rotate(p.local_anchor_a));
                        if (mov_center - plat_pt).dot(outward) >= -surf_tol
                            || p.separation >= -surf_tol
                        {
                            front = true;
                            let rel_speed = (velocity_at(mov_body, plat_pt)
                                - velocity_at(plat_body, plat_pt))
                            .dot(outward);
                            approaching |= rel_speed <= 1.0e-5;
                        }
                    }
                }
            }
            if !front {
                if allow_latch && touching {
                    *latch = 1;
                }
                suppress = true;
            } else if approaching {
                if allow_latch && touching {
                    *latch = 3;
                }
            } else {
                suppress = true;
            }
        }
        suppress
    }
}

impl PhysicsHooks2d for BaryxOneWayHooks {
    fn modify_solver_contacts(&self, pair: ContactContext2d, out: &mut SolverContact2d) {
        if pair.continuous {
            let mut latch = out.latch_state;
            self.evaluate_pair(pair, out, &mut latch, false);
        }
    }

    fn ordered_pre_solve(
        &self,
        pair: ContactContext2d,
        out: &mut SolverContact2d,
        latch: &mut u64,
    ) {
        self.evaluate_pair(pair, out, latch, true);
    }
}

#[derive(Clone, Default)]
pub(super) struct BaryxCharPassage {
    pub(super) explicit: bool,
    pub(super) natural: BTreeSet<usize>,
}

impl BaryxWorld2d {
    pub(super) fn retire_one_way_platform_state(
        solver_passages: &mut BTreeSet<(Entity, Entity)>,
        one_way_passages: &mut BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
        one_way_exits: &mut BTreeSet<(Entity, Entity)>,
        platform: Entity,
    ) {
        let mut solver_ended = Vec::new();
        solver_passages.retain(|&(owner, plat)| {
            if plat == platform {
                solver_ended.push((owner, plat));
                false
            } else {
                true
            }
        });
        one_way_exits.extend(solver_ended);
        for (&owner, platforms) in one_way_passages.iter_mut() {
            if let Some(p) = platforms.remove(&platform)
                && p.explicit
            {
                one_way_exits.insert((owner, platform));
            }
        }
        one_way_passages.retain(|_, m| !m.is_empty());
    }

    pub(super) fn retire_one_way_platform(&mut self, platform: Entity) {
        Self::retire_one_way_platform_state(
            &mut self.state.solver_passages,
            &mut self.state.one_way_passages,
            &mut self.state.one_way_exits,
            platform,
        );
    }

    pub(super) fn entities_overlap_2d(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.state.bodies.get(&a), self.state.bodies.get(&b)) else {
            return false;
        };
        if ea.parked || eb.parked {
            return false;
        }
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        let Some(tf_a) = self.storage.world().body_transform(ea.body_id) else {
            return false;
        };
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Include,
            ..QueryFilter2d::ALL
        };
        let mut hits = Vec::new();
        for mounted_a in &ca.shapes {
            let Some(desc_a) = self.storage.world().shape(mounted_a.id) else {
                continue;
            };
            hits.clear();
            let world_a = compose_tf2(tf_a, desc_a.local_transform);
            let (query_shape, _) = castable_shape_2d(&desc_a.shape);
            if self
                .storage
                .world()
                .overlap_shape(&query_shape, world_a, qf, &mut hits)
                .is_ok()
                && hits
                    .iter()
                    .any(|sid| cb.shapes.iter().any(|m| m.id == *sid))
            {
                return true;
            }
        }
        false
    }

    pub(super) fn entity_crossed_platform_2d(
        &self,
        body: Entity,
        platform: Entity,
        pre_tf: Transform2,
    ) -> bool {
        let (Some(eb), Some(ep)) = (
            self.state.bodies.get(&body),
            self.state.bodies.get(&platform),
        ) else {
            return false;
        };
        if eb.parked || ep.parked {
            return false;
        }
        let Some(cb) = eb.collider.as_ref() else {
            return false;
        };
        let Some(post_tf) = self.storage.world().body_transform(eb.body_id) else {
            return false;
        };
        let delta = post_tf.p - pre_tf.p;
        if delta.x * delta.x + delta.y * delta.y <= 0.0 {
            return false;
        }
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        for mounted in &cb.shapes {
            let Some(desc) = self.storage.world().shape(mounted.id) else {
                continue;
            };
            let (cast_shape, _) = castable_shape_2d(&desc.shape);
            let start = compose_tf2(pre_tf, desc.local_transform);
            if let Ok(Some(hit)) =
                self.storage
                    .world()
                    .cast_shape_with_collector(&cast_shape, start, delta, qf, |h| {
                        h.body == ep.body_id
                            && matches!(
                                h.status,
                                ShapeCastStatus2d::Hit | ShapeCastStatus2d::InitialOverlap
                            )
                    })
                && hit.fraction < 1.0 - 1.0e-3
            {
                // Verify we are actually past the platform and not merely arriving tangent at t≈1.
                let end = compose_tf2(post_tf, desc.local_transform);
                let mut end_contacts = Vec::new();
                let still_touching = self
                    .storage
                    .world()
                    .collide_shape(&cast_shape, end, 1.0e-3, qf, &mut end_contacts)
                    .is_ok()
                    && end_contacts.iter().any(|c| c.body == ep.body_id);
                if !still_touching {
                    return true;
                }
            }
        }
        false
    }

    // ---- Character Controllers (Top-Down & Platformer) ----

    pub(super) fn is_one_way_entity(&self, entity: Entity) -> bool {
        self.state
            .bodies
            .get(&entity)
            .and_then(|e| e.collider.as_ref())
            .is_some_and(|c| c.one_way.is_some())
    }

    pub(super) fn has_one_way_surfaces(&self) -> bool {
        self.state
            .bodies
            .values()
            .any(|e| !e.parked && e.collider.as_ref().is_some_and(|c| c.one_way.is_some()))
    }

    pub(super) fn shape_overlaps_body_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        target_body: BodyId,
        target_shape: Option<ShapeId>,
    ) -> bool {
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        let mut hits = Vec::new();
        for part in &shape.parts {
            let (qpart, _) = castable_shape_2d(part);
            hits.clear();
            if self
                .storage
                .world()
                .overlap_shape(&qpart, tf, qf, &mut hits)
                .is_ok()
            {
                for &sid in &hits {
                    if let Some(ts) = target_shape {
                        if sid == ts {
                            return true;
                        }
                    } else if self
                        .state
                        .shape_entities
                        .get(&sid)
                        .and_then(|e| self.state.bodies.get(e))
                        .is_some_and(|b| b.body_id == target_body)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(super) fn shape_ignores_one_way_sweep(
        &self,
        owner: Option<Entity>,
        pass: Option<&OneWayPassThrough2d>,
        platform: Entity,
        platform_body: BodyId,
        shape: &BaryxShape2d,
        pose: Transform2,
    ) -> bool {
        if pass.is_some_and(|p| p.ignores(platform)) {
            return true;
        }
        owner.is_some_and(|e| {
            self.state
                .one_way_passages
                .get(&e)
                .and_then(|m| m.get(&platform))
                .is_some_and(|p| {
                    p.explicit && self.shape_overlaps_body_2d(shape, pose, platform_body, None)
                })
        })
    }

    pub(super) fn shape_ignores_one_way_part(
        &self,
        owner: Option<Entity>,
        platform: Entity,
        part_index: usize,
    ) -> bool {
        owner.is_some_and(|e| {
            self.state
                .one_way_passages
                .get(&e)
                .and_then(|m| m.get(&platform))
                .is_some_and(|p| p.natural.contains(&part_index))
        })
    }

    pub(super) fn cast_one_way_2d(
        &self,
        ctx: character::CharacterSweepCtx2d<'_>,
        tf: Transform2,
        direction: Vec2,
        max_toi: f32,
        margin: f32,
        require_ground_normal: bool,
    ) -> Option<BaryxGroundHit2d> {
        let character::CharacterSweepCtx2d {
            shape,
            up,
            qf,
            filter,
            pass,
            exclude_body,
            exclude_dynamic,
            only_body,
            ..
        } = ctx;
        if !ctx.one_way || max_toi <= 0.0 {
            return None;
        }
        let dir_len = direction.length();
        if dir_len <= 0.0 {
            return None;
        }
        let motion_eps = dir_len * ONE_WAY_EPSILON;
        let eps = margin.min(ONE_WAY_EPSILON);
        let end_tf = Transform2 {
            p: tf.p + to_bx_vec2(direction * max_toi),
            q: tf.q,
        };
        let b0 = shape.compute_aabb(tf);
        let b1 = shape.compute_aabb(end_tf);
        let pad = margin + eps + 1.0e-3;
        let inv_ppm = self.inv_ppm();
        let search = Aabb2 {
            min: BxVec2::new(b0.min.x.min(b1.min.x) - pad, b0.min.y.min(b1.min.y) - pad),
            max: BxVec2::new(b0.max.x.max(b1.max.x) + pad, b0.max.y.max(b1.max.y) + pad),
        };
        let mut candidates = Vec::new();
        self.storage
            .world()
            .query_aabb(search, qf, &mut candidates)
            .ok()?;
        let mut best: Option<BaryxGroundHit2d> = None;

        for sid in candidates {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            if filter.owner == Some(entity) || !filter.query.includes_entity(entity) {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            if entry.parked || exclude_body == Some(entry.body_id) {
                continue;
            }
            if only_body.is_some_and(|b| b != entry.body_id) {
                continue;
            }
            if exclude_dynamic && entry.motion == RigidBodyMode::Dynamic {
                continue;
            }
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            if self.shape_ignores_one_way_sweep(
                filter.owner,
                pass,
                entity,
                entry.body_id,
                shape,
                tf,
            ) {
                continue;
            }
            let part_index = col
                .shapes
                .iter()
                .find(|m| m.id == sid)
                .map_or(0, |m| m.part_index);
            if self.shape_ignores_one_way_part(filter.owner, entity, part_index)
                && self.shape_overlaps_body_2d(shape, tf, entry.body_id, Some(sid))
            {
                continue;
            }
            let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let Some(shape_desc) = self.storage.world().shape(sid) else {
                continue;
            };
            let part_world_tf = compose_tf2(body_tf, shape_desc.local_transform);
            let outward = one_way_world_outward(body_tf, ow);
            if outward == Vec2::ZERO || direction.dot(outward) > motion_eps {
                continue;
            }

            let feet = shape_extrema_support_2d(shape, tf, -outward);
            let part_top = shape_support_point_2d(&shape_desc.shape, part_world_tf, outward);
            let height = (feet - part_top).dot(outward);
            if height >= -eps && direction.dot(outward) >= -motion_eps {
                continue;
            }

            let surf_tol = ow.surface_tolerance * inv_ppm;
            // Check shallow initial overlap against this one-way part using surface_tolerance.
            let mut candidate_hit: Option<BaryxGroundHit2d> = None;
            let mut overlap_blocked = false;
            if height < -eps {
                let mut contacts = Vec::new();
                for char_part in &shape.parts {
                    let (base_part, _) = castable_shape_2d(char_part);
                    contacts.clear();
                    if self
                        .storage
                        .world()
                        .collide_shape(&base_part, tf, 0.0, qf, &mut contacts)
                        .is_ok()
                        && let Some(c) = contacts
                            .iter()
                            .find(|c| c.shape == sid && c.separation <= 0.0)
                    {
                        if c.separation < -surf_tol {
                            overlap_blocked = true;
                            break;
                        }
                        let n = from_bx_vec2(c.contact_normal).normalize_or_zero();
                        if n != Vec2::ZERO {
                            candidate_hit = Some(BaryxGroundHit2d {
                                entity,
                                body_id: entry.body_id,
                                shape_id: sid,
                                toi: 0.0,
                                normal: n,
                                point: from_bx_vec2(c.witness_target),
                                rise_to_top: (margin - height).max(0.0),
                                outward,
                            });
                        }
                    }
                }
            }
            if overlap_blocked {
                continue;
            }
            if candidate_hit.is_none() {
                let disp = to_bx_vec2(direction * max_toi);
                for char_part in &shape.parts {
                    let inflated = Self::inflated_shape_2d(char_part, margin);
                    if let Ok(Some(h)) = self.storage.world().cast_shape_with_collector(
                        &inflated,
                        tf,
                        disp,
                        qf,
                        |h| {
                            h.shape == sid
                                && matches!(
                                    h.status,
                                    ShapeCastStatus2d::Hit
                                        | ShapeCastStatus2d::InitialOverlap
                                        | ShapeCastStatus2d::ZeroMotion
                                )
                        },
                    ) {
                        let toi = (h.fraction * max_toi).clamp(0.0, max_toi);
                        let mut n = from_bx_vec2(h.surface_normal).normalize_or_zero();
                        if n == Vec2::ZERO {
                            let hit_tf = Transform2 {
                                p: tf.p + to_bx_vec2(direction * toi),
                                q: tf.q,
                            };
                            let (base_part, _) = castable_shape_2d(char_part);
                            let mut contacts = Vec::new();
                            if self
                                .storage
                                .world()
                                .collide_shape(
                                    &base_part,
                                    hit_tf,
                                    margin + 2.0e-3,
                                    qf,
                                    &mut contacts,
                                )
                                .is_ok()
                                && let Some(c) = contacts.iter().find(|c| c.shape == sid)
                            {
                                n = from_bx_vec2(c.contact_normal).normalize_or_zero();
                            }
                        }
                        // If inflated cast started overlapping (within margin), double check that raw
                        // shapes aren't penetrating deeper than surface_tolerance!
                        if matches!(h.status, ShapeCastStatus2d::InitialOverlap) {
                            let (base_part, _) = castable_shape_2d(char_part);
                            let mut contacts = Vec::new();
                            if self
                                .storage
                                .world()
                                .collide_shape(&base_part, tf, 0.0, qf, &mut contacts)
                                .is_ok()
                                && contacts
                                    .iter()
                                    .any(|c| c.shape == sid && c.separation < -surf_tol)
                            {
                                continue;
                            }
                        }
                        if n != Vec2::ZERO {
                            let rise = (margin - height - direction.dot(outward) * toi).max(0.0);
                            let hit = BaryxGroundHit2d {
                                entity,
                                body_id: entry.body_id,
                                shape_id: sid,
                                toi,
                                normal: n,
                                point: from_bx_vec2(h.witness_target),
                                rise_to_top: rise,
                                outward,
                            };
                            if candidate_hit.is_none_or(|prev| hit.toi < prev.toi) {
                                candidate_hit = Some(hit);
                            }
                        }
                    }
                }
            }
            if let Some(hit) = candidate_hit
                && hit.normal.dot(outward) >= FRAC_1_SQRT_2
                && hit.normal.dot(direction) < -motion_eps
                && (!require_ground_normal || hit.normal.dot(up) >= GROUND_DOT)
                && best.is_none_or(|old| {
                    self.character_hit_rank(hit.entity, hit.shape_id, hit.toi)
                        .compare(&self.character_hit_rank(old.entity, old.shape_id, old.toi))
                        .is_lt()
                })
            {
                best = Some(hit);
            }
        }
        best
    }

    pub(super) fn track_character_passages_2d(
        &mut self,
        shape: &BaryxShape2d,
        path: &[Transform2],
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) {
        let Some(owner) = filter.owner else { return };
        let (Some(&start), Some(&end)) = (path.first(), path.last()) else {
            self.state.one_way_passages.remove(&owner);
            return;
        };
        let mut excluded = [BodyId::default(); 4];
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query, &mut excluded)
        };
        let mut active: BTreeMap<Entity, BaryxCharPassage> = BTreeMap::new();
        let mut exited: BTreeSet<(Entity, Entity)> = BTreeSet::new();

        // Check all one-way platforms overlapping `end`.
        let mut overlap_shapes = Vec::new();
        for part in &shape.parts {
            let (qpart, _) = castable_shape_2d(part);
            let mut buf = Vec::new();
            if self
                .storage
                .world()
                .overlap_shape(&qpart, end, qf, &mut buf)
                .is_ok()
            {
                overlap_shapes.extend(buf);
            }
        }
        overlap_shapes.sort_unstable_by_key(|s| (s.index, s.generation));
        overlap_shapes.dedup();
        for sid in overlap_shapes {
            let Some(&platform) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            if platform == owner || !filter.query.includes_entity(platform) {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&platform) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            let explicit = self.shape_ignores_one_way_sweep(
                Some(owner),
                pass,
                platform,
                entry.body_id,
                shape,
                start,
            );
            let part_idx = col
                .shapes
                .iter()
                .find(|m| m.id == sid)
                .map_or(0, |m| m.part_index);
            let passage = active.entry(platform).or_default();
            if explicit {
                passage.explicit = true;
            } else {
                let latched = self.shape_ignores_one_way_part(Some(owner), platform, part_idx)
                    && self.shape_overlaps_body_2d(shape, start, entry.body_id, Some(sid));
                let body_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or_default();
                let outward = one_way_world_outward(body_tf, ow);
                let surf_tol = ow.surface_tolerance * self.inv_ppm();
                let mut started_supported = false;
                for char_part in &shape.parts {
                    let (qpart, _) = castable_shape_2d(char_part);
                    let mut contacts = Vec::new();
                    if self
                        .storage
                        .world()
                        .collide_shape(&qpart, start, surf_tol, qf, &mut contacts)
                        .is_ok()
                        && contacts.iter().any(|c| {
                            c.shape == sid
                                && from_bx_vec2(c.contact_normal)
                                    .normalize_or_zero()
                                    .dot(outward)
                                    >= FRAC_1_SQRT_2
                                && c.separation >= -surf_tol
                        })
                    {
                        started_supported = true;
                        break;
                    }
                }
                if latched || !started_supported {
                    passage.natural.insert(part_idx);
                }
            }
        }
        active.retain(|_, p| p.explicit || !p.natural.is_empty());

        if let Some(pass) = pass {
            for &platform in &pass.ignored_platforms {
                if active.contains_key(&platform) {
                    continue;
                }
                let Some(entry) = self.state.bodies.get(&platform) else {
                    continue;
                };
                if entry.collider.as_ref().is_none_or(|c| c.one_way.is_none()) {
                    continue;
                }
                let crossed = self.shape_overlaps_body_2d(shape, start, entry.body_id, None)
                    || path.windows(2).any(|w| {
                        let d = w[1].p - w[0].p;
                        if d.x * d.x + d.y * d.y <= 0.0 {
                            return false;
                        }
                        shape.parts.iter().any(|part| {
                            let (qpart, _) = castable_shape_2d(part);
                            self.storage
                                .world()
                                .cast_shape_with_collector(&qpart, w[0], d, qf, |h| {
                                    h.body == entry.body_id
                                })
                                .ok()
                                .flatten()
                                .is_some()
                        })
                    });
                if crossed {
                    exited.insert((owner, platform));
                }
            }
        }
        if let Some(previous) = self.state.one_way_passages.remove(&owner) {
            for (platform, passage) in previous {
                if passage.explicit && !active.get(&platform).is_some_and(|next| next.explicit) {
                    exited.insert((owner, platform));
                }
            }
        }
        self.state.one_way_exits.extend(exited);
        if !active.is_empty() {
            self.state.one_way_passages.insert(owner, active);
        }
    }
}
