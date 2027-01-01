use super::*;
use crate::{
    CharacterMovement,
    character::sweep_character,
    one_way::CharacterPath,
    query::{
        PhysicsQueryFilter2d, PointProjection2d, PreparedShape2d, QueryPolicy, RayHit2d,
        ShapeHit2d, TopDownCharacter, query_distance, validate_ray, validate_sweep,
    },
};
use rapier2d::{
    math::Pose,
    parry::{
        bounding_volume::{Aabb, BoundingVolume},
        query::{RayIntersection, ShapeCastOptions},
    },
    prelude::{QueryFilter, QueryPipeline, Ray},
};
use std::time::Duration;

impl QueryPolicy {
    pub(crate) fn includes(&self, collider: &Collider) -> bool {
        let entity = Entity::from_bits(collider.user_data as u64);
        collider.is_enabled() && self.owner != Some(entity) && self.query.includes_entity(entity)
    }
}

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
            return self.sweep_directional_top_down(
                character,
                pose,
                displacement,
                delta.as_secs_f32(),
                filter,
                pass,
            );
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
