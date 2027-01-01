use super::*;

impl PlatformerSweep<'_> {
    pub(super) fn try_autostep(
        &self,
        stair_handle: ColliderHandle,
        character_pos: &Pose,
        up: Vector,
        translation: &mut Vector,
        remaining: &mut Vector,
        path: &mut CharacterPath,
    ) -> Result<bool, PhysicsError2d> {
        let Some(autostep) = self.config.autostep else {
            return Ok(false);
        };
        let margin = self.config.margin;
        let max_height = autostep.max_height + margin;
        let min_width = autostep.min_width + margin;
        let mut queries = self.solids;
        if !autostep.include_dynamic_bodies {
            if queries
                .colliders
                .get(stair_handle)
                .and_then(|co| co.parent())
                .and_then(|body| queries.bodies.get(body))
                .is_some_and(|body| body.is_dynamic())
            {
                return Ok(false);
            }
            queries.filter.flags |= QueryFilterFlags::EXCLUDE_DYNAMIC;
        }
        let Some(horizontal_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
            return Ok(false);
        };
        if self
            .cast_step_obstacle(&queries, character_pos, up, max_height)?
            .is_some()
        {
            return Ok(false);
        }
        let shifted = Pose::from_translation(up * max_height) * *character_pos;
        if self
            .cast_step_obstacle(&queries, &shifted, horizontal_dir, min_width)?
            .is_some()
        {
            return Ok(false);
        }
        let landing_probe = Pose::from_translation(horizontal_dir * min_width) * shifted;
        let Some(hit) = self.cast_step_obstacle(&queries, &landing_probe, -up, max_height)? else {
            return Ok(false);
        };
        let step_height = max_height - hit.time_of_impact;
        if step_height <= SWEEP_MIN_STEP * self.length_unit {
            return Ok(false);
        }
        let hit_normal = hit.normal;
        let vertical_rem = up * remaining.dot(up);
        let horizontal_rem = *remaining - vertical_rem;
        let slope_motion = native_vector(
            project_tangent(scene_vector(horizontal_rem), scene_vector(hit_normal))
                + project_tangent(scene_vector(vertical_rem), scene_vector(hit_normal)),
        );
        let angle = hit_normal.dot(up).clamp(-1.0, 1.0).acos();
        if slope_motion.dot(up) >= 0.0 && angle > self.config.max_slope_climb_angle {
            return Ok(false);
        }
        let step = up * step_height;
        let horizontal_nudge = horizontal_dir * horizontal_dir.dot(*remaining).min(min_width);
        let raised = Pose::from_translation(step) * *character_pos;
        self.validate_probe(&raised, horizontal_nudge)?;
        let nudge_distance = horizontal_nudge.length();
        if let Some(mut one_way) = self.one_way {
            one_way.filter.flags |= queries.filter.flags & QueryFilterFlags::EXCLUDE_DYNAMIC;
            if nudge_distance > SWEEP_MIN_STEP * self.length_unit
                && self
                    .cast_support(
                        &one_way,
                        &raised,
                        horizontal_nudge / nudge_distance,
                        cast_options(margin, nudge_distance),
                        SupportCast::OneWayMovement,
                        None,
                    )
                    .is_some()
            {
                return Ok(false);
            }
        }
        *remaining -= step + horizontal_nudge;
        *translation += step + horizontal_nudge;
        path.record(raised);
        path.record(Pose::from_translation(horizontal_nudge) * raised);
        Ok(true)
    }

    fn cast_step_obstacle(
        &self,
        solids: &QueryPipeline,
        pose: &Pose,
        direction: Vector,
        distance: f32,
    ) -> Result<Option<GroundHit>, PhysicsError2d> {
        self.validate_probe(pose, direction * distance)?;
        let options = cast_options(self.config.margin, distance);
        let solid = self
            .world
            .stable_cast(
                solids,
                self.shape,
                pose,
                direction,
                options,
                native_vector(self.config.up),
            )
            .and_then(|(collider, hit)| {
                let hit_pose = Pose::from_translation(direction * hit.time_of_impact) * *pose;
                let normal = self.refine_hit_normal(collider, &hit, &hit_pose, direction);
                Some(GroundHit {
                    rank: nara_physics::HitRank {
                        distance: hit.time_of_impact,
                        quality: normal.dot(native_vector(self.config.up)),
                        order: self
                            .world
                            .body_order_key(self.world.collider_entity(collider)?),
                        part: hit.subshape1,
                    },
                    collider,
                    time_of_impact: hit.time_of_impact,
                    normal,
                    point: hit.witness1,
                    rise_to_top: 0.0,
                    outward: native_vector(self.config.up),
                })
            });
        let one_way = self.one_way.and_then(|mut queries| {
            queries.filter.flags |= solids.filter.flags & QueryFilterFlags::EXCLUDE_DYNAMIC;
            self.cast_support(
                &queries,
                pose,
                direction,
                options,
                SupportCast::OneWayMovement,
                None,
            )
        });
        Ok(GroundHit::nearer(solid, one_way))
    }
}
