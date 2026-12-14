use std::collections::{HashMap, HashSet};

use nara_ecs::{Component, Entity, World, bevy_ecs::component::ComponentId};
use nara_scene_data::EntityOrderKey;

use super::{CanonicalDigest, digest::entity_order};

/// Makes an entity host-owned in a shared world, even when its component types are registered
/// for rollback. Install this before the entity first participates in a session. Fixed systems
/// must keep host-owned presentation outside their simulation inputs and outputs.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct RollbackLocal;

/// Makes an entity part of rollback before it acquires any other tracked component. This also
/// includes its transforms when a built-in system has registered scoped transform capture.
/// [`RollbackLocal`] takes precedence.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RollbackTracked;

pub(super) struct EntityScope {
    ordered: Vec<Entity>,
    ordinals: HashMap<Entity, u64>,
}

impl EntityScope {
    pub(super) fn collect(world: &World, tracked: impl Iterator<Item = ComponentId>) -> Self {
        let tracked: HashSet<_> = tracked.collect();
        let local = world.component_id::<RollbackLocal>();
        let mut ordered: Vec<_> = world
            .archetypes()
            .iter()
            .filter(|arch| {
                !local.is_some_and(|id| arch.contains(id))
                    && arch.components().iter().any(|id| tracked.contains(id))
            })
            .flat_map(|arch| arch.entities().iter().map(|row| row.id()))
            .collect();
        ordered.sort_unstable_by_key(|&entity| entity_order(world, entity));
        let ordinals = ordered
            .iter()
            .enumerate()
            .map(|(index, &entity)| (entity, index as u64))
            .collect();
        Self { ordered, ordinals }
    }

    pub(super) fn entities(&self) -> &[Entity] {
        &self.ordered
    }

    pub(super) fn ordinal(&self, entity: Entity) -> Option<u64> {
        self.ordinals.get(&entity).copied()
    }

    pub(super) fn rows<'w, T: Component>(
        &self,
        world: &'w World,
    ) -> impl Iterator<Item = (Entity, &'w T)> {
        self.ordered
            .iter()
            .filter_map(|&entity| world.get::<T>(entity).map(|value| (entity, value)))
    }

    pub(super) fn push_entity(&self, digest: &mut CanonicalDigest, key: EntityOrderKey) {
        match key {
            EntityOrderKey::Authored(uuid) => {
                digest.push_u8(0);
                digest.push_bytes(uuid.as_uuid().as_bytes());
            }
            EntityOrderKey::Runtime(entity) => {
                // Anonymous entities have the same relative order across peers. Host-owned
                // entities can consume slots without changing their simulation ordinals.
                digest.push_u8(1);
                digest.push_u64(self.ordinal(entity).unwrap_or(u64::MAX));
            }
        }
    }
}
