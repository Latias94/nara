use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use nara_core::Vec3;
use nara_ecs::{Component, Entity};

use crate::{
    Collider3d, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d,
    backend::{CharacterController3dInner, WorldInner3d},
    nonnegative_finite, positive_finite, unit_vector,
};

/// Optional automatic traversal of small steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterAutostep3d {
    /// Maximum step height in scene units, greater than zero.
    pub max_height: f32,
    /// Minimum clear width on top of the step, in scene units.
    pub min_width: f32,
    /// Allow stepping onto dynamic bodies.
    pub include_dynamic_bodies: bool,
}

/// Movement configuration for a [`CharacterController3d`]. Angles are in radians.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterConfig3d {
    /// World-space up. The constructor normalizes this vector.
    pub up: Vec3,
    /// Separation from obstacles in scene units, greater than zero.
    pub margin: f32,
    pub max_slope_climb_angle: f32,
    pub min_slope_slide_angle: f32,
    /// Maximum downward snap distance in scene units when leaving support.
    pub snap_to_ground: Option<f32>,
    pub autostep: Option<CharacterAutostep3d>,
    /// Enable pushing dynamic bodies when using the mutating movement query or the ECS motor.
    pub push_dynamic_bodies: bool,
    /// Mass used for character impulses. Defaults to the shape's mass at density 1.
    pub character_mass: Option<f32>,
}

impl Default for CharacterConfig3d {
    fn default() -> Self {
        Self {
            up: Vec3::Y,
            margin: 0.01,
            max_slope_climb_angle: FRAC_PI_4,
            min_slope_slide_angle: FRAC_PI_4,
            snap_to_ground: None,
            autostep: None,
            push_dynamic_bodies: false,
            character_mass: None,
        }
    }
}

/// A reusable convex shape and movement configuration for sweeps with sliding and grounding.
///
/// The caller owns pose, gravity, and velocity. If the starting position might overlap an
/// obstacle, check placement with [`PhysicsWorld3d::overlap_shape`].
#[derive(Component, Clone, Debug)]
pub struct CharacterController3d {
    source: Collider3d,
    config: CharacterConfig3d,
    up: Vec3,
    pub(crate) inner: CharacterController3dInner,
}

impl PartialEq for CharacterController3d {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source && self.config == other.config && self.up == other.up
    }
}

impl CharacterController3d {
    /// Validated shape and sweep parameters from which the controller was built.
    pub fn definition(&self) -> (&Collider3d, CharacterConfig3d) {
        (&self.source, self.config)
    }

    /// Validates the shape and config and prepares a reusable controller.
    pub fn new(shape: &Collider3d, config: CharacterConfig3d) -> Result<Self, PhysicsError3d> {
        if shape.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
        if !positive_finite(config.margin) {
            return Err(PhysicsError3d::InvalidMargin);
        }
        let up = unit_vector(config.up).ok_or(PhysicsError3d::InvalidCharacterUp)?;
        if !(0.0..=FRAC_PI_2).contains(&config.max_slope_climb_angle)
            || !(0.0..=FRAC_PI_2).contains(&config.min_slope_slide_angle)
        {
            return Err(PhysicsError3d::InvalidSlopeAngle);
        }
        if config
            .snap_to_ground
            .is_some_and(|distance| !nonnegative_finite(distance))
            || config.autostep.is_some_and(|step| {
                !positive_finite(step.max_height) || !nonnegative_finite(step.min_width)
            })
        {
            return Err(PhysicsError3d::InvalidCharacterDistance);
        }
        if config
            .character_mass
            .is_some_and(|mass| !positive_finite(mass))
        {
            return Err(PhysicsError3d::InvalidCharacterMass);
        }
        let source = shape.clone();
        let inner = CharacterController3dInner::new(&source, config, up)?;
        Ok(Self {
            source,
            config,
            up,
            inner,
        })
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_controller(
        &self,
    ) -> Result<&crate::backend::baryx::BaryxCharacter3d, PhysicsError3d> {
        self.inner
            .baryx_controller(&self.source, self.config, self.up)
    }
}

/// The effective movement of a character after contact, slopes, and optional stepping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterMovement3d {
    /// Apply this world displacement once to the authored pose.
    pub translation: Vec3,
    pub grounded: bool,
    /// The solver allowed unrestricted tangential travel at a contact.
    pub sliding: bool,
    /// Number of collision callbacks. Repeated hits on one collider are possible.
    pub collision_count: u32,
    pub ground_normal: Option<Vec3>,
    pub ground_entity: Option<Entity>,
    /// World displacement contributed by the starting support and allowed by the carry sweep.
    pub ground_carry: Vec3,
    pub wall_normal: Option<Vec3>,
    pub wall_entity: Option<Entity>,
    pub hit_ceiling: bool,
    pub ceiling_normal: Option<Vec3>,
    pub ceiling_entity: Option<Entity>,
    /// Angle between the supporting normal and configured up, in radians.
    pub slope_angle: Option<f32>,
}

impl PhysicsWorld3d {
    /// Computes a character's movement against the latest committed physics state.
    ///
    /// Pass an already integrated world displacement for `delta`. Set `filter.exclude` to the
    /// character's entity if it has a collider. The controller only queries the world.
    pub fn move_character(
        &self,
        character: &CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.move_character(character, pose, displacement, delta, filter)
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                world.move_character(character, pose, displacement, delta, filter)
            }
        }
    }

    /// Sweeps as in [`Self::move_character`] and queues impulses for the next physics step if pushing is enabled.
    /// Apply the returned character displacement once. Dynamic body poses update at the fixed step.
    pub fn move_character_and_push(
        &mut self,
        character: &CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        self.move_character_and_push_matching(
            character,
            pose,
            displacement,
            delta,
            (filter, None),
            |_| true,
        )
    }

    /// Sweep with an explicit push policy, overriding the controller defaults for this step.
    pub fn move_character_with_push(
        &mut self,
        character: &CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
        push: crate::CharacterPush,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        self.move_character_and_push_matching(
            character,
            pose,
            displacement,
            delta,
            (filter, Some(push)),
            |_| true,
        )
    }

    pub(crate) fn move_character_and_push_matching(
        &mut self,
        character: &CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter_push: (PhysicsQueryFilter3d, Option<crate::CharacterPush>),
        include: impl Fn(Entity) -> bool,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.move_character_and_push_matching(
                character,
                pose,
                displacement,
                delta,
                filter_push,
                include,
            ),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.move_character_and_push_matching(
                character,
                pose,
                displacement,
                delta,
                filter_push,
                include,
            ),
        }
    }
}

#[cfg(feature = "rapier")]
pub(crate) use rapier_impl::{PendingPush, RapierCharacter3d};

#[cfg(feature = "rapier")]
mod rapier_impl {
    use super::*;
    use rapier3d::{
        control::{
            CharacterAutostep, CharacterCollision, CharacterLength, KinematicCharacterController,
        },
        geometry::ContactManifold,
        math::{Pose, Vector},
        parry::{
            bounding_volume::BoundingVolume,
            query::{DefaultQueryDispatcher, PersistentQueryDispatcher, contact},
        },
        prelude::{Collider, ColliderHandle, QueryPipeline, Shape, SharedShape},
    };

    use crate::{
        backend::rapier::RapierWorld3d, native_vector, query::validate_sweep, scene_vector,
    };

    #[derive(Clone, Debug)]
    pub(crate) struct RapierCharacter3d {
        shape: SharedShape,
        native: KinematicCharacterController,
        push_mass: Option<f32>,
        margin: f32,
    }

    impl RapierCharacter3d {
        pub(crate) fn new(
            shape: &Collider3d,
            config: CharacterConfig3d,
            up: Vec3,
        ) -> Result<Self, PhysicsError3d> {
            let shape = shape.native_shape()?;
            let push_mass = config.push_dynamic_bodies.then(|| {
                config
                    .character_mass
                    .unwrap_or_else(|| shape.mass_properties(1.0).mass())
            });
            Ok(Self {
                shape,
                push_mass,
                margin: config.margin,
                native: KinematicCharacterController {
                    up: native_vector(up),
                    offset: CharacterLength::Absolute(config.margin),
                    normal_nudge_factor: config.margin * 0.1,
                    max_slope_climb_angle: config.max_slope_climb_angle,
                    min_slope_slide_angle: config.min_slope_slide_angle,
                    snap_to_ground: config.snap_to_ground.map(CharacterLength::Absolute),
                    autostep: config.autostep.map(|step| CharacterAutostep {
                        max_height: CharacterLength::Absolute(step.max_height),
                        min_width: CharacterLength::Absolute(step.min_width),
                        include_dynamic_bodies: step.include_dynamic_bodies,
                    }),
                    ..Default::default()
                },
            })
        }
    }

    impl RapierWorld3d {
        pub(crate) fn move_character(
            &self,
            character: &CharacterController3d,
            pose: PhysicsPose3d,
            displacement: Vec3,
            delta: Duration,
            filter: PhysicsQueryFilter3d,
        ) -> Result<CharacterMovement3d, PhysicsError3d> {
            let rapier = &character.inner.0.rapier;
            let pose = validate_sweep(&rapier.shape, pose, displacement)?;
            self.with_queries(filter, |queries| {
                rapier.sweep(
                    self,
                    queries,
                    pose,
                    native_vector(displacement),
                    delta.as_secs_f32(),
                    |_| {},
                )
            })
        }

        pub(crate) fn move_character_and_push_matching(
            &mut self,
            character: &CharacterController3d,
            pose: PhysicsPose3d,
            displacement: Vec3,
            delta: Duration,
            (filter, settings): (PhysicsQueryFilter3d, Option<crate::CharacterPush>),
            include: impl Fn(Entity) -> bool,
        ) -> Result<CharacterMovement3d, PhysicsError3d> {
            let rapier = &character.inner.0.rapier;
            let pose = validate_sweep(&rapier.shape, pose, displacement)?;
            let seconds = delta.as_secs_f32();
            let push = settings
                .or_else(|| {
                    rapier.push_mass.map(|character_mass| crate::CharacterPush {
                        character_mass,
                        ..Default::default()
                    })
                })
                .filter(|p| p.push_dynamic_bodies && !delta.is_zero());
            if push.is_some() && !(displacement / seconds).length_squared().is_finite() {
                return Err(PhysicsError3d::InvalidDisplacement);
            }
            let mut hits = Vec::new();
            let movement = self.with_queries_matching(filter, &include, |queries| {
                rapier.sweep(
                    self,
                    queries,
                    pose,
                    native_vector(displacement),
                    seconds,
                    |hit| {
                        if push.is_some() {
                            hits.push(hit);
                        }
                    },
                )
            })?;
            if let Some(push) = push {
                self.push_hits(push, &hits);
            }
            Ok(movement)
        }
    }

    use nara_physics::{GROUND_DOT, GROUND_PREDICTION};

    #[derive(Clone, Copy)]
    struct GroundHit {
        rank: nara_physics::HitRank<nara_scene::EntityOrderKey>,
        collider: ColliderHandle,
        normal: Vector,
        point: Vector,
    }

    impl GroundHit {
        fn prefer(self, other: Self) -> Self {
            if other.rank.compare(&self.rank).is_lt() {
                other
            } else {
                self
            }
        }

        fn carry(self, queries: &QueryPipeline, seconds: f32) -> Vector {
            queries
                .colliders
                .get(self.collider)
                .and_then(Collider::parent)
                .and_then(|handle| queries.bodies.get(handle))
                .filter(|body| !body.is_fixed())
                .map_or(Vector::ZERO, |body| {
                    body.velocity_at_point(self.point) * seconds
                })
        }
    }

    impl RapierCharacter3d {
        fn sweep(
            &self,
            world: &RapierWorld3d,
            queries: QueryPipeline<'_>,
            pose: Pose,
            desired: Vector,
            seconds: f32,
            mut on_hit: impl FnMut(PushHit),
        ) -> Result<CharacterMovement3d, PhysicsError3d> {
            let up = self.native.up;
            let mut movement = CharacterMovement3d::default();
            let mut sweep_segment = |query: &QueryPipeline, pose: &Pose, desired| {
                let mut incident = IncidentMotion::new(desired, seconds);
                self.native
                    .move_shape(0.0, query, self.shape.as_ref(), pose, desired, |mut hit| {
                        // Resolve reported obstacles and push recipients across equal-TOI contacts.
                        let direction = hit.translation_remaining.try_normalize().or_else(|| {
                            (hit.translation_applied - incident.previous).try_normalize()
                        });
                        if let Some(direction) = direction {
                            let start = Pose::from_translation(incident.previous) * *pose;
                            let options = rapier3d::parry::query::ShapeCastOptions {
                                target_distance: self.margin,
                                stop_at_penetration: false,
                                max_time_of_impact: hit.hit.time_of_impact.next_up(),
                                compute_impact_geometry_on_penetration: true,
                            };
                            if let Some((handle, candidate)) = world.stable_cast(
                                query,
                                &self.shape,
                                &start,
                                direction,
                                options,
                                up,
                            ) && candidate.time_of_impact == hit.hit.time_of_impact
                            {
                                hit.handle = handle;
                                hit.hit = candidate;
                            }
                        }
                        movement.collision_count += 1;
                        let collider = query.colliders.get(hit.handle);
                        let normal = collider.map_or(hit.hit.normal1, |collider| {
                            self.surface_normal(collider, &hit)
                        });
                        let facing = normal.dot(up);
                        let entity =
                            collider.map(|collider| Entity::from_bits(collider.user_data as u64));
                        if facing < -GROUND_DOT && !movement.hit_ceiling {
                            movement.hit_ceiling = true;
                            movement.ceiling_normal = Some(scene_vector(normal));
                            movement.ceiling_entity = entity;
                        } else if facing >= -GROUND_DOT
                            && movement.wall_normal.is_none()
                            && facing.clamp(-1.0, 1.0).acos() >= self.native.max_slope_climb_angle
                        {
                            movement.wall_normal = Some(scene_vector(normal));
                            movement.wall_entity = entity;
                        }
                        on_hit(incident.hit(&hit, normal));
                    })
            };

            let starting_ground = self.ground(world, &queries, &pose, None);
            let vertical = up * desired.dot(up);
            let horizontal = desired - vertical;
            let non_slip_ground = starting_ground.filter(|support| {
                support.normal.dot(up) >= self.native.min_slope_slide_angle.cos()
            });
            let split_grounded_sweep = non_slip_ground.is_some()
                && desired.dot(up) < 0.0
                && horizontal.length_squared() > 0.0;
            let (swept_translation, mut sliding) = if split_grounded_sweep {
                let first = sweep_segment(&queries, &pose, horizontal);
                let mid = Pose::from_translation(first.translation) * pose;
                let second = sweep_segment(&queries, &mid, vertical);
                (
                    first.translation + second.translation,
                    first.is_sliding_down_slope || second.is_sliding_down_slope,
                )
            } else {
                let swept = sweep_segment(&queries, &pose, desired);
                let settled_idle = horizontal.length_squared() == 0.0
                    && desired.dot(up) < 0.0
                    && !swept.is_sliding_down_slope
                    && non_slip_ground.is_some_and(|support| {
                        support.rank.distance >= 0.0
                            && support.rank.distance <= self.margin + 1.0e-4
                    });
                let translation = if settled_idle {
                    Vector::ZERO
                } else {
                    swept.translation
                };
                (translation, swept.is_sliding_down_slope)
            };
            let end = Pose::from_translation(swept_translation) * pose;
            let separation_axis = starting_ground.map_or(up, |support| support.normal);
            let taking_off = desired.dot(separation_axis) > 0.0
                && swept_translation.dot(separation_axis) > self.margin * 0.1;
            let mut ground = if taking_off {
                None
            } else {
                self.ground(world, &queries, &end, None)
            };
            let mut carry = Vector::ZERO;
            if let Some(support) = starting_ground
                && ground.is_none_or(|ground| ground.collider == support.collider)
            {
                let displacement = support.carry(&queries, seconds);
                if displacement != Vector::ZERO {
                    validate_sweep(
                        &self.shape,
                        PhysicsPose3d::from_native(&end),
                        scene_vector(displacement),
                    )?;
                    let obstacles =
                        queries.with_filter(queries.filter.exclude_collider(support.collider));
                    let carried = sweep_segment(&obstacles, &end, displacement);
                    carry = carried.translation;
                    sliding |= carried.is_sliding_down_slope;
                    let carried_end = Pose::from_translation(carry) * end;
                    ground = self.ground(world, &obstacles, &carried_end, None);
                    if !taking_off {
                        let relative_end = Pose::from_translation(carry - displacement) * end;
                        if let Some(hit) =
                            self.ground(world, &queries, &relative_end, Some(support.collider))
                        {
                            ground = Some(ground.map_or(hit, |other| hit.prefer(other)));
                        }
                    }
                }
            }
            movement.translation = scene_vector(swept_translation + carry);
            movement.sliding = sliding;
            movement.ground_carry = scene_vector(carry);
            movement.grounded = ground.is_some();
            if let Some(ground) = ground {
                movement.ground_normal = Some(scene_vector(ground.normal));
                movement.ground_entity = queries
                    .colliders
                    .get(ground.collider)
                    .map(|collider| Entity::from_bits(collider.user_data as u64));
                movement.slope_angle = Some(ground.normal.dot(up).clamp(0.0, 1.0).acos());
            }
            Ok(movement)
        }

        fn surface_normal(&self, collider: &Collider, hit: &CharacterCollision) -> Vector {
            let normal = hit.hit.normal1;
            let collider_pose = *collider.position();
            let (pose, shape): (_, &dyn Shape) = if let Some(compound) =
                collider.shape().as_compound()
            {
                let Some((pose, shape)) = compound.shapes().get(hit.hit.subshape1 as usize) else {
                    return normal;
                };
                (collider_pose * *pose, shape.as_ref())
            } else {
                (collider_pose, collider.shape())
            };
            contact(
                &pose,
                shape,
                &hit.character_pos,
                self.shape.as_ref(),
                self.margin * 1.1,
            )
            .ok()
            .flatten()
            .map(|contact| contact.normal1)
            .filter(|refined| refined.dot(normal) >= 0.9)
            .unwrap_or(normal)
        }

        fn ground(
            &self,
            world: &RapierWorld3d,
            queries: &QueryPipeline,
            pose: &Pose,
            only: Option<ColliderHandle>,
        ) -> Option<GroundHit> {
            let prediction = self.margin + GROUND_PREDICTION;
            let bounds = self.shape.compute_aabb(pose).loosened(prediction);
            let mut manifolds: Vec<ContactManifold> = Vec::new();
            let mut ground = None;
            for (handle, collider) in queries.intersect_aabb_conservative(bounds) {
                if only.is_some_and(|only| only != handle) {
                    continue;
                }
                let Some(entity) = world.collider_entity(handle) else {
                    continue;
                };
                manifolds.clear();
                let relative = collider.position().inv_mul(pose);
                if DefaultQueryDispatcher
                    .contact_manifolds(
                        &relative,
                        collider.shape(),
                        self.shape.as_ref(),
                        prediction,
                        &mut manifolds,
                        &mut None,
                    )
                    .is_err()
                {
                    continue;
                }
                for manifold in &manifolds {
                    let part = *collider.position()
                        * manifold.subshape_pos1().copied().unwrap_or(Pose::IDENTITY);
                    let normal = part.rotation * manifold.local_n1;
                    if normal.dot(self.native.up) >= GROUND_DOT
                        && let Some(point) = manifold
                            .find_deepest_contact()
                            .filter(|point| point.dist <= prediction)
                    {
                        let hit = GroundHit {
                            rank: nara_physics::HitRank {
                                distance: point.dist,
                                quality: normal.dot(self.native.up),
                                order: world.entity_order(entity),
                                part: manifold.subshape1,
                            },
                            collider: handle,
                            normal,
                            point: part * point.local_p1,
                        };
                        ground = Some(ground.map_or(hit, |other| hit.prefer(other)));
                    }
                }
            }
            ground
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) struct PushHit {
        pub handle: ColliderHandle,
        pub normal: Vector,
        pub point: Vector,
        pub velocity: Vector,
    }

    struct IncidentMotion {
        seconds: f32,
        max_speed: f32,
        previous: Vector,
    }

    impl IncidentMotion {
        fn new(desired: Vector, seconds: f32) -> Self {
            Self {
                seconds,
                max_speed: if seconds > 0.0 {
                    desired.length() / seconds
                } else {
                    0.0
                },
                previous: Vector::ZERO,
            }
        }

        fn hit(&mut self, collision: &CharacterCollision, normal: Vector) -> PushHit {
            let remaining = collision.translation_remaining;
            let distance = collision.hit.time_of_impact + remaining.length();
            let direction = remaining
                .try_normalize()
                .or_else(|| (collision.translation_applied - self.previous).try_normalize())
                .unwrap_or_default();
            let speed = if self.seconds > 0.0 && distance > 0.0 {
                let incoming = (distance / self.seconds).min(self.max_speed);
                self.seconds *= remaining.length() / distance;
                incoming
            } else {
                0.0
            };
            self.previous = collision.translation_applied;
            PushHit {
                handle: collision.handle,
                normal,
                point: collision.hit.witness1,
                velocity: direction * speed,
            }
        }
    }

    #[derive(Clone)]
    pub(crate) struct PendingPush {
        local_point: Vector,
        handle: ColliderHandle,
        direction: Vector,
        velocity: Vector,
        push: crate::CharacterPush,
    }

    impl PendingPush {
        fn resolve(
            &self,
            target_entity: nara_ecs::Entity,
        ) -> nara_physics::PendingCharacterPush<Vector> {
            nara_physics::PendingCharacterPush {
                target_entity,
                local_point: self.local_point,
                direction: self.direction,
                velocity: self.velocity,
                push: self.push,
            }
        }
    }

    impl RapierWorld3d {
        pub(crate) fn encode_pending_pushes(&self, out: &mut nara_app::FixedBytes<'_>) {
            let pushes: Vec<_> = self
                .pending_pushes
                .iter()
                .filter_map(|p| Some(p.resolve(self.collider_entity(p.handle)?)))
                .collect();
            nara_physics::encode_pending_pushes(&pushes, out, |v| v.to_array());
        }

        pub(crate) fn push_hits(&mut self, push: crate::CharacterPush, hits: &[PushHit]) {
            let start = self.pending_pushes.len();
            for &PushHit {
                handle,
                normal,
                point,
                velocity,
            } in hits
            {
                let collider = &self.native.colliders[handle];
                let Some(parent) = collider.parent() else {
                    continue;
                };
                let body = &self.native.bodies[parent];
                if collider.is_sensor()
                    || !body.is_dynamic()
                    || !velocity.length_squared().is_finite()
                    || !point.is_finite()
                {
                    continue;
                }
                let Some(direction) = (-normal).try_normalize() else {
                    continue;
                };
                if velocity.dot(direction) <= 0.0 {
                    continue;
                }
                if self.pending_pushes[start..]
                    .iter()
                    .any(|p| self.native.colliders[p.handle].parent() == Some(parent))
                {
                    continue;
                }
                let local_point = body.position().inverse_transform_point(point);
                self.pending_pushes.push(PendingPush {
                    handle,
                    local_point,
                    direction,
                    velocity,
                    push,
                });
            }
        }

        pub(crate) fn apply_character_pushes(&mut self) {
            self.pending_pushes.sort_unstable_by_key(|p| {
                let &entity = self.collider_entities.get(&p.handle)?;
                Some(
                    p.resolve(entity)
                        .sort_key(self.bodies.get(&entity)?.order, |v| v.to_array()),
                )
            });
            for PendingPush {
                local_point,
                handle,
                direction,
                velocity,
                push,
            } in self.pending_pushes.drain(..)
            {
                let Some(collider) = self.native.colliders.get(handle) else {
                    continue;
                };
                if collider.is_sensor() || !collider.is_enabled() {
                    continue;
                }
                let Some(parent) = collider.parent() else {
                    continue;
                };
                let body = &mut self.native.bodies[parent];
                if !body.is_dynamic() || !body.is_enabled() {
                    continue;
                }
                let point = *body.position() * local_point;
                let closing = (velocity - body.velocity_at_point(point)).dot(direction);
                let impulse = push.impulse(body.mass(), closing);
                if impulse > 0.0 {
                    body.apply_impulse(direction * impulse, true);
                }
            }
        }
    }
}

#[cfg(test)]
mod push_tests {
    use crate::{
        Collider3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Velocity3d, backend::WorldInner3d,
    };
    use nara_app::{App, FixedBytes, FixedTime};
    use nara_core::Vec3;
    use nara_physics::{CharacterPush, PendingCharacterPush, PhysicsBackend};
    use nara_scene::spatial::{SpatialPlugin, Transform};

    fn enqueue(world: &mut PhysicsWorld3d, p: PendingCharacterPush<Vec3>) {
        match &mut world.inner {
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(w) => w.enqueue_test_push(p),
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(w) => {
                let entry = &w.bodies[&p.target_entity];
                let hit = super::rapier_impl::PushHit {
                    handle: entry.collider.as_ref().unwrap().handle,
                    normal: crate::native_vector(-p.direction),
                    point: *w.native.bodies[entry.handle].position()
                        * crate::native_vector(p.local_point),
                    velocity: crate::native_vector(p.velocity),
                };
                w.push_hits(p.push, &[hit]);
            }
        }
    }

    fn check_permutations(backend: PhysicsBackend) {
        let run = |indices: [usize; 5]| {
            let mut app = App::new();
            app.add_plugins((SpatialPlugin, Physics3dPlugin::with_backend(backend)))
                .unwrap();
            let ecs = app.world_mut().unwrap();
            ecs.resource_mut::<PhysicsWorld3d>()
                .set_gravity(Vec3::ZERO)
                .unwrap();
            let [a, b, other] = [0., 10., 20.].map(|x| {
                ecs.spawn((
                    RigidBody3d::Dynamic,
                    Collider3d::Cuboid {
                        half_extents: Vec3::splat(0.5),
                    },
                    Transform::from_xyz(x, 0., 0.),
                    Velocity3d::default(),
                ))
                .id()
            });
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app
                .world_mut()
                .unwrap()
                .resource_mut::<PhysicsWorld3d>()
                .into_inner();
            let push = |target_entity, speed: f32, y, character_mass| PendingCharacterPush {
                target_entity,
                local_point: Vec3::Y * y,
                direction: Vec3::X * speed.signum(),
                velocity: Vec3::X * speed,
                push: CharacterPush {
                    character_mass,
                    ..Default::default()
                },
            };
            let pushes = [
                push(a, 2., 0., 1.),
                push(a, 4., 0., 1.),
                push(a, -1., 0.25, 0.25),
                push(b, -3., -0.5, 4.),
                push(b, 1., 0.5, 0.125),
            ];
            let digest = |physics: &PhysicsWorld3d, ids: &[_]| {
                let ordinal = |e| [b, a].iter().position(|&id| e == id).map(|i| i as u64);
                let mut bytes = FixedBytes::new(&ordinal);
                physics.encode_solver_state(ids, &mut bytes);
                bytes.try_finish().unwrap()
            };
            let empty = digest(world, &[b, a]);
            for i in indices {
                enqueue(world, pushes[i]);
            }
            let checkpoint = digest(world, &[b, a]);
            assert_ne!(checkpoint, empty);
            if backend == PhysicsBackend::Rapier {
                enqueue(world, push(other, 8., 0., 1.));
                assert_eq!(checkpoint, digest(world, &[b, other, a]));
            }
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let velocities = [a, b].map(|e| {
                let v = app.world().get::<Velocity3d>(e).unwrap();
                assert!(v.linear.is_finite() && v.linear.x != 0.);
                (
                    v.linear.to_array().map(f32::to_bits),
                    v.angular.to_array().map(f32::to_bits),
                )
            });
            (checkpoint, velocities)
        };
        let expected = run([0, 1, 2, 3, 4]);
        for order in [
            [4, 3, 2, 1, 0],
            [1, 0, 2, 3, 4],
            [3, 1, 4, 2, 0],
            [2, 4, 0, 3, 1],
        ] {
            assert_eq!(run(order), expected);
        }
    }
    #[cfg(feature = "rapier")]
    #[test]
    fn rapier_push_permutations_match_checkpoint_and_next_tick() {
        check_permutations(PhysicsBackend::Rapier);
    }
    #[cfg(feature = "baryx")]
    #[test]
    fn baryx_push_permutations_match_checkpoint_and_next_tick() {
        check_permutations(PhysicsBackend::Baryx);
    }
}
