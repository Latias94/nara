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
    /// Indexed by TagId. Slot zero is reserved.
    pub inherited_counts: Vec<u32>,
}
