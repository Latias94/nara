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
    for (seat, queue) in &state.input.seats {
        let mut previous = None;
        bound("buffer per seat", queue.len(), limits.max_buffer_per_seat)?;
        for intent in queue {
            if !state.actors.contains_key(&intent.actor) {
                return Err(GameplayError::UnknownActor(intent.actor));
            }
            if state.input.seat_bindings.get(seat) != Some(&intent.actor)
                || intent.token >= state.input.next_token
                || previous
                    .replace(intent.token)
                    .is_some_and(|p| p >= intent.token)
                || !tokens.insert(intent.token)
            {
                return Err(GameplayError::InvalidState);
            }
        }
    }
    let mut pending = None;
    for effect in &state.pending_settled_effects {
        let key = (effect.sim_tick, effect.actor, effect.ordinal);
        if effect.sim_tick >= state.sim_tick || pending.replace(key).is_some_and(|p| p >= key) {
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

fn validate_primary(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    check_binding(&state.binding, catalog)?;
    check_state_budgets(state, catalog, GameplayLimits::MAX)?;
    validate_structure(state)?;
    validate_records(&state.actors, state.sim_tick, &state.interactions, catalog)
}

pub(crate) fn validate(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    validate_primary(state, catalog)?;
    for actor in state.actors.values() {
        if inherited(actor, catalog)? != actor.tags.inherited_counts
            || attributes::derive(catalog, actor, &actor.attributes.base)?
                != actor.attributes.current
        {
            return Err(GameplayError::InvalidState);
        }
    }
    Ok(())
}

fn validate_records(
    actors: &Actors,
    tick: SimTick,
    interactions: &InteractionState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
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
        let mut expected = BTreeMap::new();
        let mut exclusive = BTreeSet::new();
        for effect in actor.effects.values() {
            let spec = catalog
                .effect(&effect.effect_id)
                .ok_or(GameplayError::InvalidState)?;
            if let Some(StackingPolicy::ReplaceStrongest { group, .. }) = &spec.stacking
                && !exclusive.insert(group)
            {
                return Err(GameplayError::InvalidState);
            }
            for &tag in &spec.grants {
                let key = (tag, TagSource::Effect(effect.instance_id));
                let count = expected.entry(key).or_insert(0u32);
                *count += 1;
                if *count > actor.tags.grants.get(&key).copied().unwrap_or_default() {
                    return Err(GameplayError::InvalidState);
                }
            }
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
                (Some(period), Some(next)) => {
                    let span = u64::from(period.get());
                    next >= now
                        && next - now <= span
                        && next > effect.start_tick
                        && (next - effect.start_tick).is_multiple_of(span)
                }
                (None, None) => true,
                _ => false,
            };
            let max = match &spec.stacking {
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
        for (&key, &count) in &actor.tags.grants {
            if catalog.tag(key.0).is_none()
                || matches!(key.1, TagSource::Effect(_)) && expected.remove(&key) != Some(count)
            {
                return Err(GameplayError::InvalidState);
            }
        }
        if !expected.is_empty() {
            return Err(GameplayError::InvalidState);
        }
        let combat = &actor.combat;
        if let Some(active) = &combat.active_attack {
            let spec = catalog
                .ability(&active.ability_id)
                .ok_or(GameplayError::InvalidState)?;
            // Cursor points at the next unprocessed tick. Exits there have not run yet.
            if active.id.source != AttackSource::Local
                || active.id.activation_serial == 0
                || active.id.activation_serial != combat.activation_serial
                || active.cursor >= spec.duration
            {
                return Err(GameplayError::InvalidState);
            }
            let expected: BTreeSet<_> = spec
                .windows
                .iter()
                .filter(|w| w.start < active.cursor && active.cursor <= w.end)
                .map(|w| w.id.clone())
                .collect();
            if active.active_windows != expected {
                return Err(GameplayError::InvalidState);
            }
        }
        if combat
            .consumed_hits
            .iter()
            .any(|h| h.attack.actor != actor.key || !combat::hits::owns_attack(combat, h.attack))
        {
            return Err(GameplayError::InvalidState);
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
        let spec = catalog
            .interactable(&hold.template_id)
            .ok_or(GameplayError::InvalidState)?;
        if interactions
            .previous_inside
            .get(&(hold.actor, hold.target))
            .is_some_and(|inside| inside.template != hold.template_id)
            || spec.mode != InteractionMode::Hold
            || spec.action_id != hold.action_id
            || hold.held_ticks.0 == 0
            || hold.held_ticks.0 >= spec.required_ticks.get()
        {
            return Err(GameplayError::InvalidState);
        }
    }
    Ok(())
}

fn inherited(
    actor: &GameplayActor,
    catalog: &GameplayCatalogAsset,
) -> Result<BTreeMap<TagId, u32>, GameplayError> {
    let mut counts = BTreeMap::new();
    for (&(tag, _), &count) in &actor.tags.grants {
        let mut next = Some(tag);
        while let Some(id) = next {
            let slot = counts.entry(id).or_insert(0u32);
            *slot = slot.checked_add(count).ok_or(GameplayError::Overflow)?;
            next = catalog.tag(id).ok_or(GameplayError::InvalidState)?.parent;
        }
    }
    Ok(counts)
}

/// Only decoded projections omit caches. Live branches must already agree with their inputs.
pub(crate) fn rebuild(
    state: &mut GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    validate_primary(state, catalog)?;
    for actor in state.actors.values_mut() {
        actor.tags.inherited_counts = inherited(actor, catalog)?;
        attributes::recompute(catalog, actor)?;
    }
    Ok(())
}
