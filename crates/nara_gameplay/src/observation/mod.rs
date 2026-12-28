//! A bounded read-only view for host-selected observer entities.
use crate::{GameplayLimits, GameplayState};
use nara_ecs::Component;
use nara_reflect::Schema;

#[derive(Component, Schema, Debug, Clone, Default, PartialEq, Eq)]
#[schema(crate = "nara_reflect", id = "nara.gameplay.Status", version = 1)]
pub struct GameplayStatus {
    pub sim_tick: u64,
    pub actor_count: u32,
    pub active_effect_count: u32,
    pub active_ability_count: u32,
    pub pending_settled_count: u32,
    pub catalog_id: String,
    /// First eight bytes of the bound catalog digest, available even without rollback.
    pub digest_hex_prefix: String,
}

pub fn project_status(state: &GameplayState) -> GameplayStatus {
    let count = |n| u32::try_from(n).unwrap_or(u32::MAX);
    let id = state.binding.catalog_id.as_str();
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&state.binding.catalog_digest.0[..8]);
    let mut status = GameplayStatus {
        sim_tick: state.sim_tick.0,
        actor_count: count(state.actors.len()),
        pending_settled_count: count(state.pending_settled_effects.len()),
        catalog_id: id[..id.floor_char_boundary(GameplayLimits::MAX.max_id_bytes)].to_owned(),
        digest_hex_prefix: format!("{:016x}", u64::from_be_bytes(prefix)),
        ..Default::default()
    };
    for actor in state.actors.values() {
        status.active_effect_count = status
            .active_effect_count
            .saturating_add(count(actor.effects.len()));
        status.active_ability_count = status
            .active_ability_count
            .saturating_add(u32::from(actor.combat.active_attack.is_some()));
    }
    status
}
