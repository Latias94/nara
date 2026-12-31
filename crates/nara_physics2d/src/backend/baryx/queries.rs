use super::*;
use crate::query::QueryPolicy;

/// Apply the same ownership and layer rules to BVH hits, direct fixture checks and
/// zero-mask shapes (which Baryx omits from its BVH even for unfiltered queries).
impl QueryPolicy {
    pub(super) fn baryx_target(
        self,
        world: &BaryxWorld2d,
        entity: Entity,
    ) -> Option<&BaryxBodyEntry> {
        if self.owner == Some(entity) || !self.query.includes_entity(entity) {
            return None;
        }
        let entry = world.state.bodies.get(&entity)?;
        let collider = entry.collider.as_ref()?;
        (!entry.parked
            && (!collider.sensor || self.query.include_sensors)
            && self
                .query
                .groups
                .is_none_or(|groups| groups.interacts_with(collider.groups)))
        .then_some(entry)
    }
}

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

    pub(super) fn shape_hit_rank(
        &self,
        entity: Entity,
        shape: ShapeId,
        distance: f32,
        quality: f32,
    ) -> HitRank<(BodyOrder, Entity)> {
        HitRank {
            distance,
            quality,
            order: (self.body_order_key(entity), entity),
            part: self.shape_part_index(shape),
        }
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
        let dir = crate::query::ray_direction(origin, direction, max_distance)?;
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
        if !ray.origin.is_finite()
            || !ray.max_t.is_finite()
            || !(ray.origin + ray.dir * ray.max_t).is_finite()
        {
            return Err(PhysicsError2d::InvalidRay);
        }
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
            .is_some_and(|hit| {
                hit.t <= f64::from(ray.max_t)
                    && (hit.t as f32) * self.state.pixels_per_meter <= max_distance
            })
        {
            return Ok(true);
        }

        Ok(self.zero_mask_shapes(filter).any(|(entity, _, shape, tf)| {
            include(entity)
                && self
                    .ray_hit(entity, &shape, tf, ray)
                    .is_some_and(|hit| hit.distance <= max_distance)
        }))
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
            if !(0.0..=max_distance).contains(&hit.distance) {
                return;
            }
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
    pub(super) fn zero_mask_shapes(
        &self,
        filter: PhysicsQueryFilter2d,
    ) -> impl Iterator<Item = (Entity, ShapeId, Shape2d, Transform2)> {
        let world = self.storage.world();
        let entities = (filter.groups.is_none()).then_some(&self.state.zero_mask_entities);
        entities
            .into_iter()
            .flatten()
            .filter_map(move |&entity| {
                let entry = QueryPolicy::from(filter).baryx_target(self, entity)?;
                let col = entry.collider.as_ref()?;
                Some((entity, col, world.body_transform(entry.body_id)?))
            })
            .flat_map(move |(entity, col, body_tf)| {
                col.shapes.iter().filter_map(move |mounted| {
                    let desc = world.shape(mounted.id)?;
                    Some((
                        entity,
                        mounted.id,
                        desc.shape,
                        compose_tf2(body_tf, desc.local_transform),
                    ))
                })
            })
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
        let point = from_bx_vec2(hit.point) * ppm;
        ((0.0..=ray.max_t).contains(&hit.t) && point.is_finite()).then(|| RayHit2d {
            entity,
            distance: hit.t * ppm,
            point,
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
        for (entity, _, shape, tf) in self.zero_mask_shapes(filter) {
            if include(entity)
                && let Some(hit) = self.ray_hit(entity, &shape, tf, ray)
            {
                visit(hit);
            }
        }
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
            .map_err(|_| PhysicsError2d::InvalidRay)?;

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

    fn query_point(&self, point: Vec2) -> Result<BxVec2, PhysicsError2d> {
        let scaled = self.to_world_vec(point);
        scaled
            .is_finite()
            .then_some(scaled)
            .ok_or(PhysicsError2d::InvalidQueryPoint)
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = self.query_point(point)?;
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_point(bx_pt, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidQueryPoint)?;
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.state.shape_entities.get(&sid).copied())
            .filter(|&e| filter.includes_entity(e))
            .collect();

        for (entity, _, shape, tf) in self.zero_mask_shapes(filter) {
            if point_in_shape_2d(&shape, tf, bx_pt) {
                entities.push(entity);
            }
        }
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
        let bx_pt = self.query_point(point)?;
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
                    .map_err(|_| PhysicsError2d::InvalidQueryPoint)?;
            } else {
                let search_r = if solid && first.inside {
                    1.0e-3
                } else {
                    (first.distance + 1.0e-3).next_up().min(f32::MAX)
                };
                let bounds = Aabb2::new(
                    BxVec2::new(
                        (bx_pt.x - search_r).max(f32::MIN),
                        (bx_pt.y - search_r).max(f32::MIN),
                    ),
                    BxVec2::new(
                        (bx_pt.x + search_r).min(f32::MAX),
                        (bx_pt.y + search_r).min(f32::MAX),
                    ),
                );
                self.storage
                    .world()
                    .query_aabb(bounds, qf, &mut candidates)
                    .map_err(|_| PhysicsError2d::InvalidQueryPoint)?;
                if !candidates.contains(&first.shape) {
                    candidates.push(first.shape);
                }
            }
        }
        candidates.extend(self.zero_mask_shapes(filter).map(|(_, sid, _, _)| sid));
        let mut best: Option<PointProjection2d> = None;
        for sid in candidates {
            let Some(&entity) = self.state.shape_entities.get(&sid) else {
                continue;
            };
            let Some(entry) = QueryPolicy::from(filter).baryx_target(self, entity) else {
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
            let (projected, distance) = if solid && h.inside {
                (point, 0.0)
            } else {
                let p = self.from_world_vec(h.point);
                let Some(distance) = crate::query::query_distance(point, p) else {
                    continue;
                };
                (p, distance)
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
        if !nara_physics::has_finite_squared_length([disp.x, disp.y]) || !(tf.p + disp).is_finite()
        {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        world_shape.validate_pose(tf)?;
        world_shape.validate_pose(Transform2 {
            p: tf.p + disp,
            q: tf.q,
        })?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut best = None;
        let mut best_rank = None;
        let valid = |status, fraction: f32| {
            matches!(
                status,
                ShapeCastStatus2d::Hit
                    | ShapeCastStatus2d::InitialOverlap
                    | ShapeCastStatus2d::ZeroMotion
            ) && (0.0..=1.0).contains(&fraction)
        };
        let rank = |entity, sid, fraction, normal: BxVec2| {
            self.shape_hit_rank(entity, sid, fraction, normal.y)
        };
        for part in &world_shape.parts {
            let (cast_part, _) = castable_shape_2d(part);
            // Only re-query if an equal-time candidate can improve on the native winner.
            // This preserves the native solver's rejection of internal edges.
            loop {
                let mut leading = None;
                let hit = self
                    .storage
                    .world()
                    .cast_shape_with_collector(&cast_part, tf, disp, qf, |h| {
                        let Some(&entity) = self.state.shape_entities.get(&h.shape) else {
                            return false;
                        };
                        if !valid(h.status, h.fraction) || !filter.includes_entity(entity) {
                            return false;
                        }
                        let key = rank(entity, h.shape, h.fraction, h.surface_normal);
                        if best_rank
                            .as_ref()
                            .is_some_and(|prior| !key.compare(prior).is_lt())
                        {
                            return false;
                        }
                        if leading
                            .as_ref()
                            .is_none_or(|prior| key.compare(prior).is_lt())
                        {
                            leading = Some(key);
                        }
                        true
                    })
                    .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                let Some(h) = hit else {
                    break;
                };
                let Some(&entity) = self.state.shape_entities.get(&h.shape) else {
                    break;
                };
                let key = rank(entity, h.shape, h.fraction, h.surface_normal);
                let retry = leading.is_some_and(|candidate| candidate.compare(&key).is_lt());
                best_rank = Some(key);
                best = Some(ShapeHit2d {
                    entity,
                    fraction: h.fraction,
                    point: self.from_world_vec(h.witness_target),
                    normal: from_bx_vec2(h.surface_normal),
                });
                if !retry {
                    break;
                }
            }
            for (entity, sid, shape, world_tf) in self.zero_mask_shapes(filter) {
                if let Some(h) =
                    cast_shape_2d(&cast_part, tf, disp, &shape, world_tf, 1.0, SimdMode::Auto)
                    && valid(h.status, h.fraction)
                {
                    let key = rank(entity, sid, h.fraction, h.surface_normal);
                    if best_rank
                        .as_ref()
                        .is_none_or(|prior| key.compare(prior).is_lt())
                    {
                        best_rank = Some(key);
                        best = Some(ShapeHit2d {
                            entity,
                            fraction: h.fraction,
                            point: self.from_world_vec(h.witness_target),
                            normal: from_bx_vec2(h.surface_normal),
                        });
                    }
                }
            }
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
        if !bounds.min.is_finite() || !bounds.max.is_finite() {
            return Err(PhysicsError2d::InvalidQueryBounds);
        }
        let world = self.storage.world();
        let mut shapes = Vec::new();
        world
            .query_aabb(bounds, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidQueryBounds)?;
        let primitives =
            |e| !self.state.compound_entities.contains(&e) && filter.includes_entity(e);
        hits.extend(
            shapes
                .into_iter()
                .filter_map(|sid| self.state.shape_entities.get(&sid).copied())
                .filter(|&e| primitives(e)),
        );
        for (entity, _, shape, tf) in self.zero_mask_shapes(filter) {
            let b = shape.compute_aabb(tf);
            if primitives(entity)
                && b.max.x >= bounds.min.x
                && b.min.x <= bounds.max.x
                && b.max.y >= bounds.min.y
                && b.min.y <= bounds.max.y
            {
                hits.push(entity);
            }
        }
        // A fixture BVH misses queries entirely in a gap between compound parts.
        for &entity in &self.state.compound_entities {
            let Some(entry) = QueryPolicy::from(filter).baryx_target(self, entity) else {
                continue;
            };
            let Some(col) = &entry.collider else {
                continue;
            };
            let ColliderSpec::Compound(spec) = &col.spec else {
                continue;
            };
            let Some(tf) = world.body_transform(entry.body_id) else {
                continue;
            };
            let local = spec.inner.baryx_compound(spec.parts())?.bounds;
            let (lo, hi) = local.at(self.from_world_vec(tf.p), tf.q);
            if hi.cmpge(min).all() && lo.cmple(max).all() {
                hits.push(entity);
            }
        }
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
        world_shape.validate_pose(tf)?;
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
            for (entity, _, shape, world_tf) in self.zero_mask_shapes(filter) {
                if baryx_2d::geom::overlap_shape_2d(part, tf, &shape, world_tf, SimdMode::Auto) {
                    hits.push(entity);
                }
            }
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
        let shape = prepared.inner.baryx_shape()?;
        shape.validate_pose(to_bx_tf2(pose)?)?;
        let shape = self.to_world_baryx_shape(shape);
        let tf = self.to_world_tf(pose)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let query = AnyHit::new(&shape, tf)?;
        if query.intersects(self.storage.world(), qf, |sid| {
            self.state
                .shape_entities
                .get(&sid)
                .is_some_and(|&e| filter.includes_entity(e))
        })? {
            return Ok(true);
        }
        Ok(self
            .zero_mask_shapes(filter)
            .any(|(_, _, target, target_tf)| query.overlaps(&target, target_tf)))
    }
}

/// Baryx overlap_shape sorts and returns all contacts. Collect only broad-phase
/// candidates here and stop narrow-phase work on the first accepted fixture.
pub(super) struct AnyHit<'a> {
    shape: &'a BaryxShape2d,
    pose: Transform2,
    bounds: Aabb2,
}

impl<'a> AnyHit<'a> {
    pub(super) fn new(shape: &'a BaryxShape2d, pose: Transform2) -> Result<Self, PhysicsError2d> {
        Ok(Self {
            shape,
            pose,
            bounds: shape.bounds_at(pose)?,
        })
    }

    fn overlaps(&self, target: &Shape2d, tf: Transform2) -> bool {
        self.shape.parts.iter().any(|part| {
            baryx_2d::geom::overlap_shape_2d(part, self.pose, target, tf, SimdMode::Auto)
        })
    }

    pub(super) fn intersects(
        &self,
        world: &World2d,
        filter: QueryFilter2d,
        mut include: impl FnMut(ShapeId) -> bool,
    ) -> Result<bool, PhysicsError2d> {
        let mut candidates = Vec::new();
        world
            .query_aabb(self.bounds, filter, &mut candidates)
            .map_err(|_| PhysicsError2d::InvalidCollider)?;
        for sid in candidates {
            if include(sid)
                && let Some(desc) = world.shape(sid)
                && let Some(body) = world
                    .shape_owner(sid)
                    .and_then(|id| world.body_transform(id))
                && self.overlaps(&desc.shape, compose_tf2(body, desc.local_transform))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ray_results_obey_the_scene_limit_after_round_trip_scaling() {
        let mut app = nara_app::App::new();
        app.insert_resource(Physics2dConfig::with_pixels_per_meter(3.0).unwrap())
            .unwrap();
        app.add_plugin(crate::Physics2dPlugin::baryx()).unwrap();
        let limit = 1.6_f32;
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Collider2d::segment(Vec2::NEG_Y, Vec2::Y),
                Transform::from_xy(limit, 0.0),
            ))
            .id();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let physics = app.world().resource::<crate::PhysicsWorld2d>();
        let filter = PhysicsQueryFilter2d::default();
        let hits = physics
            .cast_ray_all(Vec2::ZERO, Vec2::X, 2.0, filter)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, entity);
        assert_eq!(hits[0].distance, limit.next_up());
        assert!(
            physics
                .cast_ray_all(Vec2::ZERO, Vec2::X, limit, filter)
                .unwrap()
                .is_empty()
        );
        assert!(
            !physics
                .intersects_ray(Vec2::ZERO, Vec2::X, limit, filter)
                .unwrap()
        );
        assert_eq!(
            physics
                .cast_ray(Vec2::ZERO, Vec2::X, limit, filter)
                .unwrap(),
            None
        );
    }

    #[test]
    fn world_scale_overflow_reports_the_input_kind() {
        let mut world = BaryxWorld2d::new();
        world.state.pixels_per_meter = 0.5;
        let large = Vec2::X * f32::MAX;
        let filter = PhysicsQueryFilter2d::default();
        assert!(matches!(
            world.to_world_tf(PhysicsPose2d::new(large, 0.0)),
            Err(PhysicsError2d::InvalidPose)
        ));
        assert_eq!(
            world.cast_ray_all(large, Vec2::NEG_X, 1.0, filter),
            Err(PhysicsError2d::InvalidRay)
        );
        assert_eq!(
            world.cast_ray_all(Vec2::ZERO, Vec2::X, f32::MAX, filter),
            Err(PhysicsError2d::InvalidRay)
        );
        assert_eq!(
            world.colliders_at_point(large, filter),
            Err(PhysicsError2d::InvalidQueryPoint)
        );
        assert_eq!(
            world.project_point(large, true, filter),
            Err(PhysicsError2d::InvalidQueryPoint)
        );
        assert_eq!(
            world.overlap_aabb_into(Vec2::ZERO, large, filter, &mut Vec::new()),
            Err(PhysicsError2d::InvalidQueryBounds)
        );
    }

    #[test]
    fn any_hit_stops_after_first_accepted_overlap() {
        let mut world = World2d::new();
        let shape = BaryxShape2d::from_collider(&Collider2d::circle(1.0)).unwrap();
        for _ in 0..4 {
            let body = world
                .create_body(BodyDesc2d::static_at(BxVec2::ZERO))
                .unwrap();
            world
                .attach_shape(body, ShapeDesc2d::new(shape.parts[0].clone()))
                .unwrap();
        }
        world.sync_queries().unwrap();
        let query = AnyHit::new(&shape, Transform2::default()).unwrap();
        let mut inspected = 0;
        assert!(
            query
                .intersects(&world, QueryFilter2d::ALL, |_| {
                    inspected += 1;
                    inspected > 1
                })
                .unwrap()
        );
        assert_eq!(inspected, 2);
    }
}
