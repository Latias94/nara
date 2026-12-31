use super::*;

pub(crate) struct BaryxStaticScene2d {
    world: World2d,
    shape_ids: HashMap<ShapeId, StaticColliderId>,
    id_shapes: HashMap<StaticColliderId, (Transform2, bool, bool)>,
    total_colliders: usize,
}

impl BaryxStaticScene2d {
    pub(crate) fn build<'a>(
        colliders: impl IntoIterator<Item = (StaticColliderId, &'a crate::stateless::StaticCollider2d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World2d::new();
        let mut shape_ids = HashMap::new();
        let mut id_shapes = HashMap::new();
        let mut total_colliders = 0;

        let mut ordered: Vec<_> = colliders.into_iter().collect();
        ordered.sort_unstable_by_key(|(id, _)| *id);
        for (id, collider) in ordered {
            total_colliders += 1;
            let tf = to_bx_tf2(*collider.position())?;
            let bx_shape = collider.shape().baryx_shape()?;
            bx_shape.validate_pose(tf)?;

            let mut desc = BodyDesc2d::static_at(tf.p);
            desc.rotation = tf.q;
            desc.user_data = id as u64;
            let body_id = world
                .create_body(desc)
                .map_err(|_| CollisionError::InvalidGeometry("Invalid static collider pose"))?;
            if !collider.is_enabled() {
                let _ = world.set_body_enabled(body_id, false);
            }

            for part in &bx_shape.parts {
                let mut sdesc = ShapeDesc2d::new(part.clone());
                sdesc.is_sensor = collider.is_sensor();
                sdesc.user_data = id as u64;
                let sid = world.attach_shape(body_id, sdesc).map_err(|_| {
                    CollisionError::InvalidGeometry("Invalid static collider shape")
                })?;
                shape_ids.insert(sid, id);
            }
            id_shapes.insert(id, (tf, collider.is_sensor(), collider.is_enabled()));
        }
        world
            .sync_queries()
            .map_err(|_| CollisionError::InvalidGeometry("invalid query state"))?;
        Ok(Self {
            world,
            shape_ids,
            id_shapes,
            total_colliders,
        })
    }

    pub(crate) fn collider_count(&self) -> usize {
        self.total_colliders
    }

    fn static_filter(filter: StaticQueryFilter<'_>) -> QueryFilter2d<'static> {
        QueryFilter2d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter2d::ALL
        }
    }

    fn surface_ray_hit_for_shape(
        &self,
        sid: ShapeId,
        id: StaticColliderId,
        ray: Ray2d,
        solid: bool,
    ) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
        let Some(desc) = self.world.shape(sid) else {
            return Ok(None);
        };
        let tf = compose_tf2(self.id_shapes[&id].0, desc.local_transform);
        let Some(hit) = raycast_shape_2d(&desc.shape, tf, ray) else {
            return Ok(None);
        };
        if solid || !point_in_shape_2d(&desc.shape, tf, ray.origin) {
            if hit.t > ray.max_t {
                return Ok(None);
            }
            let normal = from_bx_vec2(hit.normal)
                .try_normalize()
                .ok_or(CollisionError::InvalidRayHit(id))?;
            let point = from_bx_vec2(hit.point);
            if !point.is_finite() {
                return Err(CollisionError::InvalidRayHit(id));
            }
            return Ok(Some(StaticRayHit {
                id,
                distance: hit.t + 0.0,
                point,
                normal,
            }));
        }
        // Surface ray starting inside solid: cast backward from strictly outside the shape's AABB
        let bounds = desc.shape.compute_aabb(tf);
        let center = (bounds.min + bounds.max) * 0.5;
        let span = (bounds.max - bounds.min).length() + (ray.origin - center).length() + 1.0;
        let rev_ray = Ray2d {
            origin: ray.origin + ray.dir * span,
            dir: -ray.dir,
            max_t: span,
        };
        let Some(back_hit) = raycast_shape_2d(&desc.shape, tf, rev_ray) else {
            return Ok(None);
        };
        let exit_t = span - back_hit.t;
        if exit_t < 0.0 || exit_t > ray.max_t {
            return Ok(None);
        }
        let point = from_bx_vec2(ray.origin + ray.dir * exit_t);
        let normal = from_bx_vec2(back_hit.normal)
            .try_normalize()
            .ok_or(CollisionError::InvalidRayHit(id))?;
        Ok(Some(StaticRayHit {
            id,
            distance: exit_t + 0.0,
            point,
            normal,
        }))
    }

    pub(crate) fn cast_ray(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
        solid: bool,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
        let ray = BaryxWorld2d::validate_ray_2d(origin, direction, max_distance)?;
        let mut best = None;
        self.visit_ray_hits(ray, filter, solid, include, |hit| {
            if best
                .as_ref()
                .is_none_or(|prev| StaticRayHit::compare(&hit, prev).is_lt())
            {
                best = Some(hit);
            }
        })?;
        Ok(best)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec2>>, CollisionError> {
        let ray = BaryxWorld2d::validate_ray_2d(origin, direction, max_distance)?;
        let mut per_id = HashMap::<StaticColliderId, StaticRayHit<Vec2>>::new();
        self.visit_ray_hits(
            ray,
            filter,
            false,
            |_| true,
            |hit| {
                let id = hit.id;
                per_id
                    .entry(id)
                    .and_modify(|prev| {
                        if StaticRayHit::compare(prev, &hit).is_gt() {
                            *prev = hit;
                        }
                    })
                    .or_insert(hit);
            },
        )?;
        let mut hits: Vec<_> = per_id.into_values().collect();
        hits.sort_unstable_by(StaticRayHit::compare);
        Ok(hits)
    }

    fn visit_ray_hits(
        &self,
        ray: Ray2d,
        filter: StaticQueryFilter<'_>,
        solid: bool,
        include: impl Fn(StaticColliderId) -> bool,
        mut visit: impl FnMut(StaticRayHit<Vec2>),
    ) -> Result<(), CollisionError> {
        let qf = Self::static_filter(filter);
        let end = ray.origin + ray.dir * ray.max_t;
        let aabb = Aabb2 {
            min: BxVec2::new(ray.origin.x.min(end.x), ray.origin.y.min(end.y)),
            max: BxVec2::new(ray.origin.x.max(end.x), ray.origin.y.max(end.y)),
        };
        let mut candidates = Vec::new();
        self.world
            .query_aabb(aabb, qf, &mut candidates)
            .map_err(|_| CollisionError::InvalidGeometry("invalid query state"))?;
        for sid in candidates {
            let Some(&id) = self.shape_ids.get(&sid) else {
                continue;
            };
            let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id) else {
                continue;
            };
            if !is_enabled || !filter.includes(id, is_sensor) || !include(id) {
                continue;
            }
            if let Some(hit) = self.surface_ray_hit_for_shape(sid, id, ray, solid)? {
                visit(hit);
            }
        }
        Ok(())
    }

    pub(crate) fn shape_contacts(
        &self,
        shape: &BaryxShape2d,
        pose: PhysicsPose2d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec2>, CollisionError> {
        if !nara_physics::valid_query_distance(max_clearance) {
            return Err(CollisionError::InvalidClearance);
        }
        let tf = to_bx_tf2(pose)?;
        shape.validate_pose(tf)?;
        let bounds = shape.compute_aabb(tf);
        let search = Aabb2 {
            min: bounds.min - BxVec2::splat(max_clearance),
            max: bounds.max + BxVec2::splat(max_clearance),
        };
        if !search.min.is_finite() || !search.max.is_finite() {
            return Err(CollisionError::InvalidClearance);
        }
        let qf = Self::static_filter(filter);
        let mut raw_hits = Vec::new();
        let mut per_id = HashMap::<StaticColliderId, StaticShapeContact<Vec2>>::new();
        for part in &shape.parts {
            raw_hits.clear();
            self.world
                .collide_shape(part, tf, max_clearance + 1.0e-4, qf, &mut raw_hits)
                .map_err(|_| CollisionError::InvalidClearance)?;
            for hit in &raw_hits {
                let Some(&id) = self.shape_ids.get(&hit.shape) else {
                    continue;
                };
                let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id) else {
                    continue;
                };
                if !is_enabled || !filter.includes(id, is_sensor) {
                    continue;
                }
                if hit.separation > max_clearance {
                    continue;
                }
                let normal = from_bx_vec2(hit.contact_normal)
                    .try_normalize()
                    .unwrap_or(Vec2::Y);
                let contact = StaticShapeContact::new(
                    id,
                    from_bx_vec2(hit.witness_target),
                    from_bx_vec2(hit.witness_query),
                    normal,
                    hit.separation,
                );
                per_id
                    .entry(id)
                    .and_modify(|prev| {
                        if contact.surface_clearance < prev.surface_clearance {
                            *prev = contact;
                        }
                    })
                    .or_insert(contact);
            }
        }
        let mut contacts: Vec<_> = per_id.into_values().collect();
        contacts.sort_unstable_by_key(|c| c.id);
        Ok(StaticShapeContacts {
            contacts,
            unsupported_ids: Vec::new(),
        })
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &BaryxShape2d,
        pose: PhysicsPose2d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let tf = to_bx_tf2(pose)?;
        shape.validate_pose(tf)?;
        let qf = Self::static_filter(filter);
        let mut buf = Vec::new();
        for part in &shape.parts {
            buf.clear();
            self.world
                .overlap_shape(part, tf, qf, &mut buf)
                .map_err(|_| CollisionError::InvalidGeometry("Invalid overlap shape"))?;
            for &sid in &buf {
                if let Some(&id) = self.shape_ids.get(&sid)
                    && let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id)
                    && is_enabled
                    && filter.includes(id, is_sensor)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn move_top_down(
        &self,
        shape: &BaryxShape2d,
        margin: f32,
        pose: PhysicsPose2d,
        desired: Vec2,
    ) -> Result<CharacterMovement, CollisionError> {
        let tf = to_bx_tf2(pose).map_err(|_| CollisionError::InvalidPose)?;
        if !desired.is_finite() {
            return Err(CollisionError::InvalidMovement);
        }
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        let mut translation = Vec2::ZERO;
        let mut remaining = desired;
        let mut collision_count = 0u32;
        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP {
                break;
            }
            let dir = remaining / dist;
            let current_tf = Transform2 {
                p: tf.p + to_bx_vec2(translation),
                q: tf.q,
            };
            let cast_len = dist + margin;

            let mut hit: Option<WorldShapeCastHit2d<BxVec2>> = None;
            for part in &shape.parts {
                let (part, _) = castable_shape_2d(part);
                let candidate = self
                    .world
                    .cast_shape_with_collector(
                        &part,
                        current_tf,
                        to_bx_vec2(dir * cast_len),
                        qf,
                        |h| {
                            matches!(
                                h.status,
                                ShapeCastStatus2d::Hit
                                    | ShapeCastStatus2d::InitialOverlap
                                    | ShapeCastStatus2d::ZeroMotion
                            )
                        },
                    )
                    .map_err(|_| CollisionError::InvalidMovement)?;
                if let Some(candidate) = candidate
                    && hit.is_none_or(|old| {
                        (candidate.fraction, self.shape_ids[&candidate.shape])
                            < (old.fraction, self.shape_ids[&old.shape])
                    })
                {
                    hit = Some(candidate);
                }
            }
            let Some(hit) = hit else {
                translation += remaining;
                break;
            };
            let travel = (hit.fraction * cast_len - margin).max(0.0).min(dist);
            translation += dir * travel;
            remaining -= dir * travel;
            collision_count += 1;
            let normal = from_bx_vec2(hit.surface_normal).normalize_or_zero();
            let into = remaining.dot(normal);
            if normal != Vec2::ZERO && into < 0.0 {
                remaining -= normal * into;
            } else {
                break;
            }
        }
        Ok(CharacterMovement {
            translation,
            collision_count,
        })
    }
}

#[cfg(not(feature = "rapier"))]
pub(crate) fn compute_static_aabb_2d(shape: &BaryxShape2d, pose: PhysicsPose2d) -> StaticAabb2d {
    let tf = to_bx_tf2(pose).unwrap_or_default();
    let b = shape.compute_aabb(tf);
    StaticAabb2d {
        mins: from_bx_vec2(b.min),
        maxs: from_bx_vec2(b.max),
    }
}
