use std::{collections::BTreeMap, sync::Arc};

use nara_core::EntityUuid;

/// Maps the authored target UUIDs of one procedurally spawned instance to its entities.
/// Attach it to an animation player to share clips between instances of a cooked model.
#[derive(Clone, Debug, nara_ecs::Component, PartialEq)]
pub struct AnimationTargetEntities(pub(crate) Arc<BTreeMap<EntityUuid, nara_ecs::Entity>>);

impl AnimationTargetEntities {
    #[must_use]
    pub fn new(entities: BTreeMap<EntityUuid, nara_ecs::Entity>) -> Self {
        Self(Arc::new(entities))
    }

    pub(super) fn get(&self, id: EntityUuid) -> Option<nara_ecs::Entity> {
        self.0.get(&id).copied()
    }
}
