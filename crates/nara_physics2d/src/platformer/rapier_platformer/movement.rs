use super::*;

impl<'a> PlatformerSweep<'a> {
    pub(super) fn validate_probe(&self, pose: &Pose, travel: Vector) -> Result<(), PhysicsError2d> {
        if !nara_physics::has_finite_squared_length(scene_vector(travel).to_array()) {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        validate_shape_pose(self.shape, pose)?;
        validate_shape_pose(self.shape, &(Pose::from_translation(travel) * *pose))
    }

    pub(super) fn move_shape(
        &self,
        pose: Pose,
        desired: Vector,
        seconds: f32,
        path: &mut CharacterPath,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        self.config.validate_distances(self.length_unit)?;
        let up = native_vector(self.config.up);
        let margin = self.config.margin;
        let probe = cast_options(
            margin + NORMAL_NUDGE * self.length_unit,
            GROUND_PREDICTION * self.length_unit,
        );
        let starting_ground = self.ground_hit(&pose, probe, None)?;
        let mut result = PlatformerMovement::default();
        let (mut translation, landed) =
            self.sweep_movement(pose, desired, seconds, &mut result, path)?;
        let desired_up = desired.dot(up);
        let moved_up = translation.dot(up);
        let taking_off = !landed && desired_up > 0.0 && moved_up > 0.0;
        let mut ground = None;
        if desired_up <= 0.0
            && moved_up <= (NORMAL_NUDGE + SWEEP_MIN_STEP) * self.length_unit
            && let Some(snap) = self.config.snap_to_ground
            && starting_ground.is_some()
            && let Some(hit) = self.ground_hit(
                &(Pose::from_translation(translation) * pose),
                cast_options(margin, snap),
                None,
            )?
        {
            translation -= up * hit.time_of_impact;
            ground = Some(hit);
        }

        let end = Pose::from_translation(translation) * pose;
        path.record(end);
        if !taking_off && ground.is_none() {
            ground = if translation == Vector::ZERO {
                starting_ground
            } else {
                self.ground_hit(&end, probe, None)?
            };
        }
        if let Some(support) = starting_ground
            && ground.is_none_or(|hit| hit.collider == support.collider)
            && let Some(carry) = support.carry(&self.solids, seconds)
        {
            validate_sweep(
                self.shape,
                PhysicsPose2d::from_native(&end),
                scene_vector(carry),
            )?;
            let obstacles = self.without_collider(support.collider);
            // The support moves with the character during this sweep. Its old pose would block
            // descending lifts, so sweep against other obstacles and probe it in its own frame.
            let (carried, carried_landed) =
                obstacles.sweep_movement(end, carry, seconds, &mut result, path)?;
            translation += carried;
            if !taking_off || carried_landed {
                let carried_end = Pose::from_translation(carried) * end;
                let obstacle_ground = obstacles.ground_hit(&carried_end, probe, None)?;
                ground = if taking_off {
                    obstacle_ground
                } else {
                    let relative_end = Pose::from_translation(carried - carry) * end;
                    validate_shape_pose(self.shape, &relative_end)?;
                    GroundHit::nearer(
                        obstacle_ground,
                        self.ground_hit(&relative_end, probe, Some(support.collider))?,
                    )
                };
            }
        }
        result.translation = scene_vector(translation);
        result.grounded = ground.is_some();
        result.slope_angle = ground.map(|hit| hit.normal.dot(up).clamp(0.0, 1.0).acos());
        Ok(result)
    }

    fn without_collider(&self, handle: ColliderHandle) -> Self {
        let exclude = |queries: QueryPipeline<'a>| {
            queries.with_filter(queries.filter.exclude_collider(handle))
        };
        Self {
            world: self.world,
            shape: self.shape,
            config: self.config,
            length_unit: self.length_unit,
            surfaces: self.surfaces,
            entity: self.entity,
            solids: exclude(self.solids),
            one_way: self.one_way.map(exclude),
        }
    }

    pub(super) fn sweep_movement(
        &self,
        pose: Pose,
        desired: Vector,
        seconds: f32,
        result: &mut PlatformerMovement,
        path: &mut CharacterPath,
    ) -> Result<(Vector, bool), PhysicsError2d> {
        let up = native_vector(self.config.up);
        Ok(
            match self.sweep_solids(pose, desired, seconds, result, path)? {
                SweepMovement::Complete {
                    translation,
                    solid_grounded,
                } => (translation, solid_grounded),
                SweepMovement::Landed {
                    translation,
                    remaining,
                    seconds_left,
                    hit,
                } => {
                    let GroundHit {
                        normal,
                        rise_to_top,
                        outward,
                        ..
                    } = hit;
                    let lateral = remaining.reject_from_normalized(outward);
                    // Follow the corner tangent until the feet clear the platform's top.
                    let tangent = lateral - normal * lateral.dot(normal).min(0.0);
                    let rise = tangent.dot(outward);
                    let fraction = if rise > rise_to_top {
                        rise_to_top / rise
                    } else {
                        1.0
                    };
                    let climb = tangent * fraction;
                    let landing_pose = Pose::from_translation(translation) * pose;
                    // Solid deflection can send the slide back into one-way support.
                    let climbed = self
                        .sweep_solids(landing_pose, climb, seconds_left * fraction, result, path)?
                        .translation();
                    let mut translation = translation + climbed;
                    if fraction < 1.0
                        && climbed.dot(outward) + ONE_WAY_EPSILON * self.length_unit >= rise_to_top
                    {
                        let top_pose = Pose::from_translation(translation) * pose;
                        let across = lateral - climb.reject_from_normalized(outward);
                        translation += self
                            .sweep_solids(
                                top_pose,
                                across,
                                seconds_left * (1.0 - fraction),
                                result,
                                path,
                            )?
                            .translation();
                    }
                    (translation, normal.dot(up) >= GROUND_DOT)
                }
            },
        )
    }

    fn sweep_solids(
        &self,
        pose: Pose,
        desired: Vector,
        seconds: f32,
        result: &mut PlatformerMovement,
        path: &mut CharacterPath,
    ) -> Result<SweepMovement, PhysicsError2d> {
        let config = self.config;
        let up = native_vector(config.up);
        let mut translation = Vector::ZERO;
        let mut remaining = desired;
        let mut previous = Vector::ZERO;
        let mut solid_grounded = false;
        let mut seconds_left = seconds;
        let max_speed = if seconds > 0.0 {
            desired.length() / seconds
        } else {
            0.0
        };

        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP * self.length_unit {
                break;
            }
            let dir = remaining / dist;
            let current_pose = Pose::from_translation(translation) * pose;
            self.validate_probe(&current_pose, remaining)?;
            let Some((handle, hit)) = self.world.stable_cast(
                &self.solids,
                self.shape,
                &current_pose,
                dir,
                cast_options(config.margin, dist),
                up,
            ) else {
                translation += remaining;
                break;
            };

            let allowed = dir * hit.time_of_impact;
            translation += allowed;
            remaining -= allowed;
            if let Some(landing) =
                self.one_way_landing(pose, previous, translation, remaining, seconds_left, result)
            {
                path.record(Pose::from_translation(landing.translation()) * pose);
                return Ok(landing);
            }
            previous = translation;

            let speed = if seconds_left > 0.0 {
                (dist / seconds_left).min(max_speed)
            } else {
                0.0
            };
            seconds_left *= (1.0 - hit.time_of_impact / dist).max(0.0);
            let hit_pose = Pose::from_translation(translation) * pose;
            path.record(hit_pose);
            let normal = self.refine_hit_normal(handle, &hit, &hit_pose, dir);
            solid_grounded |= normal.dot(up) >= GROUND_DOT;
            result.record_solid(normal, up, config.max_slope_climb_angle);

            let facing = normal.dot(up);
            let angle = facing.clamp(-1.0, 1.0).acos();
            let is_ceiling = facing < -GROUND_DOT;
            let is_wall = angle >= config.max_slope_climb_angle && !is_ceiling;
            let is_nonslip_slope = angle <= config.min_slope_slide_angle;

            if is_wall
                && self.try_autostep(
                    handle,
                    &hit_pose,
                    up,
                    &mut translation,
                    &mut remaining,
                    path,
                )?
            {
                previous = translation;
                continue;
            }

            path.hit(crate::character::PushHit {
                handle,
                normal,
                point: hit.witness1,
                velocity: dir * speed,
            });
            remaining = native_vector(slide_along_surface(
                scene_vector(desired),
                scene_vector(remaining),
                scene_vector(normal),
                scene_vector(up),
                is_wall,
                is_nonslip_slope,
                self.length_unit,
            ));
        }

        if let Some(landing) = self.one_way_landing(
            pose,
            previous,
            translation,
            Vector::ZERO,
            seconds_left,
            result,
        ) {
            path.record(Pose::from_translation(landing.translation()) * pose);
            Ok(landing)
        } else {
            path.record(Pose::from_translation(translation) * pose);
            Ok(SweepMovement::Complete {
                translation,
                solid_grounded,
            })
        }
    }
}
