use super::*;

impl BaryxWorld3d {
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

    pub(in crate::backend::baryx) fn collect_solid_contacts(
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

    pub(in crate::backend::baryx) fn collect_sensor_overlaps(&mut self) -> OverlapMap {
        let mut pairs = HashMap::new();
        if self.state.sensor_entities.is_empty() {
            return pairs;
        }
        let mut query = std::mem::take(&mut self.scratch.overlaps);
        for &entity in &self.state.sensor_entities {
            let Some(entry) = self.state.bodies.get(&entity) else {
                continue;
            };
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
}
