use super::query::{include_manifold, reverse_query};
use super::*;

impl ManifoldSample {
    pub(super) fn from_manifold(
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

    pub(super) fn include_hit(&mut self, impulse: f32) {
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

impl BaryxWorld2d {
    pub(in crate::backend::baryx) fn publish_events(
        &mut self,
        dt: f32,
        messages: &mut PhysicsMessages2d<'_>,
    ) {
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

impl BaryxWorldState2d {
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

    pub(super) fn collect_manifold_telemetry(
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
                if let Some(event) = accum.force_event(a, b, dt) {
                    messages.forces.write(event);
                }
            }
        }
    }
}

impl PairForceAccum2d {
    pub(super) fn force_event(self, a: Entity, b: Entity, dt: f32) -> Option<ContactForceEvent2d> {
        let total_force = self.force_vec / dt;
        let total_force_magnitude = self.total_n / dt;
        let max_force_magnitude = self.max_n / dt;
        (self.total_n > 0.0
            && total_force.is_finite()
            && total_force_magnitude.is_finite()
            && max_force_magnitude.is_finite())
        .then_some(ContactForceEvent2d {
            a,
            b,
            total_force,
            total_force_magnitude,
            max_force_direction: self.strongest_normal,
            max_force_magnitude,
        })
    }
}
