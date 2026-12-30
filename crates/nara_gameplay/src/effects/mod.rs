//! Absolute deadlines on the selected clock. Public operations stage their own
//! branch. In a full tick they share the simulation's branch and mutation budget.
pub(crate) mod budget;

use crate::*;
use sim::Draft;
use std::num::NonZeroU32;

fn publish(
    mut draft: Draft<'_>,
    state: &mut GameplayState,
    output: Option<&mut GameplayTickOutput>,
) -> Result<(), GameplayError> {
    check_state_budgets(&draft.state, draft.catalog, GameplayLimits::MAX)?;
    if draft.state != *state {
        sim::bump(&mut draft.state.revision)?;
    }
    if let Some(out) = output {
        out.events.extend(draft.output.events);
    }
    *state = draft.state;
    Ok(())
}

pub fn apply_effect(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    source: ActorKey,
    target: ActorKey,
    effect: &EffectId,
) -> Result<Option<EffectInstanceId>, GameplayError> {
    if !state.actors.contains_key(&source) {
        return Err(GameplayError::UnknownActor(source));
    }
    let mut draft = Draft::new(catalog, state)?;
    draft.expire_effects()?;
    let id = draft.apply(source, target, effect, 0)?;
    publish(draft, state, None)?;
    Ok(id)
}

pub fn expire(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    let mut draft = Draft::new(catalog, state)?;
    draft.expire_effects()?;
    publish(draft, state, Some(output))
}

pub fn periodic(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    let mut draft = Draft::new(catalog, state)?;
    draft.expire_effects()?;
    draft.periodic_effects()?;
    publish(draft, state, Some(output))
}

fn now(global: SimTick, actor: &GameplayActor, clock: EffectClock) -> u64 {
    match clock {
        EffectClock::GlobalSim => global.0,
        EffectClock::TargetActorLocal => actor.clock.tick.0,
    }
}
fn deadline(start: u64, span: Option<NonZeroU32>) -> Result<Option<u64>, GameplayError> {
    span.map(|n| {
        start
            .checked_add(u64::from(n.get()))
            .ok_or(GameplayError::Overflow)
    })
    .transpose()
}
fn expiry(start: u64, duration: EffectDuration) -> Result<Option<u64>, GameplayError> {
    match duration {
        EffectDuration::Finite(span) => deadline(start, Some(span)),
        EffectDuration::Infinite => Ok(None),
        EffectDuration::Instant => Err(GameplayError::InvalidState),
    }
}

// Keys are compared within one target actor. Independent instances never collide.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StackKey<'a> {
    Group(&'a str),
    Scoped(&'a EffectId, Option<ActorKey>),
}

pub(crate) fn stack_key(spec: &GameplayEffectSpec, source: ActorKey) -> Option<StackKey<'_>> {
    match spec.stacking.as_ref()? {
        StackingPolicy::Independent => None,
        StackingPolicy::ReplaceStrongest { group, .. } => Some(StackKey::Group(group)),
        StackingPolicy::RejectDuplicate
        | StackingPolicy::RefreshDuration
        | StackingPolicy::Stack { .. } => Some(StackKey::Scoped(
            &spec.id,
            (spec.scope == StackScope::BySource).then_some(source),
        )),
    }
}

impl<'a> Draft<'a> {
    fn effect_spec(&self, id: &EffectId) -> Result<&'a GameplayEffectSpec, GameplayError> {
        self.catalog
            .effect(id)
            .ok_or_else(|| GameplayError::UnknownReference {
                domain: "effect",
                id: id.0.clone(),
            })
    }

    pub(crate) fn apply(
        &mut self,
        source: ActorKey,
        target: ActorKey,
        id: &EffectId,
        depth: usize,
    ) -> Result<Option<EffectInstanceId>, GameplayError> {
        sim::limit(
            "reaction depth",
            GameplayLimits::MAX.max_reaction_depth,
            depth,
        )?;
        self.charge(1)?;
        let spec = self.effect_spec(id)?;
        let actor = self
            .state
            .actors
            .get(&target)
            .ok_or(GameplayError::UnknownActor(target))?;
        if spec.period.is_none() && !spec.periodic.is_empty() {
            return Err(GameplayError::InvalidCatalog {
                path: id.0.clone(),
                reason: "periodic deltas require a period".into(),
            });
        }
        if !tags::satisfies(&actor.tags, &spec.requires)? {
            return Ok(None);
        }
        if spec.duration == EffectDuration::Instant {
            if spec.stacking.is_some()
                || spec.period.is_some()
                || !spec.modifiers.is_empty()
                || !spec.periodic.is_empty()
                || !spec.grants.is_empty()
            {
                return Err(GameplayError::InvalidCatalog {
                    path: id.0.clone(),
                    reason: "instant effect has persistent state".into(),
                });
            }
            for delta in &spec.on_apply {
                self.modify(target, delta)?;
            }
            for next in &spec.on_expire {
                self.apply(source, target, next, depth + 1)?;
            }
            return Ok(None);
        }
        let start = now(self.state.sim_tick, actor, spec.clock);
        let policy = spec
            .stacking
            .as_ref()
            .unwrap_or(&StackingPolicy::Independent);
        let key = stack_key(spec, source);
        if let StackingPolicy::ReplaceStrongest { strength, .. } = policy {
            // Exclusive groups are target-wide, independent of the applying actor or effect ID.
            for incumbent in actor.effects.values() {
                let old = self.effect_spec(&incumbent.effect_id)?;
                if let Some(StackingPolicy::ReplaceStrongest {
                    strength: prior, ..
                }) = &old.stacking
                    && stack_key(old, incumbent.source) == key
                {
                    if prior >= strength {
                        return Ok(Some(incumbent.instance_id));
                    }
                    self.detach(target, incumbent.instance_id)?;
                    break;
                }
            }
        } else if key.is_some()
            && let Some(existing) = actor.effects.values().find(|e| {
                e.target == target && e.effect_id == spec.id && stack_key(spec, e.source) == key
            })
        {
            let existing = existing.instance_id;
            let active = self
                .actor_mut(target)?
                .effects
                .get_mut(&existing)
                .ok_or(GameplayError::InvalidState)?;
            let (refresh, added) = match policy {
                StackingPolicy::RefreshDuration => (true, false),
                StackingPolicy::Stack {
                    max,
                    refresh_duration,
                } => {
                    let added = active.stacks < *max;
                    if added {
                        active.stacks = active
                            .stacks
                            .checked_add(1)
                            .ok_or(GameplayError::Overflow)?;
                    }
                    (*refresh_duration, added)
                }
                StackingPolicy::RejectDuplicate => return Ok(None),
                StackingPolicy::ReplaceStrongest { .. } | StackingPolicy::Independent => {
                    unreachable!()
                }
            };
            if refresh {
                active.expires_at = expiry(start, spec.duration)?;
            }
            if refresh && !added {
                sim::bump(&mut self.actor_mut(target)?.revision)?;
            }
            if added {
                self.recompute(target)?;
                for delta in &spec.on_apply {
                    self.modify(target, delta)?;
                }
            }
            return Ok(Some(existing));
        }
        let instance_id = self.state.next_effect_instance;
        sim::bump(&mut self.state.next_effect_instance.0)?;
        let active = ActiveGameplayEffect {
            instance_id,
            effect_id: id.clone(),
            source,
            target,
            stacks: NonZeroU32::MIN,
            clock: spec.clock,
            start_tick: start,
            expires_at: expiry(start, spec.duration)?,
            next_period_tick: deadline(start, spec.period)?,
        };
        self.charge(spec.grants.len())?;
        let catalog = self.catalog;
        let actor = self.actor_mut(target)?;
        if actor.effects.insert(instance_id, active).is_some() {
            return Err(GameplayError::InvalidState);
        }
        for &tag in &spec.grants {
            tags::change(
                catalog,
                &mut actor.tags,
                tag,
                TagSource::Effect(instance_id),
                true,
            )?;
        }
        self.output
            .events
            .push(GameplayEvent::EffectApplied(target, instance_id));
        self.recompute(target)?;
        for delta in &spec.on_apply {
            self.modify(target, delta)?;
        }
        Ok(Some(instance_id))
    }

    fn detach(
        &mut self,
        target: ActorKey,
        id: EffectInstanceId,
    ) -> Result<ActiveGameplayEffect, GameplayError> {
        self.charge(1)?;
        let effect = self
            .actor_mut(target)?
            .effects
            .remove(&id)
            .ok_or(GameplayError::InvalidState)?;
        let spec = self.effect_spec(&effect.effect_id)?;
        self.charge(spec.grants.len())?;
        let catalog = self.catalog;
        let actor = self.actor_mut(target)?;
        for &tag in &spec.grants {
            tags::change(catalog, &mut actor.tags, tag, TagSource::Effect(id), false)?;
        }
        self.output
            .events
            .push(GameplayEvent::EffectExpired(target, id));
        Ok(effect)
    }
    fn follow_expiry(&mut self, effect: ActiveGameplayEffect) -> Result<(), GameplayError> {
        for next in &self.effect_spec(&effect.effect_id)?.on_expire {
            self.apply(effect.source, effect.target, next, 1)?;
        }
        Ok(())
    }
    pub(crate) fn remove_effect(
        &mut self,
        target: ActorKey,
        id: EffectInstanceId,
    ) -> Result<(), GameplayError> {
        let old = self.detach(target, id)?;
        self.recompute(target)?;
        self.follow_expiry(old)
    }
    pub(crate) fn expire_effects(&mut self) -> Result<(), GameplayError> {
        let mut due = Vec::new();
        for actor in self.state.actors.values() {
            for effect in actor.effects.values() {
                if effect
                    .expires_at
                    .is_some_and(|end| end <= now(self.state.sim_tick, actor, effect.clock))
                {
                    due.push((actor.key, effect.instance_id));
                }
            }
        }
        // Remove the whole expired set before any follow-up can refresh it.
        let mut expired = Vec::new();
        for (actor, id) in due {
            expired.push(self.detach(actor, id)?);
        }
        let affected: std::collections::BTreeSet<_> = expired.iter().map(|e| e.target).collect();
        for key in affected {
            self.recompute(key)?;
        }
        for effect in expired {
            self.follow_expiry(effect)?;
        }
        Ok(())
    }
    pub(crate) fn periodic_effects(&mut self) -> Result<(), GameplayError> {
        let mut due = Vec::new();
        for actor in self.state.actors.values() {
            for effect in actor.effects.values() {
                if effect.clock == EffectClock::TargetActorLocal && self.frozen.contains(&actor.key)
                {
                    continue;
                }
                if let Some(tick) = effect.next_period_tick
                    && tick <= now(self.state.sim_tick, actor, effect.clock)
                {
                    due.push((actor.key, effect.instance_id, tick));
                }
            }
        }
        for (key, id, tick) in due {
            self.charge(1)?;
            let active = self
                .state
                .actors
                .get(&key)
                .and_then(|actor| actor.effects.get(&id))
                .ok_or(GameplayError::InvalidState)?;
            let stacks = active.stacks.get();
            let spec = self.effect_spec(&active.effect_id)?;
            let period = spec.period.ok_or(GameplayError::InvalidState)?;
            self.actor_mut(key)?
                .effects
                .get_mut(&id)
                .ok_or(GameplayError::InvalidState)?
                .next_period_tick = deadline(tick, Some(period))?;
            if !spec.periodic.is_empty() {
                for _ in 0..stacks {
                    for delta in &spec.periodic {
                        self.modify(key, delta)?;
                    }
                }
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests;
