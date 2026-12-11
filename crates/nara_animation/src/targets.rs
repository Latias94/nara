use std::{collections::BTreeMap, sync::Arc};

use nara_core::EntityUuid;

/// Maps the authored target UUIDs of one procedurally spawned instance to its entities.
/// Attach it to an animation player to share clips between instances of a cooked model.
#[derive(Clone, Debug, bevy_ecs::component::Component)]
pub struct AnimationTargetEntities(Arc<BTreeMap<EntityUuid, bevy_ecs::entity::Entity>>);

impl AnimationTargetEntities {
    #[must_use]
    pub fn new(entities: BTreeMap<EntityUuid, bevy_ecs::entity::Entity>) -> Self {
        Self(Arc::new(entities))
    }

    pub(super) fn get(&self, id: EntityUuid) -> Option<bevy_ecs::entity::Entity> {
        self.0.get(&id).copied()
    }
}
