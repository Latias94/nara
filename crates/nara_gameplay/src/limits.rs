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

use crate::{ContentBinding, GameplayCatalogAsset, GameplayError, GameplayState};

pub(crate) fn check_roster(
    actors: usize,
    catalog: &GameplayCatalogAsset,
    limits: GameplayLimits,
) -> Result<(), GameplayError> {
    bound("actors", actors, limits.max_records)?;
    let slots = actors.saturating_mul(catalog.attributes.len());
    bound("attribute slots", slots, limits.max_records)?;
    bound(
        "state records",
        actors.saturating_add(slots),
        limits.max_records,
    )
}

// Count exactly the collections in NGPS, including map entries and nested queues.
// NSAV drops transient records and never expands this projection.
pub(crate) fn check_record_budget(
    state: &GameplayState,
    limits: GameplayLimits,
) -> Result<usize, GameplayError> {
    let mut total = 0usize;
    let mut add = |n| {
        total = total.saturating_add(n);
        bound("state records", total, limits.max_records)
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
        bound("buffer per seat", queue.len(), limits.max_buffer_per_seat)?;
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
    Ok(total)
}

pub fn check_state_budgets(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
    limits: GameplayLimits,
) -> Result<(), GameplayError> {
    check_roster(state.actors.len(), catalog, limits)?;
    let records = check_record_budget(state, limits)?;
    crate::effects::budget::check_pending(state, catalog, limits, records)
}

pub(crate) fn check_binding(
    binding: &ContentBinding,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    if binding.catalog_digest != catalog.digest() {
        return Err(GameplayError::CatalogMismatch {
            expected: catalog.digest(),
            actual: binding.catalog_digest,
        });
    }
    if binding.rules_version != catalog.rules_version {
        return Err(GameplayError::UnsupportedVersion {
            format: "gameplay rules",
            version: binding.rules_version,
        });
    }
    if binding.catalog_id != catalog.catalog_id {
        return Err(GameplayError::InvalidState);
    }
    Ok(())
}
pub(crate) fn bound(
    budget: &'static str,
    actual: usize,
    limit: usize,
) -> Result<(), GameplayError> {
    if actual > limit {
        return Err(GameplayError::LimitExceeded {
            budget,
            actual,
            limit,
        });
    }
    Ok(())
}

#[cfg(all(test, feature = "rollback"))]
#[test]
fn simulation_and_checkpoint_admission_report_the_same_binding_errors() {
    use crate::*;
    let catalog = fixture::sample_catalog_asset();
    let state = fixture::sample_gameplay_state();
    let bytes = export_portable(&state, &catalog).unwrap();
    let mut rules = catalog.spec.clone();
    rules.rules_version += 1;
    let other = CatalogDigest([42; 32]);
    for (target, expected) in [
        (
            GameplayCatalogAsset::new(catalog.spec.clone(), other),
            GameplayError::CatalogMismatch {
                expected: other,
                actual: state.binding.catalog_digest,
            },
        ),
        (
            GameplayCatalogAsset::new(rules, catalog.digest()),
            GameplayError::UnsupportedVersion {
                format: "gameplay rules",
                version: state.binding.rules_version,
            },
        ),
    ] {
        assert_eq!(
            step_tick(&target, &mut state.clone(), &GameplayTickInput::default()).unwrap_err(),
            expected
        );
        assert_eq!(capture_checkpoint(&state, &target).unwrap_err(), expected);
        assert_eq!(import_portable(&bytes, &target).unwrap_err(), expected);
    }
}
