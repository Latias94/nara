use crate::{
    ActionId, ActorKey, AttackId, AttributeId, CueId, EffectInstanceId, GameplayEntityKey,
    GameplayState, GameplayValue, HitKey, InteractionState, PromptKey, SettledEffectId, SimTick,
    TickSpan, TransitionOutcome, WindowId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameplayEvent {
    Spawned(ActorKey),
    Despawned(ActorKey),
    Transition {
        actor: ActorKey,
        outcome: TransitionOutcome,
    },
    WindowEntered(AttackId, WindowId),
    WindowExited(AttackId, WindowId),
    Point(AttackId, u32),
    WindowSample(AttackId, WindowId),
    EffectApplied(ActorKey, EffectInstanceId),
    EffectExpired(ActorKey, EffectInstanceId),
    AttributeChanged {
        actor: ActorKey,
        attribute: AttributeId,
        value: GameplayValue,
    },
    Hit(ResolvedHit),
    Interaction {
        actor: ActorKey,
        target: GameplayEntityKey,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationIntent {
    pub sim_tick: SimTick,
    pub actor: ActorKey,
    pub ordinal: u32,
    pub cue: CueId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSettledEffect {
    pub sim_tick: SimTick,
    pub actor: ActorKey,
    pub ordinal: u32,
    pub effect_id: SettledEffectId,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionPrompt {
    pub actor: ActorKey,
    pub target: GameplayEntityKey,
    pub action_id: ActionId,
    pub prompt_key: PromptKey,
    pub held_ticks: TickSpan,
    pub required_ticks: TickSpan,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHit {
    pub key: HitKey,
    pub attribute_id: AttributeId,
    pub damage: GameplayValue,
    pub stagger: TickSpan,
    pub attacker_hitstop: TickSpan,
    pub target_hitstop: TickSpan,
    pub effects: std::sync::Arc<[crate::EffectId]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HitBatch {
    pub hits: Vec<ResolvedHit>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractionPlan {
    pub(crate) presses: std::collections::BTreeMap<
        (ActorKey, GameplayEntityKey),
        (crate::InputSeatId, crate::InputToken),
    >,
    pub next: InteractionState,
    pub prompts: Vec<InteractionPrompt>,
    pub triggered: Vec<(ActorKey, GameplayEntityKey, crate::InteractableTemplateId)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameplayTickOutput {
    pub sim_tick: SimTick,
    pub events: Vec<GameplayEvent>,
    pub presentation: Vec<PresentationIntent>,
    pub settled: Vec<PendingSettledEffect>,
    pub prompts: Vec<InteractionPrompt>,
    pub hits: HitBatch,
}

/// Opaque outside simulation. Commit verifies the complete originating branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickPlan {
    // A correction can revisit the same tick and revision with different inputs.
    pub(crate) origin: GameplayState,
    pub(crate) next: GameplayState,
    pub(crate) output: GameplayTickOutput,
}

impl TickPlan {
    pub fn output(&self) -> &GameplayTickOutput {
        &self.output
    }
}
