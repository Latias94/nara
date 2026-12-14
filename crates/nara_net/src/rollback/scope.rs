use std::collections::{HashMap, HashSet};

use nara_ecs::{ChildOf, Component, Disabled, Entity, World, bevy_ecs::component::ComponentId};
use nara_scene_data::EntityOrderKey;

use crate::NetError;

use super::{CanonicalDigest, digest::entity_order, world::check_unique_keys};

pub(super) type ScopeSource = Box<dyn Fn(&World, &mut Vec<Entity>)>;

/// Makes an entity host-owned in a shared world, even when its component types are registered
/// for rollback. Install this before the entity first participates in a session. Fixed systems
/// must keep host-owned presentation outside their simulation inputs and outputs.
/// Built-in simulation components and ancestors of simulation entities cannot be host-owned.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct RollbackLocal;

/// Makes an entity part of rollback before it acquires any other tracked component. This also
/// includes its spatial state and ancestors.
/// [`RollbackLocal`] takes precedence.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RollbackTracked;

pub(super) struct EntityScope {
    ordered: Vec<Entity>,
    ordinals: HashMap<Entity, u64>,
}

impl EntityScope {
    pub(super) fn direct_entities(
        world: &World,
        tracked: impl Iterator<Item = ComponentId>,
    ) -> impl Iterator<Item = Entity> {
        let tracked: HashSet<_> = tracked.collect();
        let local = world.component_id::<RollbackLocal>();
        world
            .archetypes()
            .iter()
            .filter(move |arch| {
                !local.is_some_and(|id| arch.contains(id))
                    && arch.components().iter().any(|id| tracked.contains(id))
            })
            .flat_map(|arch| arch.entities().iter().map(|row| row.id()))
    }

    pub(super) fn collect(world: &World, mut ordered: Vec<Entity>) -> Result<Self, NetError> {
        let mut included: HashSet<_> = ordered.iter().copied().collect();
        let mut next = 0;
        while let Some(&entity) = ordered.get(next) {
            next += 1;
            if let Some(edge) = world.get::<ChildOf>(entity) {
                let parent = edge.parent();
                if world.get::<RollbackLocal>(parent).is_some() {
                    return Err(NetError::InvalidConfig(
                        "rollback simulation entities cannot have a RollbackLocal ancestor",
                    ));
                }
                if !world.entities().contains_spawned(parent) {
                    return Err(NetError::MissingCheckpointEntity(parent));
                }
                if included.insert(parent) {
                    ordered.push(parent);
                }
            }
        }

        ordered.sort_unstable_by_key(|&entity| (entity_order(world, entity), entity));
        ordered.dedup();
        let ordinals = ordered
            .iter()
            .enumerate()
            .map(|(index, &entity)| (entity, index as u64))
            .collect();
        Ok(Self { ordered, ordinals })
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

    pub(super) fn write_digest(
        &self,
        world: &World,
        digest: &mut CanonicalDigest,
    ) -> Result<(), NetError> {
        if self.ordered.is_empty() {
            return Ok(());
        }
        check_unique_keys(
            self.ordered
                .iter()
                .map(|&entity| entity_order(world, entity)),
        )?;
        digest.push_str("entity-scope");
        digest.push_u64(self.ordered.len() as u64);
        for &entity in &self.ordered {
            self.push_entity(digest, entity_order(world, entity));
            digest.push_bool(world.get::<Disabled>(entity).is_some());
            let parent = world.get::<ChildOf>(entity);
            digest.push_bool(parent.is_some());
            if let Some(parent) = parent {
                self.push_entity(digest, entity_order(world, parent.parent()));
            }
        }
        Ok(())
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

pub(super) fn entities_with<T: Component>(world: &World) -> impl Iterator<Item = Entity> {
    let component = world.component_id::<T>();
    world
        .archetypes()
        .iter()
        .filter(move |arch| component.is_some_and(|id| arch.contains(id)))
        .flat_map(|arch| arch.entities().iter().map(|row| row.id()))
}

pub(super) fn reject_local_components(
    world: &World,
    components: &[Option<ComponentId>],
    message: &'static str,
) -> Result<(), NetError> {
    if let Some(local) = world.component_id::<RollbackLocal>()
        && world.archetypes().iter().any(|arch| {
            !arch.is_empty()
                && arch.contains(local)
                && components.iter().flatten().any(|&id| arch.contains(id))
        })
    {
        return Err(NetError::InvalidConfig(message));
    }
    Ok(())
}
