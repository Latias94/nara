use super::*;

/// Static-only `baryx-3d` scene backing [`crate::stateless::StaticCollisionScene`].
pub(crate) struct BaryxStaticScene3d {
    world: World3d,
    body_ids: HashMap<BodyId, StaticColliderId>,
    shape_bodies: HashMap<ShapeId, BodyId>,
    body_sensors: HashMap<BodyId, bool>,
    total_count: usize,
}

impl BaryxStaticScene3d {
    pub(crate) fn build(
        colliders: Vec<(StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World3d::new();
        let mut body_ids = HashMap::new();
        let mut shape_bodies = HashMap::new();
        let mut body_sensors = HashMap::new();
        let total_count = colliders.len();
        for (id, collider) in colliders {
            let tf = to_bx_tf3(*collider.position())?;
            if !collider.is_enabled() {
                continue;
            }
            let bx_parts = collider.shape().baryx_parts()?;
            for (local_tf, sh) in bx_parts {
                let bounds = sh.world_aabb(compose_tf3(tf, *local_tf));
                let ext = bounds.max - bounds.min;
                if !bounds.min.is_finite()
                    || !bounds.max.is_finite()
                    || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
                {
                    return Err(PhysicsError3d::InvalidCollider.into());
                }
            }
            let mut desc = BodyDesc3d::static_at(tf.p);
            desc.rotation = tf.q;
            desc.user_data = id as u64;
            let body_id = world
                .create_body(desc)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            for (local_tf, sh) in bx_parts {
                let mut sd = ShapeDesc3d::new(sh.clone());
                sd.local_transform = *local_tf;
                sd.is_sensor = collider.is_sensor();
                sd.user_data = id as u64;
                let sid = world
                    .attach_shape(body_id, sd)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                shape_bodies.insert(sid, body_id);
            }
            body_ids.insert(body_id, id);
            body_sensors.insert(body_id, collider.is_sensor());
        }
        let _ = world.sync_queries();
        Ok(Self {
            world,
            body_ids,
            shape_bodies,
            body_sensors,
            total_count,
        })
    }

    pub(crate) fn collider_count(&self) -> usize {
        self.total_count
    }

    pub(crate) fn cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        solid: bool,
        filter: StaticQueryFilter<'_>,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        let (ray, _) = BaryxWorld3d::validate_ray_3d(origin, direction, max_distance)?;
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            treat_convex_as_solid: solid,
            ..QueryFilter3d::ALL
        };
        let mut best: Option<StaticRayHit<Vec3>> = None;
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
            let Some(&id) = self.body_ids.get(&hit.body_id) else {
                return CastControl3d::Continue;
            };
            let is_sensor = self
                .body_sensors
                .get(&hit.body_id)
                .copied()
                .unwrap_or(false);
            if !filter.includes(id, is_sensor) || !include(id) {
                return CastControl3d::Continue;
            }
            let dist = (hit.t as f32).max(0.0);
            if dist > max_distance {
                return CastControl3d::Continue;
            }
            let normal = from_bx_vec3(hit.normal).normalize_or_zero();
            let point = from_bx_vec3(hit.point);
            if !point.is_finite() || normal == Vec3::ZERO {
                return CastControl3d::Continue;
            }
            let candidate = StaticRayHit {
                id,
                distance: dist + 0.0,
                point,
                normal,
            };
            if best.is_none_or(|prior| StaticRayHit::compare(&candidate, &prior).is_lt()) {
                best = Some(candidate);
            }
            CastControl3d::Continue
        });
        Ok(best)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        let (ray, _) = BaryxWorld3d::validate_ray_3d(origin, direction, max_distance)?;
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            treat_convex_as_solid: false,
            ..QueryFilter3d::ALL
        };
        let mut per_id: HashMap<StaticColliderId, StaticRayHit<Vec3>> = HashMap::new();
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
            let Some(&id) = self.body_ids.get(&hit.body_id) else {
                return CastControl3d::Continue;
            };
            let is_sensor = self
                .body_sensors
                .get(&hit.body_id)
                .copied()
                .unwrap_or(false);
            if !filter.includes(id, is_sensor) {
                return CastControl3d::Continue;
            }
            let dist = (hit.t as f32).max(0.0);
            if dist > max_distance {
                return CastControl3d::Continue;
            }
            let normal = from_bx_vec3(hit.normal).normalize_or_zero();
            let point = from_bx_vec3(hit.point);
            if !point.is_finite() || normal == Vec3::ZERO {
                return CastControl3d::Continue;
            }
            let candidate = StaticRayHit {
                id,
                distance: dist + 0.0,
                point,
                normal,
            };
            per_id
                .entry(id)
                .and_modify(|prior| {
                    if candidate.distance < prior.distance {
                        *prior = candidate;
                    }
                })
                .or_insert(candidate);
            CastControl3d::Continue
        });
        let mut hits: Vec<_> = per_id.into_values().collect();
        hits.sort_unstable_by(StaticRayHit::compare);
        Ok(hits)
    }

    pub(crate) fn shape_contacts(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec3>, CollisionError> {
        if !nara_physics::valid_query_distance(max_clearance) {
            return Err(CollisionError::InvalidClearance);
        }
        let tf = to_bx_tf3(pose)?;
        let parts = shape.baryx_parts()?;
        let mut results = StaticShapeContacts::default();
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter3d::ALL
        };
        let mut per_id: HashMap<StaticColliderId, StaticShapeContact<Vec3>> = HashMap::new();
        for (local_tf, sh) in parts {
            let query_tf = compose_tf3(tf, *local_tf);
            let bounds = sh.world_aabb(query_tf);
            let ext = bounds.max - bounds.min;
            if !bounds.min.is_finite()
                || !bounds.max.is_finite()
                || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
            {
                return Err(PhysicsError3d::InvalidCollider.into());
            }
            let pad = BxVec3::splat(max_clearance);
            let search = Aabb3::new(bounds.min - pad, bounds.max + pad);
            let search_ext = search.max - search.min;
            if !search.min.is_finite() || !search.max.is_finite() || !search_ext.is_finite() {
                return Err(CollisionError::InvalidClearance);
            }
            if sh.is_concave() {
                let mut candidates = Vec::new();
                let _ = self.world.query_aabb(search, qf, &mut candidates);
                for sid in candidates {
                    let Some(&bid) = self.shape_bodies.get(&sid) else {
                        continue;
                    };
                    let Some(&id) = self.body_ids.get(&bid) else {
                        continue;
                    };
                    let is_sensor = self.body_sensors.get(&bid).copied().unwrap_or(false);
                    if !filter.includes(id, is_sensor) {
                        continue;
                    }
                    let (Some(desc), Some(body_pose)) =
                        (self.world.shape(sid), self.world.body_transform(bid))
                    else {
                        continue;
                    };
                    if desc.shape.is_concave() {
                        results.unsupported_ids.push(id);
                        continue;
                    }
                    let target_tf = compose_tf3(
                        Transform3 {
                            p: body_pose.p,
                            q: body_pose.q,
                        },
                        desc.local_transform,
                    );
                    visit_oriented_patches_3d(
                        &desc.shape,
                        target_tf,
                        sh,
                        query_tf,
                        max_clearance,
                        SimdMode::Auto,
                        |_, m, _, _| {
                            let Some(normal) = from_bx_vec3(m.normal).try_normalize() else {
                                return;
                            };
                            for p in m.points() {
                                let witness_target = from_bx_vec3(
                                    target_tf.p + target_tf.q.rotate(p.local_anchor_a),
                                );
                                let witness_query =
                                    from_bx_vec3(query_tf.p + query_tf.q.rotate(p.local_anchor_b));
                                let sep = (witness_query - witness_target).dot(normal);
                                if !sep.is_finite()
                                    || !witness_target.is_finite()
                                    || !witness_query.is_finite()
                                    || sep > max_clearance
                                {
                                    continue;
                                }
                                let candidate = StaticShapeContact::new(
                                    id,
                                    witness_target,
                                    witness_query,
                                    normal,
                                    sep,
                                );
                                per_id
                                    .entry(id)
                                    .and_modify(|prior| {
                                        if candidate.surface_clearance < prior.surface_clearance {
                                            *prior = candidate;
                                        }
                                    })
                                    .or_insert(candidate);
                            }
                        },
                    );
                }
                continue;
            }
            let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
            let _ = self.world.collide_shape(
                sh,
                BodyPose3d::new(query_tf.p, query_tf.q),
                max_clearance,
                qf,
                &mut hits,
            );
            for h in hits {
                let Some(&id) = self.body_ids.get(&h.body) else {
                    continue;
                };
                let is_sensor = self.body_sensors.get(&h.body).copied().unwrap_or(false);
                if !filter.includes(id, is_sensor) || h.separation > max_clearance {
                    continue;
                }
                let normal = from_bx_vec3(h.contact_normal)
                    .try_normalize()
                    .unwrap_or(Vec3::Y);
                let candidate = StaticShapeContact::new(
                    id,
                    from_bx_vec3(h.witness_target),
                    from_bx_vec3(h.witness_query),
                    normal,
                    h.separation,
                );
                per_id
                    .entry(id)
                    .and_modify(|prior| {
                        if candidate.surface_clearance < prior.surface_clearance {
                            *prior = candidate;
                        }
                    })
                    .or_insert(candidate);
            }
        }
        results.contacts = per_id.into_values().collect();
        results.contacts.sort_unstable_by_key(|c| c.id);
        results.unsupported_ids.sort_unstable();
        results.unsupported_ids.dedup();
        Ok(results)
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let contacts = self.shape_contacts(shape, pose, 0.0, filter)?;
        if contacts.contacts.iter().any(|c| c.surface_clearance <= 0.0) {
            return Ok(true);
        }
        if !contacts.unsupported_ids.is_empty() {
            return Err(CollisionError::UnsupportedShapePair);
        }
        Ok(false)
    }
}

#[cfg(not(feature = "rapier"))]
pub(crate) fn compute_static_aabb_3d(
    parts: &[(Transform3, Shape3d)],
    pose: PhysicsPose3d,
) -> StaticAabb3d {
    let tf = to_bx_tf3(pose).unwrap_or(Transform3::IDENTITY);
    let mut min = BxVec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut max = BxVec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (local, shape) in parts {
        let b = shape.world_aabb(compose_tf3(tf, *local));
        min = BxVec3::new(min.x.min(b.min.x), min.y.min(b.min.y), min.z.min(b.min.z));
        max = BxVec3::new(max.x.max(b.max.x), max.y.max(b.max.y), max.z.max(b.max.z));
    }
    StaticAabb3d {
        mins: from_bx_vec3(min),
        maxs: from_bx_vec3(max),
    }
}
