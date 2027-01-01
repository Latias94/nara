use super::*;
mod autostep;
mod movement;
mod normals;
mod support;
mod types;
use types::{GroundHit, PlatformerSweep, SupportCast, SweepMovement};

impl PlatformerMovement {
    pub(super) fn record_solid(&mut self, normal: Vector, up: Vector, max_slope_climb_angle: f32) {
        self.collision_count += 1;
        let facing = normal.dot(up);
        if facing < -GROUND_DOT {
            self.hit_ceiling = true;
        } else {
            let angle = facing.clamp(-1.0, 1.0).acos();
            if self.wall_normal.is_none() && angle > 0.0 && angle >= max_slope_climb_angle {
                self.wall_normal = Some(scene_vector(normal));
            }
        }
    }
}

impl RapierWorld2d {
    pub(crate) fn move_platformer(
        &self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        let shape = &character.inner.shape.rapier;
        let pose = validate_sweep(shape, pose, displacement)?;
        self.with_platformer_sweep(
            shape,
            character.config,
            &pose,
            filter.into(),
            None,
            |sweep| {
                sweep.move_shape(
                    pose,
                    native_vector(displacement),
                    delta.as_secs_f32(),
                    &mut CharacterPath::default(),
                )
            },
        )
    }

    pub(crate) fn sweep_platformer_with_pass(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        let shape = &character.inner.shape.rapier;
        let pose = validate_sweep(shape, pose, displacement)?;
        let mut path = if self.one_way.has_surfaces() && filter.owner.is_some() {
            CharacterPath::from_start(pose)
        } else {
            CharacterPath::default()
        };
        path.push = filter.push;
        let movement =
            self.with_platformer_sweep(shape, character.config, &pose, filter, pass, |sweep| {
                sweep.move_shape(
                    pose,
                    native_vector(displacement),
                    delta.as_secs_f32(),
                    &mut path,
                )
            })?;
        if let Some(push) = path.push.filter(|_| !delta.is_zero()) {
            self.push_hits(push, &path.hits);
        }
        self.track_character_passages(shape.as_ref(), &path, filter, pass);
        Ok(movement)
    }

    pub(crate) fn sweep_directional_top_down(
        &self,
        character: &TopDownCharacter,
        pose: Pose,
        displacement: Vec2,
        seconds: f32,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<(CharacterMovement, CharacterPath), PhysicsError2d> {
        let config = PlatformerConfig {
            margin: character.margin,
            max_slope_climb_angle: PI,
            min_slope_slide_angle: -PI,
            ..Default::default()
        };
        let shape = &character.inner.shape.rapier;
        self.with_platformer_sweep(shape, config, &pose, filter, pass, |sweep| {
            let mut path = CharacterPath::from_start(pose);
            path.push = filter.push;
            let native = sweep_character(
                &character.inner.controller,
                &sweep.solids,
                shape.as_ref(),
                &pose,
                displacement,
                seconds,
                |pose, hit| {
                    path.record(pose);
                    path.hit(hit);
                },
            );
            path.record(Pose::from_translation(native_vector(native.translation)) * pose);
            let blocked = sweep.one_way.as_ref().is_some_and(|queries| {
                path.segments().any(|(start, end)| {
                    let direction = end.translation - start.translation;
                    sweep
                        .cast_support(
                            queries,
                            start,
                            direction,
                            cast_options(config.margin, 1.0),
                            SupportCast::OneWayMovement,
                            None,
                        )
                        .is_some()
                })
            });
            if !blocked {
                return Ok((native, path));
            }
            let mut path = CharacterPath::from_start(pose);
            path.push = filter.push;
            let mut result = PlatformerMovement::default();
            let (translation, _) = sweep.sweep_movement(
                pose,
                native_vector(displacement),
                seconds,
                &mut result,
                &mut path,
            )?;
            Ok((
                CharacterMovement {
                    translation: scene_vector(translation),
                    collision_count: result.collision_count,
                },
                path,
            ))
        })
    }

    pub(crate) fn posture_blocked(
        &self,
        shape: &SharedShape,
        pose: &Pose,
        travel: Vector,
        config: PlatformerConfig,
        mut filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> bool {
        filter.query.include_sensors = false;
        self.with_platformer_sweep(shape, config, pose, filter, pass, |sweep| {
            if travel == Vector::ZERO {
                return sweep
                    .solids
                    .intersect_shape(*pose, shape.as_ref())
                    .next()
                    .is_some();
            }
            let options = cast_options(0.0, 1.0);
            sweep
                .solids
                .cast_shape(pose, travel, shape.as_ref(), options)
                .is_some()
                || sweep.one_way.as_ref().is_some_and(|queries| {
                    sweep
                        .cast_support(
                            queries,
                            pose,
                            travel,
                            options,
                            SupportCast::OneWayMovement,
                            None,
                        )
                        .is_some()
                })
        })
    }

    fn with_platformer_sweep<R>(
        &self,
        shape: &SharedShape,
        config: PlatformerConfig,
        pose: &Pose,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
        run: impl FnOnce(PlatformerSweep<'_>) -> R,
    ) -> R {
        let queries = self.queries(filter.query);
        let is_solid = |handle, collider: &Collider| {
            filter.includes(collider) && self.one_way.surface(handle).is_none()
        };
        let is_one_way = |handle, collider: &Collider| {
            filter.includes(collider)
                && self.one_way.surface(handle).is_some()
                && !self.one_way.ignores_sweep(
                    filter.owner,
                    pass,
                    handle,
                    collider,
                    pose,
                    shape.as_ref(),
                )
        };
        let (solids, one_way) = if self.one_way.has_surfaces() {
            (
                queries.with_filter(queries.filter.predicate(&is_solid)),
                Some(queries.with_filter(queries.filter.predicate(&is_one_way))),
            )
        } else {
            (
                queries.with_filter(queries.filter.predicate(&is_solid)),
                None,
            )
        };
        run(PlatformerSweep {
            world: self,
            shape,
            config,
            length_unit: self.pixels_per_meter(),
            solids,
            one_way,
            surfaces: &self.one_way,
            entity: filter.owner,
        })
    }
}
fn cast_options(margin: f32, distance: f32) -> ShapeCastOptions {
    ShapeCastOptions {
        target_distance: margin,
        stop_at_penetration: false,
        max_time_of_impact: distance,
        compute_impact_geometry_on_penetration: true,
    }
}
