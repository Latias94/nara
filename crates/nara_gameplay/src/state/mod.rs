pub mod actor;
pub mod attributes;
pub mod combat;
pub mod effects;
pub mod input;
pub mod interaction;
pub mod tags;

pub use actor::*;
pub use attributes::*;
pub use combat::*;
pub use effects::*;
pub use input::*;
pub use interaction::*;
pub use tags::*;

use crate::{ActorKey, ContentBinding, EffectInstanceId, PendingSettledEffect, SimTick};
use std::collections::BTreeMap;

/// All speculative state, including undelivered branch effects. Restore by replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct GameplayState {
    pub binding: ContentBinding,
    /// Next unprocessed global fixed tick.
    pub sim_tick: SimTick,
    pub revision: u64,
    pub actors: BTreeMap<ActorKey, GameplayActor>,
    pub next_effect_instance: EffectInstanceId,
    pub input: GameplayInputBuffer,
    pub interactions: InteractionState,
    pub pending_settled_effects: Vec<PendingSettledEffect>,
}

impl GameplayState {
    pub fn new(binding: ContentBinding) -> Self {
        Self {
            binding,
            sim_tick: SimTick(0),
            revision: 0,
            actors: BTreeMap::new(),
            next_effect_instance: EffectInstanceId(1),
            input: GameplayInputBuffer::default(),
            interactions: InteractionState::default(),
            pending_settled_effects: Vec::new(),
        }
    }
}
