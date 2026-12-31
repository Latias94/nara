use std::time::Duration;

use nara_core::Vec2;
use nara_ecs::{Component, Entity};
#[cfg(feature = "rapier")]
use rapier2d::{
    math::{Pose, Vector},
    parry::{
        bounding_volume::{Aabb, BoundingVolume},
        query::{RayIntersection, ShapeCastOptions},
    },
    prelude::{Collider, ColliderHandle, QueryFilter, QueryPipeline, Ray, SharedShape},
};

use crate::{
    CharacterMovement, Collider2d, CollisionGroups2d, OneWayPassThrough2d, PhysicsError2d,
    PhysicsPose2d, PhysicsWorld2d,
    backend::{PreparedShape2dInner, TopDownCharacterInner, WorldInner2d},
    positive_finite,
};
#[cfg(feature = "rapier")]
use crate::{
    backend::rapier::RapierWorld2d, character::sweep_character, native_vector,
    one_way::CharacterPath, scene_vector, validate_shape_pose,
};

/// Selects colliders from the latest fixed-step state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicsQueryFilter2d {
    /// Omit the collider on this entity, for example when casting from a moving character.
    pub exclude: Option<Entity>,
    /// Additional omitted entities. Empty slots do no filtering.
    pub exclude_entities: [Option<Entity>; 4],
    /// Include sensor colliders alongside solid shapes. The default includes only solid shapes.
    pub include_sensors: bool,
    /// Apply bilateral collision groups. `None` queries every group.
    pub groups: Option<CollisionGroups2d>,
}

impl PhysicsQueryFilter2d {
    #[must_use]
    pub const fn with_excluded_entities(mut self, entities: [Option<Entity>; 4]) -> Self {
        self.exclude_entities = entities;
        self
    }

    pub(crate) fn includes_entity(self, entity: Entity) -> bool {
        self.exclude != Some(entity) && !self.exclude_entities.contains(&Some(entity))
    }
}

/// Keep the motor body separate from caller filtering so one-way passage bookkeeping
/// always uses the moving entity and a support recast cannot replace the caller exclusion.
#[derive(Clone, Copy)]
pub(crate) struct QueryPolicy {
    pub query: PhysicsQueryFilter2d,
    pub owner: Option<Entity>,
    pub push: Option<crate::CharacterPush>,
}

impl From<PhysicsQueryFilter2d> for QueryPolicy {
    fn from(query: PhysicsQueryFilter2d) -> Self {
        Self {
            owner: query.exclude,
            push: None,
            query,
        }
    }
}

#[cfg(feature = "rapier")]
impl QueryPolicy {
    pub(crate) fn includes(&self, collider: &Collider) -> bool {
        let entity = Entity::from_bits(collider.user_data as u64);
        collider.is_enabled() && self.owner != Some(entity) && self.query.includes_entity(entity)
    }
}

/// The nearest point where a ray hits a collider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit2d {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec2,
    pub normal: Vec2,
}

/// Closest point on a collider matching a point projection query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointProjection2d {
    pub entity: Entity,
    pub point: Vec2,
    pub distance: f32,
    pub is_inside: bool,
}

/// The first collider hit while translating a shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeHit2d {
    pub entity: Entity,
    /// Fraction of the requested displacement traveled, in `[0, 1]`.
    pub fraction: f32,
    /// The world-space witness point and outward normal on the hit collider.
    pub point: Vec2,
    pub normal: Vec2,
}

/// A validated shape that can be reused across fixed-step collision queries.
#[derive(Clone, Debug)]
pub struct PreparedShape2d {
    pub(crate) inner: PreparedShape2dInner,
}

impl PreparedShape2d {
    pub fn new(shape: Collider2d) -> Result<Self, PhysicsError2d> {
        Ok(Self {
            inner: PreparedShape2dInner::new(shape)?,
        })
    }
}

/// A reusable native character shape with top-down sliding and an absolute separation margin.
///
/// Pose and movement history belong to the caller. Check placement with a shape overlap
/// before moving if the character could start in penetration.
#[derive(Component, Clone, Debug)]
pub struct TopDownCharacter {
    pub(crate) inner: TopDownCharacterInner,
    pub(crate) margin: f32,
}

impl PartialEq for TopDownCharacter {
    fn eq(&self, other: &Self) -> bool {
        self.margin == other.margin && self.inner.shape.source == other.inner.shape.source
    }
}

impl TopDownCharacter {
    /// Validated shape and sweep parameters from which the native controller was built.
    pub fn definition(&self) -> (&Collider2d, f32) {
        (&self.inner.shape.source, self.margin)
    }

    pub(crate) const fn margin(&self) -> f32 {
        self.margin
    }

    /// Builds the shape and validates its separation margin once.
    pub fn new(source: Collider2d, margin: f32) -> Result<Self, PhysicsError2d> {
        if !positive_finite(margin) {
            return Err(PhysicsError2d::InvalidMargin);
        }
        let inner = TopDownCharacterInner::new(source, margin)?;
        Ok(Self { inner, margin })
    }
}

impl PhysicsWorld2d {
    /// Casts a solid ray, normalizing `direction` so `max_distance` is in scene units.
    ///
    /// Rays starting inside a collider hit at distance zero. Ties prefer the lowest entity UUID.
    pub fn cast_ray(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<RayHit2d>, PhysicsError2d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    /// Finds the nearest solid hit among colliders accepted by the predicate.
    pub fn cast_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit2d>, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.cast_ray_with_predicate(origin, direction, max_distance, filter, include)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.cast_ray_with_predicate(origin, direction, max_distance, filter, include)
            }
        }
    }

    /// Tests for any solid-ray hit, including a hit at the origin inside a collider.
    pub fn intersects_ray(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        self.intersects_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    pub fn intersects_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.intersects_ray_with_predicate(
                origin,
                direction,
                max_distance,
                filter,
                include,
            ),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.intersects_ray_with_predicate(
                origin,
                direction,
                max_distance,
                filter,
                include,
            ),
        }
    }

    /// Returns one solid-ray hit per collider, ordered by distance, then by UUID or entity.
    pub fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.cast_ray_all(origin, direction, max_distance, filter)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.cast_ray_all(origin, direction, max_distance, filter)
            }
        }
    }

    /// Returns colliders containing a world point in stable UUID or entity order.
    pub fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.colliders_at_point(point, filter),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.colliders_at_point(point, filter),
        }
    }

    /// Projects onto the nearest collider, breaking ties as in [`Self::cast_ray`].
    /// With `solid`, interior points project to themselves.
    pub fn project_point(
        &self,
        point: Vec2,
        solid: bool,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<PointProjection2d>, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.project_point(point, solid, filter),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.project_point(point, solid, filter),
        }
    }

    /// Sweeps a shape along a world displacement at a constant angle. An initial overlap hits at zero.
    /// Equal impact times prefer the more upward normal, then collider identity and part index.
    pub fn cast_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<ShapeHit2d>, PhysicsError2d> {
        self.cast_prepared(&PreparedShape2d::new(shape)?, pose, displacement, filter)
    }

    pub fn cast_prepared(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<ShapeHit2d>, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.cast_prepared(shape, pose, displacement, filter),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.cast_prepared(shape, pose, displacement, filter),
        }
    }

    /// Returns entities whose current collider bounds touch or overlap the closed
    /// world-space AABB, in identity order. The shapes themselves may be disjoint.
    pub fn overlap_aabb(
        &self,
        min: Vec2,
        max: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        let mut hits = Vec::new();
        self.overlap_aabb_into(min, max, filter, &mut hits)?;
        Ok(hits)
    }

    /// Replaces `hits` on success, retaining its allocation for the next query.
    pub fn overlap_aabb_into(
        &self,
        min: Vec2,
        max: Vec2,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.overlap_aabb_into(min, max, filter, hits),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.overlap_aabb_into(min, max, filter, hits),
        }
    }

    /// Returns intersecting collider entities in identity order.
    pub fn overlap_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        let mut hits = Vec::new();
        self.overlap_prepared_into(&PreparedShape2d::new(shape)?, pose, filter, &mut hits)?;
        Ok(hits)
    }

    /// Replaces `hits` with the ordered results, retaining its allocation for the next query.
    pub fn overlap_prepared_into(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.overlap_prepared_into(shape, pose, filter, hits),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.overlap_prepared_into(shape, pose, filter, hits),
        }
    }

    pub fn intersects_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.intersects_shape(shape, pose, filter),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.intersects_shape(shape, pose, filter),
        }
    }

    /// Returns collider entities intersecting a world-space circle, in identity order.
    pub fn overlap_circle(
        &self,
        center: Vec2,
        radius: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        self.overlap_shape(
            Collider2d::Circle { radius },
            PhysicsPose2d::new(center, 0.0),
            filter,
        )
    }

    /// Sweeps and slides a character against solid colliders without changing ECS or physics state.
    pub fn move_top_down_character(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        exclude: Option<Entity>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        self.move_top_down_character_with_filter(
            character,
            pose,
            displacement,
            delta,
            PhysicsQueryFilter2d {
                exclude,
                ..Default::default()
            },
        )
    }

    /// Sweeps and slides a character against colliders matching the filter.
    pub fn move_top_down_character_with_filter(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world
                .sweep_top_down(character, pose, displacement, delta, filter.into(), None)
                .map(|(movement, _)| movement),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world
                .move_top_down_character(character, pose, displacement, delta, filter.into(), None)
                .map(|(movement, _, _)| movement),
        }
    }

    /// Sweeps and slides with optional drop-through state and records the executed path.
    pub fn move_top_down_character_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        self.sweep_top_down_with_pass(character, pose, displacement, delta, filter.into(), pass)
    }

    pub(crate) fn sweep_top_down_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.sweep_top_down_with_pass(character, pose, displacement, delta, filter, pass)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.sweep_top_down_with_pass(character, pose, displacement, delta, filter, pass)
            }
        }
    }
}

#[cfg(feature = "rapier")]
impl RapierWorld2d {
    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit2d>, PhysicsError2d> {
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries_matching(filter, include, |query| {
            self.nearest_ray_hit(query, ray, max_distance)
        }))
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError2d> {
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries_matching(filter, include, |query| {
            query
                .cast_ray(&ray, max_distance.next_up(), true)
                .is_some_and(|(_, distance)| distance <= max_distance)
        }))
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        let ray = validate_ray(origin, direction, max_distance)?;
        let mut hits: Vec<_> = self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                query
                    .intersect_ray(ray, max_distance.next_up(), true)
                    .filter(|(_, _, hit)| hit.time_of_impact <= max_distance)
                    .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
                    .collect()
            },
        );
        hits.sort_unstable_by(nara_physics::HitRank::by(|h: &RayHit2d| {
            nara_physics::HitRank::query(h.distance, (self.body_order_key(h.entity), h.entity))
        }));
        Ok(hits)
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        let mut hits: Vec<_> = self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                query
                    .intersect_point(native_vector(point))
                    .filter_map(|(handle, _)| self.collider_entity(handle))
                    .collect()
            },
        );
        hits.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        Ok(hits)
    }

    pub(crate) fn project_point(
        &self,
        point: Vec2,
        solid: bool,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<PointProjection2d>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        Ok(self.with_queries_matching(
            filter,
            |_| true,
            |query| self.point_projection(query, point, solid),
        ))
    }

    fn nearest_ray_hit(
        &self,
        query: QueryPipeline<'_>,
        ray: Ray,
        max_distance: f32,
    ) -> Option<RayHit2d> {
        let (_, nearest) = query
            .cast_ray_and_get_normal(&ray, max_distance.next_up(), true)
            .filter(|(_, hit)| hit.time_of_impact <= max_distance)?;
        query
            .intersect_ray(ray, nearest.time_of_impact.next_up(), true)
            .filter(|(_, _, hit)| hit.time_of_impact <= nearest.time_of_impact)
            .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
            .min_by(nara_physics::HitRank::by(|h: &RayHit2d| {
                nara_physics::HitRank::query(h.distance, (self.body_order_key(h.entity), h.entity))
            }))
    }

    fn point_projection(
        &self,
        query: QueryPipeline<'_>,
        point: Vec2,
        solid: bool,
    ) -> Option<PointProjection2d> {
        let origin = native_vector(point);
        let (handle, projection) = query.project_point(origin, f32::MAX, solid)?;
        let make_hit = |handle, projection: rapier2d::parry::query::PointProjection| {
            let projected = scene_vector(projection.point);
            Some(PointProjection2d {
                entity: self.collider_entity(handle)?,
                point: projected,
                distance: query_distance(point, projected)?,
                is_inside: projection.is_inside,
            })
        };
        let nearest = make_hit(handle, projection)?;
        let margin = Vector::splat(nearest.distance.next_up());
        let candidates = query
            .intersect_aabb_conservative(Aabb::new(
                (origin - margin).max(Vector::splat(f32::MIN)),
                (origin + margin).min(Vector::splat(f32::MAX)),
            ))
            .filter(|(candidate, _)| *candidate != handle)
            .filter_map(|(candidate, collider)| {
                make_hit(
                    candidate,
                    collider
                        .shape()
                        .project_point(collider.position(), origin, solid),
                )
            });
        Some(nara_physics::nearest_hit(nearest, candidates, |h| {
            nara_physics::HitRank::query(h.distance, (self.body_order_key(h.entity), h.entity))
        }))
    }

    fn ray_hit(&self, ray: &Ray, handle: ColliderHandle, hit: RayIntersection) -> Option<RayHit2d> {
        Some(RayHit2d {
            entity: self.collider_entity(handle)?,
            distance: hit.time_of_impact,
            point: scene_vector(ray.point_at(hit.time_of_impact)),
            normal: scene_vector(hit.normal),
        })
    }

    pub(crate) fn cast_prepared(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<ShapeHit2d>, PhysicsError2d> {
        let pose = validate_sweep(&shape.inner.rapier, pose, displacement)?;
        Ok(self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                self.nearest_shape_hit(
                    query,
                    &shape.inner.rapier,
                    &pose,
                    native_vector(displacement),
                )
            },
        ))
    }

    fn nearest_shape_hit(
        &self,
        query: QueryPipeline<'_>,
        shape: &SharedShape,
        pose: &Pose,
        displacement: Vector,
    ) -> Option<ShapeHit2d> {
        let options = ShapeCastOptions {
            compute_impact_geometry_on_penetration: true,
            ..ShapeCastOptions::with_max_time_of_impact(1.0_f32.next_up())
        };
        let (handle, hit) =
            self.stable_cast(&query, shape, pose, displacement, options, Vector::Y)?;
        (hit.time_of_impact <= 1.).then_some(ShapeHit2d {
            entity: self.collider_entity(handle)?,
            fraction: hit.time_of_impact,
            point: scene_vector(hit.witness1),
            normal: scene_vector(hit.normal1),
        })
    }

    /// Use the BVH minimum only as a bound. Rank in world space before discarding
    /// collider handles or compound part indices.
    pub(crate) fn stable_cast(
        &self,
        query: &QueryPipeline<'_>,
        shape: &SharedShape,
        pose: &Pose,
        displacement: Vector,
        options: ShapeCastOptions,
        up: Vector,
    ) -> Option<(ColliderHandle, rapier2d::parry::query::ShapeCastHit)> {
        use rapier2d::parry::{query::ShapeCastHit, shape::Shape};
        let (handle, first) = query.cast_shape(pose, displacement, shape.as_ref(), options)?;
        let rank = |entity, hit: &ShapeCastHit| nara_physics::HitRank {
            distance: hit.time_of_impact,
            quality: hit.normal1.dot(up),
            order: self.body_order_key(entity),
            part: hit.subshape1,
        };
        let mut best = (handle, first);
        let mut best_rank = rank(self.collider_entity(handle)?, &first);
        let bounds = shape.compute_aabb(pose);
        let offset = displacement * first.time_of_impact.next_up();
        let swept = Aabb::new(
            bounds.mins + offset.min(Vector::ZERO),
            bounds.maxs + offset.max(Vector::ZERO),
        )
        .loosened(options.target_distance + f32::EPSILON);
        let options = ShapeCastOptions {
            max_time_of_impact: first.time_of_impact.next_up(),
            ..options
        };
        for (candidate, collider) in query.intersect_aabb_conservative(swept) {
            let Some(entity) = self.collider_entity(candidate) else {
                continue;
            };
            let mut consider = |part: Option<u32>, target: &Pose, obstacle: &dyn Shape| {
                let Ok(Some(hit)) = query.dispatcher.cast_shapes(
                    &target.inv_mul(pose),
                    target.rotation.inverse() * displacement,
                    obstacle,
                    shape.as_ref(),
                    options,
                ) else {
                    return;
                };
                let mut hit = hit.transform1_by(target);
                if let Some(part) = part {
                    hit.subshape1 = part;
                }
                let key = rank(entity, &hit);
                if key.compare(&best_rank).is_lt() {
                    best = (candidate, hit);
                    best_rank = key;
                }
            };
            if let Some(compound) = collider.shape().as_compound() {
                let local = swept.transform_by(&collider.position().inverse());
                for index in compound.bvh().leaves(|node| node.aabb().intersects(&local)) {
                    let (pose, part) = &compound.shapes()[index as usize];
                    consider(Some(index), &(*collider.position() * *pose), part.as_ref());
                }
            } else if candidate != handle {
                consider(None, collider.position(), collider.shape());
            }
        }
        Some(best)
    }

    pub(crate) fn overlap_aabb_into(
        &self,
        min: Vec2,
        max: Vec2,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            return Err(PhysicsError2d::InvalidQueryBounds);
        }
        let bounds = Aabb::new(native_vector(min), native_vector(max));
        hits.clear();
        self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                let root = query.bvh.root_aabb();
                let scale = root.mins.abs().max(root.maxs.abs()).max_element();
                let search = bounds.loosened(scale * (16.0 * f32::EPSILON));
                hits.extend(
                    query
                        .intersect_aabb_conservative(search)
                        .filter(|(_, collider)| world_aabb(collider).intersects(&bounds))
                        .filter_map(|(handle, _)| self.collider_entity(handle)),
                );
            },
        );
        hits.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        Ok(())
    }

    pub(crate) fn overlap_prepared_into(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        let pose = pose.native()?;
        validate_shape_pose(&shape.inner.rapier, &pose)?;
        hits.clear();
        self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                hits.extend(
                    query
                        .intersect_shape(pose, shape.inner.rapier.as_ref())
                        .filter_map(|(handle, _)| self.collider_entity(handle)),
                );
            },
        );
        hits.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        Ok(())
    }

    pub(crate) fn intersects_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        let shape = PreparedShape2d::new(shape)?;
        let pose = pose.native()?;
        validate_shape_pose(&shape.inner.rapier, &pose)?;
        Ok(self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                query
                    .intersect_shape(pose, shape.inner.rapier.as_ref())
                    .next()
                    .is_some()
            },
        ))
    }

    pub(crate) fn sweep_top_down_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        let (movement, path) =
            self.sweep_top_down(character, pose, displacement, delta, filter, pass)?;
        if let Some(push) = path.push.filter(|_| !delta.is_zero()) {
            self.push_hits(push, &path.hits);
        }
        self.track_character_passages(character.inner.shape.rapier.as_ref(), &path, filter, pass);
        Ok(movement)
    }

    pub(crate) fn sweep_top_down(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<(CharacterMovement, CharacterPath), PhysicsError2d> {
        let pose = validate_sweep(&character.inner.shape.rapier, pose, displacement)?;
        if self.one_way.has_surfaces() {
            return Ok(self.sweep_directional_top_down(
                character,
                pose,
                displacement,
                delta.as_secs_f32(),
                filter,
                pass,
            ));
        }
        let queries = self.queries(filter.query);
        let include = |_, collider: &Collider| filter.includes(collider);
        let queries = queries.with_filter(queries.filter.predicate(&include));
        let mut path = CharacterPath::default();
        path.push = filter.push;
        Ok((
            sweep_character(
                &character.inner.controller,
                &queries,
                character.inner.shape.rapier.as_ref(),
                &pose,
                displacement,
                delta.as_secs_f32(),
                |_, hit| path.hit(hit),
            ),
            path,
        ))
    }

    fn with_queries_matching<T>(
        &self,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
        run: impl FnOnce(QueryPipeline<'_>) -> T,
    ) -> T {
        let predicate = |_, collider: &Collider| {
            let entity = Entity::from_bits(collider.user_data as u64);
            collider.is_enabled() && filter.includes_entity(entity) && include(entity)
        };
        let query = self.queries(filter);
        run(query.with_filter(query.filter.predicate(&predicate)))
    }

    pub(crate) fn queries(&self, filter: PhysicsQueryFilter2d) -> QueryPipeline<'_> {
        let mut native = QueryFilter::default();
        if !filter.include_sensors {
            native = native.exclude_sensors();
        }
        if let Some(body) = filter.exclude.and_then(|entity| self.body_handle(entity)) {
            native = native.exclude_rigid_body(body);
        }
        if let Some(groups) = filter.groups {
            native = native.groups(crate::native_groups(groups));
        }
        self.native.query_pipeline_with_filter(native)
    }
}

#[cfg(feature = "rapier")]
fn world_aabb(collider: &Collider) -> Aabb {
    let Some(compound) = collider.shape().as_compound() else {
        return collider.compute_aabb();
    };
    let local = compound.local_aabb();
    let pose = collider.position();
    if pose.rotation == Pose::IDENTITY.rotation {
        return local.translated(pose.translation);
    }
    let basis = [Vector::X, Vector::Y].map(|axis| (pose.rotation * axis).to_array().map(f64::from));
    let (mins, maxs) = nara_physics::transformed_aabb(
        local.mins.to_array(),
        local.maxs.to_array(),
        pose.translation.to_array(),
        basis,
    );
    Aabb::new(Vector::from_array(mins), Vector::from_array(maxs))
}

pub(crate) fn query_distance(a: Vec2, b: Vec2) -> Option<f32> {
    let distance = a.as_dvec2().distance(b.as_dvec2()) as f32;
    distance.is_finite().then_some(distance)
}

pub(crate) fn ray_direction(
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
) -> Result<Vec2, PhysicsError2d> {
    let direction = (direction / direction.abs().max_element())
        .try_normalize()
        .ok_or(PhysicsError2d::InvalidRay)?;
    if !origin.is_finite()
        || !nara_physics::valid_query_distance(max_distance)
        || !(origin + direction * max_distance).is_finite()
    {
        return Err(PhysicsError2d::InvalidRay);
    }
    Ok(direction)
}

#[cfg(feature = "rapier")]
pub(crate) fn validate_ray(
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
) -> Result<Ray, PhysicsError2d> {
    let direction = ray_direction(origin, direction, max_distance)?;
    Ok(Ray::new(native_vector(origin), native_vector(direction)))
}

#[cfg(feature = "rapier")]
pub(crate) fn validate_sweep(
    shape: &SharedShape,
    origin: PhysicsPose2d,
    displacement: Vec2,
) -> Result<Pose, PhysicsError2d> {
    let pose = origin.native()?;
    let destination = origin.translation + displacement;
    if !nara_physics::has_finite_squared_length(displacement.to_array()) || !destination.is_finite()
    {
        return Err(PhysicsError2d::InvalidDisplacement);
    }
    validate_shape_pose(shape, &pose)?;
    validate_shape_pose(
        shape,
        &Pose::new(native_vector(destination), origin.rotation),
    )?;
    Ok(pose)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompoundCollider2d, CompoundPart2d, Physics2dPlugin, simulation::TEST_BACKENDS};
    use nara_app::App;
    use nara_scene::spatial::Transform;

    #[test]
    fn compound_bounds_include_empty_space_without_creating_shape_hits() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let compound = CompoundCollider2d::from_parts([-5.0, 5.0].map(|x| CompoundPart2d {
                pose: PhysicsPose2d::new(Vec2::X * x, 0.0),
                shape: Collider2d::circle(0.5),
            }))
            .unwrap();
            let entity = app
                .world_mut()
                .unwrap()
                .spawn((compound, Transform::default(), CollisionGroups2d::new(2, 1)))
                .id();
            app.step_fixed(Duration::from_millis(16)).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            let gap = |filter| {
                physics
                    .overlap_aabb(-Vec2::splat(0.1), Vec2::splat(0.1), filter)
                    .unwrap()
            };
            let filter = PhysicsQueryFilter2d::default();
            assert_eq!(gap(filter), [entity], "{backend:?}");
            assert_eq!(
                gap(PhysicsQueryFilter2d {
                    groups: Some(CollisionGroups2d::new(1, 2)),
                    ..filter
                }),
                [entity]
            );
            assert!(
                gap(PhysicsQueryFilter2d {
                    groups: Some(CollisionGroups2d::new(1, 1)),
                    ..filter
                })
                .is_empty()
            );
            assert!(
                gap(filter.with_excluded_entities([None, Some(entity), None, None])).is_empty()
            );
            assert!(
                !physics
                    .intersects_shape(Collider2d::circle(0.1), PhysicsPose2d::IDENTITY, filter)
                    .unwrap()
            );
            assert!(
                physics
                    .intersects_shape(
                        Collider2d::circle(0.1),
                        PhysicsPose2d::new(Vec2::X * 5.0, 0.0),
                        filter
                    )
                    .unwrap()
            );
        }
    }

    #[test]
    fn zero_mask_compound_cast_ranks_all_parts_before_selecting_the_winner() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let shape = Collider2d::rect(Vec2::splat(2.0));
            let compound = CompoundCollider2d::from_parts(
                [Vec2::new(3.0, -1.0), Vec2::new(1.0, -3.0)].map(|center| CompoundPart2d {
                    pose: PhysicsPose2d::new(center, 0.0),
                    shape: shape.clone(),
                }),
            )
            .unwrap();
            let entity = app
                .world_mut()
                .unwrap()
                .spawn((compound, Transform::default(), CollisionGroups2d::new(0, 0)))
                .id();
            app.step_fixed(Duration::from_millis(16)).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            let hit = physics
                .cast_shape(
                    shape,
                    PhysicsPose2d::IDENTITY,
                    Vec2::new(2.0, -2.0),
                    PhysicsQueryFilter2d::default(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(hit.entity, entity);
            assert!((hit.fraction - 0.5).abs() < 1.0e-5, "{backend:?} {hit:?}");
            assert!(hit.normal.y > 0.99, "{backend:?} {hit:?}");
        }
    }

    #[test]
    fn projection_distance_avoids_intermediate_f32_overflow() {
        assert_eq!(query_distance(Vec2::ZERO, Vec2::X * 1.0e20), Some(1.0e20));
        assert_eq!(
            query_distance(Vec2::X * f32::MAX, Vec2::NEG_X * f32::MAX),
            None
        );
    }
}
