use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use bevy_ecs::{
    entity::Entity,
    entity_disabling::Disabled,
    world::{EntityWorldMut, World},
};

#[derive(Clone, Copy)]
pub(super) struct Activation {
    pub active: bool,
    pub restore: bool,
}

#[derive(Default)]
pub(super) struct Activations(BTreeMap<Entity, ActiveTarget>);

struct ActiveTarget {
    original: bool,
    owners: BTreeMap<Entity, Activation>,
}

impl ActiveTarget {
    fn active(&self) -> bool {
        self.owners
            .last_key_value()
            .map_or(self.original, |(_, claim)| claim.active)
    }
}

impl Activations {
    pub(super) fn apply(
        &mut self,
        world: &mut World,
        owner: Entity,
        current: &mut BTreeSet<Entity>,
        desired: BTreeMap<Entity, Activation>,
    ) {
        for &target in current
            .iter()
            .filter(|target| !desired.contains_key(target))
        {
            self.release(world, owner, target);
        }
        current.clear();
        for (target, claim) in desired {
            let Ok(entity) = world.get_entity_mut(target) else {
                continue;
            };
            let entry = self.0.entry(target).or_insert_with(|| ActiveTarget {
                original: !entity.contains::<Disabled>(),
                owners: BTreeMap::new(),
            });
            entry.owners.insert(owner, claim);
            current.insert(target);
            set_active(entity, entry.active());
        }
    }

    pub(super) fn release_all(
        &mut self,
        world: &mut World,
        owner: Entity,
        targets: BTreeSet<Entity>,
    ) {
        for target in targets {
            self.release(world, owner, target);
        }
    }

    fn release(&mut self, world: &mut World, owner: Entity, target: Entity) {
        let Entry::Occupied(mut entry) = self.0.entry(target) else {
            return;
        };
        let state = entry.get_mut();
        if let Some(claim) = state.owners.remove(&owner)
            && !claim.restore
        {
            state.original = claim.active;
        }
        if let Ok(entity) = world.get_entity_mut(target) {
            set_active(entity, state.active());
        }
        if state.owners.is_empty() {
            entry.remove();
        }
    }
}

fn set_active(mut entity: EntityWorldMut<'_>, active: bool) {
    let disabled = entity.contains::<Disabled>();
    if disabled && active {
        entity.remove::<Disabled>();
    } else if !disabled && !active {
        entity.insert(Disabled);
    }
}
