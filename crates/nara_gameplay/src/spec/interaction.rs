use crate::{
    ActionId, BoundaryPolicy, EffectId, HitShape, InteractableTemplateId, PromptKey, TagQuery,
    TickSpan,
};
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum InteractionMode {
    Press,
    Hold,
    OnEnter,
    OnExit,
    WhileInside { interval: NonZeroU32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CooldownScope {
    PerActor,
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct InteractableSpec {
    pub id: InteractableTemplateId,
    pub volume: HitShape,
    pub boundary: BoundaryPolicy,
    pub mode: InteractionMode,
    pub action_id: ActionId,
    pub prompt_key: PromptKey,
    pub required_ticks: NonZeroU32,
    pub minimum_facing_q15: i16,
    pub priority: i32,
    pub requires: Option<TagQuery>,
    pub cooldown: TickSpan,
    pub cooldown_scope: CooldownScope,
    pub one_shot: bool,
    pub effects: Vec<EffectId>,
}
