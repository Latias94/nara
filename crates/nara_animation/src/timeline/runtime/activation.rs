use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use nara_ecs::{
    Disabled, Entity, On, ResMut, Resource, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        lifecycle::{Insert, Remove},
    },
};

#[derive(Clone, Copy)]
pub(super) struct Activation {
    pub active: bool,
    pub restore: bool,
}

// Bevy fires Insert for replacement as well as addition. A replacement from outside
// Timeline takes ownership even if the entity already has Disabled.
#[derive(Default, Resource)]
pub(super) struct ActivationDisables(BTreeMap<Entity, DisableSource>);

enum DisableSource {
    Inserting(Entity),
    Owned(Entity),
}

impl ActivationDisables {
    fn owner(&self, entity: Entity) -> Option<Entity> {
        match self.0.get(&entity) {
            Some(DisableSource::Owned(owner)) => Some(*owner),
            _ => None,
        }
    }

    pub(super) fn suspends(world: &World, entity: Entity) -> bool {
        let Ok(row) = world.get_entity(entity) else {
            return false;
        };
        if row.contains::<Disabled>() && world.resource::<Self>().owner(entity) != Some(entity) {
            return true;
        }
        // Timeline can release its own Disabled marker. Custom disabling components belong to
        // their owners and always suspend playback.
        let disabled = world.component_id::<Disabled>();
        world
            .get_resource::<DefaultQueryFilters>()
            .is_some_and(|filters| {
                filters
                    .disabling_ids()
                    .any(|id| Some(id) != disabled && row.contains_id(id))
            })
    }

    pub(super) fn inserted(event: On<Insert<Disabled>>, mut sources: ResMut<Self>) {
        if let Entry::Occupied(mut entry) = sources.0.entry(event.entity) {
            match *entry.get() {
                DisableSource::Inserting(owner) => {
                    entry.insert(DisableSource::Owned(owner));
                }
                DisableSource::Owned(_) => {
                    entry.remove();
                }
            }
        }
    }

    pub(super) fn removed(event: On<Remove<Disabled>>, mut sources: ResMut<Self>) {
        sources.0.remove(&event.entity);
    }
}

#[derive(Default)]
pub(super) struct Activations(BTreeMap<Entity, ActiveTarget>);

struct ActiveTarget {
    original: bool,
    owners: BTreeMap<Entity, Activation>,
}

impl ActiveTarget {
    fn sync(&self, world: &mut World, target: Entity) {
        let Ok(entity) = world.get_entity(target) else {
            return;
        };
        let disabled = entity.contains::<Disabled>();
        let (active, owner) = self
            .owners
            .last_key_value()
            .map_or((self.original, None), |(&owner, claim)| {
                (claim.active, Some(owner))
            });
        if active && disabled {
            world.entity_mut(target).remove::<Disabled>();
        } else if !active {
            let mut sources = world.resource_mut::<ActivationDisables>();
            if let Some(owner) = owner {
                if !disabled {
                    sources.0.insert(target, DisableSource::Inserting(owner));
                } else if let Some(source) = sources.0.get_mut(&target) {
                    *source = DisableSource::Owned(owner);
                }
            } else {
                sources.0.remove(&target);
            }
            if !disabled {
                world.entity_mut(target).insert(Disabled);
            }
        }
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
            let Ok(entity) = world.get_entity(target) else {
                continue;
            };
            let entry = self.0.entry(target).or_insert_with(|| ActiveTarget {
                original: !entity.contains::<Disabled>(),
                owners: BTreeMap::new(),
            });
            entry.owners.insert(owner, claim);
            current.insert(target);
            entry.sync(world, target);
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
        if world.get::<super::TimelinePlayer>(target).is_some()
            && world.get::<Disabled>(target).is_some()
            && world
                .resource::<ActivationDisables>()
                .owner(target)
                .is_none()
        {
            // Preserve an external disable when releasing a TimelinePlayer's own claims.
            state.original = false;
        } else {
            state.sync(world, target);
        }
        if state.owners.is_empty() {
            entry.remove();
        }
    }
}
