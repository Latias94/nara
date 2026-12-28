use crate::{
    AbilityId, ActionId, ActionTick, ActorKey, AttackId, AttributeDelta, CatalogDigest,
    CollisionMask, DamageSpec, EffectId, EffectInstanceId, FacingQ15, GameplayEntityKey,
    GameplayValue, HitKey, HitShape, InputSeatId, InputToken, InteractableTemplateId, Position3,
    SimTick, TagId, TagSource, TickSpan,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameplayInputPhase {
    Started,
    Changed,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayInputEdge {
    pub seat: InputSeatId,
    pub action_id: ActionId,
    pub phase: GameplayInputPhase,
    pub value: GameplayValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayHeldInput {
    pub seat: InputSeatId,
    pub action_id: ActionId,
    pub value: GameplayValue,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameplayInputFrame {
    /// Apply resets before edges. They cancel gestures and latches without rearming jumps.
    pub reset_all: bool,
    pub reset_seats: Vec<InputSeatId>,
    pub edges: Vec<GameplayInputEdge>,
    pub held: Vec<GameplayHeldInput>,
    pub seat_bindings: Vec<(InputSeatId, ActorKey)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameplayCommand {
    Spawn(ActorKey),
    Despawn(ActorKey),
    Grounded {
        actor: ActorKey,
        grounded: bool,
    },
    Grant {
        actor: ActorKey,
        tag: TagId,
        source: TagSource,
    },
    Revoke {
        actor: ActorKey,
        tag: TagId,
        source: TagSource,
    },
    Modify {
        actor: ActorKey,
        delta: AttributeDelta,
    },
    ApplyEffect {
        source: ActorKey,
        target: ActorKey,
        effect_id: EffectId,
    },
    RemoveEffect {
        target: ActorKey,
        instance: EffectInstanceId,
    },
    Freeze {
        actor: ActorKey,
        ticks: TickSpan,
    },
    Transition(TransitionRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionRequest {
    pub actor: ActorKey,
    pub ability_id: AbilityId,
    pub input_token: Option<InputToken>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionPlan {
    /// Commit must recheck every identity and clock captured during planning.
    pub sim_tick: SimTick,
    pub actor: ActorKey,
    pub actor_revision: u64,
    pub active_attack: Option<AttackId>,
    pub cursor: ActionTick,
    pub input_token: Option<InputToken>,
    pub catalog_digest: CatalogDigest,
    pub ability_id: AbilityId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    Started(AttackId),
    Cancelled { previous: AttackId, next: AttackId },
    Rejected,
}

/// Authoritative discrete or swept contact in the same identity domain as sampled hits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitContactProjection {
    pub key: HitKey,
    pub damage: DamageSpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitboxProjection {
    pub attack: AttackId,
    pub group: crate::HitGroupId,
    pub pulse: u32,
    pub shape: HitShape,
    pub mask: CollisionMask,
    pub damage: DamageSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HurtboxProjection {
    pub actor: ActorKey,
    pub shape: HitShape,
    pub mask: CollisionMask,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CombatFrame {
    pub origins: Vec<(ActorKey, Position3)>,
    pub hitboxes: Vec<HitboxProjection>,
    pub hurtboxes: Vec<HurtboxProjection>,
    pub contacts: Vec<HitContactProjection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionActor {
    pub actor: ActorKey,
    pub position: Position3,
    pub facing: FacingQ15,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionCandidate {
    pub target: GameplayEntityKey,
    pub template: InteractableTemplateId,
    pub volume: HitShape,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractionFrame {
    pub actors: Vec<InteractionActor>,
    pub candidates: Vec<InteractionCandidate>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameplayTickInput {
    /// Must match the next unprocessed simulation tick in GameplayState.
    pub sim_tick: SimTick,
    pub input: GameplayInputFrame,
    pub commands: Vec<GameplayCommand>,
    pub combat: CombatFrame,
    pub interaction: InteractionFrame,
}
