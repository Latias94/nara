use super::*;

// Baryx borrows the extra body IDs for the entire query view. Intern distinct lists
// until the next exclusive step so simultaneous readers never invalidate one another.
// The common single-body filter needs no storage. Retain overflow pages across steps.
#[cfg(feature = "baryx-afterpose")]
#[derive(Default)]
pub(super) struct ExclusionLists {
    lists: [std::sync::OnceLock<([BodyId; 4], usize)>; 16],
    next: std::sync::OnceLock<Box<Self>>,
}

#[cfg(feature = "baryx-afterpose")]
impl ExclusionLists {
    fn intern(&self, ids: &[BodyId]) -> &[BodyId] {
        if ids.is_empty() {
            return &[];
        }
        let mut page = self;
        loop {
            for slot in &page.lists {
                let (saved, len) = slot.get_or_init(|| {
                    let mut saved = [BodyId::default(); 4];
                    saved[..ids.len()].copy_from_slice(ids);
                    (saved, ids.len())
                });
                if &saved[..*len] == ids {
                    return &saved[..*len];
                }
            }
            page = page.next.get_or_init(Box::default);
        }
    }

    pub(super) fn clear(&mut self) {
        for slot in &mut self.lists {
            if slot.take().is_none() {
                break;
            }
        }
        // Release overflow pages so peak multi-body spikes do not stay pinned on the heap.
        self.next.take();
    }
}

// Keep predicate samples and final welded hits in the same fraction domain.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
struct CastFraction(f32);

impl CastFraction {
    fn new(fraction: f32) -> Self {
        Self(fraction.clamp(0.0, 1.0))
    }
}

impl BaryxWorld3d {
    #[cfg(feature = "baryx-afterpose")]
    pub(crate) fn afterpose_query(
        &self,
        filter: PhysicsQueryFilter3d,
    ) -> Result<afterpose_baryx::BaryxSpatialQuery<'_>, PhysicsError3d> {
        let view = self
            .storage
            .world()
            .query_view()
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut ids = [BodyId::default(); 4];
        let filter = self.query_filter(filter, &mut ids);
        let excluded_bodies = self
            .scratch
            .afterpose_exclusions
            .intern(filter.excluded_bodies);
        Ok(afterpose_baryx::BaryxSpatialQuery::with_filter(
            view,
            QueryFilter3d {
                excluded_bodies,
                ..filter
            },
        ))
    }

    // Zero-mask shapes are mounted, but Baryx excludes them from broad-phase results.
    fn visit_zero_mask_shapes(
        &self,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
        mut visit: impl FnMut(Entity, &Shape3d, Transform3, u32),
    ) {
        self.any_zero_mask_shape(filter, include, |e, shape, tf, part| {
            visit(e, shape, tf, part);
            false
        });
    }

    fn any_zero_mask_shape(
        &self,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
        mut matches: impl FnMut(Entity, &Shape3d, Transform3, u32) -> bool,
    ) -> bool {
        if filter.groups.is_some() {
            return false;
        }
        for &entity in &self.state.zero_mask_entities {
            if filter.exclude == Some(entity) || filter.exclude_entities.contains(&Some(entity)) {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if (!filter.include_sensors && col.sensor) || !include(entity) {
                continue;
            }
            let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let body = Transform3 {
                p: pose.p,
                q: pose.q,
            };
            for (part, &sid) in col.shapes.iter().enumerate() {
                if let Some(desc) = self.storage.world().shape(sid)
                    && matches(
                        entity,
                        &desc.shape,
                        compose_tf3(body, desc.local_transform),
                        part as u32,
                    )
                {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn query_filter<'a>(
        &self,
        filter: PhysicsQueryFilter3d,
        excluded: &'a mut [BodyId; 4],
    ) -> QueryFilter3d<'a> {
        let mut count = 0;
        for entity in filter.exclude_entities.into_iter().flatten() {
            if let Some(body) = self.state.bodies.get(&entity) {
                excluded[count] = body.body_id;
                count += 1;
            }
        }
        QueryFilter3d {
            collision: filter.groups.map_or(CollisionFilter::ALL, to_bx_filter),
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            exclude_body: filter
                .exclude
                .and_then(|e| self.state.bodies.get(&e).map(|b| b.body_id)),
            ..QueryFilter3d::ALL
        }
        .exclude_bodies(&excluded[..count])
    }

    pub(super) fn validate_ray_3d(
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
    ) -> Result<(Ray3d, Vec3), PhysicsError3d> {
        let Some(dir) = unit_vector(direction) else {
            return Err(PhysicsError3d::InvalidRay);
        };
        if !origin.is_finite()
            || !nara_physics::valid_query_distance(max_distance)
            || !(origin + dir * max_distance).is_finite()
        {
            return Err(PhysicsError3d::InvalidRay);
        }
        Ok((
            Ray3d {
                origin: to_bx_vec3(origin),
                dir: to_bx_vec3(dir),
                max_t: max_distance,
            },
            dir,
        ))
    }

    fn visit_zero_mask_ray_hits(
        &self,
        filter: PhysicsQueryFilter3d,
        ray: Ray3d,
        include: impl Fn(Entity) -> bool,
        mut visit: impl FnMut(RayHit3d, u32) -> bool,
    ) -> bool {
        self.any_zero_mask_shape(filter, include, |entity, shape, world_tf, part| {
            let candidate = if point_in_shape_3d(shape, world_tf, ray.origin) {
                RayHit3d {
                    entity,
                    distance: 0.0,
                    point: from_bx_vec3(ray.origin),
                    normal: Vec3::ZERO,
                }
            } else if let Some(hit) = raycast_shape_3d(shape, world_tf, ray, SimdMode::Auto)
                && hit.t >= 0.0
                && hit.t <= ray.max_t
            {
                RayHit3d {
                    entity,
                    distance: hit.t,
                    point: from_bx_vec3(hit.point),
                    normal: from_bx_vec3(hit.normal),
                }
            } else {
                return false;
            };
            visit(candidate, part)
        })
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        let (ray, _) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut found = false;
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                if self
                    .state
                    .body_entities
                    .get(&hit.body_id)
                    .is_some_and(|&e| include(e))
                {
                    found = true;
                    CastControl3d::Stop
                } else {
                    CastControl3d::Continue
                }
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        Ok(found || self.visit_zero_mask_ray_hits(filter, ray, include, |_, _| true))
    }

    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        let mut best = None;
        self.visit_ray_hits(
            origin,
            direction,
            max_distance,
            filter,
            include,
            |h, rank| {
                if best
                    .as_ref()
                    .is_none_or(|(_, prior)| rank.compare(prior).is_lt())
                {
                    best = Some((h, rank));
                }
            },
        )?;
        Ok(best.map(|(h, _)| h))
    }
    fn hit_rank(
        &self,
        e: Entity,
        distance: f32,
        normal: Vec3,
        part: u32,
    ) -> HitRank<(EntityOrderKey, Entity)> {
        HitRank {
            distance,
            quality: normal.dot(Vec3::Y),
            order: (self.entity_order(e), e),
            part,
        }
    }
    fn visit_ray_hits(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
        mut visit: impl FnMut(RayHit3d, HitRank<(EntityOrderKey, Entity)>),
    ) -> Result<(), PhysicsError3d> {
        let (ray, _) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut record = |h: RayHit3d, part| {
            visit(
                h,
                crate::query::ray_rank(&h, self.entity_order(h.entity), part),
            )
        };
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                if let Some(&entity) = self.state.body_entities.get(&hit.body_id)
                    && include(entity)
                    && hit.t as f32 <= max_distance
                {
                    record(
                        RayHit3d {
                            entity,
                            distance: (hit.t as f32).max(0.),
                            point: from_bx_vec3(hit.point),
                            normal: if hit.started_inside {
                                Vec3::ZERO
                            } else {
                                from_bx_vec3(hit.normal)
                            },
                        },
                        self.shape_part_index(entity, hit.shape_id),
                    );
                }
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        self.visit_zero_mask_ray_hits(filter, ray, include, |h, p| {
            record(h, p);
            false
        });
        Ok(())
    }
    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        let mut hits = EntityHashMap::default();
        self.visit_ray_hits(
            origin,
            direction,
            max_distance,
            filter,
            |_| true,
            |h, rank| {
                let prior = hits.entry(h.entity).or_insert((h, rank));
                if rank.compare(&prior.1).is_lt() {
                    *prior = (h, rank);
                }
            },
        )?;
        let mut sorted: Vec<_> = hits.values().copied().collect();
        sorted.sort_unstable_by(|a, b| a.1.compare(&b.1));
        Ok(sorted.into_iter().map(|(h, _)| h).collect())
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
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = to_bx_vec3(point);
        let mut best: Option<(PointProjection3d, _)> = None;
        let mut consider = |entity, shape: &Shape3d, world_tf, part, radius: Option<f32>| {
            // Convex projections bound distance to the surface, even inside.
            let (projected, distance, is_inside) = if solid
                && point_in_shape_3d(shape, world_tf, bx_pt)
            {
                (point, 0.0, true)
            } else {
                let search_r = radius.unwrap_or_else(|| {
                    best.map_or(f32::MAX, |(b, _)| b.distance.next_up().min(f32::MAX))
                });
                let h = project_point_bounded_3d(shape, world_tf, bx_pt, search_r, SimdMode::Auto);
                if !h.distance.is_finite() {
                    return;
                }
                let p = from_bx_vec3(h.point);
                let Some(distance) = crate::query::query_distance(point, p) else {
                    return;
                };
                (p, distance, h.inside)
            };
            let rank = self.hit_rank(entity, distance, Vec3::ZERO, part);
            if best
                .as_ref()
                .is_none_or(|(_, prior)| rank.compare(prior).is_lt())
            {
                best = Some((
                    PointProjection3d {
                        entity,
                        point: projected,
                        distance,
                        is_inside,
                    },
                    rank,
                ));
            }
        };
        if let Some(first) = self
            .storage
            .world()
            .project_point(bx_pt, f32::MAX, qf)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?
        {
            let search_r = if solid && first.inside {
                1.0e-3
            } else {
                first.distance.next_up().min(f32::MAX)
            };
            let pad = BxVec3::splat(search_r);
            let bounds = Aabb3::new(
                (bx_pt - pad).max(BxVec3::splat(-f32::MAX)),
                (bx_pt + pad).min(BxVec3::splat(f32::MAX)),
            );
            let mut candidates = Vec::new();
            self.storage
                .world()
                .query_aabb(bounds, qf, &mut candidates)
                .map_err(|_| PhysicsError3d::QueryUnavailable)?;
            if !candidates.contains(&first.shape) {
                candidates.push(first.shape);
            }
            for sid in candidates {
                let Some(&entity) = self.state.shape_entities.get(&sid) else {
                    continue;
                };
                let Some(entry) = self.state.bodies.get(&entity) else {
                    continue;
                };
                let (Some(desc), Some(body_pose)) = (
                    self.storage.world().shape(sid),
                    self.storage.world().body_transform(entry.body_id),
                ) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                let world_tf = compose_tf3(body_tf, desc.local_transform);
                consider(
                    entity,
                    &desc.shape,
                    world_tf,
                    self.shape_part_index(entity, sid),
                    Some(search_r),
                );
            }
        }
        self.visit_zero_mask_shapes(
            filter,
            |_| true,
            |entity, shape, world_tf, part| {
                consider(entity, shape, world_tf, part, None);
            },
        );
        Ok(best.map(|(hit, _)| hit))
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        if !point.is_finite() {
            return Err(PhysicsError3d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = to_bx_vec3(point);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_point(bx_pt, qf, &mut shapes)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.state.shape_entities.get(&sid).copied())
            .collect();
        self.visit_zero_mask_shapes(
            filter,
            |_| true,
            |entity, shape, world_tf, _| {
                if point_in_shape_3d(shape, world_tf, bx_pt) {
                    entities.push(entity);
                }
            },
        );
        entities.sort_unstable_by_key(|&e| (self.entity_order(e), e));
        entities.dedup();
        Ok(entities)
    }

    pub(crate) fn cast_prepared_with_predicate(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        self.cast_prepared_matching(shape, pose, displacement, filter, include, |_| true)
    }

    fn cast_prepared_matching(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
        accept_overlap: impl Fn(BxVec3) -> bool,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        let bx_shape = shape.inner.baryx_shape()?;
        let tf = to_bx_tf3(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError3d::InvalidDisplacement);
        }
        bx_shape.validate_pose(tf)?;
        bx_shape.validate_pose(Transform3 {
            p: to_bx_vec3(destination),
            q: tf.q,
        })?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let start_tf = compose_tf3(tf, bx_shape.local_offset);
        let start_pose = BodyPose3d::new(start_tf.p, start_tf.q);
        let bx_disp = to_bx_vec3(displacement);
        let accept = |status, normal| match status {
            ShapeCastStatus::Hit | ShapeCastStatus::ZeroMotion => true,
            ShapeCastStatus::InitialOverlap => accept_overlap(normal),
            _ => false,
        };
        let mut scratch = baryx_3d::ShapeCastScratch3d::default();
        let mut raw_parts = HashMap::<ShapeId, CastFraction>::new();
        // Accept/reject ONLY in the predicate; consume Baryx's final post-internal-edge-removal
        // winner returned by `cast_shape_with_scratch` and propagate native query errors.
        let native_hit = self
            .storage
            .world()
            .cast_shape_with_scratch(
                &bx_shape.shape,
                start_pose,
                bx_disp,
                qf,
                &mut scratch,
                |hit| {
                    if !accept(hit.status, hit.contact_normal) {
                        return false;
                    }
                    let Some(&entity) = self.state.body_entities.get(&hit.body) else {
                        return false;
                    };
                    if !include(entity) {
                        return false;
                    }
                    let frac = CastFraction::new(hit.fraction);
                    raw_parts
                        .entry(hit.shape)
                        .and_modify(|min| min.0 = min.0.min(frac.0))
                        .or_insert(frac);
                    true
                },
            )
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;

        let mut best = None;
        let mut record = |cand: ShapeHit3d, part| {
            let rank = self.hit_rank(cand.entity, cand.fraction, cand.normal, part);
            if best
                .as_ref()
                .is_none_or(|(_, prior)| rank.compare(prior).is_lt())
            {
                best = Some((cand, rank));
            }
        };
        if let Some(winner) = native_hit {
            let mut accept_native = |hit: WorldShapeCastHit3d| {
                if let Some(&entity) = self.state.body_entities.get(&hit.body) {
                    record(
                        ShapeHit3d {
                            entity,
                            fraction: hit.fraction.clamp(0., 1.),
                            point: from_bx_vec3(hit.witness_target),
                            normal: from_bx_vec3(hit.surface_normal),
                        },
                        self.shape_part_index(entity, hit.shape),
                    );
                }
            };
            accept_native(winner);
            // Only peel off tied winners. Leave unrelated neighbours in the welder.
            raw_parts.remove(&winner.shape);
            let winning_fraction = CastFraction::new(winner.fraction);
            raw_parts.retain(|_, fraction| *fraction >= winning_fraction);
            while raw_parts.values().any(|&f| f == winning_fraction) {
                let Some(hit) = self
                    .storage
                    .world()
                    .cast_shape_with_scratch(
                        &bx_shape.shape,
                        start_pose,
                        bx_disp,
                        qf,
                        &mut scratch,
                        |h| raw_parts.contains_key(&h.shape) && accept(h.status, h.contact_normal),
                    )
                    .map_err(|_| PhysicsError3d::QueryUnavailable)?
                else {
                    break;
                };
                if CastFraction::new(hit.fraction) != winning_fraction {
                    break;
                }
                raw_parts.remove(&hit.shape);
                accept_native(hit);
            }
        }
        self.visit_zero_mask_shapes(filter, include, |entity, target, world_tf, part| {
            if let Some(hit) = cast_shape_3d(
                &bx_shape.shape,
                start_tf,
                bx_disp,
                target,
                world_tf,
                1.0,
                SimdMode::Auto,
            ) && accept(hit.status, hit.contact_normal)
            {
                let cand = ShapeHit3d {
                    entity,
                    fraction: hit.fraction.clamp(0.0, 1.0),
                    point: from_bx_vec3(hit.witness_target),
                    normal: from_bx_vec3(hit.surface_normal),
                };
                record(cand, part);
            }
        });
        Ok(best.map(|(hit, _)| hit))
    }

    pub(crate) fn overlap_aabb_into(
        &self,
        min: Vec3,
        max: Vec3,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        crate::query::validate_aabb_bounds(min, max)?;
        hits.clear();
        let query_aabb = Aabb3::new(to_bx_vec3(min), to_bx_vec3(max));
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .query_aabb(query_aabb, qf, &mut shapes)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        for sid in shapes {
            if let Some(&entity) = self.state.shape_entities.get(&sid) {
                hits.push(entity);
            }
        }
        self.visit_zero_mask_shapes(
            filter,
            |_| true,
            |entity, shape, tf, _| {
                let bounds = shape.world_aabb(tf);
                if bounds.min.x <= query_aabb.max.x
                    && bounds.max.x >= query_aabb.min.x
                    && bounds.min.y <= query_aabb.max.y
                    && bounds.max.y >= query_aabb.min.y
                    && bounds.min.z <= query_aabb.max.z
                    && bounds.max.z >= query_aabb.min.z
                {
                    hits.push(entity);
                }
            },
        );
        for (&e, &bounds) in &self.state.compound_bounds {
            let Some(body) = self.state.bodies.get(&e) else {
                continue;
            };
            let Some(c) = body.collider.as_ref() else {
                continue;
            };
            if filter.exclude != Some(e)
                && !filter.exclude_entities.contains(&Some(e))
                && (filter.include_sensors || !c.sensor)
                && filter.groups.is_none_or(|g| g.interacts_with(c.groups))
                && bounds.overlaps(self.collider_world_pose(body, c), min, max)
            {
                hits.push(e);
            }
        }
        hits.sort_unstable_by_key(|&e| (self.entity_order(e), e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn overlap_prepared_into(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        let bx_shape = shape.inner.baryx_shape()?;
        let tf = to_bx_tf3(pose)?;
        bx_shape.validate_pose(tf)?;
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let query_tf = compose_tf3(tf, bx_shape.local_offset);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_shape(
                &bx_shape.shape,
                BodyPose3d::new(query_tf.p, query_tf.q),
                qf,
                &mut shapes,
            )
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        for sid in shapes {
            if let Some(&entity) = self.state.shape_entities.get(&sid) {
                hits.push(entity);
            }
        }
        self.visit_zero_mask_shapes(
            filter,
            |_| true,
            |entity, target, tf, _| {
                if overlap_shape_3d(&bx_shape.shape, query_tf, target, tf, SimdMode::Auto) {
                    hits.push(entity);
                }
            },
        );
        hits.sort_unstable_by_key(|&e| (self.entity_order(e), e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn intersects_prepared(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
        let bx = shape.inner.baryx_shape()?;
        let tf = to_bx_tf3(pose)?;
        bx.validate_pose(tf)?;
        let tf = compose_tf3(tf, bx.local_offset);
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let world = self.storage.world();
        let mut candidates = Vec::new();
        world
            .query_aabb(bx.shape.world_aabb(tf), qf, &mut candidates)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        for sid in candidates {
            let Some(body) = self
                .state
                .shape_entities
                .get(&sid)
                .and_then(|e| self.state.bodies.get(e))
            else {
                continue;
            };
            let target = world.shape(sid).ok_or(PhysicsError3d::QueryUnavailable)?;
            let p = world
                .body_transform(body.body_id)
                .ok_or(PhysicsError3d::QueryUnavailable)?;
            let target_tf = compose_tf3(Transform3 { p: p.p, q: p.q }, target.local_transform);
            if overlap_shape_3d(&bx.shape, tf, &target.shape, target_tf, SimdMode::Auto) {
                return Ok(true);
            }
        }
        Ok(self.any_zero_mask_shape(
            filter,
            |_| true,
            |_, target, other, _| overlap_shape_3d(&bx.shape, tf, target, other, SimdMode::Auto),
        ))
    }

    pub(crate) fn posture_blocked(
        &self,
        entity: Entity,
        collider: &Collider3d,
        origin: PhysicsPose3d,
        travel: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        if !self.state.bodies.contains_key(&entity) {
            return Ok(true);
        }
        let prepared = PreparedShape3d::new(collider)?;
        // A taller capsule starts below the feet during the rounding check.
        // Ignore initial penetration when rising out of the floor, while still
        // testing every ceiling candidate in the same sweep.
        let hit =
            self.cast_prepared_matching(&prepared, origin, travel, filter, include, |normal| {
                normal.dot(to_bx_vec3(travel)) <= 0.0
            })?;
        Ok(hit.is_some())
    }

    pub(crate) fn set_posture_pose(
        &mut self,
        entity: Entity,
        new_base: PhysicsPose3d,
    ) -> Result<(), PhysicsError3d> {
        let pose = to_bx_pose3(new_base)?;
        if let Some(entry) = self.state.bodies.get(&entity) {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_transform(entry.body_id, pose.p, pose.q)
            );
            checked_native!(self, self.storage.world_mut().sync_queries());
        }
        Ok(())
    }
}

#[test]
fn cast_winners_tie_at_clamped_endpoints_only() {
    for (edge, outside, inside) in [
        (0.0, -f32::EPSILON, f32::EPSILON),
        (1.0, 1.0 + f32::EPSILON, 1.0 - f32::EPSILON),
    ] {
        let winner = CastFraction::new(outside);
        assert!(CastFraction::new(edge) == winner);
        assert!(CastFraction::new(inside) != winner);
    }
}
