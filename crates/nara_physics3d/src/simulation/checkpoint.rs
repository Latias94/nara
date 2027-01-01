use nara_app::FixedBytes;
use nara_core::Vec3;
use nara_ecs::Entity;
use nara_physics::PhysicsBodySample;

use super::{ColliderSpec, PhysicsWorld3d};
use crate::{
    MassProperties3d, PhysicsBackend, PhysicsError3d, PhysicsPose3d, Velocity3d,
    backend::WorldInner3d,
};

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

impl PhysicsCheckpoint3d {
    /// Returns which solver backend captured this checkpoint.
    #[must_use]
    pub fn backend(&self) -> PhysicsBackend {
        match &self.0 {
            #[cfg(feature = "rapier")]
            CheckpointInner3d::Rapier(_) => PhysicsBackend::Rapier,
            #[cfg(feature = "baryx")]
            CheckpointInner3d::Baryx(_) => PhysicsBackend::Baryx,
        }
    }

    #[cfg(all(test, feature = "baryx"))]
    pub(crate) fn from_baryx_for_test(cp: crate::backend::baryx::BaryxCheckpoint3d) -> Self {
        Self(CheckpointInner3d::Baryx(Box::new(cp)))
    }
}

impl PhysicsWorld3d {
    /// Fallibly captures an in-memory solver checkpoint.
    pub fn try_capture_checkpoint(&self) -> Result<PhysicsCheckpoint3d, PhysicsError3d> {
        Ok(PhysicsCheckpoint3d(match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(world) => {
                CheckpointInner3d::Rapier(Box::new(world.checkpoint_copy()))
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => {
                CheckpointInner3d::Baryx(Box::new(world.try_capture_checkpoint()?))
            }
        }))
    }

    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint3d {
        self.try_capture_checkpoint()
            .expect("failed to capture committed PhysicsCheckpoint3d")
    }

    /// Restores `checkpoint` into this world only if backends match and the checkpoint verifies
    /// cleanly. On error, leaves `self` completely unchanged.
    pub fn try_restore_checkpoint(
        &mut self,
        checkpoint: &PhysicsCheckpoint3d,
    ) -> Result<(), PhysicsError3d> {
        let world_backend = self.backend();
        let cp_backend = checkpoint.backend();
        if world_backend != cp_backend {
            return Err(PhysicsError3d::CheckpointBackendMismatch {
                world: world_backend,
                checkpoint: cp_backend,
            });
        }
        match (&mut self.inner, &checkpoint.0) {
            #[cfg(feature = "rapier")]
            (WorldInner3d::Rapier(world), CheckpointInner3d::Rapier(saved)) => {
                *world = saved.checkpoint_copy();
                // Bevy's change ticks continue monotonically. Revisit ECS inputs once so pending
                // edits from the restored boundary are seen even if their old change ticks expired.
                world.reconcile_ecs = true;
                Ok(())
            }
            #[cfg(feature = "baryx")]
            (WorldInner3d::Baryx(world), CheckpointInner3d::Baryx(saved)) => {
                world.try_restore_checkpoint(saved)
            }
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            _ => Err(PhysicsError3d::CheckpointBackendMismatch {
                world: world_backend,
                checkpoint: cp_backend,
            }),
        }
    }

    /// Restores `checkpoint`, replacing the active backend atomically when both backends are
    /// compiled and the checkpoint belongs to the other backend.
    ///
    /// # Panics
    ///
    /// Panics if checkpoint verification or restoration fails. Prefer
    /// [`Self::try_restore_checkpoint`] to handle backend mismatches or corrupt checkpoints
    /// fallibly.
    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint3d) {
        if self.backend() == checkpoint.backend() {
            self.try_restore_checkpoint(checkpoint)
                .expect("PhysicsWorld3d::restore_checkpoint failed to restore checkpoint");
        } else {
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            if let WorldInner3d::Baryx(world) = &self.inner {
                world
                    .preflight_plain_checkpoint()
                    .expect("cannot replace a networked Baryx host with a plain checkpoint");
            }
            #[cfg(all(feature = "rapier", feature = "baryx"))]
            match &checkpoint.0 {
                CheckpointInner3d::Rapier(saved) => {
                    let mut restored = saved.checkpoint_copy();
                    restored.reconcile_ecs = true;
                    self.inner = WorldInner3d::Rapier(restored);
                }
                CheckpointInner3d::Baryx(saved) => {
                    let mut staged = crate::backend::baryx::BaryxWorld3d::default();
                    staged.try_restore_checkpoint(saved).expect(
                        "PhysicsWorld3d::restore_checkpoint failed to restore Baryx checkpoint",
                    );
                    self.inner = WorldInner3d::Baryx(staged);
                }
            }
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
            WorldInner3d::Rapier(world) => world.encode_solver_state(entities, out),
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(world) => world.encode_solver_state(entities, out),
        }
    }
}

#[cfg(all(test, any(not(feature = "rapier"), not(feature = "baryx"))))]
mod backend_contract_tests {
    use super::*;
    use crate::stateless::{CollisionError, StaticCollisionScene};

    #[cfg(not(feature = "rapier"))]
    #[test]
    fn single_backend_baryx_returns_typed_error_for_rapier_requests() {
        assert_eq!(
            PhysicsWorld3d::try_with_backend(PhysicsBackend::Rapier).err(),
            Some(PhysicsError3d::BackendUnavailable(PhysicsBackend::Rapier))
        );
        assert_eq!(
            StaticCollisionScene::with_ids_and_backend(PhysicsBackend::Rapier, []).err(),
            Some(CollisionError::BackendUnavailable(PhysicsBackend::Rapier))
        );
    }

    #[cfg(not(feature = "baryx"))]
    #[test]
    fn single_backend_rapier_returns_typed_error_for_baryx_requests() {
        assert_eq!(
            PhysicsWorld3d::try_with_backend(PhysicsBackend::Baryx).err(),
            Some(PhysicsError3d::BackendUnavailable(PhysicsBackend::Baryx))
        );
        assert_eq!(
            StaticCollisionScene::with_ids_and_backend(PhysicsBackend::Baryx, []).err(),
            Some(CollisionError::BackendUnavailable(PhysicsBackend::Baryx))
        );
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
