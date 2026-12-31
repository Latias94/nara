use super::*;

impl RapierWorld3d {
    pub(crate) fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
            seam_scratch: _,
            posture_residuals,
            pending_pushes,
            areas,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            pending_rebase_contacts,
            vehicle_supports,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            errors,
            joints,
            initialized,
            reconcile_ecs,
            awake,
            velocity_kinematics,
            writeback,
            written,
            #[cfg(test)]
            bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick,
        } = self;
        Self {
            native: clone_native(native),
            seam_scratch: Default::default(),
            posture_residuals: posture_residuals.clone(),
            pending_pushes: pending_pushes.clone(),
            areas: areas.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            pending_rebase_contacts: pending_rebase_contacts.clone(),
            vehicle_supports: vehicle_supports.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            errors: errors.clone(),
            joints: joints.clone(),
            initialized: *initialized,
            reconcile_ecs: *reconcile_ecs,
            awake: awake.clone(),
            velocity_kinematics: velocity_kinematics.clone(),
            writeback: writeback.clone(),
            written: written.clone(),
            #[cfg(test)]
            bodies_synced_last_tick: *bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick: *bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick: *body_rows_scanned_last_tick,
        }
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.f32(self.native.integration_parameters.dt);
        self.encode_pending_pushes(out);
        out.flag(
            self.native.integration_parameters.friction_model
                == rapier3d::dynamics::FrictionModel::Coulomb,
        );
        out.flag(self.initialized);
        out.floats(self.gravity().to_array());
        nara_physics::encode_active_contacts(&self.active_contacts, out, |v| v.to_array());
        nara_physics::encode_contact_transitions(&self.pending_rebase_contacts, out, |v| {
            v.to_array()
        });
        for e in entities {
            if out.order(*e) == u64::MAX {
                continue;
            }
            let support = self.vehicle_supports.get(e).filter(|s| {
                out.order(s.chassis) != u64::MAX
                    && s.ground.is_none_or(|g| out.order(g) != u64::MAX)
            });
            out.option(support, |o, s| s.encode(o));
        }
        self.areas.encode(out);
        for &e in entities {
            if out.order(e) == u64::MAX {
                continue;
            }
            let joint = self.joints.handle(e);
            out.option(
                joint.and_then(|h| self.native.impulse_joints.get(h)),
                |out, j| {
                    for i in 0..6 {
                        out.f32(j.impulses[i]);
                        out.f32(j.data.motors[i].impulse);
                        out.f32(j.data.limits[i].impulse);
                    }
                },
            );
            out.option(self.bodies.get(&e), |out, entry| {
                let body = &self.native.bodies[entry.handle];
                let sleep = body.activation();
                out.tag(body.body_type() as u8);
                out.tag(body.dominance_group() as u8);
                out.tag(body.locked_axes().bits());
                out.flag(body.is_ccd_enabled());
                out.floats([
                    body.gravity_scale(),
                    body.linear_damping(),
                    body.angular_damping(),
                    body.mass(),
                    sleep.angular_threshold,
                    sleep.normalized_linear_threshold,
                    sleep.time_until_sleep,
                    sleep.time_since_can_sleep,
                ]);
                out.floats(body.user_force().to_array());
                out.floats(body.user_torque().to_array());
                encode_pose(out, PhysicsPose3d::from_native(body.next_position()));
                encode_pose(out, entry.pose.previous);
                encode_pose(out, entry.pose.current);
                out.option(entry.pose.character_target, encode_pose);
                out.option(self.posture_residuals.get(&e), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(entry.parented_position.as_ref(), |o, p| {
                    o.option(
                        p.translation_root.filter(|&root| o.order(root) != u64::MAX),
                        |o, root| o.entity(root),
                    );
                    o.flag(p.root_has_exact_override);
                    for x in p.translation {
                        o.f64(x);
                    }
                });
                out.option(entry.last_velocity, |o, v| {
                    o.floats(v.linear.to_array());
                    o.floats(v.angular.to_array());
                });
                out.option(entry.sleeping, |o, v| {
                    o.flag(v.sleeping);
                    o.flag(v.can_sleep);
                });
                out.option(entry.collider.as_ref(), |out, c| {
                    let collider = &self.native.colliders[c.handle];
                    out.flag(collider.is_sensor());
                    out.floats([
                        collider.friction(),
                        collider.restitution(),
                        collider.density(),
                    ]);
                    let groups = collider.collision_groups();
                    out.u64(groups.memberships.bits().into());
                    out.u64(groups.filter.bits().into());
                    encode_pose(out, PhysicsPose3d::from_native(collider.position()));
                    encode_pose(out, PhysicsPose3d::from_native(&c.base_offset));
                    out.option(c.mesh_residual, |o, m| o.floats(m.to_cols_array()));
                });
            });
        }
        let pairs = nara_physics::tracked_contact_pairs(
            out,
            self.native.narrow_phase.contact_pairs().filter_map(|pair| {
                Some((
                    self.collider_entity(pair.collider1)?,
                    self.collider_entity(pair.collider2)?,
                    false,
                    pair,
                ))
            }),
        );
        out.len_prefix(pairs.len());
        for nara_physics::TrackedPair {
            lo: a,
            hi: b,
            flipped,
            value: pair,
            ..
        } in pairs
        {
            out.u64(a);
            out.u64(b);
            encode_manifolds(out, pair.manifolds(), flipped);
            encode_manifolds(out, pair.solver_manifolds(), flipped);
        }
    }
}

fn encode_manifolds(
    out: &mut FixedBytes<'_>,
    manifolds: &[rapier3d::geometry::ContactManifold],
    flip: bool,
) {
    // Include every field in the sort key, including warm starts for coincident points.
    let mut encoded = Vec::with_capacity(manifolds.len());
    let sign = if flip { -1.0 } else { 1.0 };
    for m in manifolds {
        encoded.push(out.entry_bytes(|out| {
            let parts = if flip {
                [m.subshape2, m.subshape1]
            } else {
                [m.subshape1, m.subshape2]
            };
            for part in parts {
                out.u64(part.into());
            }
            out.floats((m.data.normal * sign).to_array());
            let mut points = Vec::with_capacity(m.points.len());
            for p in &m.points {
                points.push(out.entry_bytes(|out| {
                    let endpoints = |a: Vector, b: Vector| if flip { [b, a] } else { [a, b] };
                    for v in endpoints(p.local_p1, p.local_p2) {
                        out.floats(v.to_array());
                    }
                    out.floats([p.dist, p.data.impulse, p.data.warmstart_impulse]);
                    out.floats(p.data.tangent_impulse.iter().copied());
                    out.floats(p.data.warmstart_tangent_impulse.iter().copied());
                    for v in endpoints(p.data.solver_dp1, p.data.solver_dp2) {
                        out.floats(v.to_array());
                    }
                    out.f32(p.data.warmstart_twist_impulse);
                    out.floats((p.data.warmstart_tangent_world * sign).to_array());
                }));
            }
            points.sort_unstable();
            out.len_prefix(points.len());
            for point in points {
                out.bytes(&point);
            }
        }));
    }
    encoded.sort_unstable();
    out.len_prefix(encoded.len());
    for manifold in encoded {
        out.bytes(&manifold);
    }
}
pub(crate) fn encode_pose(out: &mut FixedBytes<'_>, value: PhysicsPose3d) {
    out.floats(value.translation.to_array());
    out.quat(value.rotation.to_array());
}

fn clone_native(world: &PhysicsWorld) -> PhysicsWorld {
    let PhysicsWorld {
        gravity,
        integration_parameters,
        physics_pipeline: _,
        collision_pipeline: _,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
    } = world;
    PhysicsWorld {
        gravity: *gravity,
        integration_parameters: *integration_parameters,
        physics_pipeline: Default::default(),
        collision_pipeline: Default::default(),
        islands: islands.clone(),
        broad_phase: broad_phase.clone(),
        narrow_phase: narrow_phase.clone(),
        bodies: bodies.clone(),
        colliders: colliders.clone(),
        impulse_joints: impulse_joints.clone(),
        multibody_joints: multibody_joints.clone(),
        soft_bodies: soft_bodies.clone(),
        ccd_solver: ccd_solver.clone(),
    }
}
