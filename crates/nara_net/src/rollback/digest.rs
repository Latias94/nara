pub use nara_input::replay::CanonicalDigest;

use nara_ecs::{Entity, World};
use nara_scene_data::{EntityIdentity, EntityOrderKey};

use crate::NetTick;

/// Digests are labeled with the tick whose simulation has completed. `predicted` stores
/// the first speculative result. `confirmed` stores the final result after replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncDigestRecord {
    pub tick: NetTick,
    pub predicted: Option<[u8; 32]>,
    pub confirmed: Option<[u8; 32]>,
    pub authoritative: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("desync at {tick:?}: local {local_digest:02x?}, remote {remote_digest:02x?}")]
pub struct DesyncReport {
    pub tick: NetTick,
    pub local_digest: [u8; 32],
    pub remote_digest: [u8; 32],
}

pub(super) fn entity_order(world: &World, entity: Entity) -> EntityOrderKey {
    EntityOrderKey::new(entity, world.get::<EntityIdentity>(entity))
}

pub(super) fn push_entity(digest: &mut CanonicalDigest, key: EntityOrderKey) {
    match key {
        EntityOrderKey::Authored(uuid) => {
            digest.push_u8(0);
            digest.push_bytes(uuid.as_uuid().as_bytes());
        }
        EntityOrderKey::Runtime(entity) => {
            digest.push_u8(1);
            digest.push_u64(entity.to_bits());
        }
    }
}
