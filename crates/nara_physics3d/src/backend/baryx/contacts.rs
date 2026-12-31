use super::*;
use nara_physics::prefer_contact;
pub(super) type OverlapMap =
    HashMap<(Entity, Entity), (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>)>;
type Pair = (Entity, Entity);
type PairGeometry = (Vec3, Vec3, f32, Vec<(ShapeId, ShapeId)>);
#[derive(Default)]
pub(super) struct ContactScratch {
    pub(super) retiring: EntityHashSet,
    manifold_geom: Vec<ManifoldSample>,
    by_shape: HashMap<(ShapeId, ShapeId), ShapeTelemetry>,
    ordered_shapes: Vec<ShapeTelemetry>,
    telemetry: HashMap<Pair, PairTelemetry3d>,
    active_forces: Vec<(Pair, PairTelemetry3d)>,
    ordered_kin: Vec<Pair>,
    ended_kin: Vec<ContactPair<Vec3>>,
}
struct ShapeTelemetry {
    pair: Pair,
    parts: (u32, u32),
    data: PairTelemetry3d,
}

struct ManifoldSample {
    pair: Pair,
    shapes: (ShapeId, ShapeId),
    normal: Vec3,
    best_point: Vec3,
    deepest_point: Vec3,
    best_pen: f32,
    m_max_n: f32,
    m_total_n: f32,
    m_total_t: f32,
}

#[derive(Clone, Copy, Default)]
struct PairTelemetry3d {
    best_point: Vec3,
    best_normal: Vec3,
    deepest: Option<(Vec3, Vec3, f32)>,
    /// Sum of full-step normal impulses across active manifolds.
    total_n: f32,
    /// Strongest single contact point normal impulse over the step.
    max_n: f32,
    /// Vector sum of full-step normal impulses.
    vec_n: Vec3,
    /// Peak single-substep normal impulse reported by `ContactEventKind::Hit`.
    hit_peak_n: f32,
    /// Sum of last-substep friction vector magnitudes across manifolds.
    total_t: f32,
}

impl PairTelemetry3d {
    fn accumulate(&mut self, sample: ManifoldSample) {
        self.merge(Self {
            best_point: sample.best_point,
            best_normal: sample.normal,
            deepest: Some((sample.deepest_point, sample.normal, sample.best_pen)),
            total_n: sample.m_total_n,
            max_n: sample.m_max_n,
            vec_n: sample.normal * sample.m_total_n,
            total_t: sample.m_total_t,
            hit_peak_n: 0.,
        });
    }

    fn merge(&mut self, other: Self) {
        if other.max_n > self.max_n || (self.deepest.is_none() && self.max_n == 0.) {
            self.best_point = other.best_point;
            self.best_normal = other.best_normal;
            self.max_n = other.max_n;
        }
        if let Some((point, _, depth)) = other.deepest
            && self.deepest.is_none_or(|(pt, _, prev)| {
                prefer_contact((depth, point.to_array()), (prev, pt.to_array()))
            })
        {
            self.deepest = other.deepest;
        }
        self.total_n += other.total_n;
        self.vec_n += other.vec_n;
        self.total_t += other.total_t;
        self.hit_peak_n = self.hit_peak_n.max(other.hit_peak_n);
    }

    // A Hit is a substep peak. Only the matching fixture's final manifolds
    // can already account for that impulse, including multiple contact patches.
    fn resolve_hit(&mut self) {
        let impulse = self.hit_peak_n;
        if impulse > self.total_n {
            if self.total_n > 0. {
                self.max_n = impulse * (self.max_n / self.total_n);
                self.vec_n = (self.vec_n / self.total_n) * impulse;
            } else {
                self.max_n = impulse;
                self.vec_n = self.best_normal * impulse;
            }
            self.total_n = impulse;
        }
    }
}

// Baryx can use its first argument as the numerical origin. Keep the lookup
// key independent from this order, even for bodies without authored IDs.
fn reverse_query(a: &BaryxBodyEntry, ta: Transform3, b: &BaryxBodyEntry, tb: Transform3) -> bool {
    let pose_key = |tf: Transform3| {
        (
            from_bx_vec3(tf.p).to_array().map(f32::to_bits),
            from_bx_quat(tf.q).to_array().map(f32::to_bits),
        )
    };
    let authored = |entry: &BaryxBodyEntry| match entry.order {
        EntityOrderKey::Authored(id) => Some(id),
        EntityOrderKey::Runtime(_) => None,
    };
    // Only coincident, otherwise indistinguishable bodies need the geometry bytes.
    let geometry = |entry: &BaryxBodyEntry| {
        let mut out = FixedBytes::new(&|_| None);
        if let Some(col) = &entry.collider {
            joints::encode_pose(&mut out, from_bx_tf3(col.offset));
            col.spec.encode_geometry(&mut out);
        }
        out.finish()
    };
    authored(a)
        .cmp(&authored(b))
        .then_with(|| pose_key(ta).cmp(&pose_key(tb)))
        .then_with(|| (a.motion as u8).cmp(&(b.motion as u8)))
        .then_with(|| geometry(a).cmp(&geometry(b)))
        .is_gt()
}

impl BaryxWorld3d {
    pub(super) fn flush_contact_retirements(&mut self) {
        let retiring = &mut self.scratch.contacts.retiring;
        self.state.active_contacts.retire_entities(
            retiring,
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        retiring.clear();
    }

    pub(crate) fn contact_manifolds(
        &self,
        first: Entity,
        second: Entity,
    ) -> Vec<ContactManifold<Vec3>> {
        let (a, b) = if self.entity_order(first) <= self.entity_order(second) {
            (first, second)
        } else {
            (second, first)
        };
        let mut result = Vec::new();
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) = (
                self.state.shape_entities.get(&sa),
                self.state.shape_entities.get(&sb),
            ) else {
                return;
            };
            if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let forward = ea == a && eb == b;
            let reverse = ea == b && eb == a;
            if !forward && !reverse {
                return;
            }
            let (Some(entry_a), Some(entry_b)) =
                (self.state.bodies.get(&ea), self.state.bodies.get(&eb))
            else {
                return;
            };
            let (Some(col_a), Some(col_b)) = (entry_a.collider.as_ref(), entry_b.collider.as_ref())
            else {
                return;
            };
            let (Some(pose_a), Some(pose_b), Some(desc_a), Some(desc_b)) = (
                self.storage.world().body_transform(entry_a.body_id),
                self.storage.world().body_transform(entry_b.body_id),
                self.storage.world().shape(sa),
                self.storage.world().shape(sb),
            ) else {
                return;
            };
            let body_tf_a = Transform3 {
                p: pose_a.p,
                q: pose_a.q,
            };
            let body_tf_b = Transform3 {
                p: pose_b.p,
                q: pose_b.q,
            };
            let shape_world_a = compose_tf3(body_tf_a, desc_a.local_transform);
            let shape_world_b = compose_tf3(body_tf_b, desc_b.local_transform);
            let col_local_a = compose_tf3(col_a.offset, col_a.base_offset);
            let col_local_b = compose_tf3(col_b.offset, col_b.base_offset);
            let part_tf_a = compose_tf3(inverse_tf3(col_local_a), desc_a.local_transform);
            let part_tf_b = compose_tf3(inverse_tf3(col_local_b), desc_b.local_transform);

            let raw_normal = from_bx_vec3(m.normal);
            let out_normal = if reverse { -raw_normal } else { raw_normal };
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let world_a =
                        from_bx_vec3(shape_world_a.p + shape_world_a.q.rotate(p.local_anchor_a));
                    let world_b =
                        from_bx_vec3(shape_world_b.p + shape_world_b.q.rotate(p.local_anchor_b));
                    let local_a = from_bx_vec3(part_tf_a.p + part_tf_a.q.rotate(p.local_anchor_a));
                    let local_b = from_bx_vec3(part_tf_b.p + part_tf_b.q.rotate(p.local_anchor_b));
                    let mut cp = ContactPoint {
                        local_a,
                        local_b,
                        world_a,
                        world_b,
                        distance: (world_b - world_a).dot(raw_normal),
                    };
                    if reverse {
                        std::mem::swap(&mut cp.local_a, &mut cp.local_b);
                        std::mem::swap(&mut cp.world_a, &mut cp.world_b);
                    }
                    cp
                })
                .collect();
            let parts = if forward {
                (self.shape_part_index(a, sa), self.shape_part_index(b, sb))
            } else {
                (self.shape_part_index(a, sb), self.shape_part_index(b, sa))
            };
            result.push((
                parts,
                ContactManifold {
                    a,
                    b,
                    normal: out_normal,
                    points,
                },
            ));
        });
        result.sort_by_key(|(parts, m)| {
            (
                *parts,
                m.normal.to_array().map(nara_physics::canon_f32_bits),
                m.points
                    .first()
                    .map(|p| p.local_a.to_array().map(nara_physics::canon_f32_bits)),
            )
        });
        result.into_iter().map(|(_, m)| m).collect()
    }

    pub(crate) fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self
            .state
            .active_contacts
            .values()
            .copied()
            .filter(|pair| pair.a == entity || pair.b == entity)
            .map(|p| p.ordered_by(|e| self.entity_order(e)))
            .collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    pub(super) fn is_sensor_entity(&self, entity: Entity) -> bool {
        self.state
            .bodies
            .get(&entity)
            .and_then(|b| b.collider.as_ref())
            .is_some_and(|c| c.sensor)
    }

    pub(super) fn close_entity_contacts(&mut self, entity: Entity, filter_sensor: Option<bool>) {
        let mut to_close: Vec<ContactPair<Vec3>> = self
            .state
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                (pair.a == entity || pair.b == entity)
                    && filter_sensor.is_none_or(|is_sensor| pair.is_sensor == is_sensor)
            })
            .collect();
        to_close.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        self.state
            .active_shape_pairs
            .remove_entity_pairs(entity, filter_sensor);
        for pair in to_close {
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, false));
        }
    }

    fn pair_groups_and_joints_allow(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.state.bodies.get(&a), self.state.bodies.get(&b)) else {
            return false;
        };
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        if (ca.groups.memberships.0 & cb.groups.filters.0) == 0
            || (cb.groups.memberships.0 & ca.groups.filters.0) == 0
        {
            return false;
        }
        !self
            .state
            .disabled_contact_joint_count
            .contains_key(&canonical_entity_pair(a, b))
    }

    pub(super) fn collect_solid_contacts(
        &mut self,
        pairs: &mut OverlapMap,
        exempt: Option<&EntityHashSet>,
    ) {
        pairs.clear();
        if self.state.kinematics.is_empty() && exempt.is_none() {
            return;
        }
        let mut query = std::mem::take(&mut self.scratch.overlaps);
        let non_dynamic_mask =
            (1u8 << (BodyType::Static as u8)) | (1u8 << (BodyType::Kinematic as u8));
        for &entity in self
            .state
            .kinematics
            .iter()
            .chain(exempt.into_iter().flatten())
        {
            if !self
                .state
                .body_entities
                .contains_key(&self.state.bodies[&entity].body_id)
            {
                continue;
            }
            let entry = &self.state.bodies[&entity];
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if col.sensor {
                continue;
            }
            let Some(current) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            // Velocity-driven motion against fixed geometry follows the native
            // sensor/solver boundary. Explicit targets and rebases use the new pose.
            let previous = self
                .scratch
                .velocity_start
                .get(&entity)
                .copied()
                .filter(|&p| exempt.is_none() && p != current);
            let mask = if exempt.is_some() {
                QueryFilter3d::ALL.body_types
            } else if previous.is_some() {
                1 << BodyType::Kinematic as u8
            } else {
                non_dynamic_mask
            };
            let samples = std::iter::once((current, mask))
                .chain(previous.map(|p| (p, 1 << BodyType::Static as u8)));
            for (sample, body_types) in samples {
                let Some(bounds) = self.collider_bounds_at(col, sample) else {
                    continue;
                };
                let qf = QueryFilter3d {
                    body_types,
                    collision: to_bx_filter(col.groups),
                    sensor_mode: SensorMode::Exclude,
                    exclude_body: Some(entry.body_id),
                    ..QueryFilter3d::ALL
                };
                query.candidates.clear();
                checked_native!(
                    self,
                    self.storage
                        .world()
                        .query_aabb(bounds, qf, &mut query.candidates)
                );
                query.visited.clear();
                for sid in query.candidates.drain(..) {
                    let Some(&other) = self.state.shape_entities.get(&sid) else {
                        continue;
                    };
                    if other == entity || !query.visited.insert(other) {
                        continue;
                    }
                    let Some(other_entry) = self.state.bodies.get(&other) else {
                        continue;
                    };
                    let cross =
                        exempt.is_some_and(|set| set.contains(&entity) != set.contains(&other));
                    let dynamic = entry.motion == RigidBodyMode::Dynamic
                        || other_entry.motion == RigidBodyMode::Dynamic;
                    if self.is_sensor_entity(other)
                        || (dynamic && !cross)
                        || (!dynamic && !self.state.kinematics.contains(&entity))
                    {
                        continue;
                    }
                    let (a, b) = canonical_entity_pair(entity, other);
                    if pairs.contains_key(&(a, b)) || !self.pair_groups_and_joints_allow(a, b) {
                        continue;
                    }
                    let world = self.storage.world();
                    let Some(other_pose) = world.body_transform(other_entry.body_id) else {
                        continue;
                    };
                    let poses = if entity == a {
                        (sample, other_pose)
                    } else {
                        (other_pose, sample)
                    };
                    if let Some((point, normal, penetration, shape_pairs)) =
                        self.state.collide_at(world, a, b, poses)
                    {
                        pairs.insert(
                            (a, b),
                            (
                                ContactPair {
                                    a,
                                    b,
                                    point,
                                    normal,
                                    penetration,
                                    is_sensor: false,
                                },
                                shape_pairs,
                            ),
                        );
                    }
                }
            }
        }
        self.scratch.overlaps = query;
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn collect_sensor_overlaps(
        &mut self,
    ) -> HashMap<(Entity, Entity), (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>)> {
        let mut query = std::mem::take(&mut self.scratch.overlaps);
        let mut pairs = HashMap::new();
        for (&entity, entry) in &self.state.bodies {
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if !col.sensor || !self.state.body_entities.contains_key(&entry.body_id) {
                continue;
            }
            let Some(bounds) = self.entity_world_aabb(entity) else {
                continue;
            };
            let qf = QueryFilter3d {
                collision: to_bx_filter(col.groups),
                sensor_mode: SensorMode::Include,
                exclude_body: Some(entry.body_id),
                ..QueryFilter3d::ALL
            };
            query.candidates.clear();
            checked_native!(
                self,
                self.storage
                    .world()
                    .query_aabb(bounds, qf, &mut query.candidates)
            );
            query.visited.clear();
            for sid in query.candidates.drain(..) {
                let Some(&other) = self.state.shape_entities.get(&sid) else {
                    continue;
                };
                if other == entity || !query.visited.insert(other) {
                    continue;
                }
                let Some(other_entry) = self.state.bodies.get(&other) else {
                    continue;
                };
                // Static-static sensor pairs do not trigger solver events.
                if entry.motion == RigidBodyMode::Static
                    && other_entry.motion == RigidBodyMode::Static
                {
                    continue;
                }
                let (a, b) = canonical_entity_pair(entity, other);
                if pairs.contains_key(&(a, b)) || !self.pair_groups_and_joints_allow(a, b) {
                    continue;
                }
                if let Some((point, normal, penetration, shape_pairs)) =
                    self.state.collide_entity_pair(self.storage.world(), a, b)
                {
                    pairs.insert(
                        (a, b),
                        (
                            ContactPair {
                                a,
                                b,
                                point,
                                normal,
                                penetration,
                                is_sensor: true,
                            },
                            shape_pairs,
                        ),
                    );
                }
            }
        }
        self.scratch.overlaps = query;
        pairs
    }

    pub(super) fn publish_events(&mut self, dt: f32, messages: &mut PhysicsMessages3d<'_>) {
        let mut scratch = std::mem::take(&mut self.scratch.contacts);
        self.collect_manifold_telemetry(&mut scratch);
        let world = self.storage.world();
        self.state
            .process_native_contact_events(world, &mut scratch);
        self.state
            .reconcile_kinematic_solid_contacts(&self.scratch.kin_contacts, &mut scratch);
        self.state.process_native_sensor_events(world);
        self.emit_ordered_contact_and_force_events(dt, messages, &mut scratch);
        self.scratch.contacts = scratch;
    }

    fn collect_manifold_telemetry(&self, scratch: &mut ContactScratch) {
        let pre_step_awake = &self.scratch.pre_step_awake;
        scratch.by_shape.clear();
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) = (
                self.state.shape_entities.get(&sa),
                self.state.shape_entities.get(&sb),
            ) else {
                return;
            };
            if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let (Some(entry_a), Some(entry_b)) =
                (self.state.bodies.get(&ea), self.state.bodies.get(&eb))
            else {
                return;
            };
            // Exclude cached manifolds belonging to sleeping/non-participating islands.
            let a_active = entry_a.motion == RigidBodyMode::Dynamic
                && (pre_step_awake.contains(&entry_a.body_id)
                    || self
                        .storage
                        .world()
                        .is_body_awake(entry_a.body_id)
                        .unwrap_or(false));
            let b_active = entry_b.motion == RigidBodyMode::Dynamic
                && (pre_step_awake.contains(&entry_b.body_id)
                    || self
                        .storage
                        .world()
                        .is_body_awake(entry_b.body_id)
                        .unwrap_or(false));
            let (a, b) = canonical_entity_pair(ea, eb);
            let sign = if a == ea { 1.0 } else { -1.0 };
            let normal = from_bx_vec3(m.normal) * sign;
            let mut m_total_n = 0.0f32;
            let mut m_max_n = 0.0f32;
            let mut best_point = None;
            let mut best_pen = 0.0f32;
            let mut deepest_point = Vec3::ZERO;
            for p in m.points() {
                let pen = (-p.separation).max(0.0);
                let imp = if a_active || b_active {
                    p.normal_impulse.max(0.0)
                } else {
                    0.0
                };
                m_total_n += imp;
                if best_point.is_none()
                    || prefer_contact(
                        (pen, from_bx_vec3(p.point).to_array()),
                        (best_pen, deepest_point.to_array()),
                    )
                {
                    best_pen = pen;
                    deepest_point = from_bx_vec3(p.point);
                }
                if imp >= m_max_n {
                    m_max_n = imp;
                    best_point = Some(from_bx_vec3(p.point));
                }
            }
            let Some(best_point) = best_point else {
                return;
            };
            let m_total_t = if a_active || b_active {
                m.friction_impulse.length()
            } else {
                0.0
            };
            scratch.manifold_geom.push(ManifoldSample {
                pair: (a, b),
                shapes: if ea == a { (sa, sb) } else { (sb, sa) },
                normal,
                best_point,
                deepest_point,
                best_pen,
                m_max_n,
                m_total_n,
                m_total_t,
            });
        });
        // Sort patches within each shape pair before floating-point addition.
        scratch.manifold_geom.sort_by_key(|m| {
            let (a, b) = m.pair;
            let normal = if self.entity_order(a) <= self.entity_order(b) {
                m.normal
            } else {
                -m.normal
            };
            (
                m.shapes,
                normal.to_array().map(nara_physics::canon_f32_bits),
                m.best_point.to_array().map(nara_physics::canon_f32_bits),
                m.m_max_n.to_bits(),
                m.m_total_n.to_bits(),
                m.m_total_t.to_bits(),
                m.best_pen.to_bits(),
                m.deepest_point.to_array().map(nara_physics::canon_f32_bits),
            )
        });
        for sample in scratch.manifold_geom.drain(..) {
            let (sa, sb) = sample.shapes;
            scratch
                .by_shape
                .entry(canonical_shape_pair(sa, sb))
                .or_insert_with(|| {
                    self.state
                        .shape_telemetry(self.storage.world(), sample.pair, sample.shapes)
                })
                .data
                .accumulate(sample);
        }
    }

    fn emit_ordered_contact_and_force_events(
        &mut self,
        dt: f32,
        messages: &mut PhysicsMessages3d<'_>,
        scratch: &mut ContactScratch,
    ) {
        let mut transitions = std::mem::take(&mut self.state.pending_rebase_contacts);
        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.entity_order(entity)
            });
        messages.write_contacts(ordered_transitions);

        self.state.pending_rebase_contacts = transitions;
        if dt > 0. {
            let force_pairs = &mut scratch.active_forces;
            force_pairs.clear();
            force_pairs.extend(scratch.telemetry.drain().map(|((a, b), mut sample)| {
                if self.entity_order(a) > self.entity_order(b) {
                    sample.best_normal = -sample.best_normal;
                    sample.vec_n = -sample.vec_n;
                    ((b, a), sample)
                } else {
                    ((a, b), sample)
                }
            }));
            force_pairs.sort_by_key(|&((a, b), _)| (self.entity_order(a), self.entity_order(b)));
            for ((a, b), t) in force_pairs.drain(..) {
                let (total_n, max_n, total_impulse_vec) = (t.total_n, t.max_n, t.vec_n);
                if max_n > 0.0 {
                    messages.impacts.write(ImpactEvent3d {
                        a,
                        b,
                        point: t.best_point,
                        normal: t.best_normal,
                        total_normal_impulse: total_n,
                        max_normal_impulse: max_n,
                        total_tangent_impulse: t.total_t,
                        // Baryx 3D retains grouped final-substep friction only; do not report
                        // it as per-substep accumulated scalar tangent impulse.
                        tangent_impulse_is_accumulated: false,
                    });
                }
                if total_n > 0.0 {
                    messages.forces.write(ContactForceEvent3d {
                        a,
                        b,
                        total_force: total_impulse_vec / dt,
                        total_force_magnitude: total_n / dt,
                        max_force_direction: t.best_normal,
                        max_force_magnitude: max_n / dt,
                    });
                }
            }
        }
    }
}

impl BaryxWorldState3d {
    pub(super) fn collide_entity_pair(
        &self,
        world: &World3d,
        a: Entity,
        b: Entity,
    ) -> Option<PairGeometry> {
        let pose_a = world.body_transform(self.bodies.get(&a)?.body_id)?;
        let pose_b = world.body_transform(self.bodies.get(&b)?.body_id)?;
        self.collide_at(world, a, b, (pose_a, pose_b))
    }

    fn collide_at(
        &self,
        world: &World3d,
        a: Entity,
        b: Entity,
        (pose_a, pose_b): (BodyPose3d, BodyPose3d),
    ) -> Option<PairGeometry> {
        let (ea, eb) = (self.bodies.get(&a)?, self.bodies.get(&b)?);
        let (col_a, col_b) = (ea.collider.as_ref()?, eb.collider.as_ref()?);
        let tf_body_a = Transform3 {
            p: pose_a.p,
            q: pose_a.q,
        };
        let tf_body_b = Transform3 {
            p: pose_b.p,
            q: pose_b.q,
        };
        let reverse = reverse_query(ea, tf_body_a, eb, tf_body_b);
        let (col_a, tf_body_a, col_b, tf_body_b) = if reverse {
            (col_b, tf_body_b, col_a, tf_body_a)
        } else {
            (col_a, tf_body_a, col_b, tf_body_b)
        };
        let mut best: Option<(Vec3, Vec3, f32)> = None;
        let mut overlapping_shapes = Vec::new();
        for &sa in &col_a.shapes {
            let Some(desc_a) = world.shape(sa) else {
                continue;
            };
            let tf_a = compose_tf3(tf_body_a, desc_a.local_transform);
            for &sb in &col_b.shapes {
                let Some(desc_b) = world.shape(sb) else {
                    continue;
                };
                let tf_b = compose_tf3(tf_body_b, desc_b.local_transform);
                let m = collide_shapes_3d(
                    &desc_a.shape,
                    tf_a,
                    &desc_b.shape,
                    tf_b,
                    0.0,
                    SimdMode::Auto,
                );
                let normal = from_bx_vec3(m.normal);
                let mut pair_hit = false;
                for p in m.points() {
                    if p.separation <= 0.0 {
                        pair_hit = true;
                        let pen = (-p.separation).max(0.0);
                        let pt = from_bx_vec3(p.point);
                        if best.is_none_or(|(prev, _, prev_pen)| {
                            prefer_contact((pen, pt.to_array()), (prev_pen, prev.to_array()))
                        }) {
                            best = Some((pt, normal, pen));
                        }
                    }
                }
                if pair_hit {
                    overlapping_shapes.push(canonical_shape_pair(sa, sb));
                }
            }
        }
        best.map(|(pt, n, pen)| (pt, if reverse { -n } else { n }, pen, overlapping_shapes))
    }

    // A bounce can finish within a substep, leaving no final manifold. Query
    // the actual struck parts in canonical endpoint order before using body centres.
    fn separated_hit_geometry(
        &self,
        world: &World3d,
        (a, b): Pair,
        (sa, sb): (ShapeId, ShapeId),
    ) -> (Vec3, Vec3, f32) {
        let pose = |e| world.body_transform(self.bodies[&e].body_id);
        let (pa, pb) = (pose(a), pose(b));
        let shape_pose = |p: BodyPose3d, s: &ShapeDesc3d| {
            compose_tf3(Transform3 { p: p.p, q: p.q }, s.local_transform)
        };
        if let (Some(pa), Some(pb), Some(da), Some(db)) = (pa, pb, world.shape(sa), world.shape(sb))
        {
            let (ta, tb) = (shape_pose(pa, da), shape_pose(pb, db));
            let reverse = reverse_query(&self.bodies[&a], ta, &self.bodies[&b], tb);
            let (da, ta, db, tb) = if reverse {
                (db, tb, da, ta)
            } else {
                (da, ta, db, tb)
            };
            if let Some(w) =
                baryx_3d::geom::closest_points_3d(&da.shape, ta, &db.shape, tb, SimdMode::Auto)
                && let Some(normal) = from_bx_vec3(w.point_b - w.point_a).try_normalize()
            {
                return (
                    from_bx_vec3(w.point_a * 0.5 + w.point_b * 0.5),
                    if reverse { -normal } else { normal },
                    0.0,
                );
            }
        }
        let a = pa.map_or(Vec3::ZERO, |p| from_bx_vec3(p.p));
        let b = pb.map_or(Vec3::ZERO, |p| from_bx_vec3(p.p));
        (
            a * 0.5 + b * 0.5,
            (b - a).try_normalize().unwrap_or(Vec3::Y),
            0.0,
        )
    }

    fn shape_telemetry(
        &self,
        world: &World3d,
        pair: Pair,
        (sa, sb): (ShapeId, ShapeId),
    ) -> ShapeTelemetry {
        let (a, b) = pair;
        let mut parts = (self.shape_part_index(a, sa), self.shape_part_index(b, sb));
        let (ea, eb) = (&self.bodies[&a], &self.bodies[&b]);
        if parts.0 != parts.1
            && let (Some(ta), Some(tb)) = (
                world.body_transform(ea.body_id),
                world.body_transform(eb.body_id),
            )
            && reverse_query(ea, ta.into(), eb, tb.into())
        {
            parts = (parts.1, parts.0);
        }
        ShapeTelemetry {
            pair,
            parts,
            data: PairTelemetry3d::default(),
        }
    }

    fn reduce_telemetry(
        &self,
        world: &World3d,
        scratch: &mut ContactScratch,
        hits: impl Iterator<Item = (ShapeId, ShapeId, f32)>,
    ) {
        for (sa, sb, impulse) in hits {
            if !impulse.is_finite() || impulse <= 0. {
                continue;
            }
            let key = canonical_shape_pair(sa, sb);
            let entry = match scratch.by_shape.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let (Some(&ea), Some(&eb)) =
                        (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
                    else {
                        continue;
                    };
                    if ea == eb {
                        continue;
                    }
                    let pair = canonical_entity_pair(ea, eb);
                    let shapes = if pair.0 == ea { (sa, sb) } else { (sb, sa) };
                    let mut sample = self.shape_telemetry(world, pair, shapes);
                    let (point, normal, _) = self.separated_hit_geometry(world, pair, shapes);
                    sample.data.best_point = point;
                    sample.data.best_normal = normal;
                    entry.insert(sample)
                }
            };
            entry.data.hit_peak_n = entry.data.hit_peak_n.max(impulse);
        }
        scratch.telemetry.clear();
        scratch
            .ordered_shapes
            .extend(scratch.by_shape.drain().map(|(_, sample)| sample));
        scratch
            .ordered_shapes
            .sort_unstable_by_key(|s| (s.pair, s.parts));
        for mut sample in scratch.ordered_shapes.drain(..) {
            sample.data.resolve_hit();
            scratch
                .telemetry
                .entry(sample.pair)
                .or_default()
                .merge(sample.data);
        }
    }

    fn process_native_contact_events(&mut self, world: &World3d, scratch: &mut ContactScratch) {
        let hits = world
            .events()
            .contacts
            .iter()
            .filter_map(|event| match event.kind {
                ContactEventKind::Hit { normal_impulse, .. } => {
                    Some((event.shape_a, event.shape_b, normal_impulse))
                }
                _ => None,
            });
        self.reduce_telemetry(world, scratch, hits);
        for ev in &world.events().contacts {
            if matches!(ev.kind, ContactEventKind::Hit { .. }) {
                continue;
            }
            let (Some(&ea), Some(&eb)) = (
                self.body_entities.get(&ev.body_a),
                self.body_entities.get(&ev.body_b),
            ) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            let (a, b) = canonical_entity_pair(ea, eb);
            let shape_pair = canonical_shape_pair(ev.shape_a, ev.shape_b);
            let (point, normal, penetration) = scratch
                .telemetry
                .get(&(a, b))
                .and_then(|t| t.deepest)
                .or_else(|| {
                    self.collide_entity_pair(world, a, b)
                        .map(|(p, n, pen, _)| (p, n, pen))
                })
                .unwrap_or_else(|| {
                    let shapes = if ea == a {
                        (ev.shape_a, ev.shape_b)
                    } else {
                        (ev.shape_b, ev.shape_a)
                    };
                    self.separated_hit_geometry(world, (a, b), shapes)
                });
            match ev.kind {
                ContactEventKind::Begin => {
                    if self.active_shape_pairs.begin_pair(a, b, false, shape_pair) {
                        let pair = ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: false,
                        };
                        self.pending_rebase_contacts
                            .extend(self.active_contacts.transition(pair, true));
                    }
                }
                ContactEventKind::End => {
                    if self.active_shape_pairs.end_pair(a, b, false, &shape_pair) {
                        let pair = ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: false,
                        };
                        self.pending_rebase_contacts
                            .extend(self.active_contacts.transition(pair, false));
                    }
                }
                ContactEventKind::Hit { .. } => {} // Already merged per shape pair.
            }
        }
    }

    fn reconcile_kinematic_solid_contacts(
        &mut self,
        kinematic_contacts: &OverlapMap,
        scratch: &mut ContactScratch,
    ) {
        if self.kinematics.is_empty() {
            return;
        }
        let ordered_kin = &mut scratch.ordered_kin;
        ordered_kin.clear();
        ordered_kin.extend(kinematic_contacts.keys().copied());
        ordered_kin.sort_unstable_by_key(|&(a, b)| (self.entity_order(a), self.entity_order(b)));
        for &key in ordered_kin.iter() {
            let (pair, shape_pairs) = &kinematic_contacts[&key];
            self.active_shape_pairs.replace_pairs(
                pair.a,
                pair.b,
                false,
                shape_pairs.iter().copied().collect(),
            );
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(*pair, true));
        }
        let ended_kinematic = &mut scratch.ended_kin;
        ended_kinematic.extend(self.active_contacts.values().copied().filter(|pair| {
            !pair.is_sensor
                && (self.kinematics.contains(&pair.a) || self.kinematics.contains(&pair.b))
                && [pair.a, pair.b].iter().all(|e| {
                    self.bodies
                        .get(e)
                        .is_none_or(|b| b.motion != RigidBodyMode::Dynamic)
                })
                && !kinematic_contacts.contains_key(&canonical_entity_pair(pair.a, pair.b))
        }));
        ended_kinematic
            .sort_unstable_by_key(|pair| (self.entity_order(pair.a), self.entity_order(pair.b)));
        for pair in ended_kinematic.drain(..) {
            self.active_shape_pairs
                .replace_pairs(pair.a, pair.b, false, BTreeSet::new());
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
    }

    fn process_native_sensor_events(&mut self, world: &World3d) {
        for ev in &world.events().sensors {
            let (Some(&ea), Some(&eb)) = (
                self.body_entities.get(&ev.sensor_body),
                self.body_entities.get(&ev.visitor_body),
            ) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            let (a, b) = canonical_entity_pair(ea, eb);
            let shape_pair = canonical_shape_pair(ev.sensor_shape, ev.visitor_shape);
            if ev.entered {
                if self.active_shape_pairs.begin_pair(a, b, true, shape_pair) {
                    let (point, normal, penetration) = self
                        .collide_entity_pair(world, a, b)
                        .map(|(p, n, pen, _)| (p, n, pen))
                        .unwrap_or_else(|| {
                            let pa = world
                                .body_transform(ev.sensor_body)
                                .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                            let pb = world
                                .body_transform(ev.visitor_body)
                                .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                            ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
                        });
                    let pair = ContactPair {
                        a,
                        b,
                        point,
                        normal,
                        penetration,
                        is_sensor: true,
                    };
                    self.pending_rebase_contacts
                        .extend(self.active_contacts.transition(pair, true));
                }
            } else {
                if self.active_shape_pairs.end_pair(a, b, true, &shape_pair) {
                    let pa = world
                        .body_transform(ev.sensor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pb = world
                        .body_transform(ev.visitor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pair = ContactPair {
                        a,
                        b,
                        point: (pa + pb) * 0.5,
                        normal: Vec3::ZERO,
                        penetration: 0.0,
                        is_sensor: true,
                    };
                    self.pending_rebase_contacts
                        .extend(self.active_contacts.transition(pair, false));
                }
            }
        }
    }
}

#[test]
fn secondary_manifold_controls_depth_without_replacing_peak_impulse() {
    let mut t = PairTelemetry3d::default();
    for (normal, depth, impulse) in [(Vec3::X, 0.1, 5.), (Vec3::Y, 0.4, 1.)] {
        t.accumulate(ManifoldSample {
            pair: (Entity::PLACEHOLDER, Entity::PLACEHOLDER),
            shapes: (ShapeId::default(), ShapeId::default()),
            normal,
            best_point: normal,
            deepest_point: normal * 2.,
            best_pen: depth,
            m_max_n: impulse,
            m_total_n: impulse,
            m_total_t: 0.,
        });
    }
    assert_eq!(t.deepest, Some((Vec3::Y * 2., Vec3::Y, 0.4)));
    assert_eq!(
        (t.best_point, t.best_normal, t.max_n, t.total_n),
        (Vec3::X, Vec3::X, 5., 6.)
    );
}

#[test]
fn compound_bounce_publishes_both_native_impulses_with_and_without_manifolds() {
    use super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let elastic = PhysicsMaterial::new(0., 1.);
    w.spawn((
        RigidBody3d::Static,
        Collider3d::cuboid_half(Vec3::new(5., 0.5, 5.)),
        Transform::from_xyz(0., -0.5, 0.),
        elastic,
    ));
    let parts = [-2., 2.].map(|x| {
        (
            PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
            Collider3d::sphere(0.5),
        )
    });
    w.spawn((
        RigidBody3d::Dynamic,
        crate::CompoundCollider3d::new(parts).unwrap(),
        Transform::from_xyz(0., 0.51, 0.),
        elastic,
        Velocity3d {
            linear: Vec3::NEG_Y * 60.,
            ..Default::default()
        },
    ));
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    let mut peaks = BTreeMap::new();
    {
        let mut physics = w.resource_mut::<crate::PhysicsWorld3d>();
        let backend = baryx_mut(&mut physics);
        let world = backend.storage.world();
        for event in &world.events().contacts {
            if let ContactEventKind::Hit { normal_impulse, .. } = event.kind {
                let key = canonical_shape_pair(event.shape_a, event.shape_b);
                let peak = peaks.entry(key).or_insert(0.0_f32);
                *peak = peak.max(normal_impulse);
            }
        }
        assert_eq!(peaks.len(), 2);
        assert!(peaks.values().all(|&impulse| impulse > 0.));
        // Replay only the native hits, as if both manifolds had expired.
        let mut scratch = ContactScratch::default();
        backend
            .state
            .process_native_contact_events(world, &mut scratch);
        assert_eq!(scratch.telemetry.len(), 1);
        let hits = scratch.telemetry.values().next().unwrap();
        assert_eq!(hits.total_n, peaks.values().sum::<f32>());
        assert_eq!(hits.max_n, peaks.values().copied().fold(0., f32::max));

        // Each sphere has one contact point. Its full-step impulse may exceed
        // the reported substep peak even after it has bounced off the floor.
        world.visit_contact_manifolds(|sa, sb, m| {
            assert_eq!(m.points().len(), 1);
            let peak = peaks.get_mut(&canonical_shape_pair(sa, sb)).unwrap();
            *peak = peak.max(m.points()[0].normal_impulse);
        });
    }
    let impacts = w.resource::<nara_ecs::Messages<ImpactEvent3d>>();
    assert_eq!(impacts.len(), 1);
    let impact = *impacts.get_cursor().read(impacts).next().unwrap();
    assert_eq!(impact.total_normal_impulse, peaks.values().sum::<f32>());
    assert_eq!(
        impact.max_normal_impulse,
        peaks.values().copied().fold(0., f32::max)
    );
    assert!(!impact.tangent_impulse_is_accumulated);
    let forces = w.resource::<nara_ecs::Messages<ContactForceEvent3d>>();
    assert_eq!(forces.len(), 1);
    let force = *forces.get_cursor().read(forces).next().unwrap();
    assert_eq!(
        force.total_force_magnitude,
        impact.total_normal_impulse / STEP.as_secs_f32()
    );
}

#[test]
fn compound_hits_merge_only_with_the_struck_shape_pair() {
    use super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    w.resource_mut::<crate::PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let targets = [Vec3::X, Vec3::Y].map(|axis| {
        (
            PhysicsPose3d::new(axis * 2., Quat::IDENTITY),
            Collider3d::sphere(0.5),
        )
    });
    let compound = w
        .spawn((
            RigidBody3d::Static,
            crate::CompoundCollider3d::new(targets).unwrap(),
            Transform::IDENTITY,
        ))
        .id();
    let ball = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app
        .world_mut()
        .unwrap()
        .resource_mut::<crate::PhysicsWorld3d>();
    let backend = baryx_mut(&mut physics);
    let state = &backend.state;
    let world = backend.storage.world();
    let parts = &state.bodies[&compound].collider.as_ref().unwrap().shapes;
    let (x, y) = (parts[0], parts[1]);
    let sphere = state.bodies[&ball].collider.as_ref().unwrap().shapes[0];
    let pair = canonical_entity_pair(ball, compound);
    let sign = if pair.0 == ball { 1. } else { -1. };
    let mut scratch = ContactScratch::default();
    // Two hit-only fixtures, with repeated callbacks in both orientations.
    let hits = [
        (y, sphere, 6.),
        (sphere, x, 10.),
        (x, sphere, 7.),
        (sphere, y, 10.),
    ];
    state.reduce_telemetry(world, &mut scratch, hits.into_iter());
    let result = scratch.telemetry[&pair];
    assert_eq!((result.total_n, result.max_n), (20., 10.));
    assert_eq!(result.vec_n, Vec3::new(10., 10., 0.) * sign);

    // Two retained patches on X already cover its smaller Hit. The transient
    // Y impact must leave both the resting X load and its friction unchanged.
    let shapes = if pair.0 == ball {
        (sphere, x)
    } else {
        (x, sphere)
    };
    let mut retained = state.shape_telemetry(world, pair, shapes);
    for impulse in [2., 3.] {
        retained.data.accumulate(ManifoldSample {
            pair,
            shapes,
            normal: Vec3::X * sign,
            best_point: Vec3::X,
            deepest_point: Vec3::X,
            best_pen: 0.1,
            m_max_n: impulse,
            m_total_n: impulse,
            m_total_t: 0.5,
        });
    }
    scratch
        .by_shape
        .insert(canonical_shape_pair(x, sphere), retained);
    let hits = [(sphere, x, 4.), (sphere, y, 10.)];
    state.reduce_telemetry(world, &mut scratch, hits.into_iter());
    let result = scratch.telemetry[&pair];
    assert_eq!(
        (result.total_n, result.max_n, result.total_t),
        (15., 10., 1.)
    );
    assert_eq!(result.vec_n, Vec3::new(5., 10., 0.) * sign);
    assert_eq!(
        (result.best_point, result.best_normal),
        (Vec3::Y, Vec3::Y * sign)
    );
}

#[test]
fn separated_native_hit_without_final_manifold_uses_struck_parts() {
    use super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let elastic = PhysicsMaterial::new(0., 1.);
    let floor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(5., 0.5, 5.)),
            Transform::from_xyz(0., -0.5, 0.),
            elastic,
        ))
        .id();
    let ball = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(2., 0.51, 0.),
            elastic,
            Velocity3d {
                linear: Vec3::NEG_Y * 60.,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let mut physics = app
        .world_mut()
        .unwrap()
        .resource_mut::<crate::PhysicsWorld3d>();
    let world = baryx_mut(&mut physics);
    // Replay the actual substep events without any retained manifold samples.
    let mut scratch = ContactScratch::default();
    world
        .state
        .process_native_contact_events(world.storage.world(), &mut scratch);
    let (&(a, _), hit) = scratch.telemetry.iter().next().unwrap();
    assert!(hit.hit_peak_n > 0.);
    assert!(
        hit.best_normal
            .dot(if a == floor { Vec3::Y } else { -Vec3::Y })
            > 0.99
    );
    assert!((hit.best_point.x - 2.).abs() < 0.001);
    assert!(
        world
            .state
            .collide_entity_pair(world.storage.world(), floor, ball)
            .is_none()
    );
}
