use super::*;

impl ManifoldSample {
    fn sort_key(&self, reverse: bool) -> impl Ord + use<> {
        use nara_physics::canon_f32_bits;
        let normal = if reverse { -self.normal } else { self.normal };
        (
            canonical_shape_pair(self.shapes.0, self.shapes.1),
            normal.to_array().map(canon_f32_bits),
            self.best_point.to_array().map(canon_f32_bits),
            [self.m_max_n, self.m_total_n, self.m_total_t, self.best_pen].map(canon_f32_bits),
            self.deepest_point.to_array().map(canon_f32_bits),
        )
    }
}

impl PairTelemetry3d {
    pub(super) fn accumulate(&mut self, sample: ManifoldSample) {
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

    pub(super) fn merge(&mut self, other: Self) {
        if (self.deepest.is_none() && self.max_n == 0.)
            || prefer_contact(
                (other.max_n, other.best_point.to_array()),
                (self.max_n, self.best_point.to_array()),
            )
        {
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
    pub(super) fn resolve_hit(&mut self) {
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

impl BaryxWorld3d {
    pub(super) fn collect_manifold_telemetry(&self, scratch: &mut ContactScratch) {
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
                if best_point.is_none_or(|prev: Vec3| {
                    prefer_contact(
                        (imp, from_bx_vec3(p.point).to_array()),
                        (m_max_n, prev.to_array()),
                    )
                }) {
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
            m.sort_key(self.entity_order(a) > self.entity_order(b))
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
}
impl BaryxWorldState3d {
    pub(super) fn shape_telemetry(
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

    pub(super) fn reduce_telemetry(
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
}

#[test]
fn manifold_key_is_stable_across_direction_signed_zero_and_nan_payloads() {
    let mut sample = ManifoldSample {
        pair: (Entity::PLACEHOLDER, Entity::PLACEHOLDER),
        shapes: (ShapeId::from_raw(1, 1), ShapeId::from_raw(2, 1)),
        normal: Vec3::X,
        best_point: Vec3::Y,
        deepest_point: Vec3::Z,
        best_pen: 0.,
        m_max_n: 0.,
        m_total_n: 0.,
        m_total_t: f32::NAN,
    };
    let key = sample.sort_key(false);
    sample.shapes = (sample.shapes.1, sample.shapes.0);
    sample.normal = -sample.normal;
    sample.best_pen = -0.;
    sample.m_max_n = -0.;
    sample.m_total_n = -0.;
    sample.m_total_t = f32::from_bits(0x7fc0_0001);
    assert!(key == sample.sort_key(true));
    sample.m_total_n = 1.;
    assert!(key != sample.sort_key(true));
}
