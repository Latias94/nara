use super::*;
use nara_physics::PhysicsBodySample;

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint3d(Box<PhysicsWorld3d>);

impl PhysicsWorld3d {
    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint3d {
        PhysicsCheckpoint3d(Box::new(self.checkpoint_copy()))
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint3d) {
        *self = checkpoint.0.checkpoint_copy();
        // Bevy's change ticks continue monotonically. Revisit ECS inputs once so pending
        // edits from the restored boundary are seen even if their old change ticks expired.
        self.reconcile_ecs = true;
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose3d::from_native(body.position()),
                    velocity: Velocity3d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.entity_order(sample.entity));
        samples
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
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
}

// Rapier 0.36.1 exposes all persistent solver fields, but PhysicsWorld itself has no Clone.
// The two pipelines contain scratch memory rebuilt by Rapier on use. Keep the CCD solver,
// islands, acceleration structure, narrow-phase manifolds, and all arenas verbatim.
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

use nara_app::FixedBytes;

fn pose(out: &mut FixedBytes<'_>, value: PhysicsPose3d) {
    out.floats(value.translation.to_array());
    out.quat(value.rotation.to_array());
}

impl PhysicsWorld3d {
    pub fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties3d>)> {
        self.bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }
    pub fn committed_joint(
        &self,
        e: Entity,
    ) -> Option<(crate::Joint3d, Option<crate::JointMotor3d>)> {
        self.joints.committed(e)
    }

    /// Persistent simulation inputs and warm starts. Native handles, host interpolation
    /// output, ECS change ticks and scratch allocation order are process-local.
    pub fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.f32(self.native.integration_parameters.dt);
        self.encode_pending_pushes(out);
        out.flag(
            self.native.integration_parameters.friction_model
                == rapier3d::dynamics::FrictionModel::Coulomb,
        );
        out.flag(self.initialized);
        out.len_prefix(self.pending_rebase_contacts.len());
        for (p, started) in &self.pending_rebase_contacts {
            out.entity(p.a);
            out.entity(p.b);
            out.flag(*started);
            out.flag(p.is_sensor);
            out.floats(p.point.to_array());
            out.floats(p.normal.to_array());
            out.f32(p.penetration);
        }
        let order: std::collections::HashMap<_, _> = self
            .bodies
            .iter()
            .map(|(&e, b)| (b.handle, out.order(e)))
            .collect();
        for e in entities {
            out.option(self.vehicle_supports.get(e), |o, s| {
                s.encode(o, |h| order.get(&h).copied().unwrap_or(u64::MAX))
            });
        }
        self.areas.encode(out);
        for &e in entities {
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
                pose(out, PhysicsPose3d::from_native(body.next_position()));
                pose(out, entry.pose.previous);
                pose(out, entry.pose.current);
                out.option(entry.pose.character_target, pose);
                out.option(self.posture_residuals.get(&e), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(entry.parented_position.as_ref(), |o, p| {
                    o.option(p.translation_root, |o, root| o.entity(root));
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
                    pose(out, PhysicsPose3d::from_native(collider.position()));
                    pose(out, PhysicsPose3d::from_native(&c.base_offset));
                    out.option(c.mesh_residual, |o, m| o.floats(m.to_cols_array()));
                });
            });
        }
        // Contact impulses survive into the following tick, including contacts which
        // have no gameplay event. Sort by the same identities as the component rows.
        let id = |handle| {
            self.collider_entities
                .get(&handle)
                .map(|&e| out.order(e))
                .unwrap_or(u64::MAX)
        };
        let mut pairs: Vec<_> = self
            .native
            .narrow_phase
            .contact_pairs()
            .map(|p| ((id(p.collider1), id(p.collider2)), p))
            .collect();
        pairs.sort_unstable_by_key(|p| p.0);
        out.len_prefix(pairs.len());
        for ((a, b), pair) in pairs {
            out.u64(a);
            out.u64(b);
            for manifolds in [pair.manifolds(), pair.solver_manifolds()] {
                out.len_prefix(manifolds.len());
                for m in manifolds {
                    out.u64(m.subshape1.into());
                    out.u64(m.subshape2.into());
                    out.floats(m.data.normal.to_array());
                    out.len_prefix(m.points.len());
                    for p in &m.points {
                        out.floats(p.local_p1.to_array());
                        out.floats(p.local_p2.to_array());
                        out.floats([p.dist, p.data.impulse, p.data.warmstart_impulse]);
                        out.floats(p.data.tangent_impulse.iter().copied());
                        out.floats(p.data.warmstart_tangent_impulse.iter().copied());
                        out.floats(p.data.solver_dp1.to_array());
                        out.floats(p.data.solver_dp2.to_array());
                        out.f32(p.data.warmstart_twist_impulse);
                        out.floats(p.data.warmstart_tangent_world.to_array());
                    }
                }
            }
        }
    }
}

#[test]
fn solver_pose_digest_ignores_quaternion_sign() {
    use nara_core::Quat;
    let encode = |rotation| {
        let mut out = FixedBytes::new(&|_| None);
        pose(
            &mut out,
            PhysicsPose3d {
                rotation,
                ..PhysicsPose3d::IDENTITY
            },
        );
        out.try_finish().unwrap()
    };
    for q in [
        Quat::from_rotation_x(0.75),
        Quat::from_xyzw(0., -1., 0., -0.),
    ] {
        assert_eq!(encode(q), encode(-q));
        assert_ne!(encode(q), encode(Quat::IDENTITY));
    }
}
