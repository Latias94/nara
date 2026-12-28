use crate::{
    ActorKey, AttributeId, AttributeModifier, EffectInstanceId, GameplayCatalogSpec, GameplayValue,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedModifier {
    pub modifier: AttributeModifier,
    pub source_actor: ActorKey,
    pub effect_instance_id: EffectInstanceId,
    pub ordinal: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributeSet {
    pub base: BTreeMap<AttributeId, GameplayValue>,
    pub current: BTreeMap<AttributeId, GameplayValue>,
}

impl AttributeSet {
    pub fn from_catalog(catalog: &GameplayCatalogSpec) -> Self {
        let base: BTreeMap<_, _> = catalog
            .attributes
            .iter()
            .map(|a| (a.id.clone(), a.default_base))
            .collect();
        Self {
            current: base.clone(),
            base,
        }
    }
}
