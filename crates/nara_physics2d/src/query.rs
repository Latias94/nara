use std::time::Duration;

use nara_core::Vec2;
use nara_ecs::{Component, Entity};
use rapier2d::{
    control::KinematicCharacterController,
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
    character::{sweep_character, top_down_controller},
    native_vector,
    one_way::CharacterPath,
    positive_finite, scene_vector, validate_shape_pose,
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

    fn includes(self, entity: Entity) -> bool {
        self.exclude != Some(entity) && !self.exclude_entities.contains(&Some(entity))
    }
}

/// Keep the motor body separate from caller filtering so one-way passage bookkeeping
/// always uses the moving entity and a support recast cannot replace the caller exclusion.
#[derive(Clone, Copy)]
pub(super) struct SweepFilter {
    pub query: PhysicsQueryFilter2d,
    pub owner: Option<Entity>,
    pub push: Option<crate::CharacterPush>,
}
impl From<PhysicsQueryFilter2d> for SweepFilter {
    fn from(query: PhysicsQueryFilter2d) -> Self {
        Self {
            owner: query.exclude,
            push: None,
            query,
        }
    }
}
impl SweepFilter {
    pub fn includes(&self, collider: &Collider) -> bool {
        let entity = Entity::from_bits(collider.user_data as u64);
        collider.is_enabled() && self.owner != Some(entity) && self.query.includes(entity)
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
pub struct PreparedShape2d(SharedShape);

impl PreparedShape2d {
    pub fn new(shape: Collider2d) -> Result<Self, PhysicsError2d> {
        Ok(Self(shape.native_shape()?))
    }
}

/// A reusable native character shape with top-down sliding and an absolute separation margin.
///
/// Pose and movement history belong to the caller. Check placement with a shape overlap
/// before moving if the character could start in penetration.
#[derive(Component, Clone, Debug)]
pub struct TopDownCharacter {
    source: Collider2d,
    pub(super) shape: SharedShape,
    pub(super) controller: KinematicCharacterController,
    pub(super) margin: f32,
}

impl PartialEq for TopDownCharacter {
    fn eq(&self, other: &Self) -> bool {
        // The controller is derived from the separation margin at construction.
        self.margin == other.margin && std::sync::Arc::ptr_eq(&self.shape.0, &other.shape.0)
    }
}

impl TopDownCharacter {
    /// Validated shape and sweep parameters from which the native controller was built.
    pub fn definition(&self) -> (&Collider2d, f32) {
        (&self.source, self.margin)
    }

    /// Builds the shape and validates its separation margin once.
    pub fn new(source: Collider2d, margin: f32) -> Result<Self, PhysicsError2d> {
        if !positive_finite(margin) {
            return Err(PhysicsError2d::InvalidMargin);
        }
        let shape = source.native_shape()?;
        Ok(Self {
            source,
            shape,
            controller: top_down_controller(margin),
            margin,
        })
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
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries_matching(filter, include, |query| {
            self.nearest_ray_hit(query, ray, max_distance)
        }))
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
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries_matching(filter, include, |query| {
            query
                .cast_ray(&ray, max_distance.next_up(), true)
                .is_some_and(|(_, distance)| distance <= max_distance)
        }))
    }

    /// Returns one solid-ray hit per collider, ordered by distance, then by UUID or entity.
    pub fn cast_ray_all(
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
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
        Ok(hits)
    }

    /// Returns colliders containing a world point in stable UUID or entity order.
    pub fn colliders_at_point(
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
        hits.sort_unstable_by(|a, b| self.compare_hits(0.0, *a, 0.0, *b));
        Ok(hits)
    }

    /// Projects onto the nearest collider, breaking ties as in [`Self::cast_ray`].
    /// With `solid`, interior points project to themselves.
    pub fn project_point(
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
            .min_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity))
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
                distance: point.distance(projected),
                is_inside: projection.is_inside,
            })
        };
        let nearest = make_hit(handle, projection)?;
        let margin = Vector::splat(nearest.distance.next_up());
        query
            .intersect_aabb_conservative(Aabb::new(origin - margin, origin + margin))
            .filter(|(candidate, _)| *candidate != handle)
            .filter_map(|(candidate, collider)| {
                make_hit(
                    candidate,
                    collider
                        .shape()
                        .project_point(collider.position(), origin, solid),
                )
            })
            .chain([nearest])
            .min_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity))
    }

    fn ray_hit(&self, ray: &Ray, handle: ColliderHandle, hit: RayIntersection) -> Option<RayHit2d> {
        Some(RayHit2d {
            entity: self.collider_entity(handle)?,
            distance: hit.time_of_impact,
            point: scene_vector(ray.point_at(hit.time_of_impact)),
            normal: scene_vector(hit.normal),
        })
    }

    /// Sweeps a shape along a world displacement at a constant angle. An initial overlap hits at zero.
    /// Ties use the same ordering as [`Self::cast_ray`].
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
        let pose = validate_sweep(&shape.0, pose, displacement)?;
        Ok(self.with_queries_matching(
            filter,
            |_| true,
            |query| self.nearest_shape_hit(query, &shape.0, &pose, native_vector(displacement)),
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
        let (handle, hit) = query
            .cast_shape(pose, displacement, shape.as_ref(), options)
            .filter(|(_, hit)| hit.time_of_impact <= 1.0)?;
        let make_hit = |handle, hit: rapier2d::parry::query::ShapeCastHit| {
            Some(ShapeHit2d {
                entity: self.collider_entity(handle)?,
                fraction: hit.time_of_impact,
                point: scene_vector(hit.witness1),
                normal: scene_vector(hit.normal1),
            })
        };
        let nearest = make_hit(handle, hit)?;
        let bounds = shape.compute_aabb(pose);
        let offset = displacement * nearest.fraction.next_up().min(1.0);
        let swept = Aabb::new(
            bounds.mins + offset.min(Vector::ZERO),
            bounds.maxs + offset.max(Vector::ZERO),
        );
        query
            .intersect_aabb_conservative(swept)
            .filter(|(candidate, _)| *candidate != handle)
            .filter_map(|(candidate, collider)| {
                let target = collider.position();
                let hit = query
                    .dispatcher
                    .cast_shapes(
                        &target.inv_mul(pose),
                        target.rotation.inverse() * displacement,
                        collider.shape(),
                        shape.as_ref(),
                        options,
                    )
                    .ok()
                    .flatten()?;
                (hit.time_of_impact <= nearest.fraction)
                    .then(|| make_hit(candidate, hit.transform1_by(target)))?
            })
            .chain([nearest])
            .min_by(|a, b| self.compare_hits(a.fraction, a.entity, b.fraction, b.entity))
    }

    fn compare_hits(
        &self,
        a_distance: f32,
        a: Entity,
        b_distance: f32,
        b: Entity,
    ) -> std::cmp::Ordering {
        (a_distance + 0.0)
            .total_cmp(&(b_distance + 0.0))
            .then_with(|| self.body_order_key(a).cmp(&self.body_order_key(b)))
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
        if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            return Err(PhysicsError2d::InvalidQueryBounds);
        }
        let bounds = Aabb::new(native_vector(min), native_vector(max));
        hits.clear();
        self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                // A wide compound can lose several ulps of its far endpoint at
                // the near end. Pad traversal at scene scale, then test the original bounds.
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
        let pose = pose.native()?;
        validate_shape_pose(&shape.0, &pose)?;
        hits.clear();
        self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                hits.extend(
                    query
                        .intersect_shape(pose, shape.0.as_ref())
                        .filter_map(|(handle, _)| self.collider_entity(handle)),
                );
            },
        );
        hits.sort_unstable_by_key(|&entity| self.body_order_key(entity));
        Ok(())
    }

    pub fn intersects_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        let shape = PreparedShape2d::new(shape)?;
        let pose = pose.native()?;
        validate_shape_pose(&shape.0, &pose)?;
        Ok(self.with_queries_matching(
            filter,
            |_| true,
            |query| {
                query
                    .intersect_shape(pose, shape.0.as_ref())
                    .next()
                    .is_some()
            },
        ))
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
    ///
    /// Pass the already integrated displacement for `delta`. Apply the effective translation
    /// once to the character's authored pose. Pass its entity as `exclude` if it has an ECS collider.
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
    ///
    /// Pass a world-space displacement already integrated over `delta` and apply the returned
    /// translation once. Use `filter.exclude` for the character's own entity.
    pub fn move_top_down_character_with_filter(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        self.sweep_top_down(character, pose, displacement, delta, filter.into(), None)
            .map(|(movement, _)| movement)
    }

    /// Sweeps and slides with optional drop-through state and records the executed path.
    ///
    /// Set `filter.exclude` to the character entity, pass its [`OneWayPassThrough2d`], and
    /// apply the result once. The next fixed step consumes completed named requests on that entity.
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
    pub(super) fn sweep_top_down_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        let (movement, path) =
            self.sweep_top_down(character, pose, displacement, delta, filter, pass)?;
        if let Some(push) = path.push.filter(|_| !delta.is_zero()) {
            self.push_hits(push, &path.hits);
        }
        self.track_character_passages(character.shape.as_ref(), &path, filter, pass);
        Ok(movement)
    }

    fn sweep_top_down(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<(CharacterMovement, CharacterPath), PhysicsError2d> {
        let pose = validate_sweep(&character.shape, pose, displacement)?;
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
        let include = |_, collider: &rapier2d::prelude::Collider| filter.includes(collider);
        let queries = queries.with_filter(queries.filter.predicate(&include));
        let mut path = CharacterPath::default();
        path.push = filter.push;
        Ok((
            sweep_character(
                &character.controller,
                &queries,
                character.shape.as_ref(),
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
            collider.is_enabled() && filter.includes(entity) && include(entity)
        };
        let query = self.queries(filter);
        run(query.with_filter(query.filter.predicate(&predicate)))
    }

    // Character sweeps compose their own predicate using SweepFilter::includes.
    pub(super) fn queries(&self, filter: PhysicsQueryFilter2d) -> QueryPipeline<'_> {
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

pub(super) fn validate_ray(
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
) -> Result<Ray, PhysicsError2d> {
    let direction = (direction / direction.abs().max_element())
        .try_normalize()
        .ok_or(PhysicsError2d::InvalidRay)?;
    if !origin.is_finite()
        || !nara_physics::valid_query_distance(max_distance)
        || !(origin + direction * max_distance).is_finite()
    {
        return Err(PhysicsError2d::InvalidRay);
    }
    Ok(Ray::new(native_vector(origin), native_vector(direction)))
}

pub(super) fn validate_sweep(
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
