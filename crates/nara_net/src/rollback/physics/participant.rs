//! One solver per dimension. A CoW slot belongs to a specific host and its page pool.
use crate::NetError;
use nara_ecs::{Resource, World};

pub(super) fn required<P: Resource>(world: &World) -> Result<&P, NetError> {
    world
        .get_resource::<P>()
        .ok_or(NetError::UnsupportedRollbackResource(
            std::any::type_name::<P>(),
        ))
}

pub(super) fn host_error(error: impl std::fmt::Display) -> NetError {
    NetError::PhysicsHost(error.to_string())
}

macro_rules! physics_participants {
    ($physics:ident, $checkpoint:ident, $restore:ident, $plugin:path, $id:literal,
     $push:ident, $network:literal, $snapshot:path) => {
        use super::participant::{host_error, required};
        use crate::participant::{CheckpointParticipant, ParticipantSlot};
        use std::any::{Any, TypeId};

        fn register_solver(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
            #[cfg(feature = $network)]
            if required::<$physics>(runner.app().world())?.is_networked_baryx() {
                runner
                    .register_participant(Networked)?
                    .register_portable(Networked)?;
                return Ok(());
            }
            runner.register_participant(Standalone)?;
            Ok(())
        }

        struct Standalone;
        impl Standalone {
            fn physics(world: &World) -> Result<&$physics, NetError> {
                let physics = required::<$physics>(world)?;
                #[cfg(feature = $network)]
                if physics.is_networked_baryx() {
                    return Err(NetError::InvalidConfig(
                        "networked physics requires a new rollback runner",
                    ));
                }
                Ok(physics)
            }

            fn checkpoint(slot: &dyn Any) -> Result<&$checkpoint, NetError> {
                slot.downcast_ref()
                    .ok_or(NetError::InvalidConfig("wrong physics checkpoint type"))
            }
        }

        impl CheckpointParticipant for Standalone {
            fn id(&self) -> &'static str {
                $id
            }
            fn covers_resource(&self) -> Option<TypeId> {
                Some(TypeId::of::<$physics>())
            }
            fn covers_plugin(&self) -> Option<nara_app::PluginId> {
                Some($plugin)
            }

            fn capture_into(
                &self,
                world: &mut World,
                slot: &mut ParticipantSlot,
            ) -> Result<(), NetError> {
                let checkpoint = Self::physics(world)?
                    .try_capture_checkpoint()
                    .map_err(host_error)?;
                *slot = Some(Box::new(checkpoint));
                Ok(())
            }

            fn preflight_restore(&self, world: &World, slot: &dyn Any) -> Result<(), NetError> {
                Self::checkpoint(slot)?;
                if world.contains_resource::<$physics>() {
                    Self::physics(world)?;
                }
                Ok(())
            }

            fn restore(&self, world: &mut World, slot: &dyn Any) -> Result<(), NetError> {
                $restore(
                    world,
                    Some(Self::checkpoint(slot)?),
                    $physics::try_restore_checkpoint,
                )
            }

            fn recycle(&self, _: &mut World, slot: &mut ParticipantSlot) {
                *slot = None;
            }

            fn digest(&self, world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
                // Scope-aware solver and contact writers live in physics::digest.
                digest.$push(Self::physics(world)?.gravity())?;
                Ok(())
            }
        }

        #[cfg(feature = $network)]
        struct Networked;

        #[cfg(feature = $network)]
        impl Networked {
            fn checkpoint(slot: &dyn Any) -> Result<&$snapshot, NetError> {
                slot.downcast_ref::<Option<$snapshot>>()
                    .and_then(Option::as_ref)
                    .ok_or(NetError::InvalidConfig(
                        "missing or mismatched Baryx checkpoint",
                    ))
            }

            fn physics(world: &World) -> Result<&$physics, NetError> {
                use reelback_core::RollbackBackend;
                let physics = required::<$physics>(world)?;
                let host = physics
                    .networked_host()
                    .ok_or(NetError::InvalidConfig("missing Baryx host"))?;
                if host.tick().map_err(host_error)?.0
                    != required::<nara_app::FixedTime>(world)?.tick()
                {
                    return Err(NetError::PhysicsHost(
                        concat!($network, " frame differs from the fixed clock").into(),
                    ));
                }
                Ok(physics)
            }

            fn physics_mut(world: &mut World) -> Result<&mut $physics, NetError> {
                let physics = world
                    .get_resource_mut::<$physics>()
                    .ok_or(NetError::UnsupportedRollbackResource(stringify!($physics)))?;
                Ok(physics.into_inner())
            }
        }

        #[cfg(feature = $network)]
        impl CheckpointParticipant for Networked {
            fn id(&self) -> &'static str {
                $network
            }
            fn covers_resource(&self) -> Option<TypeId> {
                Some(TypeId::of::<$physics>())
            }
            fn covers_plugin(&self) -> Option<nara_app::PluginId> {
                Some($plugin)
            }

            fn capture_into(
                &self,
                world: &mut World,
                slot: &mut ParticipantSlot,
            ) -> Result<(), NetError> {
                Self::physics(world)?;
                let slot = slot
                    .get_or_insert_with(|| Box::new(None::<$snapshot>))
                    .downcast_mut::<Option<$snapshot>>()
                    .ok_or(NetError::InvalidConfig("mismatched Baryx capture slot"))?;
                world
                    .resource_mut::<$physics>()
                    .bypass_change_detection()
                    .capture_networked_into(slot)
                    .map_err(host_error)
            }

            fn preflight_restore(&self, world: &World, slot: &dyn Any) -> Result<(), NetError> {
                // A failed step may leave the live clock ahead of the solver during rescue.
                required::<$physics>(world)?
                    .preflight_networked_restore(Self::checkpoint(slot)?)
                    .map_err(host_error)
            }

            fn restore(&self, world: &mut World, slot: &dyn Any) -> Result<(), NetError> {
                let saved = Self::checkpoint(slot)?;
                Self::physics_mut(world)?
                    .restore_networked(saved)
                    .map_err(host_error)
            }

            fn recycle(&self, world: &mut World, slot: &mut ParticipantSlot) {
                let Some(mut erased) = slot.take() else {
                    return;
                };
                if let Some(saved) = erased.downcast_mut::<Option<$snapshot>>()
                    && let Some(mut physics) = world.get_resource_mut::<$physics>()
                {
                    // Ownership validation rejects a replacement host. In that case dropping
                    // the slot releases its leases without donating pages to the wrong pool.
                    let _ = physics
                        .bypass_change_detection()
                        .recycle_networked_slot(saved);
                }
            }

            fn digest(&self, world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
                let physics = Self::physics(world)?;
                digest.$push(physics.gravity())?;
                digest.push_bytes(&physics.networked_full_digest().map_err(host_error)?);
                Ok(())
            }
        }

        #[cfg(feature = $network)]
        impl crate::participant::PortableParticipant for Networked {
            fn section_id(&self) -> &'static str {
                $network
            }

            fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
                Self::physics(world)?
                    .export_portable_networked()
                    .map_err(host_error)
            }

            fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
                // The envelope installs the fixed clock before importing into the candidate.
                let tick = required::<nara_app::FixedTime>(world)?.tick();
                let frame = Self::physics_mut(world)?
                    .import_portable_networked(bytes)
                    .map_err(host_error)?;
                if frame.0 != tick {
                    return Err(NetError::PortableCheckpoint(
                        concat!($network, " frame mismatch").into(),
                    ));
                }
                Ok(())
            }
        }
    };
}
pub(super) use physics_participants;
