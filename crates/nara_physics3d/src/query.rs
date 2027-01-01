use nara_core::{Quat, Vec3};
use nara_ecs::Entity;

pub use crate::hit::RayHit3d;
use crate::{
    Collider3d, CollisionGroups3d, PhysicsError3d, PhysicsPose3d, PhysicsWorld3d,
    backend::{PreparedShape3dInner, WorldInner3d},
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

/// A validated convex probe that can be reused across fixed-step collision queries.
/// Triangle meshes and heightfields are supported as scene targets only.
#[derive(Clone, Debug)]
pub struct PreparedShape3d {
    pub(crate) inner: PreparedShape3dInner,
}

impl PreparedShape3d {
    pub fn new(shape: &Collider3d) -> Result<Self, PhysicsError3d> {
        if shape.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
        Ok(Self {
            inner: PreparedShape3dInner::new(shape)?,
        })
    }
}

pub(crate) fn query_distance(a: Vec3, b: Vec3) -> Option<f32> {
    let distance = a.as_dvec3().distance(b.as_dvec3()) as f32;
    distance.is_finite().then_some(distance)
}

pub(crate) fn ray_rank(
    hit: &RayHit3d,
    order: nara_scene::EntityOrderKey,
    part: u32,
) -> nara_physics::HitRank<(nara_scene::EntityOrderKey, Entity)> {
    nara_physics::HitRank {
        distance: hit.distance,
        quality: hit.normal.dot(Vec3::Y),
        order: (order, hit.entity),
        part,
    }
}

impl PhysicsWorld3d {
    /// Compare hits from separate rays by distance, then by most upward-facing normal,
    /// committed entity order, and finally the local entity handle.
    pub fn compare_ray_hits(&self, a: &RayHit3d, b: &RayHit3d) -> core::cmp::Ordering {
        let rank = |hit: &RayHit3d| ray_rank(hit, self.entity_order(hit.entity), 0);
        rank(a).compare(&rank(b))
    }

    /// Borrow the committed Baryx scene for Afterpose foot planting and environment probes.
    /// Returns None when the active backend is Rapier. An unsynchronized view is an error.
    #[cfg(feature = "baryx-afterpose")]
    pub fn afterpose_query(
        &self,
    ) -> Result<Option<impl nara_animation::SpatialQuery + '_>, PhysicsError3d> {
        self.afterpose_query_with_filter(PhysicsQueryFilter3d::default())
    }

    /// Probe the committed Baryx scene with the same groups, sensor mode and body
    /// exclusions as ordinary physics casts. Returns None for Rapier.
    #[cfg(feature = "baryx-afterpose")]
    pub fn afterpose_query_with_filter(
        &self,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<impl nara_animation::SpatialQuery + '_>, PhysicsError3d> {
        match &self.inner {
            WorldInner3d::Baryx(world) => world.afterpose_query(filter).map(Some),
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(_) => Ok(None),
        }
    }

    /// Tests whether a solid ray meets any admitted collider within `max_distance` scene units.
    /// Starting inside a collider counts as a hit.
    pub fn intersects_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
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
    ) -> Result<bool, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.intersects_ray_with_predicate(
                origin,
                direction,
                max_distance,
                filter,
                include,
            ),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.intersects_ray_with_predicate(
                origin,
                direction,
                max_distance,
                filter,
                include,
            ),
        }
    }

    /// Casts a solid ray. The direction is normalized so `max_distance` uses scene units.
    ///
    /// A ray starting inside a solid collider hits at distance zero. Ties follow [`Self::compare_ray_hits`].
    pub fn cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    /// Finds the nearest solid hit among colliders accepted by an ECS entity predicate.
    pub fn cast_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.cast_ray_with_predicate(origin, direction, max_distance, filter, include)
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                world.cast_ray_with_predicate(origin, direction, max_distance, filter, include)
            }
        }
    }

    /// Returns one solid-ray hit per collider, ordered by distance, then by UUID or entity.
    pub fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.cast_ray_all(origin, direction, max_distance, filter)
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                world.cast_ray_all(origin, direction, max_distance, filter)
            }
        }
    }

    /// Projects onto the nearest collider, breaking ties as in [`Self::cast_ray`].
    /// With `solid`, interior points project to themselves.
    pub fn project_point(
        &self,
        point: Vec3,
        solid: bool,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<PointProjection3d>, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.project_point(point, solid, filter),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.project_point(point, solid, filter),
        }
    }

    /// Returns colliders containing a world point in identity order.
    pub fn colliders_at_point(
        &self,
        point: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.colliders_at_point(point, filter),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.colliders_at_point(point, filter),
        }
    }

    /// Sweeps a shape along a world displacement at a constant orientation.
    /// An initial overlap hits at zero. Ties use the same ordering as [`Self::cast_ray`].
    pub fn cast_shape(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        self.cast_prepared(&PreparedShape3d::new(shape)?, pose, displacement, filter)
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
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        self.cast_prepared_with_predicate(
            &PreparedShape3d::new(shape)?,
            pose,
            displacement,
            filter,
            include,
        )
    }

    pub fn cast_prepared(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        self.cast_prepared_with_predicate(shape, pose, displacement, filter, |_| true)
    }

    pub fn cast_prepared_with_predicate(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                world.cast_prepared_with_predicate(shape, pose, displacement, filter, include)
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                world.cast_prepared_with_predicate(shape, pose, displacement, filter, include)
            }
        }
    }

    /// Sweeps a sphere along a world displacement, returning the first hit.
    pub fn sphere_cast(
        &self,
        center: Vec3,
        radius: f32,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        self.cast_shape(
            &Collider3d::Sphere { radius },
            PhysicsPose3d::new(center, Quat::IDENTITY),
            displacement,
            filter,
        )
    }

    /// Returns entities whose current collider bounds touch or overlap the closed
    /// origin-relative AABB, in identity order. The shapes themselves may be disjoint.
    pub fn overlap_aabb(
        &self,
        min: Vec3,
        max: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        let mut hits = Vec::new();
        self.overlap_aabb_into(min, max, filter, &mut hits)?;
        Ok(hits)
    }

    /// Replaces `hits` on success, retaining its allocation for the next query.
    pub fn overlap_aabb_into(
        &self,
        min: Vec3,
        max: Vec3,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.overlap_aabb_into(min, max, filter, hits),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.overlap_aabb_into(min, max, filter, hits),
        }
    }

    /// Returns the colliders intersecting a shape, in identity order.
    pub fn overlap_shape(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        let mut hits = Vec::new();
        self.overlap_prepared_into(&PreparedShape3d::new(shape)?, pose, filter, &mut hits)?;
        Ok(hits)
    }

    /// Replaces `hits` with the ordered results, retaining its allocation for the next query.
    pub fn overlap_prepared_into(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.overlap_prepared_into(shape, pose, filter, hits),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.overlap_prepared_into(shape, pose, filter, hits),
        }
    }

    pub fn intersects_shape(
        &self,
        shape: &Collider3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
        let prepared = PreparedShape3d::new(shape)?;
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.intersects_prepared(&prepared, pose, filter),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.intersects_prepared(&prepared, pose, filter),
        }
    }

    pub fn overlap_sphere(
        &self,
        center: Vec3,
        radius: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        self.overlap_shape(
            &Collider3d::Sphere { radius },
            PhysicsPose3d::new(center, Quat::IDENTITY),
            filter,
        )
    }

    pub fn overlap_box(
        &self,
        pose: PhysicsPose3d,
        half_extents: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        self.overlap_shape(&Collider3d::Cuboid { half_extents }, pose, filter)
    }

    pub fn check_sphere(
        &self,
        center: Vec3,
        radius: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
        self.intersects_shape(
            &Collider3d::Sphere { radius },
            PhysicsPose3d::new(center, Quat::IDENTITY),
            filter,
        )
    }
}

#[cfg(feature = "rapier")]
pub(crate) use rapier_query::{validate_ray, validate_sweep};

#[cfg(feature = "rapier")]
mod rapier_query {
    use super::*;
    use rapier3d::{
        math::{Pose, Vector},
        parry::{
            bounding_volume::{Aabb, BoundingVolume},
            query::{RayIntersection, ShapeCastOptions},
        },
        prelude::{Collider, ColliderHandle, QueryFilter, QueryPipeline, Ray, SharedShape},
    };

    use crate::{
        backend::rapier::RapierWorld3d, collider::validate_shape_pose, native_vector, scene_vector,
        unit_vector,
    };

    impl PhysicsQueryFilter3d {
        pub(crate) fn includes(
            self,
            collider: &Collider,
            include: impl FnOnce(Entity) -> bool,
        ) -> bool {
            let entity = Entity::from_bits(collider.user_data as u64);
            self.exclude != Some(entity)
                && !self.exclude_entities.contains(&Some(entity))
                && include(entity)
        }

        pub(crate) fn native<'a>(
            self,
            predicate: &'a impl Fn(ColliderHandle, &Collider) -> bool,
        ) -> QueryFilter<'a> {
            let mut filter = QueryFilter::default().predicate(predicate);
            if !self.include_sensors {
                filter = filter.exclude_sensors();
            }
            if let Some(groups) = self.groups {
                filter = filter.groups(crate::collider::native_groups(groups));
            }
            filter
        }
    }

    impl RapierWorld3d {
        pub(crate) fn intersects_ray_with_predicate(
            &self,
            origin: Vec3,
            direction: Vec3,
            max_distance: f32,
            filter: PhysicsQueryFilter3d,
            include: impl Fn(Entity) -> bool,
        ) -> Result<bool, PhysicsError3d> {
            let ray = validate_ray(origin, direction, max_distance)?;
            Ok(self.with_queries_matching(filter, include, |query| {
                query
                    .cast_ray(&ray, max_distance.next_up().min(f32::MAX), true)
                    .is_some_and(|(_, distance)| distance <= max_distance)
            }))
        }

        pub(crate) fn cast_ray_with_predicate(
            &self,
            origin: Vec3,
            direction: Vec3,
            max_distance: f32,
            filter: PhysicsQueryFilter3d,
            include: impl Fn(Entity) -> bool,
        ) -> Result<Option<RayHit3d>, PhysicsError3d> {
            let ray = validate_ray(origin, direction, max_distance)?;
            Ok(self.with_queries_matching(filter, include, |query| {
                let (_, nearest) = query
                    .cast_ray_and_get_normal(&ray, max_distance.next_up().min(f32::MAX), true)
                    .filter(|(_, hit)| hit.time_of_impact <= max_distance)?;
                query
                    .intersect_ray(ray, nearest.time_of_impact.next_up().min(f32::MAX), true)
                    .filter(|(_, _, hit)| hit.time_of_impact <= nearest.time_of_impact)
                    .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
                    .min_by(nara_physics::HitRank::by(|h: &RayHit3d| {
                        super::ray_rank(h, self.entity_order(h.entity), 0)
                    }))
            }))
        }

        pub(crate) fn cast_ray_all(
            &self,
            origin: Vec3,
            direction: Vec3,
            max_distance: f32,
            filter: PhysicsQueryFilter3d,
        ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
            let ray = validate_ray(origin, direction, max_distance)?;
            let mut hits: Vec<_> = self.with_queries(filter, |query| {
                query
                    .intersect_ray(ray, max_distance.next_up().min(f32::MAX), true)
                    .filter(|(_, _, hit)| hit.time_of_impact <= max_distance)
                    .filter_map(|(handle, _, hit)| self.ray_hit(&ray, handle, hit))
                    .collect()
            });
            hits.sort_unstable_by(nara_physics::HitRank::by(|h: &RayHit3d| {
                super::ray_rank(h, self.entity_order(h.entity), 0)
            }));
            Ok(hits)
        }

        pub(crate) fn project_point(
            &self,
            point: Vec3,
            solid: bool,
            filter: PhysicsQueryFilter3d,
        ) -> Result<Option<PointProjection3d>, PhysicsError3d> {
            if !point.is_finite() {
                return Err(PhysicsError3d::InvalidQueryPoint);
            }
            Ok(self.with_queries(filter, |query| self.point_projection(query, point, solid)))
        }

        pub(crate) fn colliders_at_point(
            &self,
            point: Vec3,
            filter: PhysicsQueryFilter3d,
        ) -> Result<Vec<Entity>, PhysicsError3d> {
            if !point.is_finite() {
                return Err(PhysicsError3d::InvalidQueryPoint);
            }
            let mut hits: Vec<_> = self.with_queries(filter, |query| {
                query
                    .intersect_point(native_vector(point))
                    .filter_map(|(handle, _)| self.collider_entity(handle))
                    .collect()
            });
            hits.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
            Ok(hits)
        }

        fn point_projection(
            &self,
            query: QueryPipeline<'_>,
            point: Vec3,
            solid: bool,
        ) -> Option<PointProjection3d> {
            let origin = native_vector(point);
            let (handle, projection) = query.project_point(origin, f32::MAX, solid)?;
            let make_hit = |handle, projection: rapier3d::parry::query::PointProjection| {
                let projected = scene_vector(projection.point);
                Some(PointProjection3d {
                    entity: self.collider_entity(handle)?,
                    point: projected,
                    distance: super::query_distance(point, projected)?,
                    is_inside: projection.is_inside,
                })
            };
            let nearest = make_hit(handle, projection)?;
            let margin = Vector::splat(nearest.distance.next_up().min(f32::MAX));
            let candidates = query
                .intersect_aabb_conservative(Aabb::new(
                    (origin - margin).max(Vector::splat(-f32::MAX)),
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
                nara_physics::HitRank::query(h.distance, (self.entity_order(h.entity), h.entity))
            }))
        }

        fn ray_hit(
            &self,
            ray: &Ray,
            handle: ColliderHandle,
            hit: RayIntersection,
        ) -> Option<RayHit3d> {
            Some(RayHit3d {
                entity: self.collider_entity(handle)?,
                distance: hit.time_of_impact,
                point: scene_vector(ray.point_at(hit.time_of_impact)),
                normal: scene_vector(hit.normal),
            })
        }

        pub(crate) fn cast_prepared_with_predicate(
            &self,
            shape: &PreparedShape3d,
            pose: PhysicsPose3d,
            displacement: Vec3,
            filter: PhysicsQueryFilter3d,
            include: impl Fn(Entity) -> bool,
        ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
            let rapier = &shape.inner.pair.rapier;
            let pose = validate_sweep(rapier, pose, displacement)?;
            Ok(self.with_queries_matching(filter, include, |query| {
                self.nearest_shape_hit(query, rapier, &pose, native_vector(displacement))
            }))
        }

        fn nearest_shape_hit(
            &self,
            query: QueryPipeline<'_>,
            shape: &SharedShape,
            pose: &Pose,
            displacement: Vector,
        ) -> Option<ShapeHit3d> {
            let options = ShapeCastOptions::with_max_time_of_impact(1.0_f32.next_up());
            let (handle, hit) =
                self.stable_cast(&query, shape, pose, displacement, options, Vector::Y)?;
            (hit.time_of_impact <= 1.).then_some(ShapeHit3d {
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
        ) -> Option<(ColliderHandle, rapier3d::parry::query::ShapeCastHit)> {
            use rapier3d::parry::{query::ShapeCastHit, shape::Shape};
            let (handle, first) = query.cast_shape(pose, displacement, shape.as_ref(), options)?;
            let rank = |entity, hit: &ShapeCastHit| nara_physics::HitRank {
                distance: hit.time_of_impact,
                quality: hit.normal1.dot(up),
                order: (self.entity_order(entity), entity),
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
            min: Vec3,
            max: Vec3,
            filter: PhysicsQueryFilter3d,
            hits: &mut Vec<Entity>,
        ) -> Result<(), PhysicsError3d> {
            super::validate_aabb_bounds(min, max)?;
            let bounds = Aabb::new(native_vector(min), native_vector(max));
            hits.clear();
            self.with_queries(filter, |query| {
                let root = query.bvh.root_aabb();
                let scale = root.mins.abs().max(root.maxs.abs()).max_element();
                let search = bounds.loosened(scale * (16.0 * f32::EPSILON));
                hits.extend(
                    query
                        .intersect_aabb_conservative(search)
                        .filter(|(_, collider)| world_aabb(collider).intersects(&bounds))
                        .filter_map(|(handle, _)| self.collider_entity(handle)),
                );
            });
            hits.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
            Ok(())
        }

        pub(crate) fn overlap_prepared_into(
            &self,
            shape: &PreparedShape3d,
            pose: PhysicsPose3d,
            filter: PhysicsQueryFilter3d,
            hits: &mut Vec<Entity>,
        ) -> Result<(), PhysicsError3d> {
            let rapier = &shape.inner.pair.rapier;
            let pose = pose.native()?;
            validate_shape_pose(rapier, &pose)?;
            hits.clear();
            self.with_queries(filter, |query| {
                hits.extend(
                    query
                        .intersect_shape(pose, rapier.as_ref())
                        .filter_map(|(handle, _)| self.collider_entity(handle)),
                );
            });
            hits.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
            Ok(())
        }

        pub(crate) fn intersects_prepared(
            &self,
            shape: &PreparedShape3d,
            pose: PhysicsPose3d,
            filter: PhysicsQueryFilter3d,
        ) -> Result<bool, PhysicsError3d> {
            let rapier = &shape.inner.pair.rapier;
            let pose = pose.native()?;
            validate_shape_pose(rapier, &pose)?;
            Ok(self.with_queries(filter, |query| {
                query
                    .intersect_shape(pose, rapier.as_ref())
                    .next()
                    .is_some()
            }))
        }

        pub(crate) fn with_queries<T>(
            &self,
            filter: PhysicsQueryFilter3d,
            run: impl FnOnce(QueryPipeline<'_>) -> T,
        ) -> T {
            self.with_queries_matching(filter, |_| true, run)
        }

        pub(crate) fn with_queries_matching<T>(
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

    fn world_aabb(collider: &Collider) -> Aabb {
        let Some(compound) = collider.shape().as_compound() else {
            return collider.compute_aabb();
        };
        let local = compound.local_aabb();
        let pose = collider.position();
        if pose.rotation == Pose::IDENTITY.rotation {
            return local.translated(pose.translation);
        }
        let rotation = PhysicsPose3d::from_native(pose).rotation.as_dquat();
        let basis = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| (rotation * axis.as_dvec3()).to_array());
        let (mins, maxs) = nara_physics::transformed_aabb(
            local.mins.to_array(),
            local.maxs.to_array(),
            pose.translation.to_array(),
            basis,
        );
        Aabb::new(Vector::from_array(mins), Vector::from_array(maxs))
    }

    pub(crate) fn validate_ray(
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
    ) -> Result<Ray, PhysicsError3d> {
        let direction = unit_vector(direction).ok_or(PhysicsError3d::InvalidRay)?;
        if !origin.is_finite()
            || !nara_physics::valid_query_distance(max_distance)
            || !(origin + direction * max_distance).is_finite()
        {
            return Err(PhysicsError3d::InvalidRay);
        }
        Ok(Ray::new(native_vector(origin), native_vector(direction)))
    }

    pub(crate) fn validate_sweep(
        shape: &SharedShape,
        origin: PhysicsPose3d,
        displacement: Vec3,
    ) -> Result<Pose, PhysicsError3d> {
        let pose = origin.native()?;
        let destination = origin.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError3d::InvalidDisplacement);
        }
        validate_shape_pose(shape, &pose)?;
        let mut end = pose;
        end.translation = native_vector(destination);
        validate_shape_pose(shape, &end)?;
        Ok(pose)
    }
}

pub(crate) fn validate_aabb_bounds(min: Vec3, max: Vec3) -> Result<(), PhysicsError3d> {
    if min.is_finite()
        && max.is_finite()
        && min.cmple(max).all()
        && (max - min).length_squared().is_finite()
    {
        Ok(())
    } else {
        Err(PhysicsError3d::InvalidQueryBounds)
    }
}

#[test]
fn projection_distance_widens_before_subtracting_and_squaring() {
    assert_eq!(query_distance(Vec3::X * 1e30, Vec3::ZERO), Some(1e30));
    assert_eq!(
        query_distance(Vec3::X * f32::MAX, Vec3::NEG_X * f32::MAX),
        None
    );
}

#[test]
fn ray_comparison_ranks_distance_then_upward_normal_then_entity() {
    let mut ecs = nara_ecs::World::new();
    let [a, b] = std::array::from_fn(|_| ecs.spawn_empty().id());
    let check = |backend| {
        let world = PhysicsWorld3d::with_backend(backend);
        let hit = RayHit3d {
            entity: a.min(b),
            distance: 1.,
            normal: Vec3::X,
            point: Vec3::ZERO,
        };
        let other = RayHit3d {
            entity: a.max(b),
            ..hit
        };
        assert!(world.compare_ray_hits(&hit, &other).is_lt());
        assert!(
            world
                .compare_ray_hits(
                    &hit,
                    &RayHit3d {
                        normal: Vec3::Y,
                        ..other
                    }
                )
                .is_gt()
        );
        assert!(
            world
                .compare_ray_hits(
                    &hit,
                    &RayHit3d {
                        distance: 2.,
                        normal: Vec3::Y,
                        ..other
                    }
                )
                .is_lt()
        );
    };
    #[cfg(feature = "baryx")]
    check(crate::PhysicsBackend::Baryx);
    #[cfg(feature = "rapier")]
    check(crate::PhysicsBackend::Rapier);
}
