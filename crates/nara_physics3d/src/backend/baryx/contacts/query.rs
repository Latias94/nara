use super::*;

impl BaryxWorld3d {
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

    pub(in crate::backend::baryx) fn is_sensor_entity(&self, entity: Entity) -> bool {
        self.state
            .bodies
            .get(&entity)
            .and_then(|b| b.collider.as_ref())
            .is_some_and(|c| c.sensor)
    }
}
