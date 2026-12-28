use crate::*;
use std::collections::BTreeMap;

fn identity(
    state: &GameplayState,
    request: &TransitionRequest,
) -> Result<TransitionPlan, GameplayError> {
    let actor = state
        .actors
        .get(&request.actor)
        .ok_or(GameplayError::UnknownActor(request.actor))?;
    let active = actor.combat.active_attack.as_ref();
    Ok(TransitionPlan {
        sim_tick: state.sim_tick,
        actor: request.actor,
        actor_revision: actor.revision,
        active_attack: active.map(|a| a.id),
        cursor: active.map_or(ActionTick(0), |a| a.cursor),
        input_token: request.input_token,
        catalog_digest: state.binding.catalog_digest,
        ability_id: request.ability_id.clone(),
    })
}

/// Cancel windows permit a whiff. A combo route requires a confirmed hit from
/// exactly the activation being chained. A token must match the route's action.
fn eligible(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    request: &TransitionRequest,
) -> Result<Option<GameplayActor>, GameplayError> {
    let actor = state
        .actors
        .get(&request.actor)
        .ok_or(GameplayError::UnknownActor(request.actor))?;
    let spec =
        catalog
            .ability(&request.ability_id)
            .ok_or_else(|| GameplayError::UnknownReference {
                domain: "ability",
                id: request.ability_id.0.clone(),
            })?;
    super::timeline::validate(spec)?;
    let combat = &actor.combat;
    if actor.clock.remaining.0 > 0
        || combat.stagger_remaining.0 > 0
        || combat
            .cooldowns
            .get(&spec.id)
            .is_some_and(|until| *until > actor.clock.tick)
        || !tags::satisfies(&actor.tags, &spec.requires)?
    {
        return Ok(None);
    }
    let action = match request.input_token {
        None => None,
        Some(token) => {
            let intent = state
                .input
                .seats
                .iter()
                .filter(|(seat, _)| state.input.seat_bindings.get(seat) == Some(&actor.key))
                .flat_map(|(_, queue)| queue)
                .find(|i| {
                    i.token == token
                        && i.actor == actor.key
                        && i.expires_at > actor.clock.tick
                        && i.phase == GameplayInputPhase::Started
                });
            let Some(intent) = intent else {
                return Ok(None);
            };
            Some(&intent.action_id)
        }
    };
    let matches = |id: &ActionId| action.is_none_or(|a| a == id);
    if let Some(active) = &combat.active_attack {
        if active.cursor.0 == 0 {
            return Ok(None);
        }
        let previous = catalog
            .ability(&active.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        let cancel = matches(&spec.action_id) && previous.windows.iter().any(|w| {
            w.start <= active.cursor
                && active.cursor < w.end
                && matches!(&w.kind,WindowKind::Cancel {abilities} if abilities.contains(&spec.id))
        });
        let mut combo = false;
        if combat.consumed_hits.iter().any(|h| h.attack == active.id) {
            for route in &previous.combos {
                if route.target == spec.id
                    && route.start <= active.cursor
                    && active.cursor < route.end
                    && matches(&route.action_id)
                    && tags::satisfies(&actor.tags, &route.requires)?
                {
                    combo = true;
                }
            }
        }
        if !cancel && !combo {
            return Ok(None);
        }
    } else if !matches(&spec.action_id) {
        return Ok(None);
    }
    let mut costs = BTreeMap::new();
    for cost in &spec.costs {
        if cost.amount < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        let total = costs
            .entry(&cost.attribute_id)
            .or_insert(GameplayValue::ZERO);
        *total = total.checked_add(cost.amount)?;
    }
    let mut next = actor.clone();
    for (id, cost) in costs {
        let min = catalog
            .attribute(id)
            .ok_or(GameplayError::InvalidState)?
            .min;
        let current = actor
            .attributes
            .current
            .get(id)
            .ok_or(GameplayError::InvalidState)?;
        let base = next
            .attributes
            .base
            .get_mut(id)
            .ok_or(GameplayError::InvalidState)?;
        if current.checked_sub(cost)? < min || base.checked_sub(cost)? < min {
            return Ok(None);
        }
        *base = base.checked_sub(cost)?;
    }
    attributes::recompute(catalog, &mut next)?;
    let combat = &mut next.combat;
    // A local activation supersedes all previously projected sweeps.
    if let Some(last) = combat.consumed_hits.last() {
        combat.activation_serial = combat.activation_serial.max(last.attack.activation_serial);
    }
    combat.consumed_hits.clear();
    sim::bump(&mut combat.activation_serial)?;
    let id = AttackId {
        actor: actor.key,
        activation_serial: combat.activation_serial,
    };
    combat.active_attack = Some(ActiveAttack {
        id,
        ability_id: spec.id.clone(),
        cursor: ActionTick(0),
        active_windows: Default::default(),
    });
    if spec.cooldown.0 > 0 {
        let until = actor
            .clock
            .tick
            .0
            .checked_add(u64::from(spec.cooldown.0))
            .ok_or(GameplayError::Overflow)?;
        combat.cooldowns.insert(spec.id.clone(), ActorTick(until));
    }
    sim::bump(&mut next.revision)?;
    Ok(Some(next))
}

pub fn plan_transition(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    request: &TransitionRequest,
) -> Result<TransitionPlan, GameplayError> {
    sim::validate_binding(catalog, state)?;
    eligible(catalog, state, request)?.ok_or(GameplayError::InvalidState)?;
    identity(state, request)
}

pub fn commit_transition(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    plan: TransitionPlan,
) -> Result<TransitionOutcome, GameplayError> {
    let request = TransitionRequest {
        actor: plan.actor,
        ability_id: plan.ability_id.clone(),
        input_token: plan.input_token,
    };
    if catalog.binding() != state.binding || identity(state, &request).as_ref() != Ok(&plan) {
        return Err(GameplayError::StaleRevision);
    }
    let revision = state
        .revision
        .checked_add(1)
        .ok_or(GameplayError::Overflow)?;
    match try_transition(catalog, state, &request)? {
        TransitionOutcome::Rejected => Err(GameplayError::StaleRevision),
        accepted => {
            state.revision = revision;
            Ok(accepted)
        }
    }
}

pub(crate) fn try_transition(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    request: &TransitionRequest,
) -> Result<TransitionOutcome, GameplayError> {
    let Some(next) = eligible(catalog, state, request)? else {
        return Ok(TransitionOutcome::Rejected);
    };
    let id = next
        .combat
        .active_attack
        .as_ref()
        .ok_or(GameplayError::InvalidState)?
        .id;
    let old = state.actors[&request.actor]
        .combat
        .active_attack
        .as_ref()
        .map(|a| a.id);
    if let Some(token) = request.input_token {
        input_buffer::consume(&mut state.input, request.actor, token)?;
    }
    state.actors.insert(request.actor, next);
    Ok(match old {
        Some(previous) => TransitionOutcome::Cancelled { previous, next: id },
        None => TransitionOutcome::Started(id),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use fixture::*;
    #[test]
    fn stale_token_and_insufficient_aggregate_cost_reject_without_side_effects() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        let seat = InputSeatId::PRIMARY;
        let frame = GameplayInputFrame {
            seat_bindings: vec![(seat, actor)],
            edges: vec![GameplayInputEdge {
                seat,
                action_id: "attack".into(),
                phase: GameplayInputPhase::Started,
                value: GameplayValue::ONE,
            }],
            ..Default::default()
        };
        input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL).unwrap();
        let token = state.input.seats[&seat][0].token;
        let request = TransitionRequest {
            actor,
            ability_id: "strike".into(),
            input_token: Some(token),
        };
        let cost = AttributeDelta {
            attribute_id: "health".into(),
            amount: GameplayValue::from_int_checked(60).unwrap(),
        };
        catalog.spec.abilities[0].costs = vec![cost; 2];
        assert!(plan_transition(&catalog, &state, &request).is_err());
        catalog.spec.abilities[0].costs.pop();
        let plan = plan_transition(&catalog, &state, &request).unwrap();
        let mut branch = state.clone();
        input_buffer::consume(&mut branch.input, actor, token).unwrap();
        let before = branch.clone();
        assert_eq!(
            commit_transition(&catalog, &mut branch, plan.clone()),
            Err(GameplayError::StaleRevision)
        );
        assert_eq!(before, branch);
        commit_transition(&catalog, &mut state, plan).unwrap();
        assert_eq!(
            state.actors[&actor].attributes.base[&"health".into()],
            GameplayValue::from_int_checked(40).unwrap()
        );
        assert!(state.input.seats[&seat].is_empty());
    }
    #[test]
    fn combo_requires_its_own_hit_and_commit_rechecks_cursor() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        let target = *state.actors.keys().next_back().unwrap();
        let request = TransitionRequest {
            actor,
            ability_id: "strike".into(),
            input_token: None,
        };
        catalog.spec.abilities[0].combos.push(ComboTransition {
            action_id: "attack".into(),
            target: "strike".into(),
            start: ActionTick(2),
            end: ActionTick(4),
            priority: 1,
            requires: None,
        });
        try_transition(&catalog, &mut state, &request).unwrap();
        let a = state.actors.get_mut(&actor).unwrap();
        a.clock.tick = ActorTick(2);
        let active = a.combat.active_attack.as_mut().unwrap();
        active.cursor = ActionTick(2);
        let hit = HitKey {
            attack: active.id,
            group: HitGroupId(1),
            pulse: 0,
            target,
        };
        a.combat.consumed_hits.insert(HitKey {
            attack: AttackId {
                actor,
                activation_serial: 0,
            },
            ..hit
        });
        assert!(plan_transition(&catalog, &state, &request).is_err());
        state
            .actors
            .get_mut(&actor)
            .unwrap()
            .combat
            .consumed_hits
            .insert(hit);
        let plan = plan_transition(&catalog, &state, &request).unwrap();
        state
            .actors
            .get_mut(&actor)
            .unwrap()
            .combat
            .active_attack
            .as_mut()
            .unwrap()
            .cursor = ActionTick(3);
        assert_eq!(
            commit_transition(&catalog, &mut state, plan),
            Err(GameplayError::StaleRevision)
        );
        let fresh = plan_transition(&catalog, &state, &request).unwrap();
        assert!(matches!(
            commit_transition(&catalog, &mut state, fresh),
            Ok(TransitionOutcome::Cancelled { .. })
        ));
        assert!(!state.actors[&actor].combat.consumed_hits.contains(&hit));
    }
}
