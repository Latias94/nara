use crate::{
    ActionId, ActorKey, GameplayEntityKey, InputSeatId, InteractableTemplateId, SimTick, TickSpan,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionHold {
    pub template_id: InteractableTemplateId,
    pub seat: InputSeatId,
    pub actor: ActorKey,
    pub target: GameplayEntityKey,
    pub action_id: ActionId,
    pub held_ticks: TickSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InteractionKey {
    pub target: GameplayEntityKey,
    /// None denotes a shared cooldown or shared one-shot.
    pub actor: Option<ActorKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsideInteraction {
    pub template: InteractableTemplateId,
    pub entered: SimTick,
    pub next_trigger: Option<SimTick>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractionState {
    pub previous_inside: BTreeMap<(ActorKey, GameplayEntityKey), InsideInteraction>,
    pub holds: BTreeMap<InputSeatId, InteractionHold>,
    pub release_latches: BTreeSet<(InputSeatId, ActionId)>,
    pub cooldowns: BTreeMap<InteractionKey, SimTick>,
    pub consumed_one_shots: BTreeSet<InteractionKey>,
}
