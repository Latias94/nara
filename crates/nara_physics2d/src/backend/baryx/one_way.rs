use super::*;

pub(super) fn one_way_world_outward(body_tf: Transform2, ow: OneWayCollider2d) -> Vec2 {
    let Ok(surface) = ow.surface() else {
        return Vec2::ZERO;
    };
    from_bx_vec2(body_tf.q.rotate(to_bx_vec2(surface.normal))).normalize_or_zero()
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
    pub(super) ignored: DropThroughPolicy,
    pub(super) inv_ppm: f32,
}

/// Solver callbacks cannot borrow ECS queries. Store timed requests once per mover.
#[derive(Default)]
pub(super) struct DropThroughPolicy {
    timed: EntityHashSet,
    pairs: BTreeSet<(Entity, Entity)>,
}

impl DropThroughPolicy {
    pub(super) fn reset(&mut self, passages: &BTreeSet<(Entity, Entity)>) {
        self.timed.clear();
        self.pairs.clone_from(passages);
    }

    pub(super) fn register(&mut self, mover: Entity, pass: &OneWayPassThrough2d) {
        if pass.remaining_seconds.is_finite() && pass.remaining_seconds > 0.0 {
            self.timed.insert(mover);
        } else {
            self.pairs.extend(
                pass.ignored_platforms
                    .iter()
                    .map(|&platform| (mover, platform)),
            );
        }
    }

    pub(super) fn ignores(&self, mover: Entity, platform: Entity) -> bool {
        self.timed.contains(&mover) || self.pairs.contains(&(mover, platform))
    }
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
            |a, b| self.ignored.ignores(a, b),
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
        ignored: impl Fn(Entity, Entity) -> bool,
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
            if ignored(mov_ent, plat_ent) || *latch == 2 {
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

// Interpolate both body pivots. A fixture's local offset rotates about the pivot,
// including when a platform turns without changing its world position.
#[derive(Clone, Copy)]
struct RelativeSweep {
    start: Transform2,
    end: Transform2,
}

impl RelativeSweep {
    fn crossed(self, shape: &ShapeDesc2d, platform: Self, target: &ShapeDesc2d) -> bool {
        let (query, _) = castable_shape_2d(&shape.shape);
        let relative = (self.end.p - self.start.p) - (platform.end.p - platform.start.p);
        let offset = baryx_2d::DVec2::new(
            f64::from(platform.start.p.x) - f64::from(self.start.p.x),
            f64::from(platform.start.p.y) - f64::from(self.start.p.y),
        );
        // Baryx takes arms expressed in each fixture's frame, not in body axes.
        let local = shape.local_transform;
        let other = target.local_transform;
        baryx_2d::geom::cast_relative_2d(
            &query,
            Transform2 {
                p: self.start.p,
                q: self.start.q * local.q,
            },
            local.q.inv_rotate(local.p),
            relative,
            shortest_angle_diff(self.start.q, self.end.q),
            &target.shape,
            offset,
            platform.start.q * other.q,
            other.q.inv_rotate(other.p),
            shortest_angle_diff(platform.start.q, platform.end.q),
            1.0,
            64,
        )
        .is_some_and(|hit| {
            matches!(
                hit.status,
                ShapeCastStatus2d::Hit | ShapeCastStatus2d::InitialOverlap
            ) && hit.fraction < 1.0
                && collide_shapes_2d(
                    &query,
                    compose_tf2(self.end, local),
                    &target.shape,
                    compose_tf2(platform.end, other),
                    1.0e-3,
                )
                .points()
                .is_empty()
        })
    }
}

struct PassageBody<'a> {
    pose: Transform2,
    parts: &'a [super::sync::BaryxMountedShape],
}

impl BaryxWorld2d {
    pub(super) fn retire_one_way_platform_state(
        solver_passages: &mut BTreeSet<(Entity, Entity)>,
        one_way_passages: &mut BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
        one_way_exits: &mut BTreeSet<(Entity, Entity)>,
        platform: Entity,
    ) {
        solver_passages.retain(|&pair| {
            if pair.1 == platform {
                one_way_exits.insert(pair);
            }
            pair.1 != platform
        });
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

    fn solver_passage_pair(&self, body: Entity, platform: Entity) -> Option<[PassageBody<'_>; 2]> {
        let mover = self.state.bodies.get(&body)?;
        let target = self.state.bodies.get(&platform)?;
        let a = mover.collider.as_ref()?;
        let b = target.collider.as_ref()?;
        if mover.parked
            || target.parked
            || a.sensor
            || b.sensor
            || b.one_way.is_none()
            || !a.groups.interacts_with(b.groups)
        {
            return None;
        }
        let world = self.storage.world();
        Some([
            PassageBody {
                pose: world.body_transform(mover.body_id)?,
                parts: &a.shapes,
            },
            PassageBody {
                pose: world.body_transform(target.body_id)?,
                parts: &b.shapes,
            },
        ])
    }

    pub(super) fn entities_overlap_2d(&self, body: Entity, platform: Entity) -> bool {
        let Some([a, b]) = self.solver_passage_pair(body, platform) else {
            return false;
        };
        let world = self.storage.world();
        a.parts.iter().any(|part| {
            let Some(query) = world.shape(part.id) else {
                return false;
            };
            let (base, _) = castable_shape_2d(&query.shape);
            let pose = compose_tf2(a.pose, query.local_transform);
            b.parts.iter().any(|part| {
                world.shape(part.id).is_some_and(|fixture| {
                    baryx_2d::geom::overlap_shape_2d(
                        &base,
                        pose,
                        &fixture.shape,
                        compose_tf2(b.pose, fixture.local_transform),
                        SimdMode::Auto,
                    )
                })
            })
        })
    }

    pub(super) fn entity_crossed_platform_2d(
        &self,
        body: Entity,
        platform: Entity,
        pre_tf: Transform2,
    ) -> bool {
        let Some([cb, cp]) = self.solver_passage_pair(body, platform) else {
            return false;
        };
        let world = self.storage.world();
        let motion = RelativeSweep {
            start: pre_tf,
            end: cb.pose,
        };
        cp.parts.iter().any(|mounted| {
            // These are the exact poses seen by the pre-solve hooks before integration.
            let Some(&(_, start, ..)) = self.scratch.hooks.shapes.get(&mounted.id) else {
                return false;
            };
            let Some(target) = world.shape(mounted.id) else {
                return false;
            };
            let platform = RelativeSweep {
                start,
                end: cp.pose,
            };
            cb.parts.iter().any(|body_part| {
                world
                    .shape(body_part.id)
                    .is_some_and(|shape| motion.crossed(&shape, platform, &target))
            })
        })
    }

    // ---- Character Controllers (Top-Down & Platformer) ----

    #[cfg(test)]
    pub(crate) fn has_character_passage(&self, entity: Entity) -> bool {
        self.state.one_way_passages.contains_key(&entity)
    }

    pub(super) fn is_one_way_entity(&self, entity: Entity) -> bool {
        self.state.one_way_platforms.contains(&entity)
    }

    pub(super) fn has_one_way_surfaces(&self) -> bool {
        !self.state.one_way_platforms.is_empty()
    }

    // Direct checks bypass the BVH, so apply the caller's complete filter before
    // testing a named platform (including an overlap at the start of a drop).
    fn shape_overlaps_body_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        filter: crate::query::QueryPolicy,
        platform: Entity,
        target_shape: Option<ShapeId>,
    ) -> bool {
        let Some(entry) = filter.baryx_target(self, platform) else {
            return false;
        };
        let Some(col) = &entry.collider else {
            return false;
        };
        let world = self.storage.world();
        let Some(body_tf) = world.body_transform(entry.body_id) else {
            return false;
        };
        col.shapes.iter().any(|part| {
            if target_shape.is_some_and(|id| id != part.id) {
                return false;
            }
            let Some(target) = world.shape(part.id) else {
                return false;
            };
            let target_tf = compose_tf2(body_tf, target.local_transform);
            shape.parts.iter().any(|part| {
                let (base, _) = castable_shape_2d(part);
                baryx_2d::geom::overlap_shape_2d(
                    &base,
                    tf,
                    &target.shape,
                    target_tf,
                    SimdMode::Auto,
                )
            })
        })
    }

    pub(super) fn shape_ignores_one_way_sweep(
        &self,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
        platform: Entity,
        shape: &BaryxShape2d,
        pose: Transform2,
    ) -> bool {
        if pass.is_some_and(|p| p.ignores(platform)) {
            return true;
        }
        filter.owner.is_some_and(|e| {
            self.state
                .one_way_passages
                .get(&e)
                .and_then(|m| m.get(&platform))
                .is_some_and(|p| {
                    p.explicit && self.shape_overlaps_body_2d(shape, pose, filter, platform, None)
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
    ) -> Result<Option<BaryxGroundHit2d>, PhysicsError2d> {
        let character::CharacterSweepCtx2d {
            shape,
            up,
            qf,
            filter,
            pass,
            ..
        } = ctx;
        if !ctx.one_way || max_toi <= 0.0 {
            return Ok(None);
        }
        let dir_len = direction.length();
        if dir_len <= 0.0 {
            return Ok(None);
        }
        let motion_eps = dir_len * ONE_WAY_EPSILON;
        let eps = ctx.config.one_way_epsilon(1.0);
        let end_tf = Transform2 {
            p: tf.p + to_bx_vec2(direction * max_toi),
            q: tf.q,
        };
        let b0 = shape.bounds_at(tf)?;
        let b1 = shape.bounds_at(end_tf)?;
        let pad = margin + eps + 1.0e-3;
        let inv_ppm = self.inv_ppm();
        let search = Aabb2 {
            min: BxVec2::new(b0.min.x.min(b1.min.x) - pad, b0.min.y.min(b1.min.y) - pad),
            max: BxVec2::new(b0.max.x.max(b1.max.x) + pad, b0.max.y.max(b1.max.y) + pad),
        };
        if !search.min.is_finite()
            || !search.max.is_finite()
            || !nara_physics::has_finite_squared_length((direction * max_toi).to_array())
        {
            return Err(PhysicsError2d::InvalidQueryBounds);
        }
        let mut candidates = Vec::new();
        self.storage
            .world()
            .query_aabb(search, qf, &mut candidates)
            .map_err(|_| PhysicsError2d::InvalidQueryBounds)?;
        candidates.extend(
            self.zero_mask_shapes(filter.query)
                .map(|(_, sid, _, _)| sid),
        );
        let mut best: Option<BaryxGroundHit2d> = None;

        for sid in candidates {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            let Some(entry) = ctx.target(self, entity) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            if self.shape_ignores_one_way_sweep(filter, pass, entity, shape, tf) {
                continue;
            }
            let part_index = col
                .shapes
                .iter()
                .find(|m| m.id == sid)
                .map_or(0, |m| m.part_index);
            if self.shape_ignores_one_way_part(filter.owner, entity, part_index)
                && self.shape_overlaps_body_2d(shape, tf, filter, entity, Some(sid))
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
            // The BVH already selected the target. Test just that fixture so masked
            // targets and compound parts use identical overlap and sweep geometry.
            let disp = to_bx_vec2(direction * max_toi);
            let mut candidate = None;
            for part in &shape.parts {
                let (base, _) = castable_shape_2d(part);
                let initial = collide_shapes_2d(&base, tf, &shape_desc.shape, part_world_tf, 0.0);
                let deepest = initial
                    .points()
                    .iter()
                    .min_by(|a, b| (a.separation + 0.0).total_cmp(&(b.separation + 0.0)));
                if deepest.is_some_and(|point| point.separation < -surf_tol) {
                    candidate = None;
                    break;
                }
                let (toi, normal, point) = if height < -eps
                    && let Some(point) = deepest
                {
                    (
                        0.,
                        -initial.normal,
                        part_world_tf.p + part_world_tf.q.rotate(point.local_anchor_b),
                    )
                } else {
                    let inflated = Self::inflated_shape_2d(part, margin);
                    let Some(hit) = cast_shape_2d(
                        &inflated,
                        tf,
                        disp,
                        &shape_desc.shape,
                        part_world_tf,
                        1.,
                        SimdMode::Auto,
                    )
                    .filter(|hit| {
                        matches!(
                            hit.status,
                            ShapeCastStatus2d::Hit
                                | ShapeCastStatus2d::InitialOverlap
                                | ShapeCastStatus2d::ZeroMotion
                        )
                    }) else {
                        continue;
                    };
                    let normal = if hit.surface_normal == BxVec2::ZERO {
                        hit.contact_normal
                    } else {
                        hit.surface_normal
                    };
                    (hit.fraction * max_toi, normal, hit.witness_target)
                };
                let Some(normal) = from_bx_vec2(normal).try_normalize() else {
                    continue;
                };
                if normal.dot(outward) < FRAC_1_SQRT_2
                    || normal.dot(direction) >= -motion_eps
                    || (require_ground_normal && normal.dot(up) < GROUND_DOT)
                {
                    continue;
                }
                let hit = BaryxGroundHit2d {
                    entity,
                    body_id: entry.body_id,
                    shape_id: sid,
                    toi,
                    normal,
                    point: from_bx_vec2(point),
                    rise_to_top: (ctx.config.margin - height - direction.dot(outward) * toi)
                        .max(0.),
                    outward,
                };
                candidate = self.nearer_ground(up, candidate, Some(hit));
            }
            best = self.nearer_ground(up, best, candidate);
        }
        Ok(best)
    }

    pub(super) fn track_character_passages_2d(
        &mut self,
        shape: &BaryxShape2d,
        path: &[Transform2],
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) {
        let Some(owner) = filter.owner else { return };
        let (Some(&start), Some(&end)) = (path.first(), path.last()) else {
            self.state.one_way_passages.remove(&owner);
            return;
        };
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter.query, &mut excluded);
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
        for (entity, sid, target, target_tf) in self.zero_mask_shapes(filter.query) {
            if self.is_one_way_entity(entity)
                && shape.parts.iter().any(|part| {
                    let (base, _) = castable_shape_2d(part);
                    baryx_2d::geom::overlap_shape_2d(&base, end, &target, target_tf, SimdMode::Auto)
                })
            {
                overlap_shapes.push(sid);
            }
        }
        overlap_shapes.sort_unstable_by_key(|s| (s.index, s.generation));
        overlap_shapes.dedup();
        for sid in overlap_shapes {
            let Some(&platform) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            let Some(entry) = filter.baryx_target(self, platform) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            let explicit = self.shape_ignores_one_way_sweep(filter, pass, platform, shape, start);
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
                    && self.shape_overlaps_body_2d(shape, start, filter, platform, Some(sid));
                let body_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or_default();
                let outward = one_way_world_outward(body_tf, ow);
                let surf_tol = ow.surface_tolerance * self.inv_ppm();
                let Some(target) = self.storage.world().shape(sid) else {
                    continue;
                };
                let target_tf = compose_tf2(body_tf, target.local_transform);
                let started_supported = shape.parts.iter().any(|part| {
                    let (base, _) = castable_shape_2d(part);
                    let contact =
                        collide_shapes_2d(&base, start, &target.shape, target_tf, surf_tol);
                    (-from_bx_vec2(contact.normal))
                        .normalize_or_zero()
                        .dot(outward)
                        >= FRAC_1_SQRT_2
                        && contact
                            .points()
                            .iter()
                            .any(|point| point.separation >= -surf_tol)
                });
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
                let Some(entry) = filter.baryx_target(self, platform) else {
                    continue;
                };
                let Some(col) = entry.collider.as_ref().filter(|col| col.one_way.is_some()) else {
                    continue;
                };
                let world = self.storage.world();
                let Some(body_tf) = world.body_transform(entry.body_id) else {
                    continue;
                };
                let crossed = self.shape_overlaps_body_2d(shape, start, filter, platform, None)
                    || col.shapes.iter().any(|mounted| {
                        let Some(target) = world.shape(mounted.id) else {
                            return false;
                        };
                        let target_tf = compose_tf2(body_tf, target.local_transform);
                        path.windows(2).any(|segment| {
                            let delta = segment[1].p - segment[0].p;
                            delta != BxVec2::ZERO
                                && shape.parts.iter().any(|part| {
                                    let (base, _) = castable_shape_2d(part);
                                    cast_shape_2d(
                                        &base,
                                        segment[0],
                                        delta,
                                        &target.shape,
                                        target_tf,
                                        1.,
                                        SimdMode::Auto,
                                    )
                                    .is_some_and(|hit| {
                                        matches!(
                                            hit.status,
                                            ShapeCastStatus2d::Hit
                                                | ShapeCastStatus2d::InitialOverlap
                                        )
                                    })
                                })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(y: f32, angle: f32) -> Transform2 {
        Transform2 {
            p: BxVec2::new(0., y),
            q: Rot2::from_radians(angle),
        }
    }

    #[test]
    fn crossing_requires_relative_motion_and_tracks_both_rotating_fixtures() {
        let ball = ShapeDesc2d::new(Shape2d::Circle(Circle2d {
            center: BxVec2::ZERO,
            radius: 0.15,
        }));
        let mut platform = ShapeDesc2d::new(Shape2d::Box(Box2d {
            half_extents: BxVec2::new(1., 0.1),
        }));
        let stationary = RelativeSweep {
            start: pose(0., 0.),
            end: pose(0., 0.),
        };
        let rising = RelativeSweep {
            start: pose(-1., 0.),
            end: pose(1., 0.),
        };
        assert!(stationary.crossed(&ball, rising, &platform));
        let following = RelativeSweep {
            start: pose(0., 0.),
            end: pose(2., 0.),
        };
        assert!(!following.crossed(&ball, rising, &platform));
        let turn = RelativeSweep {
            start: pose(0., -1.),
            end: pose(0., 1.),
        };
        platform.local_transform.p = BxVec2::new(0.75, 0.);
        let mut offset_ball = ball;
        offset_ball.local_transform.p = BxVec2::new(0.75, 0.);
        assert!(stationary.crossed(&offset_ball, turn, &platform));
        assert!(turn.crossed(&offset_ball, stationary, &platform));
    }
}
