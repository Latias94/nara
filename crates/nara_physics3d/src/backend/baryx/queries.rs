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
        let mut page = self;
        loop {
            for slot in &mut page.lists {
                if slot.take().is_none() {
                    return;
                }
            }
            let Some(next) = page.next.get_mut() else {
                return;
            };
            page = next;
        }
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
        mut visit: impl FnMut(Entity, &Shape3d, Transform3),
    ) {
        if filter.groups.is_some() {
            return;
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
            for &sid in &col.shapes {
                if let Some(desc) = self.storage.world().shape(sid) {
                    visit(entity, &desc.shape, compose_tf3(body, desc.local_transform));
                }
            }
        }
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

    pub(super) fn compare_hits(
        &self,
        a_distance: f32,
        a: Entity,
        b_distance: f32,
        b: Entity,
    ) -> std::cmp::Ordering {
        (a_distance + 0.0)
            .total_cmp(&(b_distance + 0.0))
            .then_with(|| self.entity_order(a).cmp(&self.entity_order(b)))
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
        mut visit: impl FnMut(RayHit3d),
    ) {
        self.visit_zero_mask_shapes(filter, include, |entity, shape, world_tf| {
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
                return;
            };
            visit(candidate);
        });
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        Ok(self
            .cast_ray_with_predicate(origin, direction, max_distance, filter, include)?
            .is_some())
    }

    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        let (ray, _dir) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut best: Option<RayHit3d> = None;
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                let Some(&entity) = self.state.body_entities.get(&hit.body_id) else {
                    return CastControl3d::Continue;
                };
                if !include(entity) {
                    return CastControl3d::Continue;
                }
                let dist = (hit.t as f32).max(0.0);
                if dist > max_distance {
                    return CastControl3d::Continue;
                }
                let candidate = RayHit3d {
                    entity,
                    distance: dist,
                    point: from_bx_vec3(hit.point),
                    normal: if hit.started_inside {
                        Vec3::ZERO
                    } else {
                        from_bx_vec3(hit.normal)
                    },
                };
                let better = best.is_none_or(|prior| {
                    self.compare_hits(
                        candidate.distance,
                        candidate.entity,
                        prior.distance,
                        prior.entity,
                    )
                    .is_lt()
                });
                if better {
                    best = Some(candidate);
                }
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        self.visit_zero_mask_ray_hits(filter, ray, include, |candidate| {
            if best.is_none_or(|prior| {
                self.compare_hits(
                    candidate.distance,
                    candidate.entity,
                    prior.distance,
                    prior.entity,
                )
                .is_lt()
            }) {
                best = Some(candidate);
            }
        });
        Ok(best)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        let (ray, _dir) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut per_entity: EntityHashMap<RayHit3d> = EntityHashMap::default();
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                let Some(&entity) = self.state.body_entities.get(&hit.body_id) else {
                    return CastControl3d::Continue;
                };
                let dist = (hit.t as f32).max(0.0);
                if dist > max_distance {
                    return CastControl3d::Continue;
                }
                let candidate = RayHit3d {
                    entity,
                    distance: dist,
                    point: from_bx_vec3(hit.point),
                    normal: if hit.started_inside {
                        Vec3::ZERO
                    } else {
                        from_bx_vec3(hit.normal)
                    },
                };
                per_entity
                    .entry(entity)
                    .and_modify(|prior| {
                        if candidate.distance < prior.distance {
                            *prior = candidate;
                        }
                    })
                    .or_insert(candidate);
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        self.visit_zero_mask_ray_hits(
            filter,
            ray,
            |_| true,
            |candidate| {
                let entity = candidate.entity;
                per_entity
                    .entry(entity)
                    .and_modify(|prior| {
                        if candidate.distance < prior.distance {
                            *prior = candidate;
                        }
                    })
                    .or_insert(candidate);
            },
        );
        let mut hits: Vec<RayHit3d> = per_entity.values().copied().collect();
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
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
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = to_bx_vec3(point);
        let mut best: Option<PointProjection3d> = None;
        if let Some(first) = self
            .storage
            .world()
            .project_point(bx_pt, f32::MAX, qf)
            .map_err(|_| PhysicsError3d::InvalidQueryPoint)?
        {
            let search_r = if solid && first.inside {
                1.0e-3
            } else {
                first.distance + 1.0e-3
            };
            let pad = BxVec3::splat(search_r);
            let bounds = Aabb3::new(bx_pt - pad, bx_pt + pad);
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
                let h = project_point_bounded_3d(
                    &desc.shape,
                    world_tf,
                    bx_pt,
                    search_r,
                    SimdMode::Auto,
                );
                if !h.distance.is_finite() {
                    continue;
                }
                let (projected, distance) = if solid && h.inside {
                    (point, 0.0)
                } else {
                    let p = from_bx_vec3(h.point);
                    (p, point.distance(p))
                };
                let cand = PointProjection3d {
                    entity,
                    point: projected,
                    distance,
                    is_inside: h.inside,
                };
                best = Some(match best {
                    Some(prev)
                        if !self
                            .compare_hits(prev.distance, prev.entity, cand.distance, cand.entity)
                            .is_gt() =>
                    {
                        prev
                    }
                    _ => cand,
                });
            }
        }
        self.visit_zero_mask_shapes(
            filter,
            |_| true,
            |entity, shape, world_tf| {
                let search_r = best.map_or(f32::MAX, |b| b.distance + 1.0e-3);
                let h = project_point_bounded_3d(shape, world_tf, bx_pt, search_r, SimdMode::Auto);
                if !h.distance.is_finite() {
                    return;
                }
                let (projected, distance) = if solid && h.inside {
                    (point, 0.0)
                } else {
                    let p = from_bx_vec3(h.point);
                    (p, point.distance(p))
                };
                let cand = PointProjection3d {
                    entity,
                    point: projected,
                    distance,
                    is_inside: h.inside,
                };
                best = Some(match best {
                    Some(prev)
                        if !self
                            .compare_hits(prev.distance, prev.entity, cand.distance, cand.entity)
                            .is_gt() =>
                    {
                        prev
                    }
                    _ => cand,
                });
            },
        );
        Ok(best)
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
            |entity, shape, world_tf| {
                if point_in_shape_3d(shape, world_tf, bx_pt) {
                    entities.push(entity);
                }
            },
        );
        entities.sort_unstable_by_key(|&e| self.entity_order(e));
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
        if shape.inner.source.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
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
        let mut raw_entity_min: EntityHashMap<f32> = EntityHashMap::default();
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
                    let frac = hit.fraction.clamp(0.0, 1.0);
                    raw_entity_min
                        .entry(entity)
                        .and_modify(|min| *min = min.min(frac))
                        .or_insert(frac);
                    true
                },
            )
            .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

        let mut best: Option<ShapeHit3d> = native_hit.and_then(|hit| {
            let entity = *self.state.body_entities.get(&hit.body)?;
            Some(ShapeHit3d {
                entity,
                fraction: hit.fraction.clamp(0.0, 1.0),
                point: from_bx_vec3(hit.witness_target),
                normal: from_bx_vec3(hit.surface_normal),
            })
        });

        // Deterministic entity-order tie-breaking without bypassing internal-edge elimination:
        // if another accepted entity had a raw hit at <= winning fraction with lower order,
        // re-run the native cast filtered to those tied higher-priority entities.
        if let Some(winner) = best {
            let winner_order = self.entity_order(winner.entity);
            let tied_higher: EntityHashSet = raw_entity_min
                .into_iter()
                .filter_map(|(entity, frac)| {
                    (entity != winner.entity
                        && frac <= winner.fraction
                        && self.entity_order(entity) < winner_order)
                        .then_some(entity)
                })
                .collect();
            if !tied_higher.is_empty() {
                let mut candidates: Vec<Entity> = tied_higher.into_iter().collect();
                candidates.sort_unstable_by_key(|&e| self.entity_order(e));
                for candidate_entity in candidates {
                    if let Ok(Some(hit)) = self.storage.world().cast_shape_with_scratch(
                        &bx_shape.shape,
                        start_pose,
                        bx_disp,
                        qf,
                        &mut scratch,
                        |hit| {
                            accept(hit.status, hit.contact_normal)
                                && self.state.body_entities.get(&hit.body)
                                    == Some(&candidate_entity)
                        },
                    ) {
                        let cand = ShapeHit3d {
                            entity: candidate_entity,
                            fraction: hit.fraction.clamp(0.0, 1.0),
                            point: from_bx_vec3(hit.witness_target),
                            normal: from_bx_vec3(hit.surface_normal),
                        };
                        if self
                            .compare_hits(
                                cand.fraction,
                                cand.entity,
                                winner.fraction,
                                winner.entity,
                            )
                            .is_lt()
                        {
                            best = Some(cand);
                            break;
                        }
                    }
                }
            }
        }

        self.visit_zero_mask_shapes(filter, include, |entity, target, world_tf| {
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
                if best.is_none_or(|prior| {
                    self.compare_hits(cand.fraction, cand.entity, prior.fraction, prior.entity)
                        .is_lt()
                }) {
                    best = Some(cand);
                }
            }
        });
        Ok(best)
    }

    pub(crate) fn overlap_aabb_into(
        &self,
        min: Vec3,
        max: Vec3,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        if !min.is_finite()
            || !max.is_finite()
            || min.x > max.x
            || min.y > max.y
            || min.z > max.z
            || !(max - min).length_squared().is_finite()
        {
            return Err(PhysicsError3d::InvalidQueryBounds);
        }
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
            |entity, shape, tf| {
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
        hits.sort_unstable_by_key(|&e| self.entity_order(e));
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
        if shape.inner.source.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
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
            |entity, target, tf| {
                if overlap_shape_3d(&bx_shape.shape, query_tf, target, tf, SimdMode::Auto) {
                    hits.push(entity);
                }
            },
        );
        hits.sort_unstable_by_key(|&e| self.entity_order(e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn intersects_prepared(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
        let mut hits = Vec::new();
        self.overlap_prepared_into(shape, pose, filter, &mut hits)?;
        Ok(!hits.is_empty())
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
