/// Protocol hard caps enforced by simulation and codecs. These are not session settings.
/// Pending effects share the cumulative 65,536 record budget with all other state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameplayLimits {
    pub max_source_bytes: usize,
    pub max_cooked_bytes: usize,
    pub max_id_bytes: usize,
    pub max_tags: usize,
    pub max_tag_depth: usize,
    pub max_query_nodes: usize,
    pub max_mutations_per_tick: usize,
    pub max_reaction_depth: usize,
    pub max_buffer_per_seat: usize,
    pub max_interaction_candidates: usize,
    pub max_collision_pairs: usize,
    pub max_records: usize,
}

impl GameplayLimits {
    pub const MAX: Self = Self {
        max_source_bytes: 4 * 1024 * 1024,
        max_cooked_bytes: 16 * 1024 * 1024,
        max_id_bytes: 128,
        max_tags: 65_535,
        max_tag_depth: 16,
        max_query_nodes: 256,
        max_mutations_per_tick: 8_192,
        max_reaction_depth: 8,
        max_buffer_per_seat: 32,
        max_interaction_candidates: 4_096,
        max_collision_pairs: 262_144,
        max_records: 65_536,
    };
}

impl Default for GameplayLimits {
    fn default() -> Self {
        Self::MAX
    }
}

use crate::{GameplayCatalogAsset, GameplayError, GameplayState, sim::limit};

pub(crate) fn check_roster(
    actors: usize,
    catalog: &GameplayCatalogAsset,
    limits: GameplayLimits,
) -> Result<(), GameplayError> {
    limit("actors", limits.max_records, actors)?;
    let slots = actors.saturating_mul(catalog.attributes.len());
    limit("attribute slots", limits.max_records, slots)?;
    limit(
        "state records",
        limits.max_records,
        actors.saturating_add(slots),
    )
}

// Count exactly the collections in NGPS, including map entries and nested queues.
// NSAV drops transient records and never expands this projection.
pub(crate) fn check_record_budget(
    state: &GameplayState,
    limits: GameplayLimits,
) -> Result<(), GameplayError> {
    let mut total = 0usize;
    let mut add = |n| {
        total = total.saturating_add(n);
        limit("state records", limits.max_records, total)
    };
    add(state.actors.len())?;
    for actor in state.actors.values() {
        add(actor.attributes.base.len())?;
        add(actor.tags.grants.len())?;
        add(actor.effects.len())?;
        add(actor.combat.consumed_hits.len())?;
        add(actor.combat.cooldowns.len())?;
        if let Some(active) = &actor.combat.active_attack {
            add(active.active_windows.len())?;
        }
    }
    let input = &state.input;
    add(input.seats.len())?;
    for queue in input.seats.values() {
        limit("buffer per seat", limits.max_buffer_per_seat, queue.len())?;
        add(queue.len())?;
    }
    add(input.seat_bindings.len())?;
    add(input.held.len())?;
    let actions = &state.interactions;
    add(actions.previous_inside.len())?;
    add(actions.holds.len())?;
    add(actions.release_latches.len())?;
    add(actions.cooldowns.len())?;
    add(actions.consumed_one_shots.len())?;
    add(state.pending_settled_effects.len())?;
    #[cfg(feature = "rollback")]
    crate::rollback::check_limits(state)?;
    Ok(())
}

pub fn check_state_budgets(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
    limits: GameplayLimits,
) -> Result<(), GameplayError> {
    check_roster(state.actors.len(), catalog, limits)?;
    check_record_budget(state, limits)?;
    let mut periodic = 0usize;
    for actor in state.actors.values() {
        for effect in actor.effects.values() {
            let spec = catalog
                .effect(&effect.effect_id)
                .ok_or(GameplayError::InvalidState)?;
            if spec.period.is_some() {
                // Assume every clock and period align. Reserve one cursor update per effect
                // and one write per stacked delta, leaving half the tick for other work.
                periodic = periodic.saturating_add(1).saturating_add(
                    spec.periodic
                        .len()
                        .saturating_mul(effect.stacks.get() as usize),
                );
                limit(
                    "periodic mutations",
                    limits.max_mutations_per_tick / 2,
                    periodic,
                )?;
            }
        }
    }
    Ok(())
}
