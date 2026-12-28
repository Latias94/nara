use crate::{ActorKey, EffectClock, EffectId, EffectInstanceId};
use std::num::NonZeroU32;

/// Absolute times are measured on the selected clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGameplayEffect {
    pub instance_id: EffectInstanceId,
    pub effect_id: EffectId,
    pub source: ActorKey,
    pub target: ActorKey,
    pub stacks: NonZeroU32,
    pub clock: EffectClock,
    pub start_tick: u64,
    pub expires_at: Option<u64>,
    pub next_period_tick: Option<u64>,
}
