use super::*;
use crate::{PhysicsDisablePolicy2d, Velocity2d};
use nara_app::FixedBytes;
use nara_physics::PhysicsBodySample;

impl JointMotor2d {
    pub(crate) fn encode_motor(&self, out: &mut FixedBytes<'_>) {
        out.floats(self.values());
    }
    fn values(&self) -> [f32; 5] {
        [
            self.target_pos,
            self.target_vel,
            self.stiffness,
            self.damping,
            self.max_force,
        ]
    }
}

impl nara_app::FixedCheckpoint for JointMotor2d {
    const KEY: &'static str = "nara.joint-motor-2d.v1";

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.values().map(f32::to_bits) == saved.values().map(f32::to_bits)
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
        self.shape.encode_geometry(out);
    }
}

impl Collider2d {
    pub(crate) fn encode_geometry(&self, out: &mut FixedBytes<'_>) {
        match self {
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
                out.tag(if matches!(self, Collider2d::CapsuleY { .. }) {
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
                out.tag(if matches!(self, Collider2d::Polyline { .. }) {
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

fn pose(out: &mut FixedBytes<'_>, value: PhysicsPose2d) {
    out.floats(value.translation.to_array());
    out.f32(value.rotation);
}

enum CheckpointInner2d {
    #[cfg(feature = "rapier")]
    Rapier(Box<crate::backend::rapier::RapierWorld2d>),
    #[cfg(feature = "baryx")]
    Baryx(Box<crate::backend::baryx::BaryxCheckpoint2d>),
}

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint2d(CheckpointInner2d);

impl PhysicsCheckpoint2d {
    /// Returns which solver backend produced this checkpoint.
    #[must_use]
    pub fn backend(&self) -> PhysicsBackend {
        match &self.0 {
            #[cfg(feature = "rapier")]
            CheckpointInner2d::Rapier(_) => PhysicsBackend::Rapier,
            #[cfg(feature = "baryx")]
            CheckpointInner2d::Baryx(_) => PhysicsBackend::Baryx,
        }
    }

    #[cfg(all(test, feature = "baryx"))]
    pub(crate) fn from_baryx_for_test(cp: crate::backend::baryx::BaryxCheckpoint2d) -> Self {
        Self(CheckpointInner2d::Baryx(Box::new(cp)))
    }
}

impl PhysicsWorld2d {
    /// Fallibly captures an in-memory solver checkpoint.
    pub fn try_capture_checkpoint(&self) -> Result<PhysicsCheckpoint2d, PhysicsError2d> {
        Ok(PhysicsCheckpoint2d(match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                CheckpointInner2d::Rapier(Box::new(world.checkpoint_copy()))
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                CheckpointInner2d::Baryx(Box::new(world.try_capture_checkpoint()?))
            }
        }))
    }

    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint2d {
        self.try_capture_checkpoint()
            .expect("failed to capture committed PhysicsCheckpoint2d")
    }

    /// Restores solver state from `checkpoint`, returning [`PhysicsError2d::BackendMismatch`]
    /// or [`PhysicsError2d::CheckpointFailed`] without mutating this world on failure.
    pub fn try_restore_checkpoint(
        &mut self,
        checkpoint: &PhysicsCheckpoint2d,
    ) -> Result<(), PhysicsError2d> {
        let world = self.backend();
        let saved = checkpoint.backend();
        if world != saved {
            return Err(PhysicsError2d::BackendMismatch {
                world,
                checkpoint: saved,
            });
        }
        match (&mut self.inner, &checkpoint.0) {
            #[cfg(feature = "rapier")]
            (WorldInner2d::Rapier(world), CheckpointInner2d::Rapier(saved)) => {
                *world = saved.checkpoint_copy();
                Ok(())
            }
            #[cfg(feature = "baryx")]
            (WorldInner2d::Baryx(world), CheckpointInner2d::Baryx(saved)) => {
                world.try_restore_checkpoint(saved)
            }
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            _ => Err(PhysicsError2d::BackendMismatch {
                world,
                checkpoint: saved,
            }),
        }
    }

    /// Restores solver state from a checkpoint captured from the same [`PhysicsBackend`].
    ///
    /// # Panics
    ///
    /// Panics if `checkpoint.backend() != self.backend()` or checkpoint verification fails.
    /// Use [`Self::try_restore_checkpoint`] to handle errors fallibly.
    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint2d) {
        self.try_restore_checkpoint(checkpoint)
            .expect("PhysicsWorld2d::restore_checkpoint failed to restore checkpoint");
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.committed_bodies(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.committed_bodies(),
        }
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec2>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.committed_contacts(),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.committed_contacts(),
        }
    }

    pub fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties2d>)> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.committed_collider_spec(e),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.committed_collider_spec(e),
        }
    }

    pub fn committed_joint(&self, e: Entity) -> Option<Joint2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.committed_joint(e),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.committed_joint(e),
        }
    }

    /// Persistent simulation inputs and warm starts. Native handles, host interpolation
    /// output, ECS change ticks and scratch allocation order are process-local.
    /// Networked Baryx contributes the entire shared Host and companion digest,
    /// using the registered EntityKeys as the ordering authority.
    pub fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        #[cfg(feature = "reelback")]
        if self.is_networked_baryx() {
            match self.networked_full_digest() {
                Ok(digest) => out.bytes(&digest),
                Err(error) => out.fail(nara_app::FixedDigestError::Encoding(Box::new(error))),
            }
            return;
        }
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => world.encode_solver_state(entities, out),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world.encode_solver_state(entities, out),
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

    #[test]
    fn motor_checkpoint_compares_nan_payloads_by_bits() {
        use nara_app::FixedCheckpoint;
        let motor = JointMotor2d {
            target_vel: f32::from_bits(0x7fc00001),
            ..Default::default()
        };
        assert!(motor.same_fixed_state(&motor));
        assert!(!motor.same_fixed_state(&JointMotor2d {
            target_vel: f32::from_bits(0x7fc00002),
            ..motor
        }));
    }

    #[derive(Component)]
    struct ParkAfterMotor;

    fn parked_motor_bytes(backend: PhysicsBackend, rotation: Quat) -> Vec<u8> {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::with_backend(backend))
            .unwrap();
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
        assert!(physics.test_body(entity).0);
        let snapshot = physics.test_body(entity).1.pose.character_target.unwrap();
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
            .test_body(entity)
            .1
            .pose
            .character_target
            .as_mut()
            .unwrap()
            .written
            .rotation = Quat::from_xyzw(f32::INFINITY, 0.0, 0.0, 1.0);
        assert!(matches!(encode(&physics), Err(FixedDigestError::NonFinite)));
        physics.restore_checkpoint(&checkpoint);
        assert_eq!(
            physics
                .test_body(entity)
                .1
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
        for &backend in TEST_BACKENDS {
            for rotation in [
                Quat::from_rotation_z(3.5),
                Quat::from_xyzw(-1.0, 0.0, 0.0, -0.0),
                Quat::from_xyzw(-0.0, -1.0, 0.0, 0.0),
                Quat::from_xyzw(0.0, -0.0, -1.0, 0.0),
                Quat::from_xyzw(-0.0, -0.0, -0.0, -0.0),
            ] {
                assert_eq!(
                    parked_motor_bytes(backend, rotation),
                    parked_motor_bytes(backend, -rotation)
                );
            }
        }
    }
}
