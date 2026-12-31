#[cfg(feature = "rapier")]
use std::f32::consts::PI;
use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use nara_core::Vec2;
use nara_ecs::Component;
#[cfg(feature = "rapier")]
use nara_ecs::Entity;
#[cfg(feature = "rapier")]
use rapier2d::{
    math::{Pose, Vector},
    parry::{
        bounding_volume::BoundingVolume,
        query::{ShapeCastHit, ShapeCastOptions, cast_shapes, contact},
    },
    prelude::{Collider, ColliderHandle, QueryFilterFlags, QueryPipeline, Shape, SharedShape},
};

#[cfg(feature = "rapier")]
use crate::{
    CharacterMovement, TopDownCharacter,
    backend::rapier::RapierWorld2d,
    character::sweep_character,
    native_vector,
    one_way::{
        CharacterPath, NormalizedOneWaySurface, OneWayState, for_each_part_in_bounds,
        shapes_intersect,
    },
    query::validate_sweep,
    scene_vector, validate_shape_pose,
};
use crate::{
    Collider2d, OneWayPassThrough2d, PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d,
    backend::{PlatformerCharacterInner, WorldInner2d},
    nonnegative_finite, positive_finite,
};

#[cfg(feature = "rapier")]
use nara_physics::{GROUND_DOT, GROUND_PREDICTION};
pub(crate) const ONE_WAY_EPSILON: f32 = 1.0e-5;
pub(crate) const NORMAL_NUDGE: f32 = 1.0e-4;
pub(crate) const SWEEP_MIN_STEP: f32 = 1.0e-5;
const SLOPE_EPSILON: f32 = 1.0e-5;
pub(crate) const MAX_SWEEP_ITERS: usize = 20;

/// Optional automatic traversal of small steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerAutostep {
    /// Maximum step height in scene units, greater than zero.
    pub max_height: f32,
    /// Minimum clear width on top of the step, in scene units.
    pub min_width: f32,
    /// Allow stepping onto dynamic bodies.
    pub include_dynamic_bodies: bool,
}

/// Movement configuration for a [`PlatformerCharacter`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerConfig {
    /// World-space up direction. The constructor normalizes this vector.
    pub up: Vec2,
    /// Separation from obstacles in scene units, greater than zero.
    pub margin: f32,
    /// Maximum climb angle measured from up to the surface normal, in radians.
    pub max_slope_climb_angle: f32,
    /// Slope angle at which descending starts to slide along the surface, in radians.
    pub min_slope_slide_angle: f32,
    /// Maximum downward snap distance in scene units when moving from support.
    pub snap_to_ground: Option<f32>,
    /// Automatic step traversal, disabled by default.
    pub autostep: Option<PlatformerAutostep>,
}

impl Default for PlatformerConfig {
    fn default() -> Self {
        Self::for_pixels_per_meter(1.0)
    }
}

impl PlatformerConfig {
    // Posture probes have zero target separation, but still need the same front-face
    // tolerance as movement and support probes for this controller.
    pub(crate) fn one_way_epsilon(self, length_unit: f32) -> f32 {
        self.margin.min(ONE_WAY_EPSILON * length_unit)
    }

    /// Expresses the default 1 cm separation margin in scene units. Angles are unchanged.
    #[must_use]
    pub const fn for_pixels_per_meter(pixels_per_meter: f32) -> Self {
        Self {
            up: Vec2::Y,
            margin: 0.01 * pixels_per_meter,
            max_slope_climb_angle: FRAC_PI_4,
            min_slope_slide_angle: FRAC_PI_4,
            snap_to_ground: None,
            autostep: None,
        }
    }
}

/// A reusable shape and configuration for sweeps with slope, step, and ground handling.
///
/// The caller owns the character's pose, gravity, and velocity. Use a shape overlap query to
/// check placement when starting inside geometry is possible.
#[derive(Component, Clone, Debug)]
pub struct PlatformerCharacter {
    pub(crate) inner: PlatformerCharacterInner,
    pub(crate) config: PlatformerConfig,
}

impl PartialEq for PlatformerCharacter {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config && self.inner.shape.source == other.inner.shape.source
    }
}

impl PlatformerCharacter {
    /// Validated shape and sweep parameters from which the native controller was built.
    pub fn definition(&self) -> (&Collider2d, PlatformerConfig) {
        (&self.inner.shape.source, self.config)
    }

    pub(crate) const fn config(&self) -> PlatformerConfig {
        self.config
    }

    /// Validates the character shape and settings. Slope angles are in `[0, π/2]`.
    pub fn new(source: Collider2d, mut config: PlatformerConfig) -> Result<Self, PhysicsError2d> {
        if !positive_finite(config.margin) {
            return Err(PhysicsError2d::InvalidMargin);
        }
        config.up = crate::character::normalized_direction(config.up)
            .ok_or(PhysicsError2d::InvalidCharacterUp)?;
        if !(0.0..=FRAC_PI_2).contains(&config.max_slope_climb_angle)
            || !(0.0..=FRAC_PI_2).contains(&config.min_slope_slide_angle)
        {
            return Err(PhysicsError2d::InvalidSlopeAngle);
        }
        if config
            .snap_to_ground
            .is_some_and(|distance| !nonnegative_finite(distance))
            || config.autostep.is_some_and(|step| {
                !positive_finite(step.max_height) || !nonnegative_finite(step.min_width)
            })
        {
            return Err(PhysicsError2d::InvalidCharacterDistance);
        }
        let inner = PlatformerCharacterInner::new(source)?;
        Ok(Self { inner, config })
    }
}

/// The outcome of a platformer movement query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlatformerMovement {
    /// World displacement in scene units. Apply once to the authored pose.
    pub translation: Vec2,
    /// The character is supported at the returned position.
    pub grounded: bool,
    /// A contact during movement had a downward-facing normal.
    pub hit_ceiling: bool,
    /// Normal of the first wall or unclimbable slope hit during movement.
    pub wall_normal: Option<Vec2>,
    /// Angle of the supporting surface, in radians from the configured up direction.
    pub slope_angle: Option<f32>,
    /// Counts solid movement contacts and one-way landings. Repeated hits may occur.
    pub collision_count: u32,
}

#[cfg(feature = "rapier")]
impl PlatformerMovement {
    fn record_solid(&mut self, normal: Vector, up: Vector, max_slope_climb_angle: f32) {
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

impl PhysicsWorld2d {
    /// Sweeps a platformer against the latest committed colliders.
    pub fn move_platformer(
        &self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.move_platformer(character, pose, displacement, delta, filter)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world
                .move_platformer(character, pose, displacement, delta, filter.into(), None)
                .map(|(movement, _, _)| movement),
        }
    }

    /// Sweeps and queues bounded central impulses on dynamic obstacles for the next physics step.
    pub fn move_platformer_and_push(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
        push: crate::CharacterPush,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        let mut filter = crate::query::QueryPolicy::from(filter);
        filter.push = push.push_dynamic_bodies.then_some(push);
        self.sweep_platformer_with_pass(character, pose, displacement, delta, filter, None)
    }

    /// Sweeps a platformer with optional drop-through state and records its executed path.
    pub fn move_platformer_with_pass(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        self.sweep_platformer_with_pass(character, pose, displacement, delta, filter.into(), pass)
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
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.sweep_platformer_with_pass(character, pose, displacement, delta, filter, pass)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.sweep_platformer_with_pass(character, pose, displacement, delta, filter, pass)
            }
        }
    }

    pub(crate) fn posture_blocked_collider(
        &self,
        collider: &Collider2d,
        origin: PhysicsPose2d,
        travel: Vec2,
        config: PlatformerConfig,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<bool, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                let shape = collider.native_shape()?;
                let pose = validate_sweep(&shape, origin, travel)?;
                Ok(world.posture_blocked(
                    &shape,
                    &pose,
                    native_vector(travel),
                    config,
                    filter,
                    pass,
                ))
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.posture_blocked(collider, origin, travel, config, filter, pass)
            }
        }
    }
}

#[cfg(feature = "rapier")]
mod rapier_platformer {
    use super::*;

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
            let movement = self.with_platformer_sweep(
                shape,
                character.config,
                &pose,
                filter,
                pass,
                |sweep| {
                    sweep.move_shape(
                        pose,
                        native_vector(displacement),
                        delta.as_secs_f32(),
                        &mut path,
                    )
                },
            )?;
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
        ) -> (CharacterMovement, CharacterPath) {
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
                    return (native, path);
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
                );
                (
                    CharacterMovement {
                        translation: scene_vector(translation),
                        collision_count: result.collision_count,
                    },
                    path,
                )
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

    struct PlatformerSweep<'a> {
        world: &'a RapierWorld2d,
        shape: &'a SharedShape,
        config: PlatformerConfig,
        length_unit: f32,
        surfaces: &'a OneWayState,
        entity: Option<Entity>,
        solids: QueryPipeline<'a>,
        one_way: Option<QueryPipeline<'a>>,
    }

    #[derive(Clone, Copy)]
    struct GroundHit {
        rank: nara_physics::HitRank<crate::simulation::BodyOrder>,
        collider: ColliderHandle,
        time_of_impact: f32,
        normal: Vector,
        point: Vector,
        rise_to_top: f32,
        outward: Vector,
    }

    impl GroundHit {
        fn nearer(first: Option<Self>, second: Option<Self>) -> Option<Self> {
            match (first, second) {
                (Some(first), Some(second)) if first.rank.compare(&second.rank).is_le() => {
                    Some(first)
                }
                (first, second) => second.or(first),
            }
        }

        fn carry(self, queries: &QueryPipeline, seconds: f32) -> Option<Vector> {
            if seconds == 0.0 {
                return None;
            }
            let parent = queries.colliders.get(self.collider)?.parent()?;
            let body = queries.bodies.get(parent)?;
            if body.is_fixed() {
                return None;
            }
            let carry = body.velocity_at_point(self.point) * seconds;
            (carry != Vector::ZERO).then_some(carry)
        }
    }

    #[derive(Clone, Copy)]
    enum SupportCast {
        SolidGround,
        OneWayGround,
        OneWayMovement,
    }

    enum SweepMovement {
        Complete {
            translation: Vector,
            solid_grounded: bool,
        },
        Landed {
            translation: Vector,
            remaining: Vector,
            seconds_left: f32,
            hit: GroundHit,
        },
    }

    impl SweepMovement {
        fn translation(&self) -> Vector {
            match *self {
                Self::Complete { translation, .. } | Self::Landed { translation, .. } => {
                    translation
                }
            }
        }
    }

    impl<'a> PlatformerSweep<'a> {
        fn move_shape(
            &self,
            pose: Pose,
            desired: Vector,
            seconds: f32,
            path: &mut CharacterPath,
        ) -> Result<PlatformerMovement, PhysicsError2d> {
            let up = native_vector(self.config.up);
            let margin = self.config.margin;
            let probe = cast_options(
                margin + NORMAL_NUDGE * self.length_unit,
                GROUND_PREDICTION * self.length_unit,
            );
            let starting_ground = self.ground_hit(&pose, probe, None);
            let mut result = PlatformerMovement::default();
            let (mut translation, landed) =
                self.sweep_movement(pose, desired, seconds, &mut result, path);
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
                )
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
                    self.ground_hit(&end, probe, None)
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
                    obstacles.sweep_movement(end, carry, seconds, &mut result, path);
                translation += carried;
                if !taking_off || carried_landed {
                    let carried_end = Pose::from_translation(carried) * end;
                    let obstacle_ground = obstacles.ground_hit(&carried_end, probe, None);
                    ground = if taking_off {
                        obstacle_ground
                    } else {
                        let relative_end = Pose::from_translation(carried - carry) * end;
                        validate_shape_pose(self.shape, &relative_end)?;
                        GroundHit::nearer(
                            obstacle_ground,
                            self.ground_hit(&relative_end, probe, Some(support.collider)),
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

        fn sweep_movement(
            &self,
            pose: Pose,
            desired: Vector,
            seconds: f32,
            result: &mut PlatformerMovement,
            path: &mut CharacterPath,
        ) -> (Vector, bool) {
            let up = native_vector(self.config.up);
            match self.sweep_solids(pose, desired, seconds, result, path) {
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
                        .sweep_solids(landing_pose, climb, seconds_left * fraction, result, path)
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
                            )
                            .translation();
                    }
                    (translation, normal.dot(up) >= GROUND_DOT)
                }
            }
        }

        fn sweep_solids(
            &self,
            pose: Pose,
            desired: Vector,
            seconds: f32,
            result: &mut PlatformerMovement,
            path: &mut CharacterPath,
        ) -> SweepMovement {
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
                if let Some(landing) = self.one_way_landing(
                    pose,
                    previous,
                    translation,
                    remaining,
                    seconds_left,
                    result,
                ) {
                    path.record(Pose::from_translation(landing.translation()) * pose);
                    return landing;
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
                    )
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
                landing
            } else {
                path.record(Pose::from_translation(translation) * pose);
                SweepMovement::Complete {
                    translation,
                    solid_grounded,
                }
            }
        }

        fn refine_hit_normal(
            &self,
            handle: ColliderHandle,
            hit: &ShapeCastHit,
            hit_pose: &Pose,
            dir: Vector,
        ) -> Vector {
            let base = hit.normal1.try_normalize().unwrap_or(hit.normal1);
            let Some(collider) = self.solids.colliders.get(handle) else {
                return base;
            };
            let collider_pose = *collider.position();
            let (part_pose, part_shape): (Pose, &dyn Shape) = if let Some(compound) =
                collider.shape().as_compound()
            {
                let Some((local_pose, sub)) = compound.shapes().get(hit.subshape1 as usize) else {
                    return base;
                };
                (collider_pose * *local_pose, sub.as_ref())
            } else {
                (collider_pose, collider.shape())
            };
            let margin = self.config.margin;
            let contact_tolerance = 1.0e-3 * self.length_unit;
            let Ok(Some(found)) = contact(
                &part_pose,
                part_shape,
                hit_pose,
                self.shape.as_ref(),
                margin + 2.0 * contact_tolerance,
            ) else {
                return base;
            };
            if found.dist > margin + contact_tolerance {
                return base;
            }
            // `parry2d::query::contact` already returns `normal1` in world space.
            let Some(refined) = found.normal1.try_normalize() else {
                return base;
            };
            if refined.dot(dir) < 0.0 && refined.dot(base) >= 0.9 {
                refined
            } else {
                base
            }
        }

        fn try_autostep(
            &self,
            stair_handle: ColliderHandle,
            character_pos: &Pose,
            up: Vector,
            translation: &mut Vector,
            remaining: &mut Vector,
            path: &mut CharacterPath,
        ) -> bool {
            let Some(autostep) = self.config.autostep else {
                return false;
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
                    return false;
                }
                queries.filter.flags |= QueryFilterFlags::EXCLUDE_DYNAMIC;
            }
            let Some(horizontal_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
                return false;
            };
            if self
                .cast_step_obstacle(&queries, character_pos, up, max_height)
                .is_some()
            {
                return false;
            }
            let shifted = Pose::from_translation(up * max_height) * *character_pos;
            if self
                .cast_step_obstacle(&queries, &shifted, horizontal_dir, min_width)
                .is_some()
            {
                return false;
            }
            let landing_probe = Pose::from_translation(horizontal_dir * min_width) * shifted;
            let Some(hit) = self.cast_step_obstacle(&queries, &landing_probe, -up, max_height)
            else {
                return false;
            };
            let step_height = max_height - hit.time_of_impact;
            if step_height <= SWEEP_MIN_STEP * self.length_unit {
                return false;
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
                return false;
            }
            let step = up * step_height;
            let horizontal_nudge = horizontal_dir * horizontal_dir.dot(*remaining).min(min_width);
            let raised = Pose::from_translation(step) * *character_pos;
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
                    return false;
                }
            }
            *remaining -= step + horizontal_nudge;
            *translation += step + horizontal_nudge;
            path.record(raised);
            path.record(Pose::from_translation(horizontal_nudge) * raised);
            true
        }

        fn cast_step_obstacle(
            &self,
            solids: &QueryPipeline,
            pose: &Pose,
            direction: Vector,
            distance: f32,
        ) -> Option<GroundHit> {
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
            GroundHit::nearer(solid, one_way)
        }

        fn one_way_landing(
            &self,
            origin: Pose,
            from: Vector,
            to: Vector,
            remaining_after_segment: Vector,
            seconds_left: f32,
            result: &mut PlatformerMovement,
        ) -> Option<SweepMovement> {
            let queries = self.one_way.as_ref()?;
            let displacement = to - from;
            let up = native_vector(self.config.up);
            if displacement == Vector::ZERO {
                return None;
            }
            let pose = Pose::from_translation(from) * origin;
            let hit = self.cast_support(
                queries,
                &pose,
                displacement,
                cast_options(self.config.margin, 1.0),
                SupportCast::OneWayMovement,
                None,
            )?;
            result.record_solid(hit.normal, up, self.config.max_slope_climb_angle);
            let travelled = displacement * hit.time_of_impact;
            Some(SweepMovement::Landed {
                translation: from + travelled,
                seconds_left: seconds_left
                    * (1.0
                        - travelled.length()
                            / (displacement.length() + remaining_after_segment.length()))
                    .max(0.0),
                // The rest of this segment and Rapier's remaining motion already account for solids.
                remaining: displacement - travelled + remaining_after_segment,
                hit,
            })
        }

        fn ground_hit(
            &self,
            pose: &Pose,
            options: ShapeCastOptions,
            only: Option<ColliderHandle>,
        ) -> Option<GroundHit> {
            let up = native_vector(self.config.up);
            let solid = self.cast_support(
                &self.solids,
                pose,
                -up,
                options,
                SupportCast::SolidGround,
                only,
            );
            let one_way = self.one_way.as_ref().and_then(|queries| {
                self.cast_support(queries, pose, -up, options, SupportCast::OneWayGround, only)
            });
            GroundHit::nearer(solid, one_way)
        }

        fn cast_support(
            &self,
            queries: &QueryPipeline,
            pose: &Pose,
            direction: Vector,
            options: ShapeCastOptions,
            cast: SupportCast,
            only: Option<ColliderHandle>,
        ) -> Option<GroundHit> {
            let shape = self.shape.as_ref();
            let up = native_vector(self.config.up);
            let motion_epsilon = direction.length() * ONE_WAY_EPSILON;
            let margin = self.config.margin;
            let epsilon = self.config.one_way_epsilon(self.length_unit);
            let end = Pose::from_translation(direction * options.max_time_of_impact) * *pose;
            let bounds = shape
                .compute_aabb(pose)
                .merged(&shape.compute_aabb(&end))
                .loosened(options.target_distance + epsilon);
            let mut nearest: Option<GroundHit> = None;
            for (handle, collider) in queries.intersect_aabb_conservative(bounds) {
                if only.is_some_and(|only| only != handle) {
                    continue;
                }
                let Some(entity) = self.world.collider_entity(handle) else {
                    continue;
                };
                let order = self.world.body_order_key(entity);
                let collider_pose = collider.position();
                let surface = self.surfaces.surface(handle);
                let outward = surface.map_or(up, |surface| surface.normal(collider_pose));
                if surface.is_some() && direction.dot(outward) > motion_epsilon {
                    continue;
                }
                let feet = surface.and_then(|_| character_support_point(shape, pose, -outward));
                for_each_part_in_bounds(collider, &bounds, |index, part_pose, part| {
                    if surface.is_some()
                        && self.surfaces.ignores_sweep_part(self.entity, handle, index)
                        && shapes_intersect(pose, shape, part_pose, part)
                    {
                        return;
                    }
                    let height = feet.zip(part.as_support_map()).map(|(feet, part)| {
                        (feet - part.support_point(part_pose, outward)).dot(outward)
                    });
                    // Tangential travel above the entire part cannot enter its front.
                    // Avoid recasting against a rounded corner after climbing onto the top.
                    if height.is_some_and(|h| h >= -epsilon)
                        && direction.dot(outward) >= -motion_epsilon
                    {
                        return;
                    }
                    // A negative height only puts the feet below the part's highest point.
                    // On a slope or curved face the character may still be separated.
                    let hit = if let (Some(surface), Some(height)) = (surface, height)
                        && height < -epsilon
                        && let Ok(Some(hit)) = contact(part_pose, part, pose, shape, 0.0)
                        && hit.dist <= 0.0
                    {
                        if hit.dist < -surface.tolerance {
                            return;
                        }
                        Some(GroundHit {
                            rank: nara_physics::HitRank {
                                distance: 0.,
                                quality: hit.normal1.dot(up),
                                order,
                                part: index,
                            },
                            collider: handle,
                            time_of_impact: 0.0,
                            point: hit.point1,
                            normal: hit.normal1,
                            rise_to_top: margin - height,
                            outward,
                        })
                    } else {
                        cast_shapes(
                            part_pose,
                            Vector::ZERO,
                            part,
                            pose,
                            direction,
                            shape,
                            options,
                        )
                        .ok()
                        .flatten()
                        .map(|hit| GroundHit {
                            rank: nara_physics::HitRank {
                                distance: hit.time_of_impact,
                                quality: (part_pose.rotation * hit.normal1).dot(up),
                                order,
                                part: index,
                            },
                            collider: handle,
                            time_of_impact: hit.time_of_impact,
                            normal: part_pose.rotation * hit.normal1,
                            point: *part_pose * hit.witness1,
                            rise_to_top: height.map_or(0.0, |height| {
                                (margin - height - direction.dot(outward) * hit.time_of_impact)
                                    .max(0.0)
                            }),
                            outward,
                        })
                    };
                    if let Some(hit) = hit
                        && (surface.is_none()
                            || (NormalizedOneWaySurface::faces(hit.normal, outward)
                                && hit.normal.dot(direction) < -motion_epsilon))
                        && (matches!(cast, SupportCast::OneWayMovement)
                            || hit.normal.dot(up) >= GROUND_DOT)
                        && nearest.is_none_or(|old| hit.rank.compare(&old.rank).is_lt())
                    {
                        nearest = Some(hit);
                    }
                });
            }
            nearest
        }
    }

    fn character_support_point(
        shape: &dyn Shape,
        pose: &Pose,
        direction: Vector,
    ) -> Option<Vector> {
        if let Some(map) = shape.as_support_map() {
            return Some(map.support_point(pose, direction));
        }
        // A polyline has no convex support map, but its extreme vertex still defines foot height.
        let local = pose.rotation.inverse() * direction;
        let vertex = shape
            .as_polyline()?
            .vertices()
            .iter()
            .max_by(|a, b| a.dot(local).total_cmp(&b.dot(local)))?;
        Some(*pose * *vertex)
    }

    fn cast_options(margin: f32, distance: f32) -> ShapeCastOptions {
        ShapeCastOptions {
            target_distance: margin,
            stop_at_penetration: false,
            max_time_of_impact: distance,
            compute_impact_geometry_on_penetration: true,
        }
    }
} // mod rapier_platformer

pub(crate) fn project_tangent(vector: Vec2, normal: Vec2) -> Vec2 {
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

pub(crate) fn slide_along_surface(
    desired: Vec2,
    remaining: Vec2,
    normal: Vec2,
    up: Vec2,
    is_wall: bool,
    is_nonslip_slope: bool,
    length_unit: f32,
) -> Vec2 {
    let slide = project_tangent(remaining, normal);
    let horiz_input = desired - up * desired.dot(up);
    let horiz_slide = project_tangent(horiz_input, normal);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CharacterPush, CollisionGroups2d, LockedAxes2d, OneWayCollider2d, Physics2dPlugin,
        PhysicsBackend, RigidBody2d, Sensor2d, TopDownCharacter, Velocity2d,
        simulation::TEST_BACKENDS,
    };
    use nara_app::App;
    use nara_scene::spatial::Transform;

    const STEP: Duration = Duration::from_millis(10);
    const BALL: Collider2d = Collider2d::Circle { radius: 0.25 };
    const FLOOR: Collider2d = Collider2d::Box {
        half_extents: Vec2::new(2.0, 0.125),
    };

    fn scene(backend: PhysicsBackend) -> App {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::with_backend(backend))
            .unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        app
    }

    #[test]
    fn sweeps_obey_sensor_and_group_filters_even_for_zero_masks() {
        let platformer = PlatformerCharacter::new(BALL, PlatformerConfig::default()).unwrap();
        let top_down = TopDownCharacter::new(BALL, 0.01).unwrap();
        let start = PhysicsPose2d::new(Vec2::Y, 0.);
        let desired = Vec2::NEG_Y * 2.;
        for &backend in TEST_BACKENDS {
            for one_way in [false, true] {
                for zero_mask in [false, true] {
                    let mut app = scene(backend);
                    let world = app.world_mut().unwrap();
                    let mut floor = world.spawn((FLOOR, Sensor2d));
                    if one_way {
                        floor.insert(OneWayCollider2d::default());
                    }
                    if zero_mask {
                        floor.insert(CollisionGroups2d::new(1, 0));
                    }
                    app.step_fixed(STEP).unwrap();
                    let physics = app.world().resource::<PhysicsWorld2d>();
                    for (include_sensors, groups, blocked) in [
                        (false, None, false),
                        (true, None, true),
                        (true, Some(CollisionGroups2d::ALL), !zero_mask),
                    ] {
                        let filter = PhysicsQueryFilter2d {
                            include_sensors,
                            groups,
                            ..Default::default()
                        };
                        let movement = physics
                            .move_platformer(&platformer, start, desired, STEP, filter)
                            .unwrap();
                        let top = physics
                            .move_top_down_character_with_filter(
                                &top_down, start, desired, STEP, filter,
                            )
                            .unwrap();
                        for translation in [movement.translation, top.translation] {
                            assert_eq!(
                                translation.y > -1.,
                                blocked,
                                "{backend:?} {one_way} {zero_mask} {filter:?} {translation:?}"
                            );
                            if !blocked {
                                assert_eq!(translation, desired);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn zero_travel_checks_posture_but_does_not_move_an_overlapping_platformer() {
        for &backend in TEST_BACKENDS {
            let mut app = scene(backend);
            let floor = app.world_mut().unwrap().spawn(FLOOR).id();
            app.step_fixed(STEP).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            let pose = PhysicsPose2d::new(Vec2::Y * 0.3, 0.);
            let config = PlatformerConfig::default();
            let check = |travel, exclude| {
                physics.posture_blocked_collider(
                    &BALL,
                    pose,
                    travel,
                    config,
                    PhysicsQueryFilter2d {
                        exclude,
                        ..Default::default()
                    }
                    .into(),
                    None,
                )
            };
            assert_eq!(check(Vec2::ZERO, None), Ok(true));
            assert_eq!(check(Vec2::ZERO, Some(floor)), Ok(false));
            assert_eq!(
                check(Vec2::NAN, None),
                Err(PhysicsError2d::InvalidDisplacement)
            );
            let platformer = PlatformerCharacter::new(BALL, config).unwrap();
            let movement = physics
                .move_platformer(&platformer, pose, Vec2::ZERO, STEP, Default::default())
                .unwrap();
            assert_eq!(movement.translation, Vec2::ZERO);
            assert_eq!(movement.collision_count, 0);
        }
    }

    #[test]
    fn fixed_digest_only_tracks_character_interactions_with_registered_endpoints() {
        for &backend in TEST_BACKENDS {
            let mut app = scene(backend);
            let world = app.world_mut().unwrap();
            let platform = world.spawn((FLOOR, OneWayCollider2d::default())).id();
            let owner = world.spawn_empty().id();
            let target = world
                .spawn((RigidBody2d::Dynamic, BALL, Transform::from_xy(1., 2.)))
                .id();
            app.step_fixed(STEP).unwrap();
            let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
            let encode = |physics: &PhysicsWorld2d, tracked: &[nara_ecs::Entity]| {
                let order = |e| tracked.iter().position(|&id| id == e).map(|i| i as u64);
                let mut bytes = nara_app::FixedBytes::new(&order);
                physics.encode_solver_state(tracked, &mut bytes);
                bytes.try_finish().unwrap()
            };
            let tracked = [platform, owner, target];
            let baseline = encode(&physics, &[platform]);
            let before = encode(&physics, &tracked);
            let character = PlatformerCharacter::new(BALL, Default::default()).unwrap();
            physics
                .move_platformer_with_pass(
                    &character,
                    PhysicsPose2d::IDENTITY,
                    Vec2::ZERO,
                    STEP,
                    PhysicsQueryFilter2d {
                        exclude: Some(owner),
                        ..Default::default()
                    },
                    Some(&OneWayPassThrough2d {
                        ignored_platforms: vec![platform],
                        ..Default::default()
                    }),
                )
                .unwrap();
            let passage = encode(&physics, &tracked);
            assert_ne!(before, passage, "{backend:?}");
            assert_eq!(baseline, encode(&physics, &[platform]), "{backend:?}");
            physics
                .move_platformer_and_push(
                    &character,
                    PhysicsPose2d::new(Vec2::Y * 2., 0.),
                    Vec2::X,
                    STEP,
                    Default::default(),
                    CharacterPush::default(),
                )
                .unwrap();
            assert_ne!(passage, encode(&physics, &tracked), "{backend:?}");
            assert_eq!(baseline, encode(&physics, &[platform]), "{backend:?}");
        }
    }

    #[test]
    fn pending_push_rechecks_sensor_and_locked_translation_before_application() {
        for &backend in TEST_BACKENDS {
            for (sensor, locked) in [(false, false), (true, false), (false, true)] {
                let mut app = scene(backend);
                let target = app
                    .world_mut()
                    .unwrap()
                    .spawn((
                        RigidBody2d::Dynamic,
                        BALL,
                        Transform::from_xy(1., 0.),
                        Velocity2d::default(),
                    ))
                    .id();
                app.step_fixed(STEP).unwrap();
                let controller = PlatformerCharacter::new(BALL, Default::default()).unwrap();
                let world = app.world_mut().unwrap();
                let movement = world
                    .resource_mut::<PhysicsWorld2d>()
                    .move_platformer_and_push(
                        &controller,
                        PhysicsPose2d::IDENTITY,
                        Vec2::X,
                        Duration::from_millis(100),
                        Default::default(),
                        CharacterPush::default(),
                    )
                    .unwrap();
                assert!(movement.collision_count > 0);
                if sensor {
                    world.entity_mut(target).insert(Sensor2d);
                }
                if locked {
                    world.entity_mut(target).insert(LockedAxes2d {
                        lock_translation_x: true,
                        ..Default::default()
                    });
                }
                app.step_fixed(STEP).unwrap();
                let velocity = app.world().get::<Velocity2d>(target).unwrap().linear;
                if sensor || locked {
                    assert_eq!(velocity, Vec2::ZERO);
                } else {
                    assert!(velocity.x > 0.);
                }
            }
        }
    }
}
