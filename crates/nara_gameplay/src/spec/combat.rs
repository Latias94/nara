use crate::{
    AbilityId, ActionId, ActionTick, AttributeDelta, AttributeId, CollisionMask, CueId, EffectId,
    GameplayValue, HitGroupId, HitShape2d, HitShape3d, NonZeroTickSpan, SettledEffectId, TagQuery,
    TickSpan, WindowId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HitShape {
    TwoD(HitShape2d),
    ThreeD(HitShape3d),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct DamageSpec {
    pub attribute_id: AttributeId,
    pub amount: GameplayValue,
    pub stagger: TickSpan,
    pub attacker_hitstop: TickSpan,
    pub target_hitstop: TickSpan,
    pub effects: Vec<EffectId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct HitboxSpec {
    pub shape: HitShape,
    pub mask: CollisionMask,
    pub group: HitGroupId,
    pub pulse_interval: Option<NonZeroTickSpan>,
    pub damage: DamageSpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct HurtboxSpec {
    pub shape: HitShape,
    pub mask: CollisionMask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum WindowKind {
    Hitbox(HitboxSpec),
    Hurtbox(HurtboxSpec),
    Invuln,
    SuperArmor,
    Cancel { abilities: Vec<AbilityId> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ActionWindow {
    pub id: WindowId,
    pub start: ActionTick,
    pub end: ActionTick,
    pub ordinal: u32,
    pub kind: WindowKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PointEventKind {
    ApplyEffect(EffectId),
    Present(CueId),
    Settle(SettledEffectId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PointEvent {
    pub tick: ActionTick,
    pub ordinal: u32,
    pub kind: PointEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ComboTransition {
    pub action_id: ActionId,
    pub target: AbilityId,
    pub start: ActionTick,
    pub end: ActionTick,
    pub priority: i32,
    pub requires: Option<TagQuery>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct AbilitySpec {
    pub id: AbilityId,
    pub action_id: ActionId,
    /// Exclusive end. A window may exit here, but a point event must precede it.
    pub duration: ActionTick,
    pub cooldown: TickSpan,
    pub requires: Option<TagQuery>,
    pub costs: Vec<AttributeDelta>,
    pub windows: Vec<ActionWindow>,
    pub events: Vec<PointEvent>,
    pub combos: Vec<ComboTransition>,
}
