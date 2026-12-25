use nara_app::FixedBytes;
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_physics::PhysicsBodySample;

use super::{ColliderSpec, PhysicsWorld3d};
use crate::{MassProperties3d, PhysicsPose3d, Velocity3d, backend::WorldInner3d};

enum CheckpointInner3d {
    #[cfg(feature = "rapier")]
    Rapier(Box<crate::backend::rapier::RapierWorld3d>),
    #[cfg(feature = "baryx")]
    Baryx(Box<crate::backend::baryx::BaryxCheckpoint3d>),
}

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint3d(CheckpointInner3d);

impl PhysicsWorld3d {
    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint3d {
        PhysicsCheckpoint3d(match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                CheckpointInner3d::Rapier(Box::new(world.checkpoint_copy()))
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                CheckpointInner3d::Baryx(Box::new(world.capture_checkpoint()))
            }
        })
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint3d) {
        match (&mut self.inner, &checkpoint.0) {
            #[cfg(feature = "rapier")]
            (WorldInner3d::Rapier(world), CheckpointInner3d::Rapier(saved)) => {
                *world = saved.checkpoint_copy();
                // Bevy's change ticks continue monotonically. Revisit ECS inputs once so pending
                // edits from the restored boundary are seen even if their old change ticks expired.
                world.reconcile_ecs = true;
            }
            #[cfg(feature = "baryx")]
            (WorldInner3d::Baryx(world), CheckpointInner3d::Baryx(saved)) => {
                world.restore_checkpoint(saved);
            }
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            _ => panic!("cannot restore a PhysicsCheckpoint3d from a different backend"),
        }
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.committed_bodies(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.committed_bodies(),
        }
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec3>> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.committed_contacts(),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.committed_contacts(),
        }
    }

    pub fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties3d>)> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.committed_collider_spec(e),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.committed_collider_spec(e),
        }
    }

    pub fn committed_joint(
        &self,
        e: Entity,
    ) -> Option<(crate::Joint3d, Option<crate::JointMotor3d>)> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.committed_joint(e),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.committed_joint(e),
        }
    }

    /// Persistent simulation inputs and warm starts. Native handles, host interpolation
    /// output, ECS change ticks and scratch allocation order are process-local.
    pub fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => world.encode_solver_state(entities, out),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.encode_solver_state(entities, out),
        }
    }
}

#[test]
fn solver_pose_digest_ignores_quaternion_sign() {
    use nara_core::Quat;
    let encode = |rotation| {
        let mut out = FixedBytes::new(&|_| None);
        let value = PhysicsPose3d {
            rotation,
            ..PhysicsPose3d::IDENTITY
        };
        out.floats(value.translation.to_array());
        out.quat(value.rotation.to_array());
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
