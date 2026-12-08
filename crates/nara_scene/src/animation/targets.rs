#[cfg(feature = "runtime")]
use std::{collections::BTreeMap, sync::Arc};

#[cfg(feature = "runtime")]
use nara_core::EntityUuid;
pub use nara_scene_data::AnimationTargetBindings;

/// Maps the authored target UUIDs of one procedurally spawned instance to its entities.
/// Attach it to an animation player to share clips between instances of a cooked model.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, bevy_ecs::component::Component)]
pub struct AnimationTargetEntities(Arc<BTreeMap<EntityUuid, bevy_ecs::entity::Entity>>);

#[cfg(feature = "runtime")]
impl AnimationTargetEntities {
    #[must_use]
    pub fn new(entities: BTreeMap<EntityUuid, bevy_ecs::entity::Entity>) -> Self {
        Self(Arc::new(entities))
    }

    pub(super) fn get(&self, id: EntityUuid) -> Option<bevy_ecs::entity::Entity> {
        self.0.get(&id).copied()
    }
}

/// The scene's shared scope table and the UUID of this particular animation reference.
#[cfg(feature = "runtime")]
#[derive(bevy_ecs::component::Component)]
pub(crate) struct AnimationTargetScope(
    pub(crate) Arc<AnimationTargetBindings>,
    pub(crate) EntityUuid,
);

#[cfg(feature = "runtime")]
impl AnimationTargetScope {
    pub(crate) fn resolve(&self, authored: EntityUuid) -> EntityUuid {
        self.0.resolve(self.1, authored)
    }
}
