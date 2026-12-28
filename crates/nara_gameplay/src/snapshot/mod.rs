//! NSAV v1 durable projection. Reload starts a new branch at the saved simulation clocks.
//! Host delivery and presentation history must start fresh. Input, combat (including ability
//! grants and hit history), freeze and pending branch outputs are intentionally transient.
//! The host aligns the App fixed clock to the saved tick and discards all old checkpoints
//! and delivery watermarks when publishing the new session. Loading never rearms a spent jump.
//! Persistent modifiers are defined by the saved effect instances and the bound catalog.
mod digest;
mod records;
use crate::{
    rollback::validation::{self, bound},
    *,
};
use nara_reflect::SchemaValue;
pub use records::*;
use std::num::NonZeroU32;

#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct GameplaySnapshot {
    pub binding: SnapshotBinding,
    pub sim_tick: u64,
    pub next_effect_instance: u64,
    pub records: Vec<SavedActor>,
    pub previous_inside: Vec<SavedInside>,
    pub holds: Vec<SavedHold>,
    pub cooldowns: Vec<SavedCooldown>,
    pub consumed_one_shots: Vec<SavedInteractionKey>,
}

fn save_effect(
    effect: &ActiveGameplayEffect,
    global: u64,
    local: u64,
) -> Result<SavedEffect, GameplayError> {
    let target_local = effect.clock == EffectClock::TargetActorLocal;
    let now = if target_local { local } else { global };
    let remaining = |time: u64| time.checked_sub(now).ok_or(GameplayError::InvalidState);
    Ok(SavedEffect {
        instance_id: effect.instance_id.0,
        effect_id: effect.effect_id.0.clone(),
        source: effect.source.into(),
        stacks: effect.stacks.get(),
        target_local,
        elapsed: now
            .checked_sub(effect.start_tick)
            .ok_or(GameplayError::InvalidState)?,
        remaining: effect.expires_at.map(remaining).transpose()?,
        until_period: effect.next_period_tick.map(remaining).transpose()?,
    })
}
fn save_actor(actor: &GameplayActor, global: u64) -> Result<SavedActor, GameplayError> {
    let actor_tick = actor.clock.tick.0;
    let attributes = actor
        .attributes
        .base
        .iter()
        .map(|(id, base)| SavedAttribute {
            id: id.0.clone(),
            base_raw: base.raw(),
        })
        .collect();
    let grants = actor
        .tags
        .grants
        .iter()
        .filter_map(|(&(id, source), &count)| {
            let source = match source {
                TagSource::Actor(key) => SavedSource::Actor(key.into()),
                TagSource::Effect(id) => SavedSource::Effect(id.0),
                TagSource::External(id) => SavedSource::External(id),
                TagSource::Ability(_) => return None,
            };
            Some(SavedGrant {
                tag: id.0,
                source,
                count,
            })
        })
        .collect();
    let effects = actor
        .effects
        .values()
        .map(|e| save_effect(e, global, actor_tick))
        .collect::<Result<_, _>>()?;
    Ok(SavedActor {
        key: actor.key.into(),
        actor_tick,
        grounded: actor.coyote.grounded,
        last_grounded: actor.coyote.last_grounded.map(|tick| tick.0),
        coyote_consumed: actor.coyote.consumed,
        attributes,
        grants,
        effects,
    })
}

pub fn capture_snapshot(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<GameplaySnapshot, GameplayError> {
    validation::validate(state, catalog)?;
    let binding = &state.binding;
    let interactions = &state.interactions;
    let snapshot = GameplaySnapshot {
        binding: SnapshotBinding {
            asset_product_ref: None,
            catalog_id: binding.catalog_id.0.clone(),
            catalog_digest: binding.catalog_digest,
            rules_version: binding.rules_version,
        },
        sim_tick: state.sim_tick.0,
        next_effect_instance: state.next_effect_instance.0,
        records: state
            .actors
            .values()
            .map(|actor| save_actor(actor, state.sim_tick.0))
            .collect::<Result<_, _>>()?,
        previous_inside: interactions
            .previous_inside
            .iter()
            .map(|(&(actor, target), inside)| SavedInside {
                actor: actor.into(),
                target: target.into(),
                template: inside.template.0.clone(),
                entered: inside.entered.0,
                next_trigger: inside.next_trigger.map(|t| t.0),
            })
            .collect(),
        holds: interactions
            .holds
            .values()
            .map(|hold| SavedHold {
                template_id: hold.template_id.0.clone(),
                seat: hold.seat.get(),
                actor: hold.actor.into(),
                target: hold.target.into(),
                action_id: hold.action_id.0.clone(),
                held_ticks: hold.held_ticks.0,
            })
            .collect(),
        cooldowns: interactions
            .cooldowns
            .iter()
            .map(|(&key, &until)| SavedCooldown {
                key: key.into(),
                until: until.0,
            })
            .collect(),
        consumed_one_shots: interactions
            .consumed_one_shots
            .iter()
            .copied()
            .map(Into::into)
            .collect(),
    };
    snapshot.validate_records()?;
    Ok(snapshot)
}
fn grant_key(grant: &SavedGrant) -> (TagId, TagSource) {
    let source = match grant.source {
        SavedSource::Actor(key) => TagSource::Actor(key.into()),
        SavedSource::Effect(id) => TagSource::Effect(EffectInstanceId(id)),
        SavedSource::External(id) => TagSource::External(id),
    };
    (TagId(grant.tag), source)
}
fn id(text: &str) -> Result<(), GameplayError> {
    if text.is_empty() {
        return Err(GameplayError::InvalidState);
    }
    bound("snapshot ID", text.len(), GameplayLimits::MAX.max_id_bytes)
}
fn sorted<'a, T, K: Ord>(
    items: &'a [T],
    key: impl Fn(&'a T) -> K,
    remaining: &mut usize,
) -> Result<(), GameplayError> {
    bound("snapshot records", items.len(), *remaining)?;
    *remaining -= items.len();
    if !items.windows(2).all(|w| key(&w[0]) < key(&w[1])) {
        return Err(GameplayError::InvalidState);
    }
    Ok(())
}
impl GameplaySnapshot {
    fn validate_records(&self) -> Result<(), GameplayError> {
        id(&self.binding.catalog_id)?;
        let mut budget = GameplayLimits::MAX.max_records;
        sorted(&self.records, |a| ActorKey::from(a.key), &mut budget)?;
        sorted(
            &self.previous_inside,
            |i| (ActorKey::from(i.actor), GameplayEntityKey::from(i.target)),
            &mut budget,
        )?;
        for inside in &self.previous_inside {
            id(&inside.template)?;
        }
        sorted(&self.holds, |h| h.seat, &mut budget)?;
        sorted(
            &self.cooldowns,
            |c| InteractionKey::from(c.key),
            &mut budget,
        )?;
        sorted(
            &self.consumed_one_shots,
            |k| InteractionKey::from(*k),
            &mut budget,
        )?;
        for hold in &self.holds {
            id(&hold.template_id)?;
            id(&hold.action_id)?;
        }
        for actor in &self.records {
            sorted(&actor.grants, grant_key, &mut budget)?;
            sorted(&actor.effects, |e| e.instance_id, &mut budget)?;
            sorted(&actor.attributes, |a| a.id.as_str(), &mut budget)?;
            for attr in &actor.attributes {
                id(&attr.id)?;
            }
            for effect in &actor.effects {
                id(&effect.effect_id)?;
            }
        }
        Ok(())
    }
}
fn load_actor(record: &SavedActor, global: u64) -> Result<GameplayActor, GameplayError> {
    let key = record.key.into();
    let mut actor = GameplayActor {
        key,
        revision: 0,
        clock: ActorClock {
            tick: ActorTick(record.actor_tick),
            ..Default::default()
        },
        tags: Default::default(),
        attributes: Default::default(),
        effects: Default::default(),
        combat: Default::default(),
        coyote: CoyoteState {
            grounded: record.grounded,
            last_grounded: record.last_grounded.map(ActorTick),
            consumed: record.coyote_consumed,
        },
    };
    for attr in &record.attributes {
        actor.attributes.base.insert(
            AttributeId(attr.id.clone()),
            GameplayValue::from_raw(attr.base_raw),
        );
    }
    for grant in &record.grants {
        actor.tags.grants.insert(grant_key(grant), grant.count);
    }
    for effect in &record.effects {
        let (clock, now) = if effect.target_local {
            (EffectClock::TargetActorLocal, record.actor_tick)
        } else {
            (EffectClock::GlobalSim, global)
        };
        let absolute = |delta| now.checked_add(delta).ok_or(GameplayError::Overflow);
        let instance_id = EffectInstanceId(effect.instance_id);
        actor.effects.insert(
            instance_id,
            ActiveGameplayEffect {
                instance_id,
                effect_id: EffectId(effect.effect_id.clone()),
                source: effect.source.into(),
                target: key,
                clock,
                stacks: NonZeroU32::new(effect.stacks).ok_or(GameplayError::InvalidState)?,
                start_tick: now
                    .checked_sub(effect.elapsed)
                    .ok_or(GameplayError::InvalidState)?,
                expires_at: effect.remaining.map(absolute).transpose()?,
                next_period_tick: effect.until_period.map(absolute).transpose()?,
            },
        );
    }
    Ok(actor)
}

/// Construct a detached candidate. No world or host ledger is touched on failure.
pub fn restore_snapshot(
    snapshot: &GameplaySnapshot,
    catalog: &GameplayCatalogAsset,
) -> Result<GameplayState, GameplayError> {
    let saved = &snapshot.binding;
    id(&saved.catalog_id)?;
    let binding = ContentBinding {
        catalog_id: CatalogId(saved.catalog_id.clone()),
        rules_version: saved.rules_version,
        catalog_digest: saved.catalog_digest,
    };
    validation::check_binding(&binding, catalog)?;
    snapshot.validate_records()?;
    let tick = SimTick(snapshot.sim_tick);
    let next = EffectInstanceId(snapshot.next_effect_instance);
    let mut actors = std::collections::BTreeMap::new();
    let mut interactions = InteractionState::default();
    for record in &snapshot.records {
        let actor = load_actor(record, snapshot.sim_tick)?;
        actors.insert(actor.key, actor);
    }
    for inside in &snapshot.previous_inside {
        interactions.previous_inside.insert(
            (inside.actor.into(), inside.target.into()),
            InsideInteraction {
                template: InteractableTemplateId(inside.template.clone()),
                entered: SimTick(inside.entered),
                next_trigger: inside.next_trigger.map(SimTick),
            },
        );
    }
    for hold in &snapshot.holds {
        let seat = InputSeatId::new(hold.seat);
        interactions.holds.insert(
            seat,
            InteractionHold {
                template_id: InteractableTemplateId(hold.template_id.clone()),
                seat,
                actor: hold.actor.into(),
                target: hold.target.into(),
                action_id: ActionId(hold.action_id.clone()),
                held_ticks: TickSpan(hold.held_ticks),
            },
        );
    }
    for cooldown in &snapshot.cooldowns {
        interactions
            .cooldowns
            .insert(cooldown.key.into(), SimTick(cooldown.until));
    }
    interactions.consumed_one_shots.extend(
        snapshot
            .consumed_one_shots
            .iter()
            .copied()
            .map(InteractionKey::from),
    );
    let mut state = GameplayState {
        actors,
        interactions,
        sim_tick: tick,
        next_effect_instance: next,
        ..GameplayState::new(binding)
    };
    validation::rebuild(&mut state, catalog)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{sample_catalog_asset, sample_gameplay_state};
    use nara_reflect::{ComponentValue, SchemaValue};

    #[test]
    fn digest_schema_enforces_exact_length() {
        for n in [0, 31, 32, 33] {
            let value = ComponentValue::Bytes(vec![0; n]);
            assert_eq!(
                CatalogDigest::decode((&value).into(), "digest").is_ok(),
                n == 32
            );
        }
    }

    #[test]
    fn effect_phase_and_grants_follow_the_selected_clock_in_both_formats() {
        for clock in [EffectClock::TargetActorLocal, EffectClock::GlobalSim] {
            // The shared fixture has only an instant effect. Bind a local finite test rule.
            let mut catalog = sample_catalog_asset();
            let spec = &mut catalog.spec.effects[0];
            spec.clock = clock;
            spec.duration = EffectDuration::Finite(NonZeroU32::new(10).unwrap());
            spec.stacking = Some(StackingPolicy::Independent);
            spec.period = NonZeroU32::new(3);
            spec.grants = vec![TagId(2)];
            spec.periodic = std::mem::take(&mut spec.on_apply);
            catalog.digest = CatalogDigest([7; 32]);
            let mut state = sample_gameplay_state();
            state.binding = catalog.binding();
            state.sim_tick = SimTick(40);
            state.next_effect_instance = EffectInstanceId(7);
            let actor = state.actors.values_mut().next().unwrap();
            actor.clock.tick = ActorTick(16);
            let now = if clock == EffectClock::GlobalSim {
                40
            } else {
                16
            };
            let instance_id = EffectInstanceId(6);
            actor.effects.insert(
                instance_id,
                ActiveGameplayEffect {
                    instance_id,
                    effect_id: "heal".into(),
                    source: actor.key,
                    target: actor.key,
                    clock,
                    stacks: NonZeroU32::MIN,
                    start_tick: now - 4,
                    expires_at: Some(now + 6),
                    next_period_tick: Some(now + 2),
                },
            );
            actor
                .tags
                .grants
                .insert((TagId(2), TagSource::Effect(instance_id)), 1);
            actor.tags.inherited_counts = [(TagId(1), 1), (TagId(2), 1)].into();
            assert_eq!(project_status(&state).active_effect_count, 1);
            let mut saved = capture_snapshot(&state, &catalog).unwrap();
            let effect = &saved.records[0].effects[0];
            assert_eq!((effect.remaining, effect.until_period), (Some(6), Some(2)));
            assert_eq!(restore_snapshot(&saved, &catalog).unwrap(), state);
            assert_eq!(
                import_portable(&export_portable(&state, &catalog).unwrap(), &catalog).unwrap(),
                state
            );
            saved.records[0].effects[0].until_period = Some(4);
            assert!(restore_snapshot(&saved, &catalog).is_err());
        }
    }
}
