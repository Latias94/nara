use crate::{AttributeDelta, AttributeModifier, EffectId, TagId, TagQuery};
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EffectDuration {
    Instant,
    Finite(NonZeroU32),
    Infinite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum StackScope {
    ByTarget,
    BySource,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum StackingPolicy {
    Independent,
    RefreshDuration,
    Stack {
        max: NonZeroU32,
        refresh_duration: bool,
    },
    ReplaceStrongest {
        group: String,
        strength: i32,
    },
    RejectDuplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EffectClock {
    GlobalSim,
    TargetActorLocal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct GameplayEffectSpec {
    pub id: EffectId,
    pub duration: EffectDuration,
    pub clock: EffectClock,
    pub period: Option<NonZeroU32>,
    pub scope: StackScope,
    /// Instant effects have no stacking policy, modifiers or periodic execution.
    pub stacking: Option<StackingPolicy>,
    pub requires: Option<TagQuery>,
    pub grants: Vec<TagId>,
    pub modifiers: Vec<AttributeModifier>,
    pub on_apply: Vec<AttributeDelta>,
    pub periodic: Vec<AttributeDelta>,
    pub on_expire: Vec<EffectId>,
}
