use crate::{
    ActionId, ActorKey, ActorTick, GameplayInputPhase, GameplayValue, InputSeatId, InputToken,
};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedIntent {
    pub actor: ActorKey,
    pub token: InputToken,
    pub action_id: ActionId,
    pub phase: GameplayInputPhase,
    pub value: GameplayValue,
    pub expires_at: ActorTick,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameplayInputBuffer {
    pub next_token: InputToken,
    pub seats: BTreeMap<InputSeatId, VecDeque<BufferedIntent>>,
    pub seat_bindings: BTreeMap<InputSeatId, ActorKey>,
    pub held: BTreeMap<(InputSeatId, ActionId), GameplayValue>,
}

/// Only a real grounded observation can rearm a spent jump.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoyoteState {
    pub grounded: bool,
    pub last_grounded: Option<ActorTick>,
    pub consumed: bool,
}
