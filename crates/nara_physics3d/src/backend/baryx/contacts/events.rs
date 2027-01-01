use super::*;

impl BaryxWorldState3d {
    pub(super) fn process_native_contact_events(
        &mut self,
        world: &World3d,
        scratch: &mut ContactScratch,
    ) {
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

    pub(super) fn reconcile_kinematic_solid_contacts(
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

    pub(super) fn process_native_sensor_events(&mut self, world: &World3d) {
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
