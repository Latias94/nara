use crate::*;
use std::collections::{BTreeMap, BTreeSet};

type Actors = BTreeMap<ActorKey, GameplayActor>;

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

/// Check redundant keys before any conversion that would discard them. Historical sources,
/// hit targets and pending effects may outlive an incarnation and must never be rebound.
pub(crate) fn validate_structure(state: &GameplayState) -> Result<(), GameplayError> {
    let limits = GameplayLimits::MAX;
    bound("actors", state.actors.len(), limits.max_records)?;
    bound(
        "inside",
        state.interactions.previous_inside.len(),
        limits.max_records,
    )?;
    validate_identities(
        &state.actors,
        state.next_effect_instance,
        &state.interactions,
    )?;
    for actor in state.input.seat_bindings.values() {
        if !state.actors.contains_key(actor) {
            return Err(GameplayError::UnknownActor(*actor));
        }
    }
    let mut tokens = BTreeSet::new();
    for queue in state.input.seats.values() {
        bound("buffer per seat", queue.len(), limits.max_buffer_per_seat)?;
        for intent in queue {
            if !state.actors.contains_key(&intent.actor) {
                return Err(GameplayError::UnknownActor(intent.actor));
            }
            if !tokens.insert(intent.token) {
                return Err(GameplayError::InvalidState);
            }
        }
    }
    let mut pending = BTreeSet::new();
    for effect in &state.pending_settled_effects {
        if !pending.insert((effect.sim_tick, effect.actor, effect.ordinal)) {
            return Err(GameplayError::InvalidState);
        }
    }
    Ok(())
}

fn validate_identities(
    actors: &Actors,
    next: EffectInstanceId,
    interactions: &InteractionState,
) -> Result<(), GameplayError> {
    if next.0 == 0 {
        return Err(GameplayError::InvalidState);
    }
    let mut instances = BTreeSet::new();
    for (key, actor) in actors {
        if key != &actor.key
            || actor.tags.grants.values().any(|&count| count == 0)
            || actor
                .combat
                .active_attack
                .as_ref()
                .is_some_and(|a| a.id.actor != *key)
        {
            return Err(GameplayError::InvalidState);
        }
        for (id, effect) in &actor.effects {
            if id.0 == 0
                || id != &effect.instance_id
                || effect.target != *key
                || *id >= next
                || !instances.insert(*id)
            {
                return Err(GameplayError::InvalidState);
            }
        }
    }
    for (seat, hold) in &interactions.holds {
        if seat != &hold.seat || !actors.contains_key(&hold.actor) {
            return Err(GameplayError::InvalidState);
        }
    }
    Ok(())
}

fn check_dense_budget(actors: usize, catalog: &GameplayCatalogAsset) -> Result<(), GameplayError> {
    // Tiny records must not amplify into unbounded dense per-actor tables.
    let slots = actors
        .checked_mul(catalog.tags.len() + 1)
        .ok_or(GameplayError::Overflow)?;
    bound(
        "inherited tag slots",
        slots,
        GameplayLimits::MAX.max_cooked_bytes / size_of::<u32>(),
    )
}

pub(crate) fn validate(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    check_binding(&state.binding, catalog)?;
    validate_structure(state)?;
    validate_records(&state.actors, state.sim_tick, &state.interactions, catalog)
}

fn validate_records(
    actors: &Actors,
    tick: SimTick,
    interactions: &InteractionState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    check_dense_budget(actors.len(), catalog)?;
    for actor in actors.values() {
        if actor.attributes.base.len() != catalog.attributes.len() {
            return Err(GameplayError::InvalidState);
        }
        for (id, base) in &actor.attributes.base {
            let spec = catalog.attribute(id).ok_or(GameplayError::InvalidState)?;
            if base < &spec.min || base > &spec.max {
                return Err(GameplayError::InvalidRange);
            }
        }
        for &(tag, source) in actor.tags.grants.keys() {
            if catalog.tag(tag).is_none()
                || matches!(source, TagSource::Effect(id) if !actor.effects.contains_key(&id))
            {
                return Err(GameplayError::InvalidState);
            }
        }
        for effect in actor.effects.values() {
            let spec = catalog
                .effect(&effect.effect_id)
                .ok_or(GameplayError::InvalidState)?;
            let now = match effect.clock {
                EffectClock::GlobalSim => tick.0,
                EffectClock::TargetActorLocal => actor.clock.tick.0,
            };
            let duration_ok = match (spec.duration, effect.expires_at) {
                (EffectDuration::Finite(span), Some(end)) => {
                    end >= now && end - now <= u64::from(span.get()) && end > effect.start_tick
                }
                (EffectDuration::Infinite, None) => true,
                _ => false,
            };
            let period_ok = match (spec.period, effect.next_period_tick) {
                (Some(period), Some(next)) => next >= now && next - now <= u64::from(period.get()),
                (None, None) => true,
                _ => false,
            };
            let max = match spec.stacking {
                Some(StackingPolicy::Stack { max, .. }) => max.get(),
                _ => 1,
            };
            if spec.clock != effect.clock
                || effect.stacks.get() > max
                || effect.start_tick > now
                || !duration_ok
                || !period_ok
            {
                return Err(GameplayError::InvalidState);
            }
        }
        if let Some(active) = &actor.combat.active_attack {
            let spec = catalog
                .ability(&active.ability_id)
                .ok_or(GameplayError::InvalidState)?;
            if active.cursor > spec.duration
                || active
                    .active_windows
                    .iter()
                    .any(|id| !spec.windows.iter().any(|w| w.id == *id))
            {
                return Err(GameplayError::InvalidState);
            }
        }
        if actor
            .combat
            .cooldowns
            .keys()
            .any(|id| catalog.ability(id).is_none())
        {
            return Err(GameplayError::InvalidState);
        }
    }
    for ((actor, _), inside) in &interactions.previous_inside {
        if !actors.contains_key(actor)
            || inside.entered > tick
            || catalog.interactable(&inside.template).is_none()
        {
            return Err(GameplayError::InvalidState);
        }
    }
    for hold in interactions.holds.values() {
        if !catalog.interactables.iter().any(|spec| {
            spec.mode == InteractionMode::Hold
                && spec.action_id == hold.action_id
                && hold.held_ticks.0 <= spec.required_ticks.get()
        }) {
            return Err(GameplayError::InvalidState);
        }
    }
    Ok(())
}

/// Rebuild only derived values, after bounding the full allocation and validating references.
pub(crate) fn rebuild(
    state: &mut GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    validate(state, catalog)?;
    rebuild_caches(&mut state.actors, catalog)
}

pub(crate) fn prepare_snapshot(
    actors: &mut Actors,
    tick: SimTick,
    next: EffectInstanceId,
    interactions: &InteractionState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    validate_identities(actors, next, interactions)?;
    validate_records(actors, tick, interactions, catalog)?;
    rebuild_caches(actors, catalog)
}

fn rebuild_caches(
    actors: &mut Actors,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    for actor in actors.values_mut() {
        let counts = &mut actor.tags.inherited_counts;
        counts.clear();
        counts.resize(catalog.tags.len() + 1, 0);
        for (&(tag, _), &count) in &actor.tags.grants {
            let mut next = Some(tag);
            while let Some(id) = next {
                let spec = catalog.tag(id).ok_or(GameplayError::InvalidState)?;
                let slot = &mut counts[usize::from(id.0)];
                *slot = slot.checked_add(count).ok_or(GameplayError::Overflow)?;
                next = spec.parent;
            }
        }
        actor.attributes.current.clone_from(&actor.attributes.base);
        if actor.effects.values().any(|e| {
            catalog
                .effect(&e.effect_id)
                .is_some_and(|s| !s.modifiers.is_empty())
        }) {
            crate::attributes::recompute(catalog, actor)?;
        }
    }
    Ok(())
}
