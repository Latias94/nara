use crate::{ActorKey, AttackId, EffectInstanceId, TagId};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TagSource {
    Actor(ActorKey),
    Effect(EffectInstanceId),
    Ability(AttackId),
    External(u64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameplayTagContainer {
    pub grants: BTreeMap<(TagId, TagSource), u32>,
    /// Only nonzero aggregate counts, including implicit ancestors.
    pub inherited_counts: BTreeMap<TagId, u32>,
}
