use super::*;

fn project_tangent_2d(vector: Vec2, normal: Vec2) -> Vec2 {
    let (vx, vy) = (f64::from(vector.x), f64::from(vector.y));
    let (nx, ny) = (f64::from(normal.x), f64::from(normal.y));
    let n2 = nx * nx + ny * ny;
    if n2 <= f64::EPSILON {
        return vector;
    }
    let dot = (vx * nx + vy * ny) / n2;
    if dot < 0.0 {
        Vec2::new((vx - dot * nx) as f32, (vy - dot * ny) as f32)
    } else {
        vector
    }
}

fn slide_along_surface_2d(
    desired: Vec2,
    remaining: Vec2,
    normal: Vec2,
    up: Vec2,
    is_wall: bool,
    is_nonslip_slope: bool,
    length_unit: f32,
) -> Vec2 {
    let slide = project_tangent_2d(remaining, normal);
    let horiz_input = desired - up * desired.dot(up);
    let horiz_slide = project_tangent_2d(horiz_input, normal);
    let eps = SLOPE_EPSILON * remaining.length().max(length_unit);
    let horiz_eps = SLOPE_EPSILON * horiz_input.length().max(length_unit);
    let climbing = slide.dot(up) > eps;
    let climbing_intent = desired.dot(up) > SLOPE_EPSILON * length_unit;
    let slipping = slide.dot(up) < -eps;
    let slipping_intent = horiz_slide.dot(up) < -horiz_eps;

    let allowed = if (is_wall && climbing && !climbing_intent)
        || (is_nonslip_slope && slipping && !slipping_intent)
    {
        normal * remaining.dot(normal).max(0.0)
    } else {
        slide
    };
    allowed + normal * (NORMAL_NUDGE * length_unit)
}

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
    ) -> Result<Option<(WorldShapeCastHit2d<BxVec2>, f32, Vec2)>, PhysicsError2d> {
        if distance <= 0.0 {
            return Ok(None);
        }
        let disp = to_bx_vec2(dir * distance);
        let mut best: Option<(WorldShapeCastHit2d<BxVec2>, f32, Vec2)> = None;

        let CharacterSweepCtx2d {
            shape,
            qf,
            filter,
            exclude_body,
            exclude_dynamic,
            only_body,
            ..
        } = ctx;
        let mut best_rank = None;
        let mut contacts = Vec::new();
        let mut accepted: Vec<WorldShapeCastHit2d<BxVec2>> = Vec::new();
        let mut excluded_shapes: Vec<ShapeId> = Vec::new();
        let rank = |h: &WorldShapeCastHit2d<BxVec2>| {
            self.character_hit_rank(self.state.body_entities[&h.body], h.shape, h.fraction)
        };
        for part in &shape.parts {
            let inflated = Self::inflated_shape_2d(part, margin);
            accepted.clear();
            excluded_shapes.clear();
            let mut initial_checked = false;
            let hit = self
                .storage
                .world()
                .cast_shape_with_collector(&inflated, tf, disp, qf, |h| {
                    if !matches!(
                        h.status,
                        ShapeCastStatus2d::Hit
                            | ShapeCastStatus2d::InitialOverlap
                            | ShapeCastStatus2d::ZeroMotion
                    ) {
                        return false;
                    }
                    if exclude_body == Some(h.body) {
                        return false;
                    }
                    if only_body.is_some_and(|b| b != h.body) {
                        return false;
                    }
                    let Some(&entity) = self.state.body_entities.get(&h.body) else {
                        return false;
                    };
                    if filter.owner == Some(entity)
                        || !filter.query.includes_entity(entity)
                        || self.is_one_way_entity(entity)
                    {
                        return false;
                    }
                    if exclude_dynamic
                        && self.storage.world().body_type(h.body) == Some(BodyType::Dynamic)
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
                            let _ = self.storage.world().collide_shape(
                                &base_part,
                                tf,
                                margin + 2.0e-3,
                                qf,
                                &mut contacts,
                            );
                        }
                        if let Some(c) = contacts.iter().find(|c| c.shape == h.shape) {
                            let refined = from_bx_vec2(c.contact_normal).normalize_or_zero();
                            if refined != Vec2::ZERO {
                                n = refined;
                            }
                        }
                        if n != Vec2::ZERO && dir.dot(n) >= -1.0e-4 {
                            return false;
                        }
                    }

                    accepted.push(*h);
                    true
                })
                .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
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
                if self
                    .storage
                    .world()
                    .collide_shape(&base_part, hit_tf, margin + 2.0e-3, qf, &mut contacts)
                    .is_ok()
                    && let Some(c) = contacts.iter().find(|c| c.shape == h.shape)
                {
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
                let candidate = rank(&h);
                if best_rank.is_none_or(|old| candidate.compare(&old).is_lt()) {
                    best_rank = Some(candidate);
                    best = Some((h, toi, normal));
                }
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
    ) -> Option<BaryxGroundHit2d> {
        let up = ctx.up;
        let solid = self
            .cast_solid_2d(ctx, tf, -up, distance, margin)
            .ok()
            .flatten()
            .and_then(|(h, toi, normal)| {
                if normal.dot(up) < GROUND_DOT {
                    return None;
                }
                let &entity = self.state.body_entities.get(&h.body)?;
                Some(BaryxGroundHit2d {
                    entity,
                    body_id: h.body,
                    shape_id: h.shape,
                    toi,
                    normal,
                    point: from_bx_vec2(h.witness_target),
                    rise_to_top: 0.0,
                    outward: up,
                })
            });
        let one_way = self.cast_one_way_2d(ctx, tf, -up, distance, margin, true);
        self.nearer_ground(solid, one_way)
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
         -> Option<BaryxSweepResult2d> {
            let seg = to - from;
            if seg == Vec2::ZERO {
                return None;
            }
            let seg_tf = Transform2 {
                p: pose.p + to_bx_vec2(from),
                q: pose.q,
            };
            let hit = self.cast_one_way_2d(ctx, seg_tf, seg, 1.0, margin, false)?;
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
            Some(BaryxSweepResult2d::Landed {
                translation: from + travelled,
                remaining: seg - travelled + rem_after,
                seconds_left: sec_left * frac_left,
                hit,
            })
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
            let Some((hit, toi, normal)) =
                self.cast_solid_2d(ctx, current_tf, dir, dist, margin)?
            else {
                translation += remaining;
                break;
            };

            let allowed = dir * toi;
            translation += allowed;
            remaining -= allowed;
            if let Some(landing) =
                check_one_way(previous, translation, remaining, seconds_left, result)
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
                    hit.body,
                    hit_tf,
                    (&mut translation, &mut remaining),
                    path,
                )
            {
                previous = translation;
                continue;
            }

            // Record dynamic push if configured.
            if let Some(push) = filter.push
                && seconds > 0.0
                && let Some(&target_entity) = self.state.body_entities.get(&hit.body)
                && let Some(target_entry) = self.state.bodies.get(&target_entity)
                && target_entry.motion == RigidBodyMode::Dynamic
                && pushed_bodies.insert(target_entity)
            {
                let push_dir = -normal;
                let incoming = dir * speed;
                if incoming.dot(push_dir) > 0.0 {
                    let target_tf = self
                        .storage
                        .world()
                        .body_transform(hit.body)
                        .unwrap_or_default();
                    let local_point =
                        from_bx_vec2(target_tf.q.inv_rotate(hit.witness_target - target_tf.p));
                    pushes.push(PendingCharacterPush {
                        target_entity,
                        local_point,
                        direction: push_dir,
                        velocity: incoming,
                        push,
                    });
                }
            }

            if is_platformer {
                remaining = slide_along_surface_2d(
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
                    remaining = project_tangent_2d(remaining, normal)
                        + normal * (NORMAL_NUDGE * length_unit);
                } else {
                    break;
                }
            }
        }

        if let Some(landing) =
            check_one_way(previous, translation, Vec2::ZERO, seconds_left, result)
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
    ) -> bool {
        let CharacterSweepCtx2d { config, up, .. } = ctx;
        let margin = config.margin;
        let max_height = autostep.max_height + margin;
        let min_width = autostep.min_width + margin;
        let exclude_dyn = !autostep.include_dynamic_bodies;
        if exclude_dyn && self.storage.world().body_type(stair_body) == Some(BodyType::Dynamic) {
            return false;
        }
        let Some(horiz_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
            return false;
        };
        let cast_obs = |tf: Transform2, dir: Vec2, dist: f32| -> Option<(f32, Vec2)> {
            let solid = self
                .cast_solid_2d(
                    CharacterSweepCtx2d {
                        exclude_dynamic: exclude_dyn,
                        ..ctx
                    },
                    tf,
                    dir,
                    dist,
                    margin,
                )
                .ok()
                .flatten()
                .map(|(_, toi, n)| (toi, n));
            let ow = self
                .cast_one_way_2d(
                    CharacterSweepCtx2d {
                        exclude_dynamic: exclude_dyn,
                        ..ctx
                    },
                    tf,
                    dir,
                    dist,
                    margin,
                    false,
                )
                .map(|h| (h.toi, h.normal));
            match (solid, ow) {
                (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
                (a, b) => a.or(b),
            }
        };
        if cast_obs(character_tf, up, max_height).is_some() {
            return false;
        }
        let shifted = Transform2 {
            p: character_tf.p + to_bx_vec2(up * max_height),
            q: character_tf.q,
        };
        if cast_obs(shifted, horiz_dir, min_width).is_some() {
            return false;
        }
        let landing_probe = Transform2 {
            p: shifted.p + to_bx_vec2(horiz_dir * min_width),
            q: shifted.q,
        };
        let Some((drop_toi, hit_normal)) = cast_obs(landing_probe, -up, max_height) else {
            return false;
        };
        let step_height = max_height - drop_toi;
        if step_height <= SWEEP_MIN_STEP {
            return false;
        }
        let vertical_rem = up * remaining.dot(up);
        let horizontal_rem = *remaining - vertical_rem;
        let slope_motion = project_tangent_2d(horizontal_rem, hit_normal)
            + project_tangent_2d(vertical_rem, hit_normal);
        let angle = hit_normal.dot(up).clamp(-1.0, 1.0).acos();
        if slope_motion.dot(up) >= 0.0 && angle > config.max_slope_climb_angle {
            return false;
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
                )
                .is_some()
        {
            return false;
        }
        *remaining -= step + horizontal_nudge;
        *translation += step + horizontal_nudge;
        path.push(raised);
        path.push(Transform2 {
            p: raised.p + to_bx_vec2(horizontal_nudge),
            q: raised.q,
        });
        true
    }
}
