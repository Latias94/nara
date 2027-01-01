use super::*;

// Baryx can use its first argument as the numerical origin. Keep the lookup
// key independent from this order, even for bodies without authored IDs.
pub(super) fn reverse_query(
    a: &BaryxBodyEntry,
    ta: Transform2,
    b: &BaryxBodyEntry,
    tb: Transform2,
) -> bool {
    let pose_key =
        |tf: Transform2| [tf.p.x, tf.p.y, tf.q.cos, tf.q.sin].map(nara_physics::canon_f32_bits);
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
    pub(in crate::backend::baryx) fn is_sensor_entity(&self, e: Entity) -> bool {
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
}

pub(super) fn include_manifold(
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
    pub(super) fn visit_pair_geometry(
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
    pub(in crate::backend::baryx) fn kinematic_solid_pair(&self, a: Entity, b: Entity) -> bool {
        let (Some(a), Some(b)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        contact_source(a.motion, b.motion, false) == Some(ContactSource::Kinematic)
    }

    pub(super) fn manifold_parts(&self, sa: ShapeId, sb: ShapeId, forward: bool) -> (u32, u32) {
        let (a, b) = (self.shape_part_index(sa), self.shape_part_index(sb));
        if forward { (a, b) } else { (b, a) }
    }
}

impl BaryxWorld2d {
    pub(in crate::backend::baryx) fn pair_groups_and_joints_allow(
        &self,
        a: Entity,
        b: Entity,
    ) -> bool {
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

    pub(in crate::backend::baryx) fn collide_entity_pair(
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
