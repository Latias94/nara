use super::one_way::OneWayShape;
use super::*;
use nara_physics::{canonical_entity_pair, prefer_contact};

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
    deepest_point: Vec2,
    normal: Vec2,
    penetration: f32,
    normal_sum: f32,
    peak: f32,
    tangent_sum: f32,
    awake: bool,
}

impl ManifoldSample {
    fn from_manifold(
        pair: (Entity, Entity),
        parts: (u32, u32),
        manifold: &baryx_2d::geom::Manifold2d,
        normal: Vec2,
        ppm: f32,
    ) -> Option<Self> {
        let mut point: Option<Vec2> = None;
        let mut deepest_point = Vec2::ZERO;
        let mut penetration = 0.0f32;
        let mut normal_sum = 0.;
        let mut tangent_sum = 0.;
        let mut peak = 0.;
        for p in manifold.points() {
            let world_point = from_bx_vec2(p.point) * ppm;
            let depth = (-p.separation * ppm).max(0.);
            if point.is_none()
                || prefer_contact(
                    (depth, world_point.to_array()),
                    (penetration, deepest_point.to_array()),
                )
            {
                penetration = depth;
                deepest_point = world_point;
            }
            let impulse = p.normal_impulse * ppm;
            normal_sum += impulse;
            tangent_sum += p.tangent_impulse.abs() * ppm;
            if point.is_none_or(|prev| {
                prefer_contact((impulse, world_point.to_array()), (peak, prev.to_array()))
            }) {
                peak = impulse;
                point = Some(world_point);
            }
        }
        Some(Self {
            pair,
            parts,
            point: point?,
            deepest_point,
            normal,
            penetration,
            normal_sum,
            peak,
            tangent_sum,
            awake: false,
        })
    }

    fn include_hit(&mut self, impulse: f32) {
        self.awake = true;
        if impulse > self.normal_sum {
            self.peak = if self.normal_sum > 0. {
                impulse * (self.peak / self.normal_sum)
            } else {
                impulse
            };
            self.normal_sum = impulse;
        }
    }
}

#[derive(Default)]
pub(super) struct ContactScratch {
    pub(super) retiring: EntityHashSet,
    samples: Vec<ManifoldSample>,
    sample_by_shape: HashMap<ShapePairKey2d, usize>,
    force_pairs: Vec<((Entity, Entity), PairForceAccum2d)>,
    manifold_geom: HashMap<(Entity, Entity), (Vec2, Vec2, f32)>,
    active_forces: HashMap<(Entity, Entity), PairForceAccum2d>,
}

// Baryx can use its first argument as the numerical origin. Keep the lookup
// key independent from this order, even for bodies without authored IDs.
fn reverse_query(a: &BaryxBodyEntry, ta: Transform2, b: &BaryxBodyEntry, tb: Transform2) -> bool {
    let pose_key = |tf: Transform2| [tf.p.x, tf.p.y, tf.q.cos, tf.q.sin].map(f32::to_bits);
    let authored = |entry: &BaryxBodyEntry| match entry.order.0 {
        EntityOrderKey::Authored(id) => Some(id),
        EntityOrderKey::Runtime(_) => None,
    };
    // Only coincident, otherwise indistinguishable bodies need the geometry bytes.
    let geometry = |entry: &BaryxBodyEntry| {
        let mut out = FixedBytes::new(&|_| None);
        if let Some(col) = &entry.collider {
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

impl BaryxWorld2d {
    pub(super) fn flush_contact_retirements(&mut self) {
        let retiring = &mut self.scratch.contacts.retiring;
        self.state.active_contacts.retire_entities(
            retiring,
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        retiring.clear();
    }

    pub(super) fn is_sensor_entity(&self, e: Entity) -> bool {
        self.state.is_sensor_entity(e)
    }

    pub(crate) fn contact_manifolds(
        &self,
        first: Entity,
        second: Entity,
    ) -> Vec<ContactManifold<Vec2>> {
        if self.is_sensor_entity(first)
            || self.is_sensor_entity(second)
            || self.state.joint_disables_contacts(first, second)
        {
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
                self.state.visit_pair_geometry(
                    self.storage.world(),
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
                contacts.push(pair.ordered_by(|e| self.body_order_key(e)));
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
        self.state.collect_manifold_telemetry(world, scratch, hits);
        self.state.process_native_contact_events(world, scratch);
        self.state.process_native_sensor_events(world);
        self.state
            .emit_ordered_contact_and_force_events(dt, scratch, messages);
    }
}

fn include_manifold(
    best: &mut Option<(Vec2, Vec2, f32)>,
    manifold: &baryx_2d::geom::Manifold2d,
    slop: f32,
    ppm: f32,
) -> bool {
    let mut touching = false;
    for p in manifold.points().iter().filter(|p| p.separation <= slop) {
        touching = true;
        let point = from_bx_vec2(p.point) * ppm;
        let depth = (-p.separation).max(0.) * ppm;
        if best.is_none_or(|(prev, _, pen)| {
            prefer_contact((depth, point.to_array()), (pen, prev.to_array()))
        }) {
            *best = Some((point, from_bx_vec2(manifold.normal), depth));
        }
    }
    touching
}

impl BaryxWorldState2d {
    fn visit_pair_geometry(
        &self,
        world: &World2d,
        a: Entity,
        b: Entity,
        slop: f32,
        mut visit: impl FnMut(ShapeId, ShapeId, &baryx_2d::geom::Manifold2d),
    ) {
        let (Some(ea), Some(eb)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return;
        };
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return;
        };
        let (Some(tfa), Some(tfb)) = (
            world.body_transform(ea.body_id),
            world.body_transform(eb.body_id),
        ) else {
            return;
        };
        let reverse = reverse_query(ea, tfa, eb, tfb);
        let (ca, tfa, cb, tfb) = if reverse {
            (cb, tfb, ca, tfa)
        } else {
            (ca, tfa, cb, tfb)
        };
        for ma in &ca.shapes {
            let Some(da) = world.shape(ma.id) else {
                continue;
            };
            let wa = compose_tf2(tfa, da.local_transform);
            for mb in &cb.shapes {
                let Some(db) = world.shape(mb.id) else {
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
                if reverse {
                    visit(mb.id, ma.id, &m.flip());
                } else {
                    visit(ma.id, mb.id, &m);
                }
            }
        }
    }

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

    // Hit carries impulse and speed only. When no manifold survived the last
    // substep, use closest surface witnesses instead of the two body origins.
    fn separated_hit_geometry(
        &self,
        world: &World2d,
        (a, b): (Entity, Entity),
        (sa, sb): (ShapeId, ShapeId),
    ) -> Option<(Vec2, Vec2)> {
        let fixture = |entity, shape| {
            let desc = world.shape(shape)?;
            let tf = world.body_transform(self.bodies.get(&entity)?.body_id)?;
            Some((desc.shape, compose_tf2(tf, desc.local_transform)))
        };
        let (first, ta) = fixture(a, sa)?;
        let (second, tb) = fixture(b, sb)?;
        let reverse = reverse_query(&self.bodies[&a], ta, &self.bodies[&b], tb);
        let (first, ta, second, tb) = if reverse {
            (second, tb, first, ta)
        } else {
            (first, ta, second, tb)
        };
        let closest = baryx_2d::geom::closest_points_2d(&first, ta, &second, tb);
        let (pa, pb) = closest.map_or((ta.p, tb.p), |p| (p.point_a, p.point_b));
        let normal = from_bx_vec2(pb - pa)
            .try_normalize()
            .unwrap_or_else(|| from_bx_vec2(tb.p - ta.p).normalize_or_zero());
        Some((
            from_bx_vec2(pa * 0.5 + pb * 0.5) * self.pixels_per_meter,
            if reverse { -normal } else { normal },
        ))
    }

    fn collect_manifold_telemetry(
        &self,
        world: &World2d,
        scratch: &mut ContactScratch,
        hits: impl Iterator<Item = (ShapeId, ShapeId, f32)>,
    ) {
        let ContactScratch {
            samples,
            sample_by_shape,
            manifold_geom,
            active_forces,
            ..
        } = scratch;
        samples.clear();
        sample_by_shape.clear();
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
            if self.is_sensor_entity(ea)
                || self.is_sensor_entity(eb)
                || self.joint_disables_contacts(ea, eb)
            {
                return;
            }
            let (a, b) = canonical_entity_pair(ea, eb);
            let sign = if a == ea { 1.0 } else { -1.0 };
            let normal = from_bx_vec2(m.normal) * sign;
            let Some(mut sample) = ManifoldSample::from_manifold(
                (a, b),
                self.manifold_parts(sa, sb, a == ea),
                m,
                normal,
                ppm,
            ) else {
                return;
            };
            // Exclude sleeping / non-participating cached manifolds from current-step forces.
            let awake_a = self.bodies.get(&ea).is_some_and(|e| {
                e.motion != RigidBodyMode::Static && world.is_body_awake(e.body_id).unwrap_or(false)
            });
            let awake_b = self.bodies.get(&eb).is_some_and(|e| {
                e.motion != RigidBodyMode::Static && world.is_body_awake(e.body_id).unwrap_or(false)
            });

            sample.awake = awake_a || awake_b;
            sample_by_shape.insert(canonical_shape_pair_2d(sa, sb), samples.len());
            samples.push(sample);
        });
        // A hit spans all substeps. Merge it into its own fixture's final sample
        // before reducing a compound, so unrelated impulses are never rescaled.
        for (shape_a, shape_b, normal_impulse) in hits {
            let impulse = normal_impulse * ppm;
            if !positive_finite(impulse) {
                continue;
            }
            let key = canonical_shape_pair_2d(shape_a, shape_b);
            if let Some(&index) = sample_by_shape.get(&key) {
                samples[index].include_hit(impulse);
                continue;
            }
            let (Some(&ea), Some(&eb)) = (
                self.shape_entities.get(&shape_a),
                self.shape_entities.get(&shape_b),
            ) else {
                continue;
            };
            if ea == eb
                || self.is_sensor_entity(ea)
                || self.is_sensor_entity(eb)
                || self.joint_disables_contacts(ea, eb)
            {
                continue;
            }
            let (a, b) = canonical_entity_pair(ea, eb);
            let (sa, sb) = if ea == a {
                (shape_a, shape_b)
            } else {
                (shape_b, shape_a)
            };
            let Some((point, normal)) = self.separated_hit_geometry(world, (a, b), (sa, sb)) else {
                continue;
            };
            sample_by_shape.insert(key, samples.len());
            samples.push(ManifoldSample {
                pair: (a, b),
                parts: self.manifold_parts(sa, sb, true),
                point,
                deepest_point: point,
                normal,
                penetration: 0.,
                normal_sum: impulse,
                peak: impulse,
                tangent_sum: 0.,
                awake: true,
            });
        }
        // Direct part indices before sorting so runtime IDs cannot change summation order.
        for sample in samples.iter_mut() {
            let (a, b) = sample.pair;
            let (ea, eb) = (&self.bodies[&a], &self.bodies[&b]);
            if sample.parts.0 != sample.parts.1
                && let (Some(ta), Some(tb)) = (
                    world.body_transform(ea.body_id),
                    world.body_transform(eb.body_id),
                )
                && reverse_query(ea, ta, eb, tb)
            {
                sample.parts = (sample.parts.1, sample.parts.0);
            }
        }
        samples.sort_by_key(|s| (s.pair, s.parts));
        for &ManifoldSample {
            pair: (a, b),
            point: best_point,
            deepest_point,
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
                    if prefer_contact(
                        (best_pen, deepest_point.to_array()),
                        (geom.2, geom.0.to_array()),
                    ) {
                        geom.0 = deepest_point;
                        geom.1 = normal;
                        geom.2 = best_pen;
                    }
                })
                .or_insert((deepest_point, normal, best_pen));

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

    fn process_native_contact_events(&mut self, world: &World2d, scratch: &ContactScratch) {
        let ppm = self.pixels_per_meter;
        let manifold_geom = &scratch.manifold_geom;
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
                    if self.is_sensor_entity(ea)
                        || self.is_sensor_entity(eb)
                        || self.joint_disables_contacts(ea, eb)
                    {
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
                ContactEventKind::Hit { .. } => {} // Already reduced per fixture.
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
            let (a, b) = canonical_entity_pair(ea, eb);
            let shape_pair = canonical_shape_pair_2d(ev.sensor_shape, ev.visitor_shape);
            if ev.entered {
                if !self.active_shape_pairs.begin_pair(a, b, true, shape_pair) {
                    continue;
                }
                // The first native sensor event may describe either part of a compound.
                let mut best = None;
                self.visit_pair_geometry(world, a, b, 0., |_, _, m| {
                    include_manifold(&mut best, m, 0., ppm);
                });
                let (point, normal, penetration) = best.unwrap_or_else(|| {
                    let pa = world
                        .body_transform(ev.sensor_body)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    let pb = world
                        .body_transform(ev.visitor_body)
                        .map_or(Vec2::ZERO, |t| from_bx_vec2(t.p) * ppm);
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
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
            force_pairs.extend(scratch.active_forces.drain().map(|((a, b), mut sample)| {
                if self.body_order_key(a) > self.body_order_key(b) {
                    sample.strongest_normal = -sample.strongest_normal;
                    sample.force_vec = -sample.force_vec;
                    ((b, a), sample)
                } else {
                    ((a, b), sample)
                }
            }));
            force_pairs
                .sort_by_key(|&((a, b), _)| (self.body_order_key(a), self.body_order_key(b), a, b));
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
        if !ca.groups.interacts_with(cb.groups) {
            return false;
        }
        let is_sensor = ca.sensor || cb.sensor;
        if !is_sensor {
            if self.state.joint_disables_contacts(a, b) {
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

    pub(super) fn collide_entity_pair(
        &self,
        a: Entity,
        b: Entity,
        is_sensor: bool,
        ignored: &impl Fn(Entity, Entity) -> bool,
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
        self.state
            .visit_pair_geometry(self.storage.world(), a, b, slop, |sa, sb, m| {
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
                    let supported = active
                        .is_some_and(|pairs| pairs.contains(&canonical_shape_pair_2d(sa, sb)));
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
                if include_manifold(&mut best, m, slop, ppm) {
                    shape_pairs.push(canonical_shape_pair_2d(sa, sb));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, PhysicsWorld2d, RigidBody2d};

    #[test]
    fn manifold_peak_at_origin_and_deepest_penetration_are_independent() {
        let mut manifold = baryx_2d::geom::Manifold2d {
            point_count: 2,
            ..Default::default()
        };
        manifold.points[0].point = BxVec2::X;
        manifold.points[0].normal_impulse = 1.;
        manifold.points[0].separation = -0.4;
        manifold.points[1].point = BxVec2::ZERO;
        manifold.points[1].normal_impulse = 3.;
        manifold.points[1].separation = -0.1;
        for _ in 0..2 {
            let sample = ManifoldSample::from_manifold(
                (Entity::PLACEHOLDER, Entity::PLACEHOLDER),
                (0, 0),
                &manifold,
                Vec2::Y,
                10.,
            )
            .unwrap();
            assert_eq!(sample.point, Vec2::ZERO);
            assert_eq!(sample.deepest_point, Vec2::X * 10.);
            assert_eq!(sample.peak, 30.);
            assert_eq!(sample.penetration, 4.);
            assert_eq!(sample.normal_sum, 40.);
            manifold.points.swap(0, 1);
        }
    }

    #[test]
    fn hit_without_a_final_manifold_still_produces_a_force_sample() {
        let mut app = nara_app::App::new();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let a = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
            ))
            .id();
        let b = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(2., 0.),
            ))
            .id();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let physics = app
            .world()
            .resource::<PhysicsWorld2d>()
            .inner
            .as_baryx()
            .expect("expected Baryx");
        let state = &physics.state;
        let shape = |e: Entity| state.bodies[&e].collider.as_ref().unwrap().shapes[0].id;
        let world = physics.storage.world();
        assert_eq!(world.manifold_count(shape(a), shape(b)), 0);
        let mut scratch = ContactScratch::default();
        state.collect_manifold_telemetry(
            world,
            &mut scratch,
            std::iter::once((shape(b), shape(a), 7.)),
        );
        assert_eq!(scratch.active_forces.len(), 1);
        let (&(first, second), force) = scratch.active_forces.iter().next().unwrap();
        let normal = if first == a {
            assert_eq!(second, b);
            Vec2::X
        } else {
            assert_eq!((first, second), (b, a));
            -Vec2::X
        };
        assert_eq!(force.total_n, 7.);
        assert_eq!(force.max_n, 7.);
        assert_eq!(force.strongest_normal, normal);
        assert_eq!(force.force_vec, normal * 7.);
        assert_eq!(force.point, Vec2::X);
        assert!(state.active_contacts.values().next().is_none());
    }
}
