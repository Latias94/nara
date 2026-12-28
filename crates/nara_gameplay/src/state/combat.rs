use crate::{AbilityId, ActionTick, ActorTick, AttackId, HitKey, TickSpan, WindowId};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAttack {
    pub id: AttackId,
    pub ability_id: AbilityId,
    /// Next unprocessed local tick, with duration as exclusive end.
    pub cursor: ActionTick,
    pub active_windows: BTreeSet<WindowId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CombatState {
    pub active_attack: Option<ActiveAttack>,
    pub activation_serial: u64,
    pub retired_external_through: Option<u64>,
    pub consumed_hits: BTreeSet<HitKey>,
    pub cooldowns: BTreeMap<AbilityId, ActorTick>,
    pub stagger_remaining: TickSpan,
    pub invuln: bool,
    pub super_armor: bool,
}
