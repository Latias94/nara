use nara_core::EntityUuid;
use nara_ecs::{Component, Entity};

/// The UUID of an authored entity. Cooked scene and prefab instances populate it on spawn.
/// Code-first entities can supply an identity for stable ordering in spatial systems.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[component(immutable, summary_tick)]
pub struct EntityIdentity(pub EntityUuid);

/// Orders authored identities first, followed by entities without a UUID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntityOrderKey {
    Authored(EntityUuid),
    Runtime(Entity),
}

impl EntityOrderKey {
    #[must_use]
    pub fn new(entity: Entity, identity: Option<&EntityIdentity>) -> Self {
        identity.map_or(Self::Runtime(entity), |identity| Self::Authored(identity.0))
    }
}
