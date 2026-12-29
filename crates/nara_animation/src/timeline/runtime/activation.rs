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
#[derive(Default, Resource, Clone)]
pub(super) struct ActivationDisables(BTreeMap<Entity, DisableSource>);

#[derive(Clone)]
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

#[derive(Default, Clone)]
pub(super) struct Activations(BTreeMap<Entity, ActiveTarget>);

#[derive(Clone)]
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
            .iter()
            .max_by_key(|&(&owner, _)| crate::animation_order(world, owner))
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
    pub(super) fn owner(&self, world: &World, target: Entity) -> Option<Entity> {
        self.0
            .get(&target)?
            .owners
            .keys()
            .copied()
            .max_by_key(|&e| crate::animation_order(world, e))
    }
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

impl Activations {
    pub(super) fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        let mut entries: Vec<_> = self
            .0
            .iter()
            .filter_map(|(&target, state)| {
                Some((
                    out.order(target),
                    target,
                    state.original,
                    state.owners.get(&e)?,
                ))
            })
            .collect();
        entries.sort_unstable_by_key(|row| row.0);
        out.len_prefix(entries.len());
        for (i, target, original, claim) in entries {
            out.u64(i);
            out.flag(original);
            out.flag(claim.active);
            out.flag(claim.restore);
            out.flag(w.resource::<ActivationDisables>().owner(target) == Some(e));
        }
    }
}

/// Preserve disable ownership across the observer notifications generated by restoration.
pub(super) struct ActivationSnapshot(BTreeMap<Entity, (ActiveTarget, bool, Option<Entity>)>);
impl Activations {
    pub(super) fn snapshot(&self, world: &World, fixed: &BTreeSet<Entity>) -> ActivationSnapshot {
        let mut saved = BTreeMap::new();
        for (&target, state) in &self.0 {
            let mut state = state.clone();
            state.owners.retain(|e, _| fixed.contains(e));
            if !state.owners.is_empty() {
                saved.insert(
                    target,
                    (
                        state,
                        world.get::<Disabled>(target).is_some(),
                        world.resource::<ActivationDisables>().owner(target),
                    ),
                );
            }
        }
        ActivationSnapshot(saved)
    }
    pub(super) fn restore(
        &mut self,
        world: &mut World,
        fixed: &BTreeSet<Entity>,
        saved: &ActivationSnapshot,
    ) {
        self.0.retain(|&target, state| {
            let previous = state.owners.len();
            state.owners.retain(|e, _| !fixed.contains(e));
            if previous != state.owners.len() && !saved.0.contains_key(&target) {
                state.sync(world, target);
            }
            !state.owners.is_empty()
        });
        for (&target, (state, disabled, owner)) in &saved.0 {
            let mut combined = state.clone();
            if let Some(live) = self.0.get(&target) {
                combined
                    .owners
                    .extend(live.owners.iter().map(|(&e, &v)| (e, v)));
            }
            self.0.insert(target, combined);
            if let Ok(mut entity) = world.get_entity_mut(target) {
                if *disabled && !entity.contains::<Disabled>() {
                    entity.insert(Disabled);
                }
                if !disabled {
                    entity.remove::<Disabled>();
                }
                let mut sources = world.resource_mut::<ActivationDisables>();
                sources.0.remove(&target);
                if let Some(owner) = owner {
                    sources.0.insert(target, DisableSource::Owned(*owner));
                }
            }
        }
    }
}
