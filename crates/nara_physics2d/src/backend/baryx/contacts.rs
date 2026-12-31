use super::one_way::OneWayShape;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContactSource {
    Sensor,
    Solver,
    Kinematic,
}

pub(super) fn contact_source(
    a: RigidBodyMode,
    b: RigidBodyMode,
    sensor: bool,
) -> Option<ContactSource> {
    use RigidBodyMode::{Dynamic, Static};
    match (a, b) {
        (Static, Static) => None,
        _ if sensor => Some(ContactSource::Sensor),
        (Dynamic, _) | (_, Dynamic) => Some(ContactSource::Solver),
        _ => Some(ContactSource::Kinematic),
    }
}

pub(super) type ShapeKey2d = (u32, u32);
pub(super) type ShapePairKey2d = (ShapeKey2d, ShapeKey2d);

#[inline]
pub(super) fn shape_key_2d(id: ShapeId) -> ShapeKey2d {
    (id.index, id.generation)
}

#[inline]
pub(super) fn canonical_shape_pair_2d(a: ShapeId, b: ShapeId) -> ShapePairKey2d {
    let ka = shape_key_2d(a);
    let kb = shape_key_2d(b);
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

#[derive(Clone, Copy)]
struct PairForceAccum2d {
    point: Vec2,
    strongest_normal: Vec2,
    force_vec: Vec2,
    total_n: f32,
    max_n: f32,
    total_t: f32,
}

struct ManifoldSample {
    pair: (Entity, Entity),
    parts: (u32, u32),
    point: Vec2,
    normal: Vec2,
    penetration: f32,
    normal_sum: f32,
    peak: f32,
    tangent_sum: f32,
    awake: bool,
}

#[derive(Default)]
pub(super) struct ContactScratch {
    samples: Vec<ManifoldSample>,
    force_pairs: Vec<((Entity, Entity), PairForceAccum2d)>,
    manifold_geom: HashMap<(Entity, Entity), (Vec2, Vec2, f32)>,
    active_forces: HashMap<(Entity, Entity), PairForceAccum2d>,
}

impl BaryxWorld2d {
    pub(super) fn is_sensor_entity(&self, e: Entity) -> bool {
        self.state.is_sensor_entity(e)
    }

    pub(crate) fn contact_manifolds(
        &self,
        first: Entity,
        second: Entity,
    ) -> Vec<ContactManifold<Vec2>> {
        if self.is_sensor_entity(first) || self.is_sensor_entity(second) {
            return Vec::new();
        }
        let (a, b) = if self.body_order_key(first) <= self.body_order_key(second) {
            (first, second)
        } else {
            (second, first)
        };
        let mut result = Vec::new();
        let mut collect = |shape_a, shape_b, m: &baryx_2d::geom::Manifold2d| {
            let (Some(&ent_a), Some(&ent_b)) = (
                self.state.shape_entities.get(&shape_a),
                self.state.shape_entities.get(&shape_b),
            ) else {
                return;
            };
            if self.is_sensor_entity(ent_a) || self.is_sensor_entity(ent_b) {
                return;
            }
            let forward = ent_a == a && ent_b == b;
            let reverse = ent_a == b && ent_b == a;
            if !forward && !reverse {
                return;
            }
            let (Some(entry_a), Some(entry_b)) =
                (self.state.bodies.get(&ent_a), self.state.bodies.get(&ent_b))
            else {
                return;
            };
            let (Some(tf_a), Some(tf_b)) = (
                self.storage.world().body_transform(entry_a.body_id),
                self.storage.world().body_transform(entry_b.body_id),
            ) else {
                return;
            };
            let raw_normal = from_bx_vec2(m.normal);
            let ppm = self.state.pixels_per_meter;
            // `baryx-2d` already lifts `local_anchor_a/b` into body-local (= collider-local) space.
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let world_a = from_bx_vec2(tf_a.p + tf_a.q.rotate(p.local_anchor_a)) * ppm;
                    let world_b = from_bx_vec2(tf_b.p + tf_b.q.rotate(p.local_anchor_b)) * ppm;
                    let distance = (world_b - world_a).dot(raw_normal);
                    let mut cp = ContactPoint {
                        local_a: from_bx_vec2(p.local_anchor_a) * ppm,
                        local_b: from_bx_vec2(p.local_anchor_b) * ppm,
                        world_a,
                        world_b,
                        distance,
                    };
                    if reverse {
                        std::mem::swap(&mut cp.local_a, &mut cp.local_b);
                        std::mem::swap(&mut cp.world_a, &mut cp.world_b);
                    }
                    cp
                })
                .collect();
            let parts = self.state.manifold_parts(shape_a, shape_b, forward);
            result.push((
                parts,
                ContactManifold {
                    a,
                    b,
                    normal: if reverse { -raw_normal } else { raw_normal },
                    points,
                },
            ));
        };
        if self.state.kinematic_solid_pair(a, b) {
            if let Some(active) = self.state.active_shape_pairs.pairs(a, b, false) {
                self.visit_pair_geometry(
                    a,
                    b,
                    self.storage.world().config().linear_slop,
                    |sa, sb, manifold| {
                        if active.contains(&canonical_shape_pair_2d(sa, sb)) {
                            collect(sa, sb, manifold);
                        }
                    },
                );
            }
        } else {
            self.storage.world().visit_contact_manifolds(collect);
        }
        result.sort_unstable_by_key(|v| v.0);
        result.into_iter().map(|(_, m)| m).collect()
    }

    pub(crate) fn contacts_with_into(&self, entity: Entity, contacts: &mut Vec<ContactPair<Vec2>>) {
        contacts.clear();
        for pair in self.state.active_contacts.values() {
            if pair.a == entity || pair.b == entity {
                contacts.push(*pair);
            }
        }
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
    }

    pub(super) fn close_contacts_for(&mut self, entity: Entity) {
        self.close_contacts_matching(entity, |_, _| true);
    }

    pub(super) fn close_contacts_matching(
        &mut self,
        entity: Entity,
        close: impl Fn(&BaryxBodyEntry, bool) -> bool,
    ) {
        let mut pairs: Vec<ContactPair<Vec2>> = self
            .state
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                let other = if pair.a == entity {
                    pair.b
                } else if pair.b == entity {
                    pair.a
                } else {
                    return false;
                };
                self.state
                    .bodies
                    .get(&other)
                    .is_none_or(|entry| close(entry, pair.is_sensor))
            })
            .collect();
        pairs.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for pair in pairs {
            self.state.active_shape_pairs.replace_pairs(
                pair.a,
                pair.b,
                pair.is_sensor,
                BTreeSet::new(),
            );
            self.state
                .pending_rebase_contacts
                .extend(self.state.active_contacts.transition(pair, false));
        }
    }

    pub(super) fn publish_events(&mut self, dt: f32, messages: &mut PhysicsMessages2d<'_>) {
        let world = self.storage.world();
        let scratch = &mut self.scratch.contacts;
        self.state.collect_manifold_telemetry(world, scratch);
        self.state.process_native_contact_events(world, scratch);
        self.state.process_native_sensor_events(world);
        self.state
            .emit_ordered_contact_and_force_events(dt, scratch, messages);
    }
}

impl BaryxWorldState2d {
    // Baryx generates solid contacts only when at least one body is dynamic.
    pub(super) fn kinematic_solid_pair(&self, a: Entity, b: Entity) -> bool {
        let (Some(a), Some(b)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        contact_source(a.motion, b.motion, false) == Some(ContactSource::Kinematic)
    }

    fn manifold_parts(&self, sa: ShapeId, sb: ShapeId, forward: bool) -> (u32, u32) {
        let (a, b) = (self.shape_part_index(sa), self.shape_part_index(sb));
        if forward { (a, b) } else { (b, a) }
    }

    fn collect_manifold_telemetry(&self, world: &World2d, scratch: &mut ContactScratch) {
        let ContactScratch {
            samples,
            manifold_geom,
            active_forces,
            ..
        } = scratch;
        samples.clear();
        manifold_geom.clear();
        active_forces.clear();
        let ppm = self.pixels_per_meter;

        // Snapshot contact geometry (all non-sensor manifolds) for ContactEvent2d, and accumulate
        // awake-only solved impulses/vector forces for ImpactEvent2d / ContactForceEvent2d.
        world.visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let (a, b, sign) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb, 1.0)
            } else {
                (eb, ea, -1.0)
            };
            let normal = from_bx_vec2(m.normal) * sign;
            let mut manifold_n = 0.0f32;
            let mut manifold_max_n = 0.0f32;
            let mut manifold_t = 0.0f32;
            let mut best_point = Vec2::ZERO;
            let mut best_pen = 0.0f32;
            for p in m.points() {
                let pen = (-p.separation).max(0.0) * ppm;
                let n_imp = p.normal_impulse * ppm;
                let t_imp = p.tangent_impulse.abs() * ppm;
                manifold_n += n_imp;
                manifold_t += t_imp;
                if n_imp >= manifold_max_n {
                    manifold_max_n = n_imp;
                    best_point = from_bx_vec2(p.point) * ppm;
                    best_pen = best_pen.max(pen);
                }
            }
            if !m.points().is_empty() && best_point == Vec2::ZERO {
                best_point = from_bx_vec2(m.points()[0].point) * ppm;
            }
            // Exclude sleeping / non-participating cached manifolds from current-step forces.
            let awake_a = self.bodies.get(&ea).is_some_and(|e| {
                e.motion != RigidBodyMode::Static && world.is_body_awake(e.body_id).unwrap_or(false)
            });
            let awake_b = self.bodies.get(&eb).is_some_and(|e| {
                e.motion != RigidBodyMode::Static && world.is_body_awake(e.body_id).unwrap_or(false)
            });

            samples.push(ManifoldSample {
                pair: (a, b),
                parts: self.manifold_parts(sa, sb, a == ea),
                point: best_point,
                normal,
                penetration: best_pen,
                normal_sum: manifold_n,
                peak: manifold_max_n,
                tangent_sum: manifold_t,
                awake: awake_a || awake_b,
            });
        });
        // Stable part order resolves equal penetration and peak impulses, and fixes floating-point addition order.
        samples.sort_unstable_by_key(|s| (s.pair, s.parts));
        for &ManifoldSample {
            pair: (a, b),
            point: best_point,
            normal,
            penetration: best_pen,
            normal_sum: manifold_n,
            peak: manifold_max_n,
            tangent_sum: manifold_t,
            awake,
            ..
        } in samples.iter()
        {
            manifold_geom
                .entry((a, b))
                .and_modify(|geom| {
                    if best_pen > geom.2 {
                        geom.0 = best_point;
                        geom.1 = normal;
                        geom.2 = best_pen;
                    }
                })
                .or_insert((best_point, normal, best_pen));

            if !awake {
                continue;
            }
            let entry = active_forces.entry((a, b)).or_insert(PairForceAccum2d {
                point: best_point,
                strongest_normal: normal,
                force_vec: Vec2::ZERO,
                total_n: 0.0,
                max_n: 0.0,
                total_t: 0.0,
            });
            if manifold_max_n > entry.max_n {
                entry.point = best_point;
                entry.strongest_normal = normal;
                entry.max_n = manifold_max_n;
            }
            entry.force_vec += normal * manifold_n;
            entry.total_n += manifold_n;
            entry.total_t += manifold_t;
        }
    }

    fn process_native_contact_events(&mut self, world: &World2d, scratch: &mut ContactScratch) {
        let ppm = self.pixels_per_meter;
        let ContactScratch {
            manifold_geom,
            active_forces,
            ..
        } = scratch;
        for ev in &world.events().contacts {
            let (Some(&ea), Some(&eb)) = (
                self.body_entities.get(&ev.body_a),
                self.body_entities.get(&ev.body_b),
            ) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            let (a, b) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let shape_pair = canonical_shape_pair_2d(ev.shape_a, ev.shape_b);
            let (point, normal, penetration) =
                manifold_geom.get(&(a, b)).copied().unwrap_or_else(|| {
                    let pa = world
                        .body_transform(ev.body_a)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    let pb = world
                        .body_transform(ev.body_b)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
                });
            match ev.kind {
                ContactEventKind::Begin => {
                    if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                        continue;
                    }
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
                    // A pending solver End must not retire the newly probed kinematic pair.
                    if self.kinematic_solid_pair(a, b) {
                        continue;
                    }
                    // Track End by recorded active solid shape-pair rather than current sensor flag
                    // so solid-to-sensor switches never lose their closing transition, and partial
                    // compound sub-shape separation never prematurely ends the entity contact.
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
                ContactEventKind::Hit { normal_impulse, .. } => {
                    if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                        continue;
                    }
                    // `baryx-2d` reports `Hit.normal_impulse` as the peak substep-summed impact
                    // impulse while `visit_contact_manifolds` retains the final substep's impulse;
                    // promote the pair's vector impulse when a high-speed bounce exceeds it.
                    let scaled_imp = normal_impulse * ppm;
                    if scaled_imp > 0.0
                        && let Some(entry) = active_forces.get_mut(&(a, b))
                        && scaled_imp > entry.total_n
                    {
                        if entry.total_n > 0.0 {
                            let ratio = scaled_imp / entry.total_n;
                            entry.force_vec *= ratio;
                            if (entry.total_n - entry.max_n).abs() > 1.0e-6 {
                                entry.max_n *= ratio;
                            } else {
                                entry.max_n = scaled_imp;
                            }
                        } else {
                            entry.force_vec = entry.strongest_normal * scaled_imp;
                            entry.max_n = scaled_imp;
                        }
                        entry.total_n = scaled_imp;
                    }
                }
            }
        }
    }

    fn process_native_sensor_events(&mut self, world: &World2d) {
        let ppm = self.pixels_per_meter;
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
            let (a, b) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let shape_pair = canonical_shape_pair_2d(ev.sensor_shape, ev.visitor_shape);
            if ev.entered {
                if !self.active_shape_pairs.begin_pair(a, b, true, shape_pair) {
                    continue;
                }
                let (mut point, mut normal, mut penetration) = {
                    let pa = world
                        .body_transform(ev.sensor_body)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    let pb = world
                        .body_transform(ev.visitor_body)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
                };
                if let (Some(sa_desc), Some(sb_desc), Some(tfa), Some(tfb)) = (
                    world.shape(ev.sensor_shape),
                    world.shape(ev.visitor_shape),
                    world.body_transform(ev.sensor_body),
                    world.body_transform(ev.visitor_body),
                ) {
                    let m = collide_shapes_2d(
                        &sa_desc.shape,
                        compose_tf2(tfa, sa_desc.local_transform),
                        &sb_desc.shape,
                        compose_tf2(tfb, sb_desc.local_transform),
                        0.0,
                    );
                    if let Some(best) = m
                        .points()
                        .iter()
                        .min_by(|x, y| x.separation.total_cmp(&y.separation))
                    {
                        let sign = if a == ea { 1.0 } else { -1.0 };
                        point = from_bx_vec2(best.point) * ppm;
                        normal = from_bx_vec2(m.normal) * sign;
                        penetration = (-best.separation).max(0.0) * ppm;
                    }
                }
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
            } else if self.active_shape_pairs.end_pair(a, b, true, &shape_pair) {
                let pa = world
                    .body_transform(ev.sensor_body)
                    .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                let pb = world
                    .body_transform(ev.visitor_body)
                    .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                let pair = ContactPair {
                    a,
                    b,
                    point: (pa + pb) * 0.5,
                    normal: Vec2::ZERO,
                    penetration: 0.0,
                    is_sensor: true,
                };
                self.pending_rebase_contacts
                    .extend(self.active_contacts.transition(pair, false));
            }
        }
    }

    fn emit_ordered_contact_and_force_events(
        &mut self,
        dt: f32,
        scratch: &mut ContactScratch,
        messages: &mut PhysicsMessages2d<'_>,
    ) {
        let mut transitions = std::mem::take(&mut self.pending_rebase_contacts);
        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.body_order_key(entity)
            });
        messages.write_contacts(ordered_transitions);
        self.pending_rebase_contacts = transitions;

        // Emit ImpactEvent2d & ContactForceEvent2d for active awake solved solid manifolds.
        if dt > 0.0 {
            let force_pairs = &mut scratch.force_pairs;
            force_pairs.clear();
            force_pairs.extend(scratch.active_forces.drain());
            force_pairs.sort_unstable_by_key(|&((a, b), _)| {
                (self.body_order_key(a), self.body_order_key(b))
            });
            for ((a, b), accum) in force_pairs.drain(..) {
                if accum.max_n > 0.0 {
                    messages.impacts.write(ImpactEvent2d {
                        a,
                        b,
                        point: accum.point,
                        normal: accum.strongest_normal,
                        total_normal_impulse: accum.total_n,
                        max_normal_impulse: accum.max_n,
                        total_tangent_impulse: accum.total_t,
                    });
                }
                if accum.total_n > 0.0 {
                    let total_force = accum.force_vec / dt;
                    let total_mag = accum.total_n / dt;
                    let max_mag = accum.max_n / dt;
                    messages.forces.write(ContactForceEvent2d {
                        a,
                        b,
                        total_force,
                        total_force_magnitude: total_mag,
                        max_force_direction: accum.strongest_normal,
                        max_force_magnitude: max_mag,
                    });
                }
            }
        }
    }
}

impl BaryxWorld2d {
    pub(super) fn pair_groups_and_joints_allow(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.state.bodies.get(&a), self.state.bodies.get(&b)) else {
            return false;
        };
        if ea.parked || eb.parked {
            return false;
        }
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        if (ca.groups.memberships.0 & cb.groups.filters.0) == 0
            || (cb.groups.memberships.0 & ca.groups.filters.0) == 0
        {
            return false;
        }
        let is_sensor = ca.sensor || cb.sensor;
        if !is_sensor {
            let disabled_by_joint = self.state.joints.values().any(|j| {
                !j.spec.contacts_enabled
                    && ((j.spec.first == a && j.spec.second == b)
                        || (j.spec.first == b && j.spec.second == a))
            });
            if disabled_by_joint {
                return false;
            }
            if self.state.solver_passages.contains(&(a, b))
                || self.state.solver_passages.contains(&(b, a))
                || self
                    .state
                    .one_way_passages
                    .get(&a)
                    .is_some_and(|m| m.contains_key(&b))
                || self
                    .state
                    .one_way_passages
                    .get(&b)
                    .is_some_and(|m| m.contains_key(&a))
            {
                return false;
            }
        }
        true
    }

    fn one_way_shape(&self, entity: Entity, id: ShapeId) -> Option<OneWayShape> {
        let entry = self.state.bodies.get(&entity)?;
        let world = self.storage.world();
        let tf = world.body_transform(entry.body_id)?;
        let desc = world.shape(id)?;
        Some((
            entity,
            tf,
            compose_tf2(tf, desc.local_transform),
            desc.shape,
            entry.collider.as_ref()?.one_way,
        ))
    }

    fn visit_pair_geometry(
        &self,
        a: Entity,
        b: Entity,
        slop: f32,
        mut visit: impl FnMut(ShapeId, ShapeId, &baryx_2d::geom::Manifold2d),
    ) {
        let (Some(ea), Some(eb)) = (self.state.bodies.get(&a), self.state.bodies.get(&b)) else {
            return;
        };
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return;
        };
        let (Some(tfa), Some(tfb)) = (
            self.storage.world().body_transform(ea.body_id),
            self.storage.world().body_transform(eb.body_id),
        ) else {
            return;
        };
        for ma in &ca.shapes {
            let Some(da) = self.storage.world().shape(ma.id) else {
                continue;
            };
            let wa = compose_tf2(tfa, da.local_transform);
            for mb in &cb.shapes {
                let Some(db) = self.storage.world().shape(mb.id) else {
                    continue;
                };
                let wb = compose_tf2(tfb, db.local_transform);
                let mut m = collide_shapes_2d(&da.shape, wa, &db.shape, wb, slop);
                if m.points().is_empty() {
                    continue;
                }
                // Match the native visitor's body-local anchors for compound shapes.
                for point in m.points_mut() {
                    point.local_anchor_a =
                        da.local_transform.p + da.local_transform.q.rotate(point.local_anchor_a);
                    point.local_anchor_b =
                        db.local_transform.p + db.local_transform.q.rotate(point.local_anchor_b);
                }
                visit(ma.id, mb.id, &m);
            }
        }
    }

    pub(super) fn collide_entity_pair(
        &self,
        a: Entity,
        b: Entity,
        is_sensor: bool,
        ignored: &BTreeSet<(Entity, Entity)>,
    ) -> Option<(ContactPair<Vec2>, Vec<ShapePairKey2d>)> {
        let slop = if is_sensor {
            0.0
        } else {
            self.storage.world().config().linear_slop
        };
        let ppm = self.state.pixels_per_meter;
        let mut shape_pairs = Vec::new();
        let mut best: Option<(Vec2, Vec2, f32)> = None;
        let one_way = !is_sensor && (self.is_one_way_entity(a) || self.is_one_way_entity(b));
        let active = self.state.active_shape_pairs.pairs(a, b, false);
        self.visit_pair_geometry(a, b, slop, |sa, sb, m| {
            if one_way {
                let (Some(first), Some(second)) =
                    (self.one_way_shape(a, sa), self.one_way_shape(b, sb))
                else {
                    return;
                };
                let pair = ContactContext2d {
                    a: (sa, self.state.bodies[&a].body_id),
                    b: (sb, self.state.bodies[&b].body_id),
                    normal: m.normal,
                    continuous: false,
                };
                // The active shape pair is the supplement's supported latch. Its lifetime
                // follows the contact through origin shifts and checkpoint restores.
                let supported =
                    active.is_some_and(|pairs| pairs.contains(&canonical_shape_pair_2d(sa, sb)));
                let mut latch = if supported { 3 } else { 0 };
                if BaryxOneWayHooks::suppresses(
                    pair,
                    [&first, &second],
                    &mut latch,
                    false,
                    self.inv_ppm(),
                    ignored,
                    |body, point| {
                        self.body_velocity_at_point_2d(body, point)
                            .unwrap_or_default()
                    },
                ) {
                    return;
                }
            }
            if let Some(deepest) = m
                .points()
                .iter()
                .filter(|p| p.separation <= slop)
                .min_by(|x, y| x.separation.total_cmp(&y.separation))
            {
                shape_pairs.push(canonical_shape_pair_2d(sa, sb));
                let point = from_bx_vec2(deepest.point) * ppm;
                let normal = from_bx_vec2(m.normal);
                let penetration = (-deepest.separation).max(0.0) * ppm;
                if best.is_none_or(|(_, _, prev)| penetration > prev) {
                    best = Some((point, normal, penetration));
                }
            }
        });
        best.map(|(point, normal, penetration)| {
            (
                ContactPair {
                    a,
                    b,
                    point,
                    normal,
                    penetration,
                    is_sensor,
                },
                shape_pairs,
            )
        })
    }
}
