use std::borrow::Cow;

use super::*;

fn scale_platformer_config(config: PlatformerConfig, factor: f32) -> PlatformerConfig {
    if factor == 1.0 {
        return config;
    }
    PlatformerConfig {
        margin: config.margin * factor,
        snap_to_ground: config.snap_to_ground.map(|d| d * factor),
        autostep: config.autostep.map(|a| crate::PlatformerAutostep {
            max_height: a.max_height * factor,
            min_width: a.min_width * factor,
            include_dynamic_bodies: a.include_dynamic_bodies,
        }),
        ..config
    }
}

mod query;
mod sweep;
use crate::query::QueryPolicy;

#[derive(Clone, Copy)]
pub(super) struct CharacterSweepCtx2d<'a> {
    pub(super) shape: &'a BaryxShape2d,
    pub(super) config: PlatformerConfig,
    pub(super) up: Vec2,
    pub(super) qf: QueryFilter2d<'a>,
    pub(super) filter: QueryPolicy,
    pub(super) pass: Option<&'a OneWayPassThrough2d>,
    pub(super) exclude_body: Option<BodyId>,
    pub(super) only_body: Option<BodyId>,
    pub(super) exclude_dynamic: bool,
    pub(super) one_way: bool,
    is_platformer: bool,
}

#[derive(Default)]
pub(super) struct CastScratch2d {
    pub(super) contacts: Vec<WorldShapeCastHit2d>,
    pub(super) accepted: Vec<WorldShapeCastHit2d<BxVec2>>,
    pub(super) excluded_shapes: Vec<ShapeId>,
}

#[derive(Default)]
struct SweepAccum2d {
    result: PlatformerMovement,
    pushes: Vec<PendingCharacterPush<Vec2>>,
    pushed_bodies: EntityHashSet,
    path: SweepPath,
    cast: CastScratch2d,
}

#[derive(Default)]
struct SweepPath(Option<Vec<Transform2>>);
impl SweepPath {
    fn push(&mut self, tf: Transform2) {
        if let Some(path) = &mut self.0 {
            path.push(tf);
        }
    }
}

struct CharacterMove<'a> {
    pose: PhysicsPose2d,
    displacement: Vec2,
    delta: Duration,
    filter: QueryPolicy,
    pass: Option<&'a OneWayPassThrough2d>,
}
struct CharacterCast<'a> {
    shape: Cow<'a, BaryxShape2d>,
    pose: Transform2,
    displacement: Vec2,
    config: PlatformerConfig,
}

type SweepOutput<'a, M> = (
    M,
    Vec<PendingCharacterPush<Vec2>>,
    (Cow<'a, BaryxShape2d>, Vec<Transform2>),
);
#[derive(Clone, Copy)]
pub(super) struct BaryxGroundHit2d {
    pub(super) entity: Entity,
    pub(super) body_id: BodyId,
    pub(super) shape_id: ShapeId,
    pub(super) toi: f32,
    pub(super) normal: Vec2,
    pub(super) point: Vec2,
    pub(super) rise_to_top: f32,
    pub(super) outward: Vec2,
}

impl BaryxWorld2d {
    pub(super) fn nearer_ground(
        &self,
        up: Vec2,
        a: Option<BaryxGroundHit2d>,
        b: Option<BaryxGroundHit2d>,
    ) -> Option<BaryxGroundHit2d> {
        a.into_iter()
            .chain(b)
            .min_by(HitRank::by(|h: &BaryxGroundHit2d| {
                self.shape_hit_rank(h.entity, h.shape_id, h.toi, h.normal.dot(up))
            }))
    }

    pub(crate) fn posture_blocked(
        &self,
        shape: &Collider2d,
        origin: PhysicsPose2d,
        travel: Vec2,
        config: PlatformerConfig,
        mut filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<bool, PhysicsError2d> {
        filter.query.include_sensors = false;
        let scene_shape = BaryxShape2d::from_collider(shape)?;
        let CharacterCast {
            shape: bx_shape,
            pose: tf,
            displacement: travel_m,
            config,
        } = self.character_cast(&scene_shape, origin, travel, config)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter.query, &mut excluded);
        let dist = travel_m.length();
        let ctx = CharacterSweepCtx2d {
            shape: &bx_shape,
            config,
            up: config.up,
            qf,
            filter,
            pass,
            exclude_body: None,
            only_body: None,
            exclude_dynamic: false,
            one_way: self.has_one_way_surfaces(),
            is_platformer: false,
        };
        let mut scratch = CastScratch2d::default();
        if dist == 0.0 {
            let mut blocked = false;
            ctx.solid_contacts(
                self,
                tf,
                0.,
                &mut scratch.contacts,
                |_, _, _, separation| blocked |= separation <= 0.,
            )?;
            return Ok(blocked);
        }
        if self
            .cast_solid_2d(ctx, tf, travel_m / dist, dist, 0.0, false, &mut scratch)?
            .is_some()
        {
            return Ok(true);
        }
        Ok(self
            .cast_one_way_2d(ctx, tf, travel_m, 1.0, 0.0, false)?
            .is_some())
    }

    pub(crate) fn move_top_down_character<'a>(
        &self,
        character: &'a TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<SweepOutput<'a, CharacterMovement>, PhysicsError2d> {
        let config = PlatformerConfig {
            margin: character.margin,
            max_slope_climb_angle: PI,
            min_slope_slide_angle: -PI,
            ..Default::default()
        };
        let (movement, pushes, path) = self.sweep_2d_character(
            character.inner.shape.baryx_shape()?,
            config,
            CharacterMove {
                pose,
                displacement,
                delta,
                filter,
                pass,
            },
            false,
        )?;
        Ok((
            CharacterMovement {
                translation: movement.translation,
                collision_count: movement.collision_count,
            },
            pushes,
            path,
        ))
    }

    pub(crate) fn sweep_top_down_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        let (movement, pushes, (shape, path)) =
            self.move_top_down_character(character, pose, displacement, delta, filter, pass)?;
        if !delta.is_zero() {
            self.state.pending_pushes.extend(pushes);
        }
        self.track_character_passages_2d(&shape, &path, filter, pass);
        Ok(movement)
    }

    pub(crate) fn move_platformer<'a>(
        &self,
        character: &'a PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<SweepOutput<'a, PlatformerMovement>, PhysicsError2d> {
        self.sweep_2d_character(
            character.inner.shape.baryx_shape()?,
            character.config,
            CharacterMove {
                pose,
                displacement,
                delta,
                filter,
                pass,
            },
            true,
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
        let (movement, pushes, (shape, path)) =
            self.move_platformer(character, pose, displacement, delta, filter, pass)?;
        if !delta.is_zero() {
            self.state.pending_pushes.extend(pushes);
        }
        self.track_character_passages_2d(&shape, &path, filter, pass);
        Ok(movement)
    }

    fn sweep_2d_character<'a>(
        &self,
        shape: &'a BaryxShape2d,
        config: PlatformerConfig,
        request: CharacterMove<'_>,
        is_platformer: bool,
    ) -> Result<SweepOutput<'a, PlatformerMovement>, PhysicsError2d> {
        let CharacterMove {
            pose,
            displacement,
            delta,
            filter,
            pass,
        } = request;
        let CharacterCast {
            shape: world_shape,
            pose: tf,
            displacement,
            config,
        } = self.character_cast(shape, pose, displacement, config)?;
        let ppm = self.state.pixels_per_meter;
        let shape = &world_shape;

        // Top-down movement has no support axis. Neutralize the quality component of
        // HitRank for every sweep path, including one-way and zero-mask fixtures.
        let up = if is_platformer {
            config.up.normalize_or_zero()
        } else {
            Vec2::ZERO
        };
        let margin = config.margin;

        let seconds = delta.as_secs_f32();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter.query, &mut excluded);

        let ctx = CharacterSweepCtx2d {
            shape,
            config,
            up,
            qf,
            filter,
            pass,
            exclude_body: None,
            only_body: None,
            exclude_dynamic: false,
            one_way: self.has_one_way_surfaces(),
            is_platformer,
        };
        let mut acc = SweepAccum2d::default();
        if ctx.one_way && filter.owner.is_some() {
            acc.path.0 = Some(vec![tf]);
        }
        // Only the top-down controller performs implicit recovery. Platformer movement
        // starts at the supplied pose and permits travel out of an existing overlap.
        let (depen, sweep_tf) = if is_platformer {
            (Vec2::ZERO, tf)
        } else {
            self.resolve_character_penetration(ctx, tf, &mut acc)?
        };
        let starting_ground = if is_platformer {
            self.ground_hit_2d(
                ctx,
                sweep_tf,
                GROUND_PREDICTION,
                margin + NORMAL_NUDGE,
                &mut acc.cast,
            )?
        } else {
            None
        };
        let (travel, landed) =
            self.sweep_movement_2d(ctx, sweep_tf, displacement, seconds, &mut acc)?;
        let mut translation = depen + travel;
        if is_platformer {
            translation = self.resolve_platformer_ground(
                ctx,
                tf,
                (displacement, seconds),
                translation,
                (starting_ground, landed),
                &mut acc,
            )?;
        }
        let SweepAccum2d {
            mut result,
            mut pushes,
            path,
            ..
        } = acc;
        result.translation = translation * ppm;
        if !result.translation.is_finite() {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        pushes.retain_mut(|p| {
            p.local_point *= ppm;
            p.velocity *= ppm;
            p.local_point.is_finite() && p.velocity.length_squared().is_finite()
        });
        Ok((result, pushes, (world_shape, path.0.unwrap_or_default())))
    }

    fn character_cast<'a>(
        &self,
        shape: &'a BaryxShape2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        config: PlatformerConfig,
    ) -> Result<CharacterCast<'a>, PhysicsError2d> {
        let validate = |shape: &BaryxShape2d, pose: Transform2, travel: Vec2| {
            let end = pose.p + to_bx_vec2(travel);
            if !nara_physics::has_finite_squared_length(travel.to_array()) || !end.is_finite() {
                return Err(PhysicsError2d::InvalidDisplacement);
            }
            shape.validate_pose(pose)?;
            shape.validate_pose(Transform2 { p: end, ..pose })
        };
        let scene_pose = to_bx_tf2(pose)?;
        validate(shape, scene_pose, displacement)?;
        let factor = self.inv_ppm();
        let shape = self.to_world_baryx_shape(shape);
        let displacement = displacement * factor;
        let pose = if factor == 1.0 {
            scene_pose
        } else {
            // Conversion can overflow even when both endpoints fit in scene units.
            let native = self.to_world_tf(pose)?;
            validate(&shape, native, displacement)?;
            native
        };
        config.validate_distances(self.state.pixels_per_meter)?;
        let config = scale_platformer_config(config, factor);
        config.validate_distances(1.)?;
        Ok(CharacterCast {
            shape,
            pose,
            displacement,
            config,
        })
    }

    fn resolve_character_penetration(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        tf: Transform2,
        acc: &mut SweepAccum2d,
    ) -> Result<(Vec2, Transform2), PhysicsError2d> {
        let margin = ctx.config.margin;
        let mut depen = Vec2::ZERO;
        for _ in 0..4 {
            let cur_tf = Transform2 {
                p: tf.p + to_bx_vec2(depen),
                q: tf.q,
            };
            let mut best_push = Vec2::ZERO;
            let mut rank = None;
            ctx.solid_contacts(
                self,
                cur_tf,
                margin,
                &mut acc.cast.contacts,
                |entity, sid, normal, separation| {
                    let depth = margin - separation;
                    let Some(normal) = normal.try_normalize() else {
                        return;
                    };
                    let candidate = self.shape_hit_rank(entity, sid, -depth, 0.);
                    if depth > SWEEP_MIN_STEP
                        && rank.is_none_or(|old| candidate.compare(&old).is_lt())
                    {
                        rank = Some(candidate);
                        best_push = normal * depth;
                    }
                },
            )?;
            if rank.is_none() {
                break;
            }
            depen += best_push;
            acc.result.collision_count += 1;
        }
        let sweep_tf = Transform2 {
            p: tf.p + to_bx_vec2(depen),
            q: tf.q,
        };
        if depen != Vec2::ZERO {
            acc.path.push(sweep_tf);
        }
        Ok((depen, sweep_tf))
    }

    fn resolve_platformer_ground(
        &self,
        ctx: CharacterSweepCtx2d<'_>,
        tf: Transform2,
        (displacement, seconds): (Vec2, f32),
        mut translation: Vec2,
        (starting_ground, landed): (Option<BaryxGroundHit2d>, bool),
        acc: &mut SweepAccum2d,
    ) -> Result<Vec2, PhysicsError2d> {
        let CharacterSweepCtx2d {
            shape, config, up, ..
        } = ctx;
        let margin = config.margin;
        let length_unit = 1.;
        let probe_margin = margin + NORMAL_NUDGE * length_unit;
        let probe_dist = GROUND_PREDICTION * length_unit;
        let desired_up = displacement.dot(up);
        let moved_up = translation.dot(up);
        let taking_off = !landed && desired_up > 0.0 && moved_up > 0.0;
        let mut ground = None;
        if desired_up <= 0.0
            && moved_up <= (NORMAL_NUDGE + SWEEP_MIN_STEP) * length_unit
            && let Some(snap) = config.snap_to_ground
            && starting_ground.is_some()
            && let Some(hit) = self.ground_hit_2d(
                ctx,
                Transform2 {
                    p: tf.p + to_bx_vec2(translation),
                    q: tf.q,
                },
                snap,
                margin,
                &mut acc.cast,
            )?
        {
            translation -= up * hit.toi;
            ground = Some(hit);
        }

        let end = Transform2 {
            p: tf.p + to_bx_vec2(translation),
            q: tf.q,
        };
        acc.path.push(end);
        if !taking_off && ground.is_none() {
            ground = if translation == Vec2::ZERO {
                starting_ground
            } else {
                self.ground_hit_2d(ctx, end, probe_dist, probe_margin, &mut acc.cast)?
            };
        }

        // Sweep moving-platform carry against other obstacles, excluding the support body.
        if let Some(support) = starting_ground
            && seconds > 0.0
            && ground.is_none_or(|hit| hit.body_id == support.body_id)
            && self.storage.world().body_type(support.body_id) != Some(BodyType::Static)
            && let Some(vel) = self.body_velocity_at_point_2d(support.body_id, support.point)
        {
            let carry = vel * seconds;
            if carry != Vec2::ZERO {
                let end_pose = from_bx_tf2(end);
                let carry_dest = end_pose.translation + carry;
                if !nara_physics::has_finite_squared_length(carry.to_array())
                    || !carry_dest.is_finite()
                {
                    return Err(PhysicsError2d::InvalidDisplacement);
                }
                shape.validate_pose(Transform2 {
                    p: to_bx_vec2(carry_dest),
                    q: end.q,
                })?;
                let (carried, carried_landed) = self.sweep_movement_2d(
                    CharacterSweepCtx2d {
                        exclude_body: Some(support.body_id),
                        ..ctx
                    },
                    end,
                    carry,
                    seconds,
                    acc,
                )?;
                translation += carried;
                if !taking_off || carried_landed {
                    let carried_end = Transform2 {
                        p: end.p + to_bx_vec2(carried),
                        q: end.q,
                    };
                    let obstacle_ground = self.ground_hit_2d(
                        CharacterSweepCtx2d {
                            exclude_body: Some(support.body_id),
                            ..ctx
                        },
                        carried_end,
                        probe_dist,
                        probe_margin,
                        &mut acc.cast,
                    )?;
                    ground = if taking_off {
                        obstacle_ground
                    } else {
                        let relative_end = Transform2 {
                            p: end.p + to_bx_vec2(carried - carry),
                            q: end.q,
                        };
                        shape.validate_pose(relative_end)?;
                        let support_ground = self.ground_hit_2d(
                            CharacterSweepCtx2d {
                                only_body: Some(support.body_id),
                                ..ctx
                            },
                            relative_end,
                            probe_dist,
                            probe_margin,
                            &mut acc.cast,
                        )?;
                        self.nearer_ground(up, obstacle_ground, support_ground)
                    };
                }
            }
        }

        acc.result.grounded = ground.is_some();
        acc.result.slope_angle = ground.map(|h| h.normal.dot(up).clamp(0.0, 1.0).acos());
        Ok(translation)
    }

    pub(super) fn body_velocity_at_point_2d(
        &self,
        body_id: BodyId,
        world_point: Vec2,
    ) -> Option<Vec2> {
        if let Some(&entity) = self.state.body_entities.get(&body_id)
            && let Some(entry) = self.state.bodies.get(&entity)
            && entry.motion == RigidBodyMode::KinematicPosition
        {
            let tf = self.storage.world().body_transform(body_id)?;
            let (lin, ang) = entry.kinematic_vel;
            let r = world_point - from_bx_vec2(tf.p);
            return Some(lin + Vec2::new(-ang * r.y, ang * r.x));
        }
        self.storage
            .world()
            .velocity_at_point(body_id, to_bx_vec2(world_point))
            .map(from_bx_vec2)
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
        let ppm = self.state.pixels_per_meter;
        let inv_ppm = 1.0 / ppm;
        for PendingCharacterPush {
            target_entity,
            local_point,
            direction,
            velocity,
            push,
        } in self.state.pending_pushes.drain(..)
        {
            let Some(entry) = self.state.bodies.get(&target_entity) else {
                continue;
            };
            if entry.parked
                || entry.motion != RigidBodyMode::Dynamic
                || entry
                    .collider
                    .as_ref()
                    .is_none_or(|collider| collider.sensor)
                || !positive_finite(entry.cached_mass)
            {
                continue;
            }
            let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let world_point = tf.p + tf.q.rotate(to_bx_vec2(local_point * inv_ppm));
            let Some(target_vel) = self
                .storage
                .world()
                .velocity_at_point(entry.body_id, world_point)
            else {
                continue;
            };
            let target_vel = from_bx_vec2(target_vel) * ppm;
            let closing = (velocity - target_vel).dot(direction);
            let impulse = push.impulse(entry.cached_mass, closing);
            let mut applied = Velocity2d::linear(direction * (impulse * inv_ppm));
            entry.locked_axes.constrain_velocity(&mut applied);
            if impulse > 0.0 && applied.linear.is_finite() && applied.linear != Vec2::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(entry.body_id, to_bx_vec2(applied.linear))
                );
            }
        }
    }
}

impl BaryxWorld2d {
    pub(crate) fn motor_base(&self, entity: Entity, local: &Transform) -> PhysicsPose2d {
        if let Some(entry) = self.state.bodies.get(&entity)
            && same_rotation(local.rotation, entry.accepted.rotation)
        {
            PhysicsPose2d::new(local.xy(), entry.pose.current.rotation)
        } else {
            PhysicsPose2d::from_transform(local)
        }
    }

    pub(crate) fn record_character_target(&mut self, entity: Entity, target: MotorTarget) {
        if let Some(entry) = self.state.bodies.get_mut(&entity) {
            entry.pose.character_target =
                Some(MotorTarget::chain(entry.pose.character_target, target));
        }
    }

    pub(crate) fn retain_posture_residuals(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        self.state
            .posture_residuals
            .retain(|&entity, _| keep(entity));
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 2] {
        self.state
            .posture_residuals
            .get(&entity)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn set_posture_residual(&mut self, entity: Entity, residual: [f64; 2]) {
        self.state.posture_residuals.insert(entity, residual);
    }

    pub(crate) fn remove_posture_residual(&mut self, entity: Entity) {
        self.state.posture_residuals.remove(&entity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, PhysicsWorld2d, RigidBody2d};
    use nara_app::App;

    #[test]
    fn platformer_ties_prefer_the_configured_support_axis_before_entity_order() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let ecs = app.world_mut().unwrap();
        ecs.resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let [below, above] = [-0.6, 0.6].map(|y| {
            ecs.spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.4),
                Transform::from_xy(2., y),
            ))
            .id()
        });
        let dt = Duration::from_millis(16);
        app.step_fixed(dt).unwrap();
        let world = app
            .world()
            .resource::<PhysicsWorld2d>()
            .inner
            .as_baryx()
            .expect("expected Baryx");
        for (up, expected) in [(Vec2::Y, below), (Vec2::NEG_Y, above)] {
            let character = PlatformerCharacter::new(
                Collider2d::circle(0.6),
                PlatformerConfig {
                    up,
                    ..Default::default()
                },
            )
            .unwrap();
            let filter = QueryPolicy {
                query: Default::default(),
                owner: None,
                push: Some(crate::CharacterPush::default()),
            };
            let (_, pushes, _) = world
                .move_platformer(
                    &character,
                    PhysicsPose2d::IDENTITY,
                    Vec2::X * 4.,
                    dt,
                    filter,
                    None,
                )
                .unwrap();
            assert_eq!(
                pushes.first().map(|p| p.target_entity),
                Some(expected),
                "up={up:?}"
            );
        }
    }
}
