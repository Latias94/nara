use super::*;
use nara_app::FixedBytes;
use nara_physics::PhysicsBodySample;

impl JointMotor2d {
    fn encode_motor(&self, out: &mut FixedBytes<'_>) {
        out.floats([
            self.target_pos,
            self.target_vel,
            self.stiffness,
            self.damping,
            self.max_force,
        ]);
    }
}

impl nara_app::FixedCheckpoint for JointMotor2d {
    const KEY: &'static str = "nara.joint-motor-2d.v1";

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn encode(&self, _: &nara_ecs::World, _: Entity, out: &mut FixedBytes<'_>) {
        self.encode_motor(out);
    }
}

impl nara_app::FixedCheckpoint for CompoundCollider2d {
    const KEY: &'static str = "nara.compound-collider-2d.v1";

    fn fixed_in_world(&self, world: &nara_ecs::World, owner: Entity) -> bool {
        // Generated chunks are restored as a group by TilemapColliderCheckpoint2d.
        world
            .get::<crate::tilemap::TilemapColliderOrder>(owner)
            .is_none()
    }

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn encode(&self, _: &nara_ecs::World, _: Entity, out: &mut FixedBytes<'_>) {
        self.encode_checkpoint(out);
    }
}

impl CompoundCollider2d {
    /// Writes the ordered local poses and shapes for both pending and committed geometry.
    pub fn encode_checkpoint(&self, out: &mut FixedBytes<'_>) {
        if self.boxes().is_empty() {
            out.len_prefix(self.parts().len());
            for part in self.parts() {
                part.encode_checkpoint(out);
            }
        } else {
            // Stream compact tile boxes in the same format without expanding the chunk.
            out.len_prefix(self.boxes().len());
            for &local in self.boxes() {
                CompoundPart2d::from(local).encode_checkpoint(out);
            }
        }
    }
}

impl CompoundPart2d {
    fn encode_checkpoint(&self, out: &mut FixedBytes<'_>) {
        pose(out, self.pose);
        match &self.shape {
            Collider2d::Box { half_extents } => {
                out.tag(0);
                out.floats(half_extents.to_array());
            }
            Collider2d::Circle { radius } => {
                out.tag(1);
                out.f32(*radius);
            }
            Collider2d::CapsuleX {
                half_height,
                radius,
            }
            | Collider2d::CapsuleY {
                half_height,
                radius,
            } => {
                out.tag(if matches!(self.shape, Collider2d::CapsuleY { .. }) {
                    2
                } else {
                    3
                });
                out.floats([*half_height, *radius]);
            }
            Collider2d::Segment { a, b } => {
                out.tag(4);
                out.floats(a.to_array());
                out.floats(b.to_array());
            }
            Collider2d::Polyline { vertices } | Collider2d::ConvexPolygon { points: vertices } => {
                out.tag(if matches!(self.shape, Collider2d::Polyline { .. }) {
                    5
                } else {
                    6
                });
                out.len_prefix(vertices.len());
                for point in vertices.iter() {
                    out.floats(point.to_array());
                }
            }
        }
    }
}

// A disabled entity is invisible to normal body queries. Restore its ECS policy along
// with the fixed timeline so the first reconciliation keeps the saved native handles.
impl nara_app::FixedCheckpoint for PhysicsDisablePolicy2d {
    const KEY: &'static str = "nara.physics-disable-policy-2d.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn encode(&self, _: &nara_ecs::World, _: Entity, out: &mut FixedBytes<'_>) {
        out.flag(*self == Self::Sleep);
    }
}

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint2d(Box<PhysicsWorld2d>);

impl PhysicsWorld2d {
    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint2d {
        PhysicsCheckpoint2d(Box::new(self.checkpoint_copy()))
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint2d) {
        *self = checkpoint.0.checkpoint_copy();
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose2d::from_native(body.position()),
                    velocity: Velocity2d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.body_order_key(sample.entity));
        samples
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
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
            identity,
            #[cfg(test)]
                synced_last_tick: _,
            #[cfg(test)]
                written_back_last_tick: _,
            #[cfg(test)]
                writeback_candidates_last_tick: _,
            synchronized: _,
            configured,
            custom_gravity,
            areas,
            one_way,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            pending_rebase_contacts,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            awake,
            writeback: _,
            velocity_kinematics,
            committed_tick,
            errors,
            joints,
            joint_errors,
        } = self;
        Self {
            native: clone_native(native),
            posture_residuals: posture_residuals.clone(),
            pending_pushes: pending_pushes.clone(),
            identity: identity.clone(),
            #[cfg(test)]
            synced_last_tick: 0,
            #[cfg(test)]
            written_back_last_tick: 0,
            #[cfg(test)]
            writeback_candidates_last_tick: 0,
            synchronized: false,
            configured: *configured,
            custom_gravity: *custom_gravity,
            areas: areas.clone(),
            one_way: one_way.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            pending_rebase_contacts: pending_rebase_contacts.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            awake: awake.clone(),
            writeback: Vec::new(),
            velocity_kinematics: velocity_kinematics.clone(),
            committed_tick: *committed_tick,
            errors: errors.clone(),
            joints: joints.clone(),
            joint_errors: joint_errors.clone(),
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

fn pose(out: &mut FixedBytes<'_>, value: PhysicsPose2d) {
    out.floats(value.translation.to_array());
    out.f32(value.rotation);
}

impl PhysicsWorld2d {
    pub fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties2d>)> {
        self.bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }
    pub fn committed_joint(&self, e: Entity) -> Option<Joint2d> {
        self.joints.get(&e).map(|j| j.spec)
    }

    /// Persistent simulation inputs and warm starts. Native handles, host interpolation
    /// output, ECS change ticks and scratch allocation order are process-local.
    pub fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.f32(self.native.integration_parameters.dt);
        self.encode_pending_pushes(out);
        out.flag(self.configured);
        out.flag(self.custom_gravity);
        out.len_prefix(self.pending_rebase_contacts.len());
        for (pair, started) in &self.pending_rebase_contacts {
            out.entity(pair.a);
            out.entity(pair.b);
            out.flag(*started);
            out.flag(pair.is_sensor);
            out.floats(pair.point.to_array());
            out.floats(pair.normal.to_array());
            out.f32(pair.penetration);
        }
        self.one_way.encode(&self.native.colliders, out);
        self.areas.encode(out);
        for &e in entities {
            let joint = self.joints.get(&e);
            out.option(
                joint.and_then(|entry| self.native.impulse_joints.get(entry.handle)),
                |out, j| {
                    out.option(joint.and_then(|entry| entry.motor), |out, motor| {
                        motor.encode_motor(out)
                    });
                    for i in 0..3 {
                        out.f32(j.impulses[i]);
                        out.f32(j.data.motors[i].impulse);
                        out.f32(j.data.limits[i].impulse);
                    }
                },
            );
            out.option(self.bodies.get(&e), |out, entry| {
                let body = &self.native.bodies[entry.handle];
                let sleep = body.activation();
                // Preserve the encoding of active bodies while distinguishing parked slots.
                out.tag(body.body_type() as u8 | (u8::from(entry.parked) << 7));
                if entry.parked {
                    out.flag(entry.explicit_body);
                }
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
                out.f32(body.user_torque());
                pose(out, PhysicsPose2d::from_native(body.next_position()));
                pose(out, entry.pose.previous);
                pose(out, entry.pose.current);
                out.option(entry.pose.character_target, |out, motor| {
                    pose(out, motor.target);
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
                out.option(self.posture_residuals.get(&e), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                // Stationary nonfixed bodies implicitly commit their unchanged pose each tick.
                out.u64(if body.is_fixed() {
                    entry.pose.tick
                } else {
                    self.committed_tick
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
                    pose(out, PhysicsPose2d::from_native(collider.position()));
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
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, Physics2dSet};
    use nara_app::{App, CoreStage, FixedDigestError};
    use nara_core::Quat;
    use nara_ecs::{Commands, Component, Disabled, IntoScheduleConfigs};
    use std::time::Duration;

    #[derive(Component)]
    struct ParkAfterMotor;

    fn parked_motor_bytes(rotation: Quat) -> Vec<u8> {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|mut commands: Commands, motors: Query<Entity, With<ParkAfterMotor>>| {
                for entity in &motors {
                    commands.entity(entity).insert(Disabled);
                }
            })
            .after(Physics2dSet::DriveCharacters)
            .before(Physics2dSet::SimulateBodies),
        )
        .unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Collider2d::circle(0.5),
                CharacterMotor2d::default(),
                PhysicsDisablePolicy2d::Sleep,
            ))
            .id();
        let step = Duration::from_millis(20);
        app.step_fixed(step).unwrap();
        app.world_mut().unwrap().entity_mut(entity).insert((
            Transform::from_rotation(rotation),
            CharacterMotor2d {
                velocity: Vec2::X,
                ..Default::default()
            },
            ParkAfterMotor,
        ));
        app.step_fixed(step).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let checkpoint = physics.capture_checkpoint();
        assert!(physics.bodies[&entity].parked);
        let snapshot = physics.bodies[&entity].pose.character_target.unwrap();
        assert_eq!(
            snapshot.before.rotation.to_array().map(f32::to_bits),
            rotation.to_array().map(f32::to_bits)
        );
        assert_eq!(
            snapshot.written.rotation.to_array().map(f32::to_bits),
            rotation.to_array().map(f32::to_bits)
        );
        let encode = |physics: &PhysicsWorld2d| {
            let mut bytes = FixedBytes::new(&|_| Some(1));
            physics.encode_solver_state(&[entity], &mut bytes);
            bytes.try_finish()
        };
        physics
            .bodies
            .get_mut(&entity)
            .unwrap()
            .pose
            .character_target
            .as_mut()
            .unwrap()
            .written
            .rotation = Quat::from_xyzw(f32::INFINITY, 0.0, 0.0, 1.0);
        assert!(matches!(encode(&physics), Err(FixedDigestError::NonFinite)));
        physics.restore_checkpoint(&checkpoint);
        assert_eq!(
            physics.bodies[&entity]
                .pose
                .character_target
                .unwrap()
                .written
                .rotation
                .to_array()
                .map(f32::to_bits),
            rotation.to_array().map(f32::to_bits)
        );
        encode(&physics).unwrap()
    }

    #[test]
    fn parked_motor_digests_use_canonical_quaternions_and_keep_raw_checkpoints() {
        for rotation in [
            Quat::from_rotation_z(3.5),
            Quat::from_xyzw(-1.0, 0.0, 0.0, -0.0),
            Quat::from_xyzw(-0.0, -1.0, 0.0, 0.0),
            Quat::from_xyzw(0.0, -0.0, -1.0, 0.0),
            Quat::from_xyzw(-0.0, -0.0, -0.0, -0.0),
        ] {
            assert_eq!(parked_motor_bytes(rotation), parked_motor_bytes(-rotation));
        }
    }
}
