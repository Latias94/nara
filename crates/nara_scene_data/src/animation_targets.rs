use std::collections::BTreeMap;
#[cfg(feature = "authoring")]
use std::collections::BTreeSet;
#[cfg(feature = "runtime")]
use std::sync::Arc;

use nara_core::EntityUuid;

/// A scene's shared UUID bindings and the owner whose scope resolves its authored targets.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, bevy_ecs::component::Component)]
pub struct AnimationTargetScope {
    bindings: Arc<AnimationTargetBindings>,
    owner: EntityUuid,
}

#[cfg(feature = "runtime")]
impl AnimationTargetScope {
    #[must_use]
    pub fn new(bindings: Arc<AnimationTargetBindings>, owner: EntityUuid) -> Self {
        Self { bindings, owner }
    }

    #[must_use]
    pub fn owner(&self) -> EntityUuid {
        self.owner
    }

    #[must_use]
    pub fn resolve(&self, authored: EntityUuid) -> EntityUuid {
        self.bindings.resolve(self.owner, authored)
    }
}

/// The lookup scopes of animation references in a flattened scene. Each prefab instance's UUID
/// map is stored once and can be shared by every player authored in or mounted through it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnimationTargetBindings {
    pub(crate) scopes: Vec<BTreeMap<EntityUuid, EntityUuid>>,
    pub(crate) players: BTreeMap<EntityUuid, Vec<u32>>,
}

impl AnimationTargetBindings {
    // The deepest authoring chain contains 32 prefab scopes and the scene scope.
    pub const MAX_SCOPES_PER_PLAYER: usize = 33;

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty() && self.players.is_empty()
    }

    /// Builds bindings from decoded scopes and owner order, rejecting invalid scope indices.
    pub fn from_parts(
        scopes: Vec<BTreeMap<EntityUuid, EntityUuid>>,
        players: BTreeMap<EntityUuid, Vec<u32>>,
    ) -> Option<Self> {
        let bindings = Self { scopes, players };
        bindings.validate(|_| true).then_some(bindings)
    }

    /// Authored-to-expanded UUID mappings in scope index order.
    pub fn scopes(&self) -> &[BTreeMap<EntityUuid, EntityUuid>] {
        &self.scopes
    }

    /// Scope lookup order keyed by animation owner.
    pub fn players(&self) -> &BTreeMap<EntityUuid, Vec<u32>> {
        &self.players
    }

    /// Checks that the table is well formed and every owner exists.
    pub fn validate(&self, contains: impl Fn(EntityUuid) -> bool) -> bool {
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
