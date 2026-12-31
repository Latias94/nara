use super::*;

struct StaticFixture {
    pose: Transform2,
    sensor: bool,
    enabled: bool,
    // Convex fan pieces share this outer boundary. Internal edges are never ray surfaces.
    hull: Option<Arc<[Vec2]>>,
}

impl StaticFixture {
    fn included(&self, id: StaticColliderId, filter: StaticQueryFilter<'_>) -> bool {
        self.enabled && filter.includes(id, self.sensor)
    }
}

/// Contact completeness is per authored collider. An invalid witness on one
/// fixture prevents reporting a misleading best contact from another fixture.
#[derive(Default)]
struct StaticContacts(BTreeMap<StaticColliderId, Option<StaticShapeContact<Vec2>>>);

impl StaticContacts {
    fn record(&mut self, id: StaticColliderId, contact: Option<StaticShapeContact<Vec2>>) {
        self.0
            .entry(id)
            .and_modify(|best| {
                if let Some(previous) = best
                    && contact.is_none_or(|candidate| {
                        candidate.surface_clearance < previous.surface_clearance
                    })
                {
                    *best = contact;
                }
            })
            .or_insert(contact);
    }

    fn finish(self) -> StaticShapeContacts<Vec2> {
        let mut results = StaticShapeContacts::default();
        for (id, contact) in self.0 {
            if let Some(hit) = contact {
                results.contacts.push(hit);
            } else {
                results.unsupported_ids.push(id);
            }
        }
        results
    }
}

pub(crate) struct BaryxStaticScene2d {
    world: World2d,
    shape_ids: HashMap<ShapeId, StaticColliderId>,
    fixtures: HashMap<StaticColliderId, StaticFixture>,
}

impl BaryxStaticScene2d {
    pub(crate) fn build<'a>(
        colliders: impl IntoIterator<Item = (StaticColliderId, &'a crate::stateless::StaticCollider2d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World2d::new();
        let mut shape_ids = HashMap::new();
        let mut fixtures = HashMap::new();
        for (id, collider) in colliders {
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
                world
                    .set_body_enabled(body_id, false)
                    .map_err(|_| CollisionError::InvalidGeometry("Invalid disabled collider"))?;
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
            fixtures.insert(
                id,
                StaticFixture {
                    pose: tf,
                    sensor: collider.is_sensor(),
                    enabled: collider.is_enabled(),
                    hull: if bx_shape.parts.len() > 1 {
                        bx_shape.hull_points.clone()
                    } else {
                        None
                    },
                },
            );
        }
        world
            .sync_queries()
            .map_err(|_| CollisionError::InvalidGeometry("invalid query state"))?;
        Ok(Self {
            world,
            shape_ids,
            fixtures,
        })
    }

    pub(crate) fn collider_count(&self) -> usize {
        self.fixtures.len()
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
        fixture: &StaticFixture,
        sid: ShapeId,
        id: StaticColliderId,
        ray: Ray2d,
        solid: bool,
    ) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
        let Some(desc) = self.world.shape(sid) else {
            return Ok(None);
        };
        let tf = compose_tf2(fixture.pose, desc.local_transform);
        let Some(hit) = raycast_shape_2d(&desc.shape, tf, ray) else {
            return Ok(None);
        };
        if solid || !point_in_shape_2d(&desc.shape, tf, ray.origin) {
            if !(0.0..=ray.max_t).contains(&hit.t) {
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
        if !(0.0..=ray.max_t).contains(&exit_t) {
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
        let mut tested_hulls = BTreeSet::new();
        for sid in candidates {
            let Some(&id) = self.shape_ids.get(&sid) else {
                continue;
            };
            let Some(fixture) = self.fixtures.get(&id) else {
                continue;
            };
            if !fixture.included(id, filter) {
                continue;
            }
            let hit = if let Some(hull) = &fixture.hull {
                if !tested_hulls.insert(id) || !include(id) {
                    continue;
                }
                hull_ray_hit(id, hull, fixture.pose, ray, solid)?
            } else {
                if !include(id) {
                    continue;
                }
                self.surface_ray_hit_for_shape(fixture, sid, id, ray, solid)?
            };
            if let Some(hit) = hit {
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
        let bounds = shape.bounds_at(tf)?;
        let search = Aabb2 {
            min: bounds.min - BxVec2::splat(max_clearance),
            max: bounds.max + BxVec2::splat(max_clearance),
        };
        if !search.min.is_finite() || !search.max.is_finite() {
            return Err(CollisionError::InvalidClearance);
        }
        let qf = Self::static_filter(filter);
        let mut raw_hits = Vec::new();
        let mut contacts = StaticContacts::default();
        let scale = (bounds.max - bounds.min).length();
        let prediction = nara_physics::contact_prediction(max_clearance, scale);
        for part in &shape.parts {
            raw_hits.clear();
            self.world
                .collide_shape(part, tf, prediction, qf, &mut raw_hits)
                .map_err(|_| CollisionError::InvalidClearance)?;
            for hit in &raw_hits {
                let Some(&id) = self.shape_ids.get(&hit.shape) else {
                    continue;
                };
                if !self
                    .fixtures
                    .get(&id)
                    .is_some_and(|fixture| fixture.included(id, filter))
                    || hit.separation > max_clearance
                {
                    continue;
                }
                let contact = crate::stateless::checked_contact(
                    id,
                    from_bx_vec2(hit.witness_target),
                    from_bx_vec2(hit.witness_query),
                    from_bx_vec2(hit.contact_normal),
                    hit.separation,
                );
                contacts.record(id, contact);
            }
        }
        Ok(contacts.finish())
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &BaryxShape2d,
        pose: PhysicsPose2d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let tf = to_bx_tf2(pose)?;
        let query = queries::AnyHit::new(shape, tf)?;
        Ok(
            query.intersects(&self.world, Self::static_filter(filter), |sid| {
                self.shape_ids.get(&sid).is_some_and(|&id| {
                    self.fixtures
                        .get(&id)
                        .is_some_and(|fixture| fixture.included(id, filter))
                })
            })?,
        )
    }

    pub(crate) fn move_top_down(
        &self,
        shape: &BaryxShape2d,
        margin: f32,
        pose: PhysicsPose2d,
        desired: Vec2,
    ) -> Result<CharacterMovement, CollisionError> {
        let tf = to_bx_tf2(pose).map_err(|_| CollisionError::InvalidPose)?;
        shape.validate_pose(tf)?;
        shape.validate_pose(Transform2 {
            p: tf.p + to_bx_vec2(desired),
            q: tf.q,
        })?;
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
            // The margin is a normal clearance, independent of the approach angle.
            let mut hit: Option<WorldShapeCastHit2d<BxVec2>> = None;
            for part in &shape.parts {
                let inflated = BaryxWorld2d::inflated_shape_2d(part, margin);
                let candidate = self
                    .world
                    .cast_shape_with_collector(
                        &inflated,
                        current_tf,
                        to_bx_vec2(remaining),
                        qf,
                        |h| {
                            matches!(
                                h.status,
                                ShapeCastStatus2d::Hit
                                    | ShapeCastStatus2d::InitialOverlap
                                    | ShapeCastStatus2d::ZeroMotion
                            ) && (0.0..=1.0).contains(&h.fraction)
                                && dir.dot(from_bx_vec2(h.contact_normal)) < -f32::EPSILON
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
            let travel = remaining * hit.fraction;
            translation += travel;
            collision_count += 1;
            remaining = crate::platformer::project_tangent(
                remaining - travel,
                from_bx_vec2(hit.contact_normal),
            );
        }
        Ok(CharacterMovement {
            translation,
            collision_count,
        })
    }
}

/// Clip the ray against all outward half-spaces of the original CCW hull.
/// Using the exit of a single fan piece would expose a partition diagonal.
fn hull_ray_hit(
    id: StaticColliderId,
    hull: &[Vec2],
    pose: Transform2,
    ray: Ray2d,
    solid: bool,
) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
    let origin = from_bx_vec2(ray.origin).as_dvec2() - from_bx_vec2(pose.p).as_dvec2();
    let direction = from_bx_vec2(ray.dir).as_dvec2();
    let x = Vec2::new(pose.q.cos, pose.q.sin).as_dvec2();
    let rotate = |p: Vec2| x * f64::from(p.x) + x.perp() * f64::from(p.y);
    let mut enter = (f64::NEG_INFINITY, Vec2::ZERO);
    let mut exit = (f64::INFINITY, Vec2::ZERO);
    let mut inside = true;
    for (&a, &b) in hull.iter().zip(hull.iter().cycle().skip(1)) {
        let a = rotate(a);
        let normal = -(rotate(b) - a).perp();
        let gap = normal.dot(a - origin);
        let speed = normal.dot(direction);
        inside &= gap >= 0.0;
        if speed == 0.0 {
            if gap < 0.0 {
                return Ok(None);
            }
            continue;
        }
        let t = gap / speed;
        if speed < 0.0 && t > enter.0 {
            enter = (t, normal.as_vec2());
        } else if speed > 0.0 && t < exit.0 {
            exit = (t, normal.as_vec2());
        }
        if enter.0 > exit.0 {
            return Ok(None);
        }
    }
    let (distance, normal) = if inside && solid {
        (0.0, -from_bx_vec2(ray.dir))
    } else if inside {
        exit
    } else {
        enter
    };
    let distance = distance as f32 + 0.0;
    if !(0.0..=ray.max_t).contains(&distance) {
        return Ok(None);
    }
    let normal = normal
        .try_normalize()
        .ok_or(CollisionError::InvalidRayHit(id))?;
    Ok(Some(StaticRayHit {
        id,
        distance,
        point: from_bx_vec2(ray.origin + ray.dir * distance),
        normal,
    }))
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

#[test]
fn invalid_normals_mark_the_whole_collider_unsupported_in_either_order() {
    let mut contacts = StaticContacts::default();
    for (id, normal) in [
        (7, Vec2::Y),
        (7, Vec2::ZERO),
        (1, Vec2::NAN),
        (1, Vec2::X),
        (3, Vec2::X),
    ] {
        contacts.record(
            id,
            crate::stateless::checked_contact(id, Vec2::ZERO, Vec2::ZERO, normal, 0.0),
        );
    }
    let result = contacts.finish();
    assert_eq!(result.unsupported_ids, [1, 7]);
    assert_eq!(result.contacts.len(), 1);
    assert_eq!(result.contacts[0].id, 3);
}
