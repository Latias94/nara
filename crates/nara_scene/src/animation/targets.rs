use std::collections::BTreeMap;
#[cfg(feature = "authoring")]
use std::collections::BTreeSet;
#[cfg(feature = "runtime")]
use std::sync::Arc;

use nara_core::EntityUuid;

/// The lookup scopes of animation references in a flattened scene. Each prefab instance's UUID
/// map is stored once and can be shared by every player authored in or mounted through it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnimationTargetBindings {
    pub(crate) scopes: Vec<BTreeMap<EntityUuid, EntityUuid>>,
    pub(crate) players: BTreeMap<EntityUuid, Vec<u32>>,
}

impl AnimationTargetBindings {
    // The deepest authoring chain contains 32 prefab scopes and the scene scope.
    pub(crate) const MAX_SCOPES_PER_PLAYER: usize = 33;

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty() && self.players.is_empty()
    }

    pub(crate) fn validate(&self, contains: impl Fn(EntityUuid) -> bool) -> bool {
        if self.players.is_empty() {
            return self.scopes.is_empty();
        }
        self.scopes.iter().all(|scope| !scope.is_empty())
            && self.players.iter().all(|(&owner, order)| {
                contains(owner)
                    && (1..=Self::MAX_SCOPES_PER_PLAYER).contains(&order.len())
                    && order
                        .iter()
                        .all(|&index| (index as usize) < self.scopes.len())
            })
    }

    /// Resolve a target using the scope of `owner`, falling back to a final scene UUID.
    #[must_use]
    pub fn resolve(&self, owner: EntityUuid, authored: EntityUuid) -> EntityUuid {
        self.ordered_scopes(owner)
            .find_map(|scope| scope.get(&authored).copied())
            .unwrap_or(authored)
    }

    fn ordered_scopes(
        &self,
        owner: EntityUuid,
    ) -> impl Iterator<Item = &BTreeMap<EntityUuid, EntityUuid>> {
        self.players
            .get(&owner)
            .into_iter()
            .flatten()
            .map(|&index| &self.scopes[index as usize])
    }

    /// Find owners whose lookup scope changed between two flattened snapshots.
    #[cfg(feature = "authoring")]
    #[must_use]
    pub fn changed_owners(&self, previous: &Self) -> BTreeSet<EntityUuid> {
        let mut equal_scopes = BTreeMap::new();
        self.players
            .iter()
            .filter(|&(owner, current)| {
                !previous.players.get(owner).is_some_and(|prior| {
                    current.len() == prior.len()
                        && current.iter().zip(prior).all(|(&left, &right)| {
                            *equal_scopes.entry((left, right)).or_insert_with(|| {
                                self.scopes[left as usize] == previous.scopes[right as usize]
                            })
                        })
                })
            })
            .map(|(owner, _)| *owner)
            .chain(
                previous
                    .players
                    .keys()
                    .filter(|id| !self.players.contains_key(id))
                    .copied(),
            )
            .collect()
    }

    /// Copy selected players from another flattened scene, sharing their scope maps.
    #[cfg(feature = "authoring")]
    pub fn extend_from(&mut self, source: &Self, select: impl Fn(EntityUuid) -> bool) {
        let mut indices = BTreeMap::new();
        for (&owner, scopes) in &source.players {
            if select(owner) {
                let order = scopes
                    .iter()
                    .map(|&old| {
                        *indices.entry(old).or_insert_with(|| {
                            let next = self.scopes.len() as u32;
                            self.scopes.push(source.scopes[old as usize].clone());
                            next
                        })
                    })
                    .collect();
                self.players.insert(owner, order);
            }
        }
    }
}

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
