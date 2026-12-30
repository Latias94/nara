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

#[derive(Debug, Clone, Default, Eq)]
pub struct AttributeSet {
    pub base: BTreeMap<AttributeId, GameplayValue>,
    pub(crate) aggregator: Option<std::sync::Arc<crate::attributes::AttributeAggregator>>,
    pub current: BTreeMap<AttributeId, GameplayValue>,
}

// Cache residency is independent of branch identity. Validation still checks
// both the observable table and any resident index against the active effects.
impl PartialEq for AttributeSet {
    fn eq(&self, other: &Self) -> bool {
        self.base == other.base && self.current == other.current
    }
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
            aggregator: Some(Default::default()),
            base,
        }
    }
}
