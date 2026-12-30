use crate::{
    AbilityId, AbilitySpec, AttributeId, AttributeSpec, CatalogDigest, CatalogId, ContentBinding,
    EffectId, GameplayEffectSpec, GameplayTagSpec, InteractableSpec, InteractableTemplateId, TagId,
};

/// Canonical tables are ordered by ID. Tags are in segment preorder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct GameplayCatalogSpec {
    pub catalog_id: CatalogId,
    pub rules_version: u32,
    pub tags: Vec<GameplayTagSpec>,
    pub attributes: Vec<AttributeSpec>,
    pub effects: Vec<GameplayEffectSpec>,
    pub abilities: Vec<AbilitySpec>,
    pub interactables: Vec<InteractableSpec>,
}

macro_rules! lookup {
    ($method:ident,$field:ident,$id:ty,$record:ty) => {
        pub fn $method(&self, id: &$id) -> Option<&$record> {
            self.$field
                .binary_search_by(|entry| entry.id.cmp(id))
                .ok()
                .map(|index| &self.$field[index])
        }
    };
}

impl GameplayCatalogSpec {
    pub fn tag(&self, id: TagId) -> Option<&GameplayTagSpec> {
        self.tags
            .get(usize::from(id.0).checked_sub(1)?)
            .filter(|t| t.id == id)
    }

    /// Compare whole segments so a sibling prefix cannot split a subtree.
    pub fn tag_id(&self, path: &str) -> Option<TagId> {
        self.tags
            .binary_search_by(|tag| tag.path.split('.').cmp(path.split('.')))
            .ok()
            .map(|index| self.tags[index].id)
    }
    lookup!(attribute, attributes, AttributeId, AttributeSpec);
    lookup!(effect, effects, EffectId, GameplayEffectSpec);
    lookup!(ability, abilities, AbilityId, AbilitySpec);
    lookup!(
        interactable,
        interactables,
        InteractableTemplateId,
        InteractableSpec
    );
}

/// Only the decoder, compiler and internal fixtures can bind a catalog to a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayCatalogAsset {
    pub(crate) spec: GameplayCatalogSpec,
    pub(crate) digest: CatalogDigest,
    timelines: std::collections::BTreeMap<AbilityId, crate::combat::timeline::Timeline>,
}

impl GameplayCatalogAsset {
    pub(crate) fn new(spec: GameplayCatalogSpec, digest: CatalogDigest) -> Self {
        let timelines = spec
            .abilities
            .iter()
            .map(|a| (a.id.clone(), crate::combat::timeline::Timeline::compile(a)))
            .collect();
        Self {
            spec,
            digest,
            timelines,
        }
    }
    pub(crate) fn timeline(
        &self,
        id: &AbilityId,
    ) -> Result<&crate::combat::timeline::Timeline, crate::GameplayError> {
        self.timelines
            .get(id)
            .ok_or(crate::GameplayError::InvalidState)
    }
    #[cfg(test)]
    pub(crate) fn recompile(&mut self) {
        *self = Self::new(self.spec.clone(), self.digest);
    }

    pub fn spec(&self) -> &GameplayCatalogSpec {
        &self.spec
    }

    pub fn digest(&self) -> CatalogDigest {
        self.digest
    }

    pub fn binding(&self) -> ContentBinding {
        ContentBinding {
            catalog_id: self.spec.catalog_id.clone(),
            rules_version: self.spec.rules_version,
            catalog_digest: self.digest,
        }
    }
}

impl std::ops::Deref for GameplayCatalogAsset {
    type Target = GameplayCatalogSpec;
    fn deref(&self) -> &Self::Target {
        &self.spec
    }
}
