use super::*;

use crate::platformer::{project_tangent, slide_along_surface};

enum BaryxSweepResult2d {
    Complete {
        translation: Vec2,
        solid_grounded: bool,
    },
    Landed {
        translation: Vec2,
        remaining: Vec2,
        seconds_left: f32,
        hit: BaryxGroundHit2d,
    },
}

impl BaryxSweepResult2d {
    fn translation(&self) -> Vec2 {
        match *self {
            Self::Complete { translation, .. } | Self::Landed { translation, .. } => translation,
        }
    }
}

impl BaryxWorld2d {
    pub(super) fn cast_solid_2d(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        tf: Transform2,
        dir: Vec2,
        distance: f32,
        margin: f32,
        ground_only: bool,
    ) -> Result<Option<BaryxGroundHit2d>, PhysicsError2d> {
        if distance <= 0.0 {
            return Ok(None);
        }
        let disp = to_bx_vec2(dir * distance);
        if !nara_physics::has_finite_squared_length((dir * distance).to_array())
            || !(tf.p + disp).is_finite()
        {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        ctx.shape.validate_pose(tf)?;
        ctx.shape.validate_pose(Transform2 {
            p: tf.p + disp,
            ..tf
        })?;
        let mut best = None;
        let CharacterSweepCtx2d {
            shape,
            qf,
            filter,
            up,
            ..
        } = ctx;
        let mut contacts = Vec::new();
        let mut accepted: Vec<WorldShapeCastHit2d<BxVec2>> = Vec::new();
        let mut excluded_shapes: Vec<ShapeId> = Vec::new();
        let rank = |h: &WorldShapeCastHit2d<BxVec2>| {
            self.shape_hit_rank(
                self.state.body_entities[&h.body],
                h.shape,
                h.fraction,
                from_bx_vec2(h.surface_normal).normalize_or_zero().dot(up),
            )
        };
        for part in &shape.parts {
            let inflated = Self::inflated_shape_2d(part, margin);
            excluded_shapes.clear();
            // Recast only if exact separation changes a candidate into a non-support.
            // Keep seam welding in the native collector, including ties on compound parts.
            let mut rejected = 0;
            loop {
                accepted.clear();
                let mut initial_checked = false;
                let mut refinement_error = false;
                let hit = self
                    .storage
                    .world()
                    .cast_shape_with_collector(&inflated, tf, disp, qf, |h| {
                        if excluded_shapes.contains(&h.shape)
                            || !matches!(
                                h.status,
                                ShapeCastStatus2d::Hit
                                    | ShapeCastStatus2d::InitialOverlap
                                    | ShapeCastStatus2d::ZeroMotion
                            )
                        {
                            return false;
                        }
                        if !self
                            .state
                            .body_entities
                            .get(&h.body)
                            .is_some_and(|&e| ctx.solid(self, e))
                        {
                            return false;
                        }
                        // Skip non-blocking grazing contacts at t == 0 when moving tangent or away.
                        if matches!(
                            h.status,
                            ShapeCastStatus2d::InitialOverlap | ShapeCastStatus2d::ZeroMotion
                        ) || h.fraction <= 1.0e-6
                        {
                            let mut n = from_bx_vec2(h.surface_normal).normalize_or_zero();
                            if !initial_checked {
                                let (base_part, _) = castable_shape_2d(part);
                                contacts.clear();
                                initial_checked = true;
                                refinement_error = self
                                    .storage
                                    .world()
                                    .collide_shape(
                                        &base_part,
                                        tf,
                                        margin + 2.0e-3,
                                        qf,
                                        &mut contacts,
                                    )
                                    .is_err();
                            }
                            if let Some(c) = contacts.iter().find(|c| c.shape == h.shape) {
                                let refined = from_bx_vec2(c.contact_normal).normalize_or_zero();
                                if refined != Vec2::ZERO {
                                    n = refined;
                                }
                            }
                            if (n != Vec2::ZERO && dir.dot(n) >= -1.0e-4)
                                || (ground_only && n.dot(up) < GROUND_DOT)
                            {
                                return false;
                            }
                        } else if ground_only
                            && from_bx_vec2(h.surface_normal).normalize_or_zero().dot(up)
                                < GROUND_DOT
                        {
                            return false;
                        }
                        accepted.push(*h);
                        true
                    })
                    .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                if refinement_error {
                    return Err(PhysicsError2d::InvalidDisplacement);
                }
                if let Some(mut h) = hit {
                    // Only on exact fraction ties, re-query excluding the winner's shape so native
                    // internal-edge seam welding still rejects welded seams while preserving HitRank.
                    while accepted.iter().any(|cand| {
                        cand.fraction == h.fraction
                            && cand.shape != h.shape
                            && !excluded_shapes.contains(&cand.shape)
                            && rank(cand).compare(&rank(&h)).is_lt()
                    }) {
                        excluded_shapes.push(h.shape);
                        let next = self
                            .storage
                            .world()
                            .cast_shape_with_collector(&inflated, tf, disp, qf, |cand| {
                                !excluded_shapes.contains(&cand.shape)
                                    && accepted.iter().any(|prev| prev.shape == cand.shape)
                            })
                            .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                        let Some(next) = next else {
                            break;
                        };
                        if next.fraction != h.fraction {
                            break;
                        }
                        if rank(&next).compare(&rank(&h)).is_lt() {
                            h = next;
                        } else {
                            excluded_shapes.push(next.shape);
                        }
                    }
                    let toi = (h.fraction * distance).clamp(0.0, distance);
                    let mut normal = from_bx_vec2(h.surface_normal).normalize_or_zero();
                    let hit_tf = Transform2 {
                        p: tf.p + to_bx_vec2(dir * toi),
                        q: tf.q,
                    };
                    // Refine normal using exact separation query (critical on corners & initial overlap).
                    contacts.clear();
                    let (base_part, _) = castable_shape_2d(part);
                    self.storage
                        .world()
                        .collide_shape(&base_part, hit_tf, margin + 2.0e-3, qf, &mut contacts)
                        .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                    if let Some(c) = contacts.iter().find(|c| c.shape == h.shape) {
                        let refined = from_bx_vec2(c.contact_normal).normalize_or_zero();
                        if refined != Vec2::ZERO
                            && (normal == Vec2::ZERO
                                || (refined.dot(dir) < 0.0 && refined.dot(normal) >= 0.9))
                        {
                            normal = refined;
                        }
                    }
                    if normal == Vec2::ZERO {
                        normal = -dir;
                    }
                    if ground_only && normal.dot(up) < GROUND_DOT {
                        excluded_shapes.truncate(rejected);
                        excluded_shapes.push(h.shape);
                        rejected += 1;
                        continue;
                    }
                    best = self.nearer_ground(
                        up,
                        best,
                        Some(BaryxGroundHit2d {
                            entity: self.state.body_entities[&h.body],
                            body_id: h.body,
                            shape_id: h.shape,
                            toi,
                            normal,
                            point: from_bx_vec2(h.witness_target),
                            outward: up,
                            rise_to_top: 0.,
                        }),
                    );
                }
                break;
            }
            for (entity, sid, target, target_tf) in self.zero_mask_shapes(filter.query) {
                if !ctx.solid(self, entity) {
                    continue;
                }
                let Some(hit) =
                    cast_shape_2d(&inflated, tf, disp, &target, target_tf, 1., SimdMode::Auto)
                        .filter(|h| {
                            matches!(
                                h.status,
                                ShapeCastStatus2d::Hit
                                    | ShapeCastStatus2d::InitialOverlap
                                    | ShapeCastStatus2d::ZeroMotion
                            )
                        })
                else {
                    continue;
                };
                let toi = hit.fraction * distance;
                let mut normal = from_bx_vec2(hit.surface_normal)
                    .try_normalize()
                    .unwrap_or(-dir);
                let at_hit = Transform2 {
                    p: tf.p + to_bx_vec2(dir * toi),
                    q: tf.q,
                };
                let (base, _) = castable_shape_2d(part);
                let manifold =
                    collide_shapes_2d(&base, at_hit, &target, target_tf, margin + 2.0e-3);
                if !manifold.points().is_empty()
                    && let Some(refined) = (-from_bx_vec2(manifold.normal)).try_normalize()
                    && (hit.fraction <= 1.0e-6
                        || (refined.dot(dir) < 0. && refined.dot(normal) >= 0.9))
                {
                    normal = refined;
                }
                if (ground_only && normal.dot(up) < GROUND_DOT)
                    || (hit.fraction <= 1.0e-6 && dir.dot(normal) >= -1.0e-4)
                {
                    continue;
                }
                best = self.nearer_ground(
                    up,
                    best,
                    Some(BaryxGroundHit2d {
                        entity,
                        body_id: self.state.bodies[&entity].body_id,
                        shape_id: sid,
                        toi,
                        normal,
                        point: from_bx_vec2(hit.witness_target),
                        outward: up,
                        rise_to_top: 0.,
                    }),
                );
            }
        }
        Ok(best)
    }

    pub(super) fn ground_hit_2d(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        tf: Transform2,
        distance: f32,
        margin: f32,
    ) -> Result<Option<BaryxGroundHit2d>, PhysicsError2d> {
        let up = ctx.up;
        let solid = self.cast_solid_2d(ctx, tf, -up, distance, margin, true)?;
        let one_way = self.cast_one_way_2d(ctx, tf, -up, distance, margin, true)?;
        Ok(self.nearer_ground(up, solid, one_way))
    }

    pub(super) fn sweep_movement_2d(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        pose: Transform2,
        desired: Vec2,
        seconds: f32,
        acc: &mut SweepAccum2d,
    ) -> Result<(Vec2, bool), PhysicsError2d> {
        let up = ctx.up;
        match self.sweep_solids_2d(ctx, pose, desired, seconds, acc)? {
            BaryxSweepResult2d::Complete {
                translation,
                solid_grounded,
            } => Ok((translation, solid_grounded)),
            BaryxSweepResult2d::Landed {
                translation,
                remaining,
                seconds_left,
                hit,
            } => {
                let normal = hit.normal;
                let outward = hit.outward;
                let rise_to_top = hit.rise_to_top;
                let lateral = remaining - outward * remaining.dot(outward);
                let tangent = lateral - normal * lateral.dot(normal).min(0.0);
                let rise = tangent.dot(outward);
                let fraction = if rise > rise_to_top {
                    rise_to_top / rise
                } else {
                    1.0
                };
                let climb = tangent * fraction;
                let landing_pose = Transform2 {
                    p: pose.p + to_bx_vec2(translation),
                    q: pose.q,
                };
                let climbed = self
                    .sweep_solids_2d(ctx, landing_pose, climb, seconds_left * fraction, acc)?
                    .translation();
                let mut total = translation + climbed;
                if fraction < 1.0 && climbed.dot(outward) + ONE_WAY_EPSILON >= rise_to_top {
                    let top_pose = Transform2 {
                        p: pose.p + to_bx_vec2(total),
                        q: pose.q,
                    };
                    let across = lateral - (climb - outward * climb.dot(outward));
                    total += self
                        .sweep_solids_2d(
                            ctx,
                            top_pose,
                            across,
                            seconds_left * (1.0 - fraction),
                            acc,
                        )?
                        .translation();
                }
                Ok((total, normal.dot(up) >= GROUND_DOT))
            }
        }
    }

    fn sweep_solids_2d(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        pose: Transform2,
        desired: Vec2,
        seconds: f32,
        acc: &mut SweepAccum2d,
    ) -> Result<BaryxSweepResult2d, PhysicsError2d> {
        let CharacterSweepCtx2d {
            config,
            filter,
            is_platformer,
            up,
            ..
        } = ctx;
        let SweepAccum2d {
            result,
            pushes,
            pushed_bodies,
            path,
        } = acc;
        let margin = config.margin;
        let length_unit = 1.0;
        let mut translation = Vec2::ZERO;
        let mut remaining = desired;
        let mut previous = Vec2::ZERO;
        let mut solid_grounded = false;
        let mut seconds_left = seconds;
        let max_speed = if seconds > 0.0 {
            desired.length() / seconds
        } else {
            0.0
        };

        let check_one_way = |from: Vec2,
                             to: Vec2,
                             rem_after: Vec2,
                             sec_left: f32,
                             res: &mut PlatformerMovement|
         -> Result<Option<BaryxSweepResult2d>, PhysicsError2d> {
            let seg = to - from;
            if seg == Vec2::ZERO {
                return Ok(None);
            }
            let seg_tf = Transform2 {
                p: pose.p + to_bx_vec2(from),
                q: pose.q,
            };
            let Some(hit) = self.cast_one_way_2d(ctx, seg_tf, seg, 1.0, margin, false)? else {
                return Ok(None);
            };
            res.collision_count += 1;
            if is_platformer {
                let facing = hit.normal.dot(up);
                if facing < -GROUND_DOT {
                    res.hit_ceiling = true;
                } else {
                    let angle = facing.clamp(-1.0, 1.0).acos();
                    if res.wall_normal.is_none()
                        && angle > 0.0
                        && angle >= config.max_slope_climb_angle
                    {
                        res.wall_normal = Some(hit.normal);
                    }
                }
            }
            let travelled = seg * hit.toi;
            let total_len = seg.length() + rem_after.length();
            let frac_left = if total_len > 0.0 {
                (1.0 - travelled.length() / total_len).max(0.0)
            } else {
                0.0
            };
            Ok(Some(BaryxSweepResult2d::Landed {
                translation: from + travelled,
                remaining: seg - travelled + rem_after,
                seconds_left: sec_left * frac_left,
                hit,
            }))
        };

        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP * length_unit {
                break;
            }
            let dir = remaining / dist;
            let current_tf = Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            };
            let Some(hit) = self.cast_solid_2d(ctx, current_tf, dir, dist, margin, false)? else {
                translation += remaining;
                break;
            };

            let BaryxGroundHit2d { toi, normal, .. } = hit;
            let allowed = dir * toi;
            translation += allowed;
            remaining -= allowed;
            if let Some(landing) =
                check_one_way(previous, translation, remaining, seconds_left, result)?
            {
                path.push(Transform2 {
                    p: pose.p + to_bx_vec2(landing.translation()),
                    q: pose.q,
                });
                return Ok(landing);
            }
            previous = translation;

            let speed = if seconds_left > 0.0 {
                (dist / seconds_left).min(max_speed)
            } else {
                0.0
            };
            seconds_left *= (1.0 - toi / dist).max(0.0);
            let hit_tf = Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            };
            path.push(hit_tf);

            let facing = normal.dot(up);
            solid_grounded |= facing >= GROUND_DOT;
            result.collision_count += 1;
            let angle = facing.clamp(-1.0, 1.0).acos();
            let is_ceiling = facing < -GROUND_DOT;
            let is_wall = is_platformer && angle >= config.max_slope_climb_angle && !is_ceiling;
            let is_nonslip_slope = is_platformer && angle <= config.min_slope_slide_angle;
            if is_platformer {
                if is_ceiling {
                    result.hit_ceiling = true;
                } else if result.wall_normal.is_none()
                    && angle > 0.0
                    && angle >= config.max_slope_climb_angle
                {
                    result.wall_normal = Some(normal);
                }
            }

            // Autostep for platformers hitting a wall.
            if is_wall
                && let Some(step) = config.autostep
                && self.try_autostep_2d(
                    ctx,
                    step,
                    hit.body_id,
                    hit_tf,
                    (&mut translation, &mut remaining),
                    path,
                )?
            {
                previous = translation;
                continue;
            }

            let push_dir = -normal;
            let incoming = dir * speed;
            if let Some(push) = filter.push
                && seconds > 0.0
                && incoming.length_squared().is_finite()
                && incoming.dot(push_dir) > 0.0
                && self.state.dynamic_bodies.contains(&hit.entity)
                && !self.state.is_sensor_entity(hit.entity)
                && let Some(target_tf) = self.storage.world().body_transform(hit.body_id)
                && hit.point.is_finite()
                && pushed_bodies.insert(hit.entity)
            {
                let local_point =
                    from_bx_vec2(target_tf.q.inv_rotate(to_bx_vec2(hit.point) - target_tf.p));
                pushes.push(PendingCharacterPush {
                    target_entity: hit.entity,
                    local_point,
                    direction: push_dir,
                    velocity: incoming,
                    push,
                });
            }

            if is_platformer {
                remaining = slide_along_surface(
                    desired,
                    remaining,
                    normal,
                    up,
                    is_wall,
                    is_nonslip_slope,
                    length_unit,
                );
            } else {
                let into = remaining.dot(normal);
                if into < 0.0 {
                    remaining =
                        project_tangent(remaining, normal) + normal * (NORMAL_NUDGE * length_unit);
                } else {
                    break;
                }
            }
        }

        if let Some(landing) =
            check_one_way(previous, translation, Vec2::ZERO, seconds_left, result)?
        {
            path.push(Transform2 {
                p: pose.p + to_bx_vec2(landing.translation()),
                q: pose.q,
            });
            Ok(landing)
        } else {
            path.push(Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            });
            Ok(BaryxSweepResult2d::Complete {
                translation,
                solid_grounded,
            })
        }
    }

    fn try_autostep_2d(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        autostep: crate::PlatformerAutostep,
        stair_body: BodyId,
        character_tf: Transform2,
        (translation, remaining): (&mut Vec2, &mut Vec2),
        path: &mut SweepPath,
    ) -> Result<bool, PhysicsError2d> {
        let CharacterSweepCtx2d { config, up, .. } = ctx;
        let margin = config.margin;
        let max_height = autostep.max_height + margin;
        let min_width = autostep.min_width + margin;
        let exclude_dyn = !autostep.include_dynamic_bodies;
        if exclude_dyn && self.storage.world().body_type(stair_body) == Some(BodyType::Dynamic) {
            return Ok(false);
        }
        let Some(horiz_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
            return Ok(false);
        };
        let cast_obs =
            |tf: Transform2, dir: Vec2, dist: f32| -> Result<Option<(f32, Vec2)>, PhysicsError2d> {
                let probe = CharacterSweepCtx2d {
                    exclude_dynamic: exclude_dyn,
                    ..ctx
                };
                let solid = self.cast_solid_2d(probe, tf, dir, dist, margin, false)?;
                let one_way = self.cast_one_way_2d(probe, tf, dir, dist, margin, false)?;
                Ok(self
                    .nearer_ground(up, solid, one_way)
                    .map(|hit| (hit.toi, hit.normal)))
            };
        if cast_obs(character_tf, up, max_height)?.is_some() {
            return Ok(false);
        }
        let shifted = Transform2 {
            p: character_tf.p + to_bx_vec2(up * max_height),
            q: character_tf.q,
        };
        if cast_obs(shifted, horiz_dir, min_width)?.is_some() {
            return Ok(false);
        }
        let landing_probe = Transform2 {
            p: shifted.p + to_bx_vec2(horiz_dir * min_width),
            q: shifted.q,
        };
        let Some((drop_toi, hit_normal)) = cast_obs(landing_probe, -up, max_height)? else {
            return Ok(false);
        };
        let step_height = max_height - drop_toi;
        if step_height <= SWEEP_MIN_STEP {
            return Ok(false);
        }
        let vertical_rem = up * remaining.dot(up);
        let horizontal_rem = *remaining - vertical_rem;
        let slope_motion =
            project_tangent(horizontal_rem, hit_normal) + project_tangent(vertical_rem, hit_normal);
        let angle = hit_normal.dot(up).clamp(-1.0, 1.0).acos();
        if slope_motion.dot(up) >= 0.0 && angle > config.max_slope_climb_angle {
            return Ok(false);
        }
        let step = up * step_height;
        let horizontal_nudge = horiz_dir * horiz_dir.dot(*remaining).min(min_width);
        let raised = Transform2 {
            p: character_tf.p + to_bx_vec2(step),
            q: character_tf.q,
        };
        let nudge_dist = horizontal_nudge.length();
        if nudge_dist > SWEEP_MIN_STEP
            && self
                .cast_one_way_2d(
                    CharacterSweepCtx2d {
                        exclude_dynamic: exclude_dyn,
                        ..ctx
                    },
                    raised,
                    horizontal_nudge / nudge_dist,
                    nudge_dist,
                    margin,
                    false,
                )?
                .is_some()
        {
            return Ok(false);
        }
        *remaining -= step + horizontal_nudge;
        *translation += step + horizontal_nudge;
        path.push(raised);
        path.push(Transform2 {
            p: raised.p + to_bx_vec2(horizontal_nudge),
            q: raised.q,
        });
        Ok(true)
    }
}
