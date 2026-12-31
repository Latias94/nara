use super::*;

/// Static-only `baryx-3d` scene backing [`crate::stateless::StaticCollisionScene`].
pub(crate) struct BaryxStaticScene3d {
    world: World3d,
    body_ids: HashMap<BodyId, StaticColliderId>,
    shape_bodies: HashMap<ShapeId, (BodyId, usize)>,
    body_sensors: HashMap<BodyId, bool>,
    total_count: usize,
}

// None is sticky: one unsupported part invalidates the entire collider.
#[derive(Default)]
struct StaticContacts(BTreeMap<StaticColliderId, Option<StaticShapeContact<Vec3>>>);

impl StaticContacts {
    fn unsupported(&mut self, id: StaticColliderId) {
        self.0.insert(id, None);
    }
    fn record(&mut self, candidate: StaticShapeContact<Vec3>) {
        self.0
            .entry(candidate.id)
            .and_modify(|slot| {
                if let Some(prior) = slot
                    && prefer_contact(&candidate, prior)
                {
                    *prior = candidate;
                }
            })
            .or_insert(Some(candidate));
    }
    fn finish(self) -> StaticShapeContacts<Vec3> {
        let mut results = StaticShapeContacts::default();
        for (id, slot) in self.0 {
            match slot {
                Some(contact) => results.contacts.push(contact),
                None => results.unsupported_ids.push(id),
            }
        }
        results
    }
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
            let bx_parts = collider.shape().baryx_parts()?;
            for (local_tf, sh) in bx_parts {
                validate_shape_3d_pose(sh, compose_tf3(tf, *local_tf))?;
            }
            if !collider.is_enabled() {
                continue;
            }
            let mut desc = BodyDesc3d::static_at(tf.p);
            desc.rotation = tf.q;
            desc.user_data = id as u64;
            let body_id = world
                .create_body(desc)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            for (part, (local_tf, sh)) in bx_parts.iter().enumerate() {
                let mut sd = ShapeDesc3d::new(sh.clone());
                sd.local_transform = *local_tf;
                sd.is_sensor = collider.is_sensor();
                sd.user_data = id as u64;
                let sid = world
                    .attach_shape(body_id, sd)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                shape_bodies.insert(sid, (body_id, part));
            }
            body_ids.insert(body_id, id);
            body_sensors.insert(body_id, collider.is_sensor());
        }
        world
            .sync_queries()
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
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
        Ok(self
            .ray_hits(origin, direction, max_distance, solid, filter, include)?
            .into_iter()
            .next())
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        self.ray_hits(origin, direction, max_distance, false, filter, |_| true)
    }

    fn ray_hits(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        solid: bool,
        filter: StaticQueryFilter<'_>,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        let (ray, dir) = BaryxWorld3d::validate_ray_3d(origin, direction, max_distance)?;
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            treat_convex_as_solid: solid,
            ..QueryFilter3d::ALL
        };
        let mut per_id: HashMap<StaticColliderId, (StaticRayHit<Vec3>, usize)> = HashMap::new();
        let mut invalid = None;
        self.world
            .cast_ray_with_control(ray, qf, |hit| {
                let Some(&id) = self.body_ids.get(&hit.body_id) else {
                    return CastControl3d::Continue;
                };
                if !filter.includes(id, self.body_sensors[&hit.body_id]) || !include(id) {
                    return CastControl3d::Continue;
                }
                let inside = solid && hit.started_inside;
                let distance = if inside { 0. } else { hit.t as f32 + 0. };
                let point = if inside {
                    origin
                } else {
                    from_bx_vec3(hit.point)
                };
                let normal = if inside {
                    Some(-dir)
                } else {
                    from_bx_vec3(hit.normal).try_normalize()
                };
                let Some(normal) = normal.filter(|_| point.is_finite() && distance.is_finite())
                else {
                    invalid = Some(CollisionError::InvalidRayHit(id));
                    return CastControl3d::Stop;
                };
                if (0.0..=max_distance).contains(&distance) {
                    let part = self.shape_bodies[&hit.shape_id].1;
                    let candidate = StaticRayHit {
                        id,
                        distance,
                        point,
                        normal,
                    };
                    let prior = per_id.entry(id).or_insert((candidate, part));
                    if (distance, part) < (prior.0.distance, prior.1) {
                        *prior = (candidate, part);
                    }
                }
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        if let Some(error) = invalid {
            return Err(error);
        }
        let mut hits: Vec<_> = per_id.into_values().map(|(h, _)| h).collect();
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
        let mut results = StaticContacts::default();
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter3d::ALL
        };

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
                self.world
                    .query_aabb(search, qf, &mut candidates)
                    .map_err(|_| PhysicsError3d::QueryUnavailable)?;
                for sid in candidates {
                    let Some(&(bid, _)) = self.shape_bodies.get(&sid) else {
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
                        results.unsupported(id);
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
                                results.unsupported(id);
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
                                {
                                    results.unsupported(id);
                                    return;
                                }
                                if sep > max_clearance {
                                    continue;
                                }
                                let candidate = StaticShapeContact::new(
                                    id,
                                    witness_target,
                                    witness_query,
                                    normal,
                                    sep,
                                );
                                results.record(candidate);
                            }
                        },
                    );
                }
                continue;
            }
            let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
            self.world
                .collide_shape(
                    sh,
                    BodyPose3d::new(query_tf.p, query_tf.q),
                    max_clearance,
                    qf,
                    &mut hits,
                )
                .map_err(|_| PhysicsError3d::QueryUnavailable)?;
            for h in hits {
                let Some(&id) = self.body_ids.get(&h.body) else {
                    continue;
                };
                let is_sensor = self.body_sensors.get(&h.body).copied().unwrap_or(false);
                if !filter.includes(id, is_sensor) {
                    continue;
                }
                let Some(normal) = from_bx_vec3(h.contact_normal).try_normalize().filter(|_| {
                    h.separation.is_finite()
                        && h.witness_query.is_finite()
                        && h.witness_target.is_finite()
                }) else {
                    results.unsupported(id);
                    continue;
                };
                if h.separation > max_clearance {
                    continue;
                }
                let candidate = StaticShapeContact::new(
                    id,
                    from_bx_vec3(h.witness_target),
                    from_bx_vec3(h.witness_query),
                    normal,
                    h.separation,
                );
                results.record(candidate);
            }
        }
        Ok(results.finish())
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let tf = to_bx_tf3(pose)?;
        let parts = shape.baryx_parts()?;
        for (local, sh) in parts {
            validate_shape_3d_pose(sh, compose_tf3(tf, *local))?;
        }
        let mut unsupported = false;
        let mut candidates = Vec::new();
        for (local, sh) in parts {
            let query = compose_tf3(tf, *local);
            candidates.clear();
            self.world
                .query_aabb(sh.world_aabb(query), QueryFilter3d::ALL, &mut candidates)
                .map_err(|_| PhysicsError3d::QueryUnavailable)?;
            for &sid in &candidates {
                let (body, _) = self.shape_bodies[&sid];
                if !filter.includes(self.body_ids[&body], self.body_sensors[&body]) {
                    continue;
                }
                let target = self
                    .world
                    .shape(sid)
                    .ok_or(PhysicsError3d::QueryUnavailable)?;
                let pose = self
                    .world
                    .body_transform(body)
                    .ok_or(PhysicsError3d::QueryUnavailable)?;
                let target_tf = compose_tf3(
                    Transform3 {
                        p: pose.p,
                        q: pose.q,
                    },
                    target.local_transform,
                );
                if sh.is_concave() && target.shape.is_concave() {
                    unsupported = true;
                    continue;
                }
                let hit = if sh.is_concave() {
                    overlap_shape_3d(&target.shape, target_tf, sh, query, SimdMode::Auto)
                } else {
                    overlap_shape_3d(sh, query, &target.shape, target_tf, SimdMode::Auto)
                };
                if hit {
                    return Ok(true);
                }
            }
        }
        if unsupported {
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

fn prefer_contact(a: &StaticShapeContact<Vec3>, b: &StaticShapeContact<Vec3>) -> bool {
    let key = |c: &StaticShapeContact<Vec3>| {
        (
            c.point.to_array().map(f32::to_bits),
            c.query_point.to_array().map(f32::to_bits),
            c.normal.to_array().map(f32::to_bits),
        )
    };
    a.surface_clearance
        .total_cmp(&b.surface_clearance)
        .then_with(|| key(a).cmp(&key(b)))
        .is_lt()
}

#[test]
fn unsupported_part_poisons_the_entire_static_collider_in_either_order() {
    let mut contacts = StaticContacts::default();
    let valid = |id| StaticShapeContact::new(id, Vec3::ZERO, Vec3::Y, Vec3::Y, 1.);
    contacts.record(valid(1));
    contacts.unsupported(1);
    contacts.unsupported(2);
    contacts.record(valid(2));
    contacts.record(valid(3));
    let result = contacts.finish();
    assert_eq!(result.unsupported_ids, [1, 2]);
    assert_eq!(result.contacts, [valid(3)]);
}
