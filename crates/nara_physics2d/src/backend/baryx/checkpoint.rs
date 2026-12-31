use super::*;

/// Verified in-memory checkpoint for [`BaryxWorld2d`].
pub(crate) struct BaryxCheckpoint2d {
    snapshot: World2dSnapshot,
    expected_digest: [u8; 32],
    state: BaryxWorldState2d,
}

pub(super) fn canonical_contact_feature(id: u16, swap: bool) -> u16 {
    // Match baryx-geom2d Manifold2d::flip, including constant features.
    if swap { id ^ 0x8000 } else { id }
}

type CanonicalContactPoint2d = ([f32; 2], [f32; 2], [f32; 3], u16);
pub(super) fn encode_contact_points(pts: &mut [CanonicalContactPoint2d], out: &mut FixedBytes<'_>) {
    pts.sort_unstable_by_key(|p| {
        (
            p.0.map(nara_physics::canon_f32_bits),
            p.1.map(nara_physics::canon_f32_bits),
            p.2.map(nara_physics::canon_f32_bits),
            p.3,
        )
    });
    out.len_prefix(pts.len());
    for &(la, lb, scalars, feature_id) in pts.iter() {
        out.floats(la);
        out.floats(lb);
        out.floats(scalars);
        out.u64(u64::from(feature_id));
    }
}

impl BaryxWorld2d {
    pub(crate) fn try_capture_checkpoint(&self) -> Result<BaryxCheckpoint2d, PhysicsError2d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let mut snapshot = World2dSnapshot::default();
        self.storage
            .world()
            .capture_snapshot_read_only(&mut snapshot)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let expected_digest = self
            .storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        Ok(BaryxCheckpoint2d {
            snapshot,
            expected_digest,
            state: self.state.clone(),
        })
    }

    pub(crate) fn try_restore_checkpoint(
        &mut self,
        cp: &BaryxCheckpoint2d,
    ) -> Result<(), PhysicsError2d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        if !positive_finite(cp.state.pixels_per_meter) || !cp.state.gravity.is_finite() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let world_gravity = to_bx_vec2(cp.state.gravity * (1.0 / cp.state.pixels_per_meter));
        let mut staged = World2d::try_with_config(world_gravity, SolverConfig::default())
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        staged
            .restore_snapshot(&cp.snapshot)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        staged
            .sync_queries()
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let restored_digest = staged
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        if restored_digest != cp.expected_digest {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        for entry in cp.state.bodies.values() {
            if staged.body_transform(entry.body_id).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }
        for &sid in cp.state.shape_entities.keys() {
            if staged.shape(sid).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }
        for entry in cp.state.joints.values() {
            if staged.joint_desc(entry.joint_id).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }

        // All verification checks passed: commit atomically.
        *self.storage.world_mut() = staged;
        self.state = cp.state.clone();
        self.state.synchronized = false;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn corrupt_checkpoint_for_test(cp: &mut BaryxCheckpoint2d) {
        cp.expected_digest[0] ^= 0xFF;
    }

    pub(crate) fn state_digest(&self) -> Result<[u8; 32], PhysicsError2d> {
        self.storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::InvalidPose)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError2d> {
        let mut out = Vec::new();
        self.storage
            .world()
            .encode_binary_state(&mut out)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        Ok(out)
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        let raw = match self.encode_binary_state() {
            Ok(bytes) => bytes,
            Err(err) => {
                out.fail(nara_app::FixedDigestError::Encoding(Box::new(err)));
                return;
            }
        };
        self.encode_native_state(entities, out, &raw);
    }

    pub(super) fn encode_native_state(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        raw: &[u8],
    ) {
        let internals = match solver_cache::parse(raw) {
            Ok(caches) => caches,
            Err(err) => {
                out.fail(nara_app::FixedDigestError::Encoding(Box::new(err)));
                return;
            }
        };
        self.encode_components(entities, out, Some(internals));
    }

    pub(super) fn encode_components(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        caches: Option<solver_cache::Caches>,
    ) {
        let include_native = caches.is_some();
        let internals = caches.unwrap_or_default();

        self.encode_transitions(out, &internals);
        self.encode_passages_and_areas(out);
        self.encode_bodies(entities, out, &internals, include_native);
        if include_native {
            self.encode_manifolds(out, internals);
        }
    }

    fn encode_transitions(&self, out: &mut FixedBytes<'_>, internals: &solver_cache::Caches) {
        let ppm = self.state.pixels_per_meter;

        out.tag(0xB3);
        out.f32(internals.prev_h);
        out.f32(ppm);
        out.floats(self.state.gravity.to_array());
        out.flag(self.state.configured);
        out.flag(self.state.custom_gravity);

        nara_physics::encode_pending_pushes(&self.state.pending_pushes, out, |v| v.to_array());
        let transitions: Vec<_> = self
            .state
            .pending_rebase_contacts
            .iter()
            .map(|&(pair, phase)| (pair.ordered_by(|e| out.order(e)), phase))
            .collect();
        nara_physics::encode_contact_transitions(&transitions, out, |v| v.to_array());
        nara_physics::encode_active_contacts(&self.state.active_contacts, out, |v| v.to_array());
        // Active shape-pair refcount state mapped to canonical (entity_order, part_index) pairs.
        let mut shape_key_map: HashMap<ShapeKey2d, (u64, u32)> = HashMap::new();
        for (&sid, &ent) in &self.state.shape_entities {
            let ord = out.order(ent);
            if ord != u64::MAX {
                shape_key_map.insert(shape_key_2d(sid), (ord, self.shape_part_index(sid)));
            }
        }
        let mut active_shape_pairs: Vec<(u64, u32, u64, u32, bool)> = Vec::new();
        for (&(_, _, is_sensor), pairs) in self.state.active_shape_pairs.iter() {
            for &(sa, sb) in pairs {
                let (Some(&ka), Some(&kb)) = (shape_key_map.get(&sa), shape_key_map.get(&sb))
                else {
                    continue;
                };
                let (lo, hi) = if ka <= kb { (ka, kb) } else { (kb, ka) };
                active_shape_pairs.push((lo.0, lo.1, hi.0, hi.1, is_sensor));
            }
        }
        active_shape_pairs.sort_unstable();
        out.len_prefix(active_shape_pairs.len());
        for (ea, pa, eb, pb, is_sensor) in active_shape_pairs {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.flag(is_sensor);
        }

        // Native solver contact latches (explicit & natural one-way states), mapped canonically.
        let mut latches: Vec<(u64, u32, u64, u32, u64)> = Vec::new();
        for &(sa, sb, value) in &internals.latches {
            let (Some(&ka), Some(&kb)) = (shape_key_map.get(&sa), shape_key_map.get(&sb)) else {
                continue;
            };
            let (lo, hi) = if ka <= kb { (ka, kb) } else { (kb, ka) };
            latches.push((lo.0, lo.1, hi.0, hi.1, value));
        }
        latches.sort_unstable();
        out.len_prefix(latches.len());
        for (ea, pa, eb, pb, value) in latches {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.u64(value);
        }
    }

    fn encode_passages_and_areas(&self, out: &mut FixedBytes<'_>) {
        // Wrapper-side one-way passages (solver & character explicit + natural part indices).
        let mut solver_passages: Vec<(u64, u64)> = self
            .state
            .solver_passages
            .iter()
            .filter_map(|&(owner, plat)| {
                let oo = out.order(owner);
                let op = out.order(plat);
                (oo != u64::MAX && op != u64::MAX).then_some((oo, op))
            })
            .collect();
        solver_passages.sort_unstable();
        out.len_prefix(solver_passages.len());
        for (oo, op) in solver_passages {
            out.u64(oo);
            out.u64(op);
        }

        let mut one_way_exits: Vec<(u64, u64)> = self
            .state
            .one_way_exits
            .iter()
            .filter_map(|&(owner, plat)| {
                let oo = out.order(owner);
                let op = out.order(plat);
                (oo != u64::MAX && op != u64::MAX).then_some((oo, op))
            })
            .collect();
        one_way_exits.sort_unstable();
        out.len_prefix(one_way_exits.len());
        for (oo, op) in one_way_exits {
            out.u64(oo);
            out.u64(op);
        }

        let mut char_passages: Vec<(u64, u64, &BaryxCharPassage)> = Vec::new();
        for (&owner, platforms) in &self.state.one_way_passages {
            let oo = out.order(owner);
            if oo == u64::MAX {
                continue;
            }
            for (&plat, passage) in platforms {
                let op = out.order(plat);
                if op != u64::MAX {
                    char_passages.push((oo, op, passage));
                }
            }
        }
        char_passages.sort_unstable_by_key(|&(oo, op, _)| (oo, op));
        out.len_prefix(char_passages.len());
        for (oo, op, passage) in char_passages {
            out.u64(oo);
            out.u64(op);
            out.flag(passage.explicit);
            out.len_prefix(passage.natural.len());
            for &part_idx in &passage.natural {
                out.u64(part_idx as u64);
            }
        }

        // Physics area overlaps and applied overrides.
        self.state.areas.overlaps.encode_tracked(out);
        let mut area_applied: Vec<_> = self
            .state
            .areas
            .applied
            .iter()
            .filter_map(|(&ent, &eff)| {
                let oe = out.order(ent);
                (oe != u64::MAX).then_some((oe, eff))
            })
            .collect();
        area_applied.sort_unstable_by_key(|&(oe, _)| oe);
        out.len_prefix(area_applied.len());
        for (oe, applied) in area_applied {
            out.u64(oe);
            out.f32(applied.effect.gravity_scale);
            out.floats(applied.effect.damping);
            out.floats(applied.effect.extra_force.to_array());
            out.f32(applied.resting);
        }
    }

    fn encode_bodies(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        internals: &solver_cache::Caches,
        include_native: bool,
    ) {
        let encode_pose = |out: &mut FixedBytes<'_>, p: PhysicsPose2d| {
            out.floats(p.translation.to_array());
            out.f32(p.rotation);
        };
        let ppm = self.state.pixels_per_meter;
        // Per-entity joints and bodies in canonical caller-provided `entities` order.
        for &entity in entities {
            out.option(self.state.joints.get(&entity), |out, joint| {
                joint.encode_spec(out);
                if !include_native {
                    return;
                }
                let Some(cache) = internals
                    .joints
                    .get(joint.joint_id.index as usize)
                    .filter(|c| c.alive)
                else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 2D joint".into(),
                    ));
                    return;
                };
                out.floats(cache.impulses);
                out.option(cache.spring, |out, (params, effort)| {
                    out.floats(params);
                    out.option(effort, |out, v| out.f32(v));
                });
                out.f32(cache.spring_impulse);
                out.f32(cache.last_h);
            });

            let body = self.state.bodies.get(&entity);
            #[cfg(feature = "reelback")]
            let body = body.or_else(|| self.network.parked.get(&entity));
            out.option(body, |out, entry| {
                out.tag(entry.motion as u8 | (u8::from(entry.parked) << 7));
                if entry.parked {
                    out.flag(entry.explicit_body);
                }
                out.flag(entry.locked_axes.lock_translation_x);
                out.flag(entry.locked_axes.lock_translation_y);
                out.flag(entry.locked_axes.lock_rotation);
                out.flag(entry.ccd);
                out.flag(
                    self.storage
                        .world()
                        .is_body_awake(entry.body_id)
                        .unwrap_or(false),
                );
                out.floats([
                    entry.gravity_scale,
                    entry.active_gravity_scale,
                    entry.damping.0,
                    entry.damping.1,
                    entry.active_damping.0,
                    entry.active_damping.1,
                    entry.cached_mass,
                    entry.cached_local_com.x,
                    entry.cached_local_com.y,
                    entry.cached_inertia,
                    entry.user_force.x,
                    entry.user_force.y,
                    entry.user_torque,
                    entry.kinematic_vel.0.x * ppm,
                    entry.kinematic_vel.0.y * ppm,
                    entry.kinematic_vel.1,
                ]);
                if include_native {
                    if let Some(body_internal) = internals.bodies.get(entry.body_id.index as usize)
                    {
                        out.f32(body_internal.sleep_time);
                        out.tag(body_internal.motion_flags);
                        out.floats(body_internal.sleep_drift);
                        out.flag(body_internal.unstepped_start_asleep);
                        let prev_pose = self.from_world_tf(body_internal.prev_transform);
                        encode_pose(out, prev_pose);
                    } else {
                        out.fail(nara_app::FixedDigestError::Encoding(
                            "missing Baryx 2D body".into(),
                        ));
                        return;
                    }
                }
                if let Some(tf) = self.storage.world().body_transform(entry.body_id) {
                    encode_pose(out, self.from_world_tf(tf));
                }
                if let Some((lin, ang)) = self.storage.world().body_velocity(entry.body_id) {
                    out.floats(self.from_world_vec(lin).to_array());
                    out.f32(ang);
                }
                encode_pose(out, entry.local_target);
                encode_pose(out, entry.world_target);
                out.option(entry.parent_axes, |out, axes| {
                    out.floats(axes.matrix2.x_axis.to_array());
                    out.floats(axes.matrix2.y_axis.to_array());
                    out.floats(axes.translation.to_array());
                });
                encode_pose(out, entry.pose.previous);
                encode_pose(out, entry.pose.current);
                out.option(entry.pose.character_target, |out, motor| {
                    encode_pose(out, motor.target);
                    for snapshot in [motor.before, motor.written] {
                        out.floats(snapshot.translation.to_array());
                        let rotation = snapshot.rotation;
                        if !rotation.is_finite() {
                            out.fail(nara_app::FixedDigestError::NonFinite);
                            return;
                        }
                        let [x, y, z, w] = rotation.to_array();
                        let flip = w < 0.0
                            || w == 0.0
                                && (x < 0.0 || x == 0.0 && (y < 0.0 || y == 0.0 && z < 0.0));
                        out.floats((if flip { -rotation } else { rotation }).to_array());
                        out.floats(snapshot.scale.to_array());
                    }
                });
                out.option(
                    self.state.posture_residuals.get(&entity),
                    |out, residual| {
                        for &axis in residual {
                            out.f64(axis);
                        }
                    },
                );
                out.flag(entry.pose.snap);
                out.u64(if entry.motion == RigidBodyMode::Static {
                    entry.pose.tick
                } else {
                    self.state.committed_tick
                });
                out.option(entry.collider.as_ref(), |out, col| {
                    out.flag(col.sensor);
                    out.floats([col.material.friction, col.material.restitution]);
                    out.u64(u64::from(col.groups.memberships.0));
                    out.u64(u64::from(col.groups.filters.0));
                    out.option(col.one_way, |out, ow| {
                        out.floats(ow.normal.to_array());
                        out.f32(ow.surface_tolerance);
                    });
                });
            });
        }
    }

    fn encode_manifolds(&self, out: &mut FixedBytes<'_>, internals: solver_cache::Caches) {
        // Contact manifold warm-start impulses & witness anchors in canonical entity+part order.
        type CanonicalManifold2d = (
            (u64, u32, u64, u32),
            [f32; 2],
            f32,
            (bool, f32),
            Vec<CanonicalContactPoint2d>,
        );
        let mut manifolds: Vec<CanonicalManifold2d> = Vec::new();
        // The native visitor follows CNST order, including sleeping non-retired contacts.
        let mut steps = internals
            .active
            .into_iter()
            .map(|h| (false, h))
            .chain(internals.sleeping.into_iter().map(|h| (true, h)));
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let Some(step) = steps.next() else {
                out.fail(nara_app::FixedDigestError::Encoding(
                    "missing Baryx 2D contact".into(),
                ));
                return;
            };
            let (Some(&ea), Some(&eb)) = (
                self.state.shape_entities.get(&sa),
                self.state.shape_entities.get(&sb),
            ) else {
                return;
            };
            let oa = out.order(ea);
            let ob = out.order(eb);
            if oa == u64::MAX || ob == u64::MAX {
                return;
            }
            let pa = self.shape_part_index(sa);
            let pb = self.shape_part_index(sb);
            let swap = (oa, pa) > (ob, pb);
            let key = if swap {
                (ob, pb, oa, pa)
            } else {
                (oa, pa, ob, pb)
            };
            let normal = if swap {
                [-m.normal.x + 0.0, -m.normal.y + 0.0]
            } else {
                [m.normal.x + 0.0, m.normal.y + 0.0]
            };
            let rolling = if swap {
                -m.rolling_impulse + 0.0
            } else {
                m.rolling_impulse + 0.0
            };
            let pts: Vec<_> = m
                .points()
                .iter()
                .map(|p| {
                    let la = [p.local_anchor_a.x + 0.0, p.local_anchor_a.y + 0.0];
                    let lb = [p.local_anchor_b.x + 0.0, p.local_anchor_b.y + 0.0];
                    let (a_loc, b_loc) = if swap { (lb, la) } else { (la, lb) };
                    (
                        a_loc,
                        b_loc,
                        [
                            p.separation + 0.0,
                            p.normal_impulse + 0.0,
                            p.tangent_impulse + 0.0,
                        ],
                        canonical_contact_feature(p.feature_id.0, swap),
                    )
                })
                .collect();
            manifolds.push((key, normal, rolling, step, pts));
        });
        if steps.next().is_some() {
            out.fail(nara_app::FixedDigestError::Encoding(
                "extra Baryx 2D contact".into(),
            ));
            return;
        }
        manifolds.sort_unstable_by_key(|(key, ..)| *key);
        out.len_prefix(manifolds.len());
        for ((ea, pa, eb, pb), normal, rolling, (sleeping, h), mut pts) in manifolds {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.floats(normal);
            out.f32(rolling);
            out.flag(sleeping);
            out.f32(h);
            encode_contact_points(&mut pts, out);
        }
    }
}
