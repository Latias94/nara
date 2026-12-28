use crate::{
    ActiveGameplayEffect, ActorKey, ActorTick, AttributeSet, CombatState, CoyoteState,
    EffectInstanceId, GameplayCatalogAsset, GameplayTagContainer, TickSpan,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActorClock {
    pub tick: ActorTick,
    pub remaining: TickSpan,
    /// Merge by maximum at the start of the next simulation tick.
    pub pending_freeze: TickSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorStep {
    Frozen,
    Advance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayActor {
    pub key: ActorKey,
    pub revision: u64,
    pub clock: ActorClock,
    pub tags: GameplayTagContainer,
    pub attributes: AttributeSet,
    pub effects: BTreeMap<EffectInstanceId, ActiveGameplayEffect>,
    pub combat: CombatState,
    pub coyote: CoyoteState,
}

impl GameplayActor {
    pub fn new(key: ActorKey, catalog: &GameplayCatalogAsset) -> Self {
        Self {
            key,
            revision: 0,
            clock: ActorClock::default(),
            tags: GameplayTagContainer {
                inherited_counts: vec![0; catalog.tags.len() + 1],
                ..Default::default()
            },
            attributes: AttributeSet::from_catalog(catalog),
            effects: BTreeMap::new(),
            combat: CombatState::default(),
            coyote: CoyoteState::default(),
        }
    }
}
