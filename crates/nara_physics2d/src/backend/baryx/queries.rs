use super::*;

impl BaryxWorld2d {
    pub(super) fn query_filter<'a>(
        &self,
        filter: PhysicsQueryFilter2d,
        excluded: &'a mut [BodyId; 4],
    ) -> QueryFilter2d<'a> {
        let mut count = 0;
        for entity in filter.exclude_entities.into_iter().flatten() {
            if let Some(body) = self.state.bodies.get(&entity) {
                excluded[count] = body.body_id;
                count += 1;
            }
        }
        QueryFilter2d {
            collision: filter.groups.map_or(CollisionFilter::ALL, to_bx_filter),
            exclude_body: filter
                .exclude
                .and_then(|e| self.state.bodies.get(&e))
                .map(|b| b.body_id),
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter2d::ALL
        }
        .exclude_bodies(&excluded[..count])
    }

    fn compare_hits(
        &self,
        a_distance: f32,
        a: Entity,
        b_distance: f32,
        b: Entity,
    ) -> std::cmp::Ordering {
        HitRank::query(a_distance, (self.body_order_key(a), a))
            .compare(&HitRank::query(b_distance, (self.body_order_key(b), b)))
    }

    pub(super) fn validate_ray_2d(
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
    ) -> Result<Ray2d, PhysicsError2d> {
        let dir = (direction / direction.abs().max_element())
            .try_normalize()
            .ok_or(PhysicsError2d::InvalidRay)?;
        if !origin.is_finite()
            || !nara_physics::valid_query_distance(max_distance)
            || !(origin + dir * max_distance).is_finite()
        {
            return Err(PhysicsError2d::InvalidRay);
        }
        Ok(Ray2d {
            origin: to_bx_vec2(origin),
            dir: to_bx_vec2(dir),
            max_t: max_distance,
        })
    }

    fn world_ray_2d(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
    ) -> Result<Ray2d, PhysicsError2d> {
        let mut ray = Self::validate_ray_2d(origin, direction, max_distance)?;
        let inv_ppm = self.inv_ppm();
        ray.origin = ray.origin * inv_ppm;
        ray.max_t *= inv_ppm;
        Ok(ray)
    }

    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit2d>, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let first = self
            .storage
            .world()
            .cast_ray_with_predicate(ray, qf, |_, body_id| {
                self.state
                    .body_entities
                    .get(&body_id)
                    .is_some_and(|&e| filter.includes_entity(e) && include(e))
            })
            .map_err(|_| PhysicsError2d::InvalidRay)?;
        let check_zero_mask = filter.groups.is_none() && !self.state.zero_mask_entities.is_empty();
        if first.is_none() && !check_zero_mask {
            return Ok(None);
        }

        // Restrict the second BVH walk to possible ties, allowing for rounding at the endpoint.
        let ray = first.map_or(ray, |hit| Ray2d {
            max_t: (hit.t as f32).next_up().min(ray.max_t),
            ..ray
        });
        let mut best: Option<RayHit2d> = None;
        let mut consider = |hit: RayHit2d| {
            if hit.distance <= max_distance
                && best.is_none_or(|prev| {
                    self.compare_hits(hit.distance, hit.entity, prev.distance, prev.entity)
                        .is_lt()
                })
            {
                best = Some(hit);
            }
        };
        if first.is_some() {
            self.collect_ray_hits(
                ray,
                qf,
                &|e| filter.includes_entity(e) && include(e),
                &mut consider,
            )?;
        }
        self.collect_zero_mask_ray_hits(ray, filter, &include, consider);
        Ok(best)
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        if self
            .storage
            .world()
            .cast_ray_with_predicate(ray, qf, |_, body_id| {
                self.state
                    .body_entities
                    .get(&body_id)
                    .is_some_and(|&e| filter.includes_entity(e) && include(e))
            })
            .map_err(|_| PhysicsError2d::InvalidRay)?
            .is_some_and(|hit| hit.t <= f64::from(ray.max_t))
        {
            return Ok(true);
        }

        let mut found = false;
        self.collect_zero_mask_ray_hits(ray, filter, &include, |_| found = true);
        Ok(found)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut per_entity = HashMap::<Entity, RayHit2d>::new();

        let mut consider = |hit: RayHit2d| {
            per_entity
                .entry(hit.entity)
                .and_modify(|prev| {
                    if hit.distance < prev.distance {
                        *prev = hit;
                    }
                })
                .or_insert(hit);
        };
        self.collect_ray_hits(ray, qf, &|e| filter.includes_entity(e), &mut consider)?;
        self.collect_zero_mask_ray_hits(ray, filter, &|_| true, consider);
        let mut hits: Vec<RayHit2d> = per_entity.into_values().collect();
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
        Ok(hits)
    }

    // Baryx omits zero-mask shapes from its BVH even for unfiltered queries.
    fn visit_zero_mask_shapes(
        &self,
        filter: PhysicsQueryFilter2d,
        mut visit: impl FnMut(Entity, ShapeId, &Shape2d, Transform2),
    ) {
        if filter.groups.is_some() {
            return;
        }
        for &entity in &self.state.zero_mask_entities {
            if !filter.includes_entity(entity) {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            if entry.parked {
                continue;
            }
            let Some(col) = &entry.collider else {
                continue;
            };
            if col.sensor && !filter.include_sensors {
                continue;
            }
            let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            for mounted in &col.shapes {
                let Some(desc) = self.storage.world().shape(mounted.id) else {
                    continue;
                };
                let world_tf = compose_tf2(body_tf, desc.local_transform);
                visit(entity, mounted.id, &desc.shape, world_tf);
            }
        }
    }

    fn ray_hit(
        &self,
        entity: Entity,
        shape: &Shape2d,
        tf: Transform2,
        ray: Ray2d,
    ) -> Option<RayHit2d> {
        let ppm = self.state.pixels_per_meter;
        let hit = raycast_shape_2d(shape, tf, ray)?;
        (hit.t <= ray.max_t).then(|| RayHit2d {
            entity,
            distance: hit.t * ppm,
            point: from_bx_vec2(hit.point) * ppm,
            normal: from_bx_vec2(hit.normal),
        })
    }

    fn collect_zero_mask_ray_hits(
        &self,
        ray: Ray2d,
        filter: PhysicsQueryFilter2d,
        include: &dyn Fn(Entity) -> bool,
        mut visit: impl FnMut(RayHit2d),
    ) {
        self.visit_zero_mask_shapes(filter, |entity, _, shape, tf| {
            if include(entity)
                && let Some(hit) = self.ray_hit(entity, shape, tf, ray)
            {
                visit(hit);
            }
        });
    }

    fn collect_ray_hits(
        &self,
        ray: Ray2d,
        qf: QueryFilter2d,
        include: &dyn Fn(Entity) -> bool,
        mut visit: impl FnMut(RayHit2d),
    ) -> Result<(), PhysicsError2d> {
        // Compute ray AABB to visit every candidate shape cleanly.
        let end = ray.origin + ray.dir * ray.max_t;
        let aabb = Aabb2 {
            min: BxVec2::new(ray.origin.x.min(end.x), ray.origin.y.min(end.y)),
            max: BxVec2::new(ray.origin.x.max(end.x), ray.origin.y.max(end.y)),
        };
        let mut candidates = Vec::new();
        self.storage
            .world()
            .query_aabb(aabb, qf, &mut candidates)
            .map_err(|_| PhysicsError2d::InvalidPose)?;

        for sid in candidates {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            if !include(entity) {
                continue;
            }

            let world = self.storage.world();
            if let Some(entry) = self.state.bodies.get(&entity)
                && let Some(body_tf) = world.body_transform(entry.body_id)
                && let Some(desc) = world.shape(sid)
                && let Some(hit) = self.ray_hit(
                    entity,
                    &desc.shape,
                    compose_tf2(body_tf, desc.local_transform),
                    ray,
                )
            {
                visit(hit);
            }
        }
        Ok(())
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = self.to_world_vec(point);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_point(bx_pt, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.state.shape_entities.get(&sid).copied())
            .filter(|&e| filter.includes_entity(e))
            .collect();

        self.visit_zero_mask_shapes(filter, |entity, _, shape, tf| {
            if point_in_shape_2d(shape, tf, bx_pt) {
                entities.push(entity);
            }
        });
        entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        entities.dedup();
        Ok(entities)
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
        self.project_filtered_point(
            point,
            solid,
            filter,
            self.query_filter(filter, &mut [BodyId::default(); 4]),
        )
    }

    pub(super) fn project_filtered_point(
        &self,
        point: Vec2,
        solid: bool,
        filter: PhysicsQueryFilter2d,
        qf: QueryFilter2d,
    ) -> Result<Option<PointProjection2d>, PhysicsError2d> {
        let bx_pt = self.to_world_vec(point);
        let first = self
            .storage
            .world()
            .project_point(bx_pt, f32::INFINITY, qf)
            .map_err(|_| PhysicsError2d::InvalidQueryPoint)?;
        let check_zero_mask = filter.groups.is_none() && !self.state.zero_mask_entities.is_empty();
        if first.is_none() && !check_zero_mask {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        if let Some(first) = first {
            // If the native exclusion list overflowed, an excluded nearest hit provides no bound.
            if self
                .state
                .shape_entities
                .get(&first.shape)
                .is_none_or(|&e| !filter.includes_entity(e))
            {
                self.storage
                    .world()
                    .query_aabb(
                        Aabb2::new(
                            BxVec2::new(f32::MIN, f32::MIN),
                            BxVec2::new(f32::MAX, f32::MAX),
                        ),
                        qf,
                        &mut candidates,
                    )
                    .map_err(|_| PhysicsError2d::InvalidPose)?;
            } else {
                let search_r = if solid && first.inside {
                    1.0e-3
                } else {
                    first.distance + 1.0e-3
                };
                let bounds = Aabb2::new(
                    BxVec2::new(bx_pt.x - search_r, bx_pt.y - search_r),
                    BxVec2::new(bx_pt.x + search_r, bx_pt.y + search_r),
                );
                self.storage
                    .world()
                    .query_aabb(bounds, qf, &mut candidates)
                    .map_err(|_| PhysicsError2d::InvalidPose)?;
                if !candidates.contains(&first.shape) {
                    candidates.push(first.shape);
                }
            }
        }
        self.visit_zero_mask_shapes(filter, |_, sid, _, _| candidates.push(sid));
        let mut best: Option<PointProjection2d> = None;
        for sid in candidates {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            if !filter.includes_entity(entity) {
                continue;
            }
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
            let (Some(desc), Some(body_tf)) = (
                self.storage.world().shape(sid),
                self.storage.world().body_transform(entry.body_id),
            ) else {
                continue;
            };
            let world_tf = compose_tf2(body_tf, desc.local_transform);
            let h = project_point_2d(&desc.shape, world_tf, bx_pt, SimdMode::Auto);
            if !h.distance.is_finite() {
                continue;
            }
            let (projected, distance) = if solid && h.inside {
                (point, 0.0)
            } else {
                let p = self.from_world_vec(h.point);
                (p, point.distance(p))
            };
            let cand = PointProjection2d {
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
        Ok(best)
    }

    pub(crate) fn cast_prepared(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<ShapeHit2d>, PhysicsError2d> {
        let bx_shape = shape.inner.baryx_shape()?;
        let scene_tf = to_bx_tf2(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        bx_shape.validate_pose(scene_tf)?;
        bx_shape.validate_pose(Transform2 {
            p: to_bx_vec2(destination),
            q: scene_tf.q,
        })?;
        let world_shape = self.to_world_baryx_shape(bx_shape);
        let tf = self.to_world_tf(pose)?;
        let disp = self.to_world_vec(displacement);
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut best: Option<ShapeHit2d> = None;
        for part in &world_shape.parts {
            let (cast_part, _skin) = castable_shape_2d(part);
            let mut seen_bodies: Vec<BodyId> = Vec::new();
            let mut best_part_frac: Option<f32> = None;
            loop {
                let hit = self
                    .storage
                    .world()
                    .cast_shape_with_collector(&cast_part, tf, disp, qf, |h| {
                        matches!(
                            h.status,
                            ShapeCastStatus2d::Hit
                                | ShapeCastStatus2d::InitialOverlap
                                | ShapeCastStatus2d::ZeroMotion
                        ) && !seen_bodies.contains(&h.body)
                            && self
                                .state
                                .body_entities
                                .get(&h.body)
                                .is_some_and(|&e| filter.includes_entity(e))
                    })
                    .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                let Some(h) = hit else {
                    break;
                };
                if h.fraction > 1.0 {
                    break;
                }
                if let Some(min_f) = best_part_frac
                    && h.fraction > min_f + 1.0e-6
                {
                    break;
                }
                best_part_frac = Some(best_part_frac.map_or(h.fraction, |f| f.min(h.fraction)));
                seen_bodies.push(h.body);
                if let Some(&entity) = self.state.body_entities.get(&h.body) {
                    let candidate = ShapeHit2d {
                        entity,
                        fraction: h.fraction,
                        point: self.from_world_vec(h.witness_target),
                        normal: from_bx_vec2(h.surface_normal),
                    };
                    best = Some(match best {
                        Some(prev)
                            if !self
                                .compare_hits(
                                    prev.fraction,
                                    prev.entity,
                                    candidate.fraction,
                                    candidate.entity,
                                )
                                .is_gt() =>
                        {
                            prev
                        }
                        _ => candidate,
                    });
                }
            }
            self.visit_zero_mask_shapes(filter, |entity, _, shape, world_tf| {
                if let Some(h) =
                    cast_shape_2d(&cast_part, tf, disp, shape, world_tf, 1.0, SimdMode::Auto)
                    && matches!(
                        h.status,
                        ShapeCastStatus2d::Hit
                            | ShapeCastStatus2d::InitialOverlap
                            | ShapeCastStatus2d::ZeroMotion
                    )
                    && h.fraction <= 1.0
                {
                    let candidate = ShapeHit2d {
                        entity,
                        fraction: h.fraction,
                        point: self.from_world_vec(h.witness_target),
                        normal: from_bx_vec2(h.surface_normal),
                    };
                    best = Some(match best {
                        Some(prev)
                            if !self
                                .compare_hits(
                                    prev.fraction,
                                    prev.entity,
                                    candidate.fraction,
                                    candidate.entity,
                                )
                                .is_gt() =>
                        {
                            prev
                        }
                        _ => candidate,
                    });
                }
            });
        }
        Ok(best)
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
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bounds = Aabb2 {
            min: self.to_world_vec(min),
            max: self.to_world_vec(max),
        };
        let mut shapes = Vec::new();
        self.storage
            .world()
            .query_aabb(bounds, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        for sid in shapes {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            if filter.includes_entity(entity) {
                hits.push(entity);
            }
        }
        self.visit_zero_mask_shapes(filter, |entity, _, shape, tf| {
            let b = shape.compute_aabb(tf);
            if b.max.x >= bounds.min.x
                && b.min.x <= bounds.max.x
                && b.max.y >= bounds.min.y
                && b.min.y <= bounds.max.y
            {
                hits.push(entity);
            }
        });
        hits.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn overlap_prepared_into(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        let bx_shape = shape.inner.baryx_shape()?;
        bx_shape.validate_pose(to_bx_tf2(pose)?)?;
        let world_shape = self.to_world_baryx_shape(bx_shape);
        let tf = self.to_world_tf(pose)?;
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut shapes = Vec::new();
        for part in &world_shape.parts {
            shapes.clear();
            self.storage
                .world()
                .overlap_shape(part, tf, qf, &mut shapes)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
            for &sid in &shapes {
                if let Some(&entity) = self.state.shape_entities.get(&sid)
                    && filter.includes_entity(entity)
                {
                    hits.push(entity);
                }
            }
            self.visit_zero_mask_shapes(filter, |entity, _, shape, world_tf| {
                let m = collide_shapes_2d(part, tf, shape, world_tf, 0.0);
                if m.points().iter().any(|p| p.separation <= 0.0) {
                    hits.push(entity);
                }
            });
        }
        hits.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn intersects_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        let prepared = PreparedShape2d::new(shape)?;
        let mut hits = Vec::new();
        self.overlap_prepared_into(&prepared, pose, filter, &mut hits)?;
        Ok(!hits.is_empty())
    }
}
