use bevy_ecs::entity::Entity;
use nara_core::Vec3;
use rapier3d::{
    math::Pose,
    parry::query::ShapeCastOptions,
    prelude::{Collider, QueryFilter, QueryPipeline, Ray, SharedShape},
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
    /// Include sensor colliders. The default includes only solid shapes.
    pub include_sensors: bool,
    /// Apply bilateral collision groups. `None` queries every group.
    pub groups: Option<CollisionGroups3d>,
}

/// The nearest collider hit by a ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit3d {
    pub entity: Entity,
    pub distance: f32,
    pub point: Vec3,
    pub normal: Vec3,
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
        let direction = unit_vector(direction).ok_or(PhysicsError::InvalidRay)?;
        if !origin.is_finite()
            || !max_distance.is_finite()
            || max_distance < 0.0
            || !(origin + direction * max_distance).is_finite()
        {
            return Err(PhysicsError::InvalidRay);
        }
        let ray = Ray::new(native_vector(origin), native_vector(direction));
        // The native BVH uses a strict upper bound, so admit hits exactly at the endpoint.
        let query = self.queries(filter);
        let Some((_, nearest)) = query
            .cast_ray_and_get_normal(&ray, max_distance.next_up(), true)
            .filter(|(_, hit)| hit.time_of_impact <= max_distance)
        else {
            return Ok(None);
        };
        Ok(query
            .intersect_ray(ray, nearest.time_of_impact.next_up(), true)
            .filter(|(_, _, hit)| hit.time_of_impact <= nearest.time_of_impact)
            .filter_map(|(handle, _, hit)| {
                Some(RayHit3d {
                    entity: self.collider_entity(handle)?,
                    distance: hit.time_of_impact,
                    point: origin + direction * hit.time_of_impact,
                    normal: scene_vector(hit.normal),
                })
            })
            .min_by(|first, second| {
                first
                    .distance
                    .total_cmp(&second.distance)
                    .then_with(|| first.entity.cmp(&second.entity))
            }))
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
        self.sweep(self.queries(filter), shape, pose, displacement)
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
        let predicate = |handle, _: &Collider| self.collider_entity(handle).is_some_and(&include);
        let query = self.queries(filter);
        self.sweep(
            query.with_filter(query.filter.predicate(&predicate)),
            shape,
            pose,
            displacement,
        )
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
        let mut entities: Vec<_> = self
            .queries(filter)
            .intersect_shape(pose, shape.as_ref())
            .filter_map(|(handle, _)| self.collider_entity(handle))
            .collect();
        entities.sort_unstable();
        Ok(entities)
    }

    pub(super) fn queries(&self, filter: PhysicsQueryFilter3d) -> QueryPipeline<'_> {
        let mut native = QueryFilter::default();
        if !filter.include_sensors {
            native = native.exclude_sensors();
        }
        if let Some(body) = filter.exclude.and_then(|entity| self.body_handle(entity)) {
            native = native.exclude_rigid_body(body);
        }
        if let Some(groups) = filter.groups {
            native = native.groups(groups.native());
        }
        self.native.query_pipeline_with_filter(native)
    }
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
