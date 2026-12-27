use std::collections::{HashMap, HashSet};

use nara_ecs::{ChildOf, Component, Disabled, Entity, World, bevy_ecs::component::ComponentId};
use nara_scene_data::{EntityIdentity, EntityOrderKey};
use reelback_core::EntityKey;

use crate::NetError;

use super::{CanonicalDigest, digest::entity_order};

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

/// Stable incarnation for code-first simulation entities. A networked physics binding
/// already supplies this key. If both are present, they must agree.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackIdentity(pub EntityKey);

impl RollbackIdentity {
    /// Provide the same ordering to spatial and navigation systems when spawning a runtime
    /// entity without an authored UUID. Both parts of the incarnation are significant.
    #[must_use]
    pub fn spatial_identity(self) -> EntityIdentity {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.0.network_id.get().to_be_bytes());
        bytes[8..12].copy_from_slice(&self.0.spawn_incarnation.to_be_bytes());
        EntityIdentity(nara_core::EntityUuid::try_from_bytes(bytes).expect("nonzero network id"))
    }
}

pub(super) fn network_key(world: &World, entity: Entity) -> Result<Option<EntityKey>, NetError> {
    let key = world.get::<RollbackIdentity>(entity).map(|id| id.0);
    #[cfg(feature = "baryx-2d")]
    let key = merge_key(
        key,
        world
            .get_resource::<nara_physics2d::PhysicsWorld2d>()
            .and_then(|p| p.networked_entity_key(entity)),
    )?;
    #[cfg(feature = "baryx-3d")]
    let key = merge_key(
        key,
        world
            .get_resource::<nara_physics3d::PhysicsWorld3d>()
            .and_then(|p| p.networked_entity_key(entity)),
    )?;
    Ok(key)
}

#[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
fn merge_key(a: Option<EntityKey>, b: Option<EntityKey>) -> Result<Option<EntityKey>, NetError> {
    if matches!((a,b), (Some(x),Some(y)) if x != y) {
        return Err(NetError::InvalidConfig(
            "conflicting rollback and physics entity keys",
        ));
    }
    Ok(a.or(b))
}

/// Canonical order for capture, digest and pruning of speculative entities. Check UUIDs
/// independently because a second subsystem may still use them to order its own work.
pub(super) fn sort_entities(world: &World, entities: &mut Vec<Entity>) -> Result<(), NetError> {
    let mut rows = Vec::with_capacity(entities.len());
    let mut seen = HashSet::with_capacity(entities.len());
    let mut keys = HashSet::new();
    let mut uuids = HashSet::new();
    let mut anonymous = false;
    for &entity in entities.iter() {
        if !seen.insert(entity) {
            continue;
        }
        let key = network_key(world, entity)?;
        let order = entity_order(world, entity);
        if key.is_some_and(|k| !keys.insert(k))
            || matches!(order, EntityOrderKey::Authored(id) if !uuids.insert(id))
        {
            return Err(NetError::InvalidConfig(
                "duplicate identity in rollback scope",
            ));
        }
        anonymous |= key.is_none() && matches!(order, EntityOrderKey::Runtime(_));
        rows.push((key, order, entity));
    }
    let networked = !keys.is_empty()
        || world
            .get_resource::<super::NetworkBindings>()
            .is_some_and(|bindings| !bindings.identities.is_empty());
    #[cfg(feature = "baryx-2d")]
    let networked = networked
        || world
            .get_resource::<nara_physics2d::PhysicsWorld2d>()
            .is_some_and(nara_physics2d::PhysicsWorld2d::is_networked_baryx);
    #[cfg(feature = "baryx-3d")]
    let networked = networked
        || world
            .get_resource::<nara_physics3d::PhysicsWorld3d>()
            .is_some_and(nara_physics3d::PhysicsWorld3d::is_networked_baryx);
    if networked {
        if anonymous {
            return Err(NetError::InvalidConfig(
                "networked simulation entities and parents need stable identities",
            ));
        }
        #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
        super::navigation::validate_identities(
            world,
            rows.iter().filter_map(|&(_, order, entity)| {
                matches!(order, EntityOrderKey::Runtime(_)).then_some(entity)
            }),
        )?;
    }
    rows.sort_unstable();
    entities.clear();
    entities.extend(rows.into_iter().map(|(_, _, entity)| entity));
    Ok(())
}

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

        sort_entities(world, &mut ordered)?;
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
        digest.push_str("entity-scope");
        digest.push_u64(self.ordered.len() as u64);
        for &entity in &self.ordered {
            self.push_entity(digest, entity_order(world, entity));
            let key = network_key(world, entity)?;
            digest.push_bool(key.is_some());
            if let Some(key) = key {
                digest.push_u64(key.network_id.get());
                digest.push_u32(key.spawn_incarnation);
            }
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
                // The scope table binds this ordinal to the complete network key. Anonymous
                // standalone worlds retain their original relative simulation order.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(id: u64, incarnation: u32) -> RollbackIdentity {
        RollbackIdentity(EntityKey::try_from_raw(id, incarnation).unwrap())
    }

    #[test]
    fn network_order_includes_the_parent_and_distinguishes_incarnations() {
        let digest = |reverse: bool, incarnation| {
            let mut world = World::new();
            let mut ids = [Entity::PLACEHOLDER; 2];
            for index in if reverse { [1, 0] } else { [0, 1] } {
                if reverse {
                    world.spawn((RollbackLocal, identity(50, 2)));
                }
                ids[index] = world.spawn(identity(50 + index as u64, incarnation)).id();
            }
            world.entity_mut(ids[1]).insert(ChildOf(ids[0]));
            let scope = EntityScope::collect(&world, vec![ids[1], ids[1]]).unwrap();
            assert_eq!(scope.entities(), &ids);
            let mut digest = CanonicalDigest::new("network-order");
            scope.write_digest(&world, &mut digest).unwrap();
            digest.finish()
        };
        assert_eq!(digest(false, 2), digest(true, 2));
        assert_ne!(digest(false, 2), digest(false, 3));
        assert_ne!(
            identity(50, 2).spatial_identity(),
            identity(50, 3).spatial_identity()
        );
    }

    #[test]
    fn reject_unidentified_ancestors_and_duplicate_network_keys() {
        let mut world = World::new();
        let parent = world.spawn_empty().id();
        let child = world.spawn((identity(3, 0), ChildOf(parent))).id();
        assert!(EntityScope::collect(&world, vec![child]).is_err());
        world.entity_mut(parent).insert(identity(3, 0));
        assert!(EntityScope::collect(&world, vec![child]).is_err());
        world.entity_mut(parent).insert(identity(3, 1));
        let scope = EntityScope::collect(&world, vec![child]).unwrap();
        assert_eq!(scope.entities(), &[child, parent]);
    }
}
