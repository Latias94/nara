use bevy_ecs::entity::Entity;
use nara_core::Vec3;
use rapier3d::{
    math::Pose,
    parry::query::{RayIntersection, ShapeCastOptions},
    prelude::{Collider, ColliderHandle, QueryFilter, QueryPipeline, Ray, SharedShape},
};

use crate::{
    Collider3d, CollisionGroups3d, PhysicsError, PhysicsPose3d, PhysicsWorld3d,
    collider::validate_shape_pose, native_vector, scene_vector, unit_vector,
};

/// Selects colliders from the latest fixed-step state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicsQueryFilter3d {
    /// Omit this entity's collider, for example when casting from a moving character.
    pub exclude: Option<Entity>,
    /// Additional omitted entities. Empty slots do no filtering.
    pub exclude_entities: [Option<Entity>; 4],
    /// Include sensor colliders. The default includes only solid shapes.
    pub include_sensors: bool,
    /// Apply bilateral collision groups. `None` queries every group.
    pub groups: Option<CollisionGroups3d>,
}

impl PhysicsQueryFilter3d {
    pub(super) fn includes(
        self,
        collider: &Collider,
        include: impl FnOnce(Entity) -> bool,
    ) -> bool {
        let entity = Entity::from_bits(collider.user_data as u64);
        self.exclude != Some(entity)
            && !self.exclude_entities.contains(&Some(entity))
            && include(entity)
    }

    pub(super) fn native<'a>(
        self,
        predicate: &'a impl Fn(ColliderHandle, &Collider) -> bool,
    ) -> QueryFilter<'a> {
        let mut filter = QueryFilter::default().predicate(predicate);
        if !self.include_sensors {
            filter = filter.exclude_sensors();
        }
        if let Some(groups) = self.groups {
            filter = filter.groups(groups.native());
        }
        filter
    }
}

/// The nearest collider hit by a ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit3d {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
}

impl RayHit3d {
    fn compare(a: &Self, b: &Self) -> std::cmp::Ordering {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.entity.cmp(&b.entity))
    }
}

/// Closest point on a collider matching a point projection query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointProjection3d {
    pub entity: Entity,
    pub point: Vec3,
    pub distance: f32,
    pub is_inside: bool,
}

/// The first collider hit while translating a shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeHit3d {
    pub entity: Entity,
    /// Fraction of the requested displacement traveled, in `[0, 1]`.
    pub fraction: f32,
    /// The solver's world-space witness point on the hit collider.
    pub point: Vec3,
    /// The solver's world-space outward normal on the hit collider.
    pub normal: Vec3,
}

impl PhysicsWorld3d {
    /// Tests whether a solid ray meets any admitted collider within `max_distance` scene units.
    /// Starting inside a collider counts as a hit.
    pub fn intersects_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError> {
        self.intersects_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    /// Tests a solid ray while also selecting colliders by their ECS entity.
    pub fn intersects_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError> {
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries_matching(filter, include, |query| {
            query
                .cast_ray(&ray, max_distance.next_up(), true)
                .is_some_and(|(_, distance)| distance <= max_distance)
        }))
    }

    /// Casts a solid ray. The direction is normalized so `max_distance` uses scene units.
    ///
    /// A ray starting inside a solid collider hits at distance zero. Ties use entity order.
    pub fn cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError> {
        let ray = validate_ray(origin, direction, max_distance)?;
        Ok(self.with_queries(filter, |query| {
            let (_, nearest) = query
                .cast_ray_and_get_normal(&ray, max_distance.next_up(), true)
                .filter(|(_, hit)| hit.time_of_impact <= max_distance)?;
            query
                .intersect_ray(ray, nearest.time_of_impact.next_up(), true)
                .filter(|(_, _, hit)| hit.time_of_impact <= nearest.time_of_impact)
                .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
                .min_by(RayHit3d::compare)
        }))
    }

    /// Returns one solid-ray hit per collider, ordered by distance and then by entity.
    pub fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError> {
        let ray = validate_ray(origin, direction, max_distance)?;
        let mut hits: Vec<_> = self.with_queries(filter, |query| {
            query
                .intersect_ray(ray, max_distance.next_up(), true)
                .filter(|(_, _, hit)| hit.time_of_impact <= max_distance)
                .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
                .collect()
        });
        hits.sort_unstable_by(RayHit3d::compare);
        Ok(hits)
    }

    /// Projects onto the nearest collider. With `solid`, interior points project to themselves.
    pub fn project_point(
        &self,
        point: Vec3,
        solid: bool,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<PointProjection3d>, PhysicsError> {
        if !point.is_finite() {
            return Err(PhysicsError::InvalidQueryPoint);
        }
        Ok(self.with_queries(filter, |query| {
            let (handle, projection) =
                query.project_point(native_vector(point), f32::MAX, solid)?;
            let projected = scene_vector(projection.point);
            Some(PointProjection3d {
                entity: self.collider_entity(handle)?,
                point: projected,
                distance: point.distance(projected),
                is_inside: projection.is_inside,
            })
        }))
    }

    fn ray_hit(&self, ray: &Ray, handle: ColliderHandle, hit: RayIntersection) -> Option<RayHit3d> {
        Some(RayHit3d {
            entity: self.collider_entity(handle)?,
            distance: hit.time_of_impact,
            point: scene_vector(ray.point_at(hit.time_of_impact)),
            normal: scene_vector(hit.normal),
        })
    }

    /// Sweeps a shape along a world displacement at a constant orientation.
    /// An initial overlap hits at zero.
    pub fn cast_shape(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<ShapeHit3d>, PhysicsError> {
        self.with_queries(filter, |query| self.sweep(query, shape, pose, displacement))
    }

    /// Sweeps as in [`Self::cast_shape`], additionally requiring `include` to accept the
    /// collider's ECS entity. Rejected colliders do not block hits farther along the sweep.
    pub fn cast_shape_with_predicate(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<ShapeHit3d>, PhysicsError> {
        self.with_queries_matching(filter, include, |query| {
            self.sweep(query, shape, pose, displacement)
        })
    }

    fn sweep(
        &self,
        query: QueryPipeline<'_>,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
    ) -> Result<Option<ShapeHit3d>, PhysicsError> {
        let shape = shape.native_shape()?;
        let pose = validate_sweep(&shape, pose, displacement)?;
        let hit = query.cast_shape(
            &pose,
            native_vector(displacement),
            shape.as_ref(),
            ShapeCastOptions::with_max_time_of_impact(1.0_f32.next_up()),
        );
        Ok(hit
            .filter(|(_, hit)| hit.time_of_impact <= 1.0)
            .and_then(|(handle, hit)| {
                Some(ShapeHit3d {
                    entity: self.collider_entity(handle)?,
                    fraction: hit.time_of_impact,
                    point: scene_vector(hit.witness1),
                    normal: scene_vector(hit.normal1),
                })
            }))
    }

    /// Returns the colliders intersecting a shape, in entity order.
    pub fn overlap_shape(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError> {
        let shape = shape.native_shape()?;
        let pose = pose.native()?;
        validate_shape_pose(&shape, &pose)?;
        let mut entities: Vec<_> = self.with_queries(filter, |query| {
            query
                .intersect_shape(pose, shape.as_ref())
                .filter_map(|(handle, _)| self.collider_entity(handle))
                .collect()
        });
        entities.sort_unstable();
        Ok(entities)
    }

    pub(super) fn with_queries<T>(
        &self,
        filter: PhysicsQueryFilter3d,
        run: impl FnOnce(QueryPipeline<'_>) -> T,
    ) -> T {
        self.with_queries_matching(filter, |_| true, run)
    }

    pub(super) fn with_queries_matching<T>(
        &self,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
        run: impl FnOnce(QueryPipeline<'_>) -> T,
    ) -> T {
        let predicate = |_, collider: &Collider| filter.includes(collider, &include);
        run(self
            .native
            .query_pipeline_with_filter(filter.native(&predicate)))
    }
}

pub(super) fn validate_ray(
    origin: Vec3,
    direction: Vec3,
    max_distance: f32,
) -> Result<Ray, PhysicsError> {
    let direction = unit_vector(direction).ok_or(PhysicsError::InvalidRay)?;
    if !origin.is_finite()
        || !max_distance.is_finite()
        || max_distance < 0.0
        || !(origin + direction * max_distance).is_finite()
    {
        return Err(PhysicsError::InvalidRay);
    }
    Ok(Ray::new(native_vector(origin), native_vector(direction)))
}

pub(super) fn validate_sweep(
    shape: &SharedShape,
    origin: PhysicsPose3d,
    displacement: Vec3,
) -> Result<Pose, PhysicsError> {
    let pose = origin.native()?;
    let destination = origin.translation + displacement;
    if !displacement.length_squared().is_finite() || !destination.is_finite() {
        return Err(PhysicsError::InvalidDisplacement);
    }
    validate_shape_pose(shape, &pose)?;
    let mut end = pose;
    end.translation = native_vector(destination);
    validate_shape_pose(shape, &end)?;
    Ok(pose)
}
