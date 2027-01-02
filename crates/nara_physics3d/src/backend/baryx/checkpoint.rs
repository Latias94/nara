use super::*;
use nara_physics::contacts::ContactPartKey;

/// Snapshot captured for [`crate::PhysicsCheckpoint3d`] when running on Baryx 3D.
pub(crate) struct BaryxCheckpoint3d {
    pub(super) binary_state: Vec<u8>,
    pub(super) limits: BinaryLimits,
    expected_digest: [u8; 32],
    state: BaryxWorldState3d,
}

impl BaryxWorld3d {
    pub(crate) fn preflight_plain_checkpoint(&self) -> Result<(), PhysicsError3d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        Ok(())
    }

    pub(crate) fn try_capture_checkpoint(&self) -> Result<BaryxCheckpoint3d, PhysicsError3d> {
        self.preflight_plain_checkpoint()?;
        let binary_state = self
            .encode_binary_state()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        let expected_digest = self
            .state_digest()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        Ok(BaryxCheckpoint3d {
            limits: self.checkpoint_binary_limits(&binary_state)?,
            binary_state,
            expected_digest,
            state: self.state.clone(),
        })
    }

    fn checkpoint_binary_limits(&self, bytes: &[u8]) -> Result<BinaryLimits, PhysicsError3d> {
        // Preserve the full legal terrain envelope for a single 4096 x 4096 cell field.
        self.mounted_limits(
            bytes,
            BinaryLimits {
                max_vertices: 4097 * 4097,
                max_triangles: 4096 * 4096 * 2,
                ..Default::default()
            },
        )
    }

    pub(super) fn mounted_limits(
        &self,
        bytes: &[u8],
        mut limits: BinaryLimits,
    ) -> Result<BinaryLimits, PhysicsError3d> {
        // Capture trusted ceilings alongside the snapshot. Restoring never derives a budget
        // from a potentially damaged frame. The generation pools include retired slots.
        let [bodies, shapes, joints, _] = stat_reader(bytes)
            .and_then(|(mut r, _)| stat_pools(&mut r))
            .ok_or(PhysicsError3d::CheckpointFailed)?;
        limits.max_total_bytes = limits.max_total_bytes.max(bytes.len());
        limits.max_bodies = limits.max_bodies.max(bodies);
        limits.max_shapes = limits.max_shapes.max(shapes);
        limits.max_joints = limits.max_joints.max(joints);
        // Native conversion can turn a thin static box into a mesh. Count mounted parts
        // even when the shape table can deduplicate some of their backing storage.
        let mut vertices = 0usize;
        let mut triangles = 0usize;
        self.storage.world().visit_shapes(|_, _, desc| {
            let (v, t) = match &desc.shape {
                Shape3d::TriMesh(mesh) => (mesh.vertices().len(), mesh.indices().len()),
                Shape3d::HeightField(field) => (
                    field.samples().len(),
                    (field.rows() as usize - 1)
                        .saturating_mul(field.cols() as usize - 1)
                        .saturating_mul(2),
                ),
                Shape3d::ConvexHull(hull) => {
                    let v = hull.vertices().len();
                    // A triangulated convex polyhedron has 2V - 4 triangles.
                    (v, v.saturating_mul(2).saturating_sub(4))
                }
                _ => (0, 0),
            };
            vertices = vertices.saturating_add(v);
            triangles = triangles.saturating_add(t);
        });
        limits.max_vertices = limits.max_vertices.max(vertices);
        limits.max_triangles = limits.max_triangles.max(triangles);
        Ok(limits)
    }

    pub(crate) fn try_restore_checkpoint(
        &mut self,
        cp: &BaryxCheckpoint3d,
    ) -> Result<(), PhysicsError3d> {
        self.preflight_plain_checkpoint()?;
        let limits = cp.limits;

        // Decode and verify into a fresh temporary world before mutating `self`.
        let mut staged = World3d::new();
        staged
            .decode_binary_state_with_limits(&cp.binary_state, limits)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        staged
            .sync_queries()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        let restored_digest = staged
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        if restored_digest != cp.expected_digest {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        for entry in cp.state.bodies.values() {
            if staged.body_transform(entry.body_id).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }
        for &sid in cp.state.shape_entities.keys() {
            if staged.shape(sid).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }
        for entry in cp.state.joints.values() {
            if staged.joint_desc(entry.joint_id).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }

        // All checks passed: commit atomically.
        *self.storage.world_mut() = staged;
        self.state = cp.state.clone();
        self.state.reconcile_ecs = true;
        self.scratch = Default::default();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn corrupt_checkpoint_for_test(cp: &mut BaryxCheckpoint3d) {
        cp.binary_state.truncate(cp.binary_state.len() / 2);
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        let native_caches = match self.extract_native_solver_caches() {
            Ok(caches) => caches,
            Err(e) => {
                out.fail(e);
                return;
            }
        };
        let mut wakes: Vec<_> = self
            .state
            .pending_wakes
            .iter()
            .copied()
            .filter(|&e| out.order(e) != u64::MAX)
            .collect();
        wakes.sort_unstable_by_key(|&e| out.order(e));
        out.len_prefix(wakes.len());
        for e in wakes {
            out.entity(e);
        }
        self.encode_components(entities, out, Some(native_caches));
    }

    pub(super) fn encode_components(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        caches: Option<NativeSolverCaches>,
    ) {
        let include_native = caches.is_some();
        let native_caches = caches.unwrap_or_default();

        out.floats(self.state.gravity.to_array());
        out.flag(self.state.per_contact_friction);
        out.flag(self.state.initialized);
        out.f32(self.state.last_step_dt);

        nara_physics::encode_pending_pushes(&self.state.pending_pushes, out, |v| v.to_array());
        nara_physics::encode_contact_transitions(&self.state.pending_rebase_contacts, out, |v| {
            v.to_array()
        });
        // The network v1 envelope already writes contacts before the pending wakes.
        if include_native {
            nara_physics::encode_active_contacts(&self.state.active_contacts, out, |v| {
                v.to_array()
            });
        }
        self.encode_pairs(out);
        self.encode_entities(entities, out, include_native, &native_caches);
        self.encode_warm_starts(out, native_caches);
    }

    fn encode_pairs(&self, out: &mut FixedBytes<'_>) {
        // Canonical active compound/primitive shape-pair contact sets (zero native handle IDs).

        self.state.active_shape_pairs.encode_parts(
            out,
            nara_physics::contacts::PartMultiplicity::Unique,
            |shape, out| {
                let entity = *self.state.shape_entities.get(&shape)?;
                Some((out.order(entity), self.shape_part_index(entity, shape)))
            },
        );
    }

    fn encode_entities(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        include_native: bool,
        native_caches: &NativeSolverCaches,
    ) {
        if include_native {
            for e in entities {
                if out.order(*e) == u64::MAX {
                    continue;
                }
                let support = self.state.vehicle_supports.get(e).filter(|s| {
                    out.order(s.chassis) != u64::MAX
                        && s.ground.is_none_or(|g| out.order(g) != u64::MAX)
                });
                out.option(support, |o, s| s.encode(o));
            }
        }

        self.state.areas.overlaps.encode_tracked(out);
        self.state.areas.effects.encode(out);
        for &e in entities {
            out.option(self.state.joints.get(&e), |out, j| {
                out.f32(j.revolute_angle);
                if !include_native {
                    // Network v1 encodes the complete spec in encode_topology.
                    out.entity(j.spec.first);
                    out.entity(j.spec.second);
                    return;
                }
                j.encode_spec(out);
                let Some(cache) = native_caches.joint_caches.get(&j.joint_id) else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 3D joint".into(),
                    ));
                    return;
                };
                out.option(Some(cache), |o, cache| {
                    o.floats(cache.linear);
                    o.floats(cache.angular);
                    o.floats(cache.rows);
                    o.f32(cache.phase);
                    o.f32(cache.last_h);
                });
            });
            let body = self.state.bodies.get(&e);
            #[cfg(feature = "reelback")]
            let body = body.or_else(|| self.network.parked.get(&e));
            out.option(body, |out, entry| {
                out.tag(entry.motion as u8);
                out.tag(to_bx_locked_axes(entry.locked_axes).0);
                out.flag(entry.ccd);
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                out.flag(awake);
                out.flag(entry.was_awake);
                let sleep_timer = if !include_native {
                    0.0
                } else if let Some(&timer) = native_caches.body_sleep.get(&entry.body_id) {
                    timer
                } else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 3D body".into(),
                    ));
                    return;
                };
                if self.storage.standalone().is_some() {
                    out.f32(entry.damping_dt);
                }
                out.floats([
                    entry.gravity_scale,
                    entry.applied_gravity_scale,
                    entry.damping.0,
                    entry.damping.1,
                    entry.applied_damping.0,
                    entry.applied_damping.1,
                    entry.cached_mass,
                    sleep_timer,
                    entry.vehicle_quiet_time,
                ]);
                out.floats(
                    native_caches
                        .sleep_drift
                        .get(&entry.body_id)
                        .copied()
                        .unwrap_or_default(),
                );
                out.floats(entry.cached_local_com.to_array());
                out.floats([
                    entry.cached_local_inertia.xx,
                    entry.cached_local_inertia.yy,
                    entry.cached_local_inertia.zz,
                    entry.cached_local_inertia.xy,
                    entry.cached_local_inertia.xz,
                    entry.cached_local_inertia.yz,
                ]);
                out.floats(entry.user_force.to_array());
                out.floats(entry.user_torque.to_array());
                let pose = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .map(from_bx_pose3)
                    .unwrap_or(PhysicsPose3d::IDENTITY);
                out.floats(pose.translation.to_array());
                out.quat(pose.rotation.to_array());
                let (lin, ang) = self
                    .storage
                    .world()
                    .body_velocity(entry.body_id)
                    .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                out.floats(from_bx_vec3(lin).to_array());
                out.floats(from_bx_vec3(ang).to_array());
                out.floats(entry.kinematic_vel.0.to_array());
                out.floats(entry.kinematic_vel.1.to_array());
                out.option(entry.pending_kinematic_target, |o, t| {
                    o.floats(t.translation.to_array());
                    o.quat(t.rotation.to_array());
                });
                out.floats(entry.pose.previous.translation.to_array());
                out.quat(entry.pose.previous.rotation.to_array());
                out.floats(entry.pose.current.translation.to_array());
                out.quat(entry.pose.current.rotation.to_array());
                out.option(entry.pose.character_target, |o, t| {
                    o.floats(t.translation.to_array());
                    o.quat(t.rotation.to_array());
                });
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(entry.parented_position.as_ref(), |o, p| {
                    o.option(p.translation_root, |o, root| o.entity(root));
                    o.flag(p.root_has_exact_override);
                    for x in p.translation {
                        o.f64(x);
                    }
                });
                out.option(entry.last_velocity, |o, v| {
                    o.floats(v.linear.to_array());
                    o.floats(v.angular.to_array());
                });
                out.option(entry.sleeping, |o, s| {
                    o.flag(s.sleeping);
                    o.flag(s.can_sleep);
                });
                out.option(self.state.posture_residuals.get(&e), |o, residual| {
                    for &axis in residual {
                        o.f64(axis);
                    }
                });
                out.option(entry.collider.as_ref(), |o, col| {
                    o.flag(col.sensor);
                    o.floats([col.material.friction, col.material.restitution]);
                    o.u64(u64::from(col.groups.memberships.0));
                    o.u64(u64::from(col.groups.filters.0));
                    let col_offset = from_bx_tf3(col.offset);
                    o.floats(col_offset.translation.to_array());
                    o.quat(col_offset.rotation.to_array());
                    let base = from_bx_tf3(col.base_offset);
                    o.floats(base.translation.to_array());
                    o.quat(base.rotation.to_array());
                    o.option(col.mesh_residual, |o, m| o.floats(m.to_cols_array()));
                });
            });
        }
    }

    fn encode_warm_starts(&self, out: &mut FixedBytes<'_>, native_caches: NativeSolverCaches) {
        // Canonical native contact warm-start caches (both awake and sleeping), ordered by
        // durable entity ordinal + compound part index (zero native slot/generation IDs).
        {
            type CanonWarm = (
                [u32; 3],
                [u32; 3],
                [u32; 3],
                u32,
                u32,
                u32,
                Vec<([f32; 3], [f32; 3], u32, f32)>,
                [f32; 3],
                [f32; 3],
                [f32; 3],
                f32,
                f32,
            );
            type CanonContactEntry = ((ContactPartKey, ContactPartKey), bool, bool, Vec<CanonWarm>);
            let mut canonical_contacts: Vec<CanonContactEntry> = Vec::new();
            for pair in native_caches.contact_warms {
                let (Some(&ea), Some(&eb)) = (
                    self.state.shape_entities.get(&pair.shapes[0]),
                    self.state.shape_entities.get(&pair.shapes[1]),
                ) else {
                    continue;
                };
                let (oa, ob) = (out.order(ea), out.order(eb));
                if oa == u64::MAX || ob == u64::MAX {
                    continue;
                }
                let ka = (oa, self.shape_part_index(ea, pair.shapes[0]));
                let kb = (ob, self.shape_part_index(eb, pair.shapes[1]));
                let flip = ka > kb;
                // Direct sphere/capsule pairs use symmetric sweep features. Baryx
                // generates them in either order without a reference-face flip bit.
                let symmetric_sweeps = flip
                    && pair.shapes.iter().all(|&id| {
                        self.storage.world().shape(id).is_some_and(|s| {
                            matches!(s.shape, Shape3d::Sphere(_) | Shape3d::Capsule(_))
                        })
                    });
                let key = if flip { (kb, ka) } else { (ka, kb) };
                let point_key = |p: &([f32; 3], [f32; 3], u32, f32)| {
                    (
                        p.2,
                        p.0.map(nara_physics::canon_f32_bits),
                        p.1.map(nara_physics::canon_f32_bits),
                        nara_physics::canon_f32_bits(p.3),
                    )
                };
                let mut warms: Vec<CanonWarm> = pair
                    .warms
                    .into_iter()
                    .map(|mut w| {
                        if flip {
                            w.normal = [-w.normal[0], -w.normal[1], -w.normal[2]];
                            w.slide = [-w.slide[0], -w.slide[1], -w.slide[2]];
                            w.roll = [-w.roll[0], -w.roll[1], -w.roll[2]];
                            for i in 0..w.count.min(4) {
                                w.anchors[i].swap(0, 1);
                                let fid = w.ids[i];
                                if symmetric_sweeps {
                                    continue;
                                }
                                if ((fid >> 16) & 0xff) == 2 {
                                    let a = ((fid >> 8) & 0xff) ^ 0x80;
                                    let b = (fid & 0xff) ^ 0x80;
                                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                                    w.ids[i] = (2 << 16) | (lo << 8) | hi;
                                } else {
                                    w.ids[i] = fid ^ (1 << 31);
                                }
                            }
                        }
                        let mut pts: Vec<([f32; 3], [f32; 3], u32, f32)> = (0..w.count.min(4))
                            .map(|i| (w.anchors[i][0], w.anchors[i][1], w.ids[i], w.lambda[i]))
                            .collect();
                        pts.sort_unstable_by_key(point_key);
                        let n_key = w.normal.map(nara_physics::canon_f32_bits);
                        let s_key = w.slide.map(nara_physics::canon_f32_bits);
                        let r_key = w.roll.map(nara_physics::canon_f32_bits);
                        (
                            n_key,
                            s_key,
                            r_key,
                            nara_physics::canon_f32_bits(w.spin),
                            nara_physics::canon_f32_bits(w.last_h),
                            w.count as u32,
                            pts,
                            w.normal,
                            w.slide,
                            w.roll,
                            w.spin,
                            w.last_h,
                        )
                    })
                    .collect();
                let warm_key = |a: &CanonWarm| (a.0, a.1, a.2, a.3, a.4, a.5);
                warms.sort_unstable_by(|a, b| {
                    warm_key(a)
                        .cmp(&warm_key(b))
                        .then_with(|| a.6.iter().map(point_key).cmp(b.6.iter().map(point_key)))
                });
                canonical_contacts.push((key, pair.touching, pair.is_sensor, warms));
            }
            canonical_contacts.sort_unstable_by_key(|a| (a.0, a.1, a.2));
            out.len_prefix(canonical_contacts.len());
            for (((oa, pa), (ob, pb)), touching, is_sensor, warms) in canonical_contacts {
                out.u64(oa);
                out.u64(u64::from(pa));
                out.u64(ob);
                out.u64(u64::from(pb));
                out.flag(touching);
                out.flag(is_sensor);
                out.len_prefix(warms.len());
                for (_, _, _, _, _, _, pts, normal, slide, roll, spin, last_h) in warms {
                    out.floats(normal);
                    out.floats(slide);
                    out.floats(roll);
                    out.floats([spin, last_h]);
                    out.len_prefix(pts.len());
                    for (la, lb, fid, lambda) in pts {
                        out.floats(la);
                        out.floats(lb);
                        out.u64(u64::from(fid));
                        out.f32(lambda);
                    }
                }
            }
        }
    }

    pub(super) fn extract_native_solver_caches(
        &self,
    ) -> Result<NativeSolverCaches, nara_app::FixedDigestError> {
        let bytes = self
            .encode_binary_state()
            .map_err(|e| nara_app::FixedDigestError::Encoding(Box::new(e)))?;
        solver_caches(&bytes)
    }
}

impl BaryxWorld3d {
    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        let mut samples: Vec<_> = self
            .state
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = from_bx_pose3(self.storage.world().body_transform(entry.body_id)?);
                let velocity = if entry.motion == RigidBodyMode::KinematicPosition {
                    Velocity3d {
                        linear: entry.kinematic_vel.0,
                        angular: entry.kinematic_vel.1,
                    }
                } else {
                    let (lin, ang) = self
                        .storage
                        .world()
                        .body_velocity(entry.body_id)
                        .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                    Velocity3d {
                        linear: from_bx_vec3(lin),
                        angular: from_bx_vec3(ang),
                    }
                };
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity,
                    sleeping: entry.motion == RigidBodyMode::Dynamic && !awake,
                })
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.entity_order(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self
            .state
            .active_contacts
            .values()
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

    pub(crate) fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties3d>)> {
        self.state
            .bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, e: Entity) -> Option<(Joint3d, Option<JointMotor3d>)> {
        self.state
            .joints
            .get(&e)
            .map(|entry| (entry.spec, entry.motor))
    }
}

#[test]
fn fixed_support_omits_untracked_endpoints() {
    let mut world = BaryxWorld3d::default();
    let mut ecs = nara_ecs::World::new();
    let [wheel, chassis, ground] = std::array::from_fn(|_| ecs.spawn_empty().id());
    let encode = |w: &BaryxWorld3d, omitted| {
        let order = |e| (e != omitted).then_some(0);
        let mut bytes = FixedBytes::new(&order);
        w.encode_solver_state(&[wheel], &mut bytes);
        bytes.try_finish().unwrap()
    };
    for omitted in [wheel, chassis, ground] {
        world.state.vehicle_supports.clear();
        let before = encode(&world, omitted);
        world.state.vehicle_supports.insert(
            wheel,
            Support {
                chassis,
                ground: Some(ground),
                ground_velocity: Vec3::ZERO,
                normal: Vec3::Y,
                length: 1.,
                normal_load: 1.,
                input: Default::default(),
            },
        );
        assert_eq!(encode(&world, omitted), before);
    }
}
