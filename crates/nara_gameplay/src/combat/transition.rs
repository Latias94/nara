use crate::*;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

/// A plan belongs to exactly one branch, even after rollback to the same revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionPlan {
    request: TransitionRequest,
    origin: GameplayState,
    candidate: Candidate,
}
impl TransitionPlan {
    pub fn request(&self) -> &TransitionRequest {
        &self.request
    }
    pub fn actor(&self) -> ActorKey {
        self.request.actor
    }
    pub fn actor_revision(&self) -> u64 {
        self.source_actor().revision
    }
    pub fn ability_id(&self) -> &AbilityId {
        &self.request.ability_id
    }
    pub fn input_token(&self) -> Option<InputToken> {
        self.request.input_token
    }
    pub fn catalog_digest(&self) -> CatalogDigest {
        self.origin.binding.catalog_digest
    }
    pub fn active_attack(&self) -> Option<AttackId> {
        self.source_actor()
            .combat
            .active_attack
            .as_ref()
            .map(|attack| attack.id)
    }
    pub fn cursor(&self) -> ActionTick {
        self.source_actor()
            .combat
            .active_attack
            .as_ref()
            .map_or(ActionTick(0), |attack| attack.cursor)
    }
    pub fn source_actor(&self) -> &GameplayActor {
        &self.origin.actors[&self.request.actor]
    }
    pub fn sim_tick(&self) -> SimTick {
        self.origin.sim_tick
    }
    pub fn input(&self) -> &GameplayInputBuffer {
        &self.origin.input
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    press: Option<(InputSeatId, InputToken)>,
    rank: Option<(Reverse<i32>, usize)>,
}
/// Cancel windows permit a whiff. A combo route requires a confirmed hit from
/// exactly the activation being chained. A token must match the route's action.
fn eligible(
    index: &input_buffer::InputIndex,
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    request: &TransitionRequest,
) -> Result<Option<Candidate>, GameplayError> {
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
    // Catalog construction already validated the timeline.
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
    let (action, press) = match request.input_token {
        None => (None, None),
        Some(token) => {
            let Some((seat, action)) = index.token(actor.key, token) else {
                return Ok(None);
            };
            (Some(action), Some((*seat, token)))
        }
    };
    let matches = |id: &ActionId| action.is_none_or(|a| a == id);
    let mut rank = None;
    if let Some(active) = &combat.active_attack {
        if active.cursor.0 == 0 {
            return Ok(None);
        }
        let previous = catalog
            .ability(&active.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        let cancel = matches(&spec.action_id)
            && catalog
                .timeline(&active.ability_id)?
                .can_cancel(&spec.id, active.cursor);

        if combat.consumed_hits.iter().any(|h| h.attack == active.id) {
            for (ordinal, route) in previous.combos.iter().enumerate() {
                if route.target == spec.id
                    && route.start <= active.cursor
                    && active.cursor < route.end
                    && matches(&route.action_id)
                    && tags::satisfies(&actor.tags, &route.requires)?
                {
                    let edge = (Reverse(route.priority), ordinal);
                    rank = Some(rank.map_or(edge, |best| edge.min(best)));
                }
            }
        }
        if !cancel && rank.is_none() {
            return Ok(None);
        }
    } else if !matches(&spec.action_id) {
        return Ok(None);
    }

    Ok(check_costs(catalog, actor, spec, |_, _| {})?.then_some(Candidate { rank, press }))
}

fn check_costs(
    catalog: &GameplayCatalogAsset,
    actor: &GameplayActor,
    spec: &AbilitySpec,
    mut write: impl FnMut(&AttributeId, GameplayValue),
) -> Result<bool, GameplayError> {
    let mut costs = BTreeMap::new();
    for cost in &spec.costs {
        if cost.amount < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        *costs.entry(&cost.attribute_id).or_insert(0i128) += i128::from(cost.amount.raw());
    }

    for (id, cost) in costs {
        let attr = catalog.attribute(id).ok_or(GameplayError::InvalidState)?;
        let bounds = i128::from(attr.min.raw())..=i128::from(attr.max.raw());
        let after = |table: &BTreeMap<AttributeId, GameplayValue>| {
            table
                .get(id)
                .map(|v| i128::from(v.raw()) - cost)
                .ok_or(GameplayError::InvalidState)
        };
        let base = after(&actor.attributes.base)?;
        if !bounds.contains(&base) || !bounds.contains(&after(&actor.attributes.current)?) {
            return Ok(false);
        }
        write(id, GameplayValue::from_raw(base as i64));
    }
    Ok(true)
}

pub fn plan_transition(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    request: &TransitionRequest,
) -> Result<TransitionPlan, GameplayError> {
    check_binding(&state.binding, catalog)?;
    let candidate = eligible(
        &input_buffer::InputIndex::new(state),
        catalog,
        state,
        request,
    )?
    .ok_or(GameplayError::InvalidState)?;
    Ok(TransitionPlan {
        request: request.clone(),
        origin: state.clone(),
        candidate,
    })
}

pub fn commit_transition(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    plan: TransitionPlan,
) -> Result<TransitionOutcome, GameplayError> {
    if *state != plan.origin || catalog.binding() != state.binding {
        return Err(GameplayError::StaleRevision);
    }
    let mut draft = sim::Draft::new(catalog, state)?;
    let outcome = draft.start_attack(&plan.request, plan.candidate)?;
    sim::bump(&mut draft.state.revision)?;
    check_state_budgets(&draft.state, catalog, GameplayLimits::MAX)?;
    *state = draft.state;
    Ok(outcome)
}

impl sim::Draft<'_> {
    fn start_attack(
        &mut self,
        request: &TransitionRequest,
        candidate: Candidate,
    ) -> Result<TransitionOutcome, GameplayError> {
        self.charge(1)?;
        let actor = request.actor;
        let spec = self
            .catalog
            .ability(&request.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        let mut writes = BTreeMap::new();
        if !check_costs(
            self.catalog,
            &self.state.actors[&actor],
            spec,
            |id, value| {
                writes.insert(id.clone(), value);
            },
        )? {
            return Err(GameplayError::InvalidState);
        }
        let old = self.end_attack(actor)?;
        if let Some(press) = candidate.press {
            input_buffer::consume_at(&mut self.state.input, actor, press)?;
        }
        if !writes.is_empty() {
            self.write_attributes(actor, writes)?;
        }
        let next = self.actor_mut(actor)?;
        let combat = &mut next.combat;
        sim::bump(&mut combat.activation_serial)?;
        let id = AttackId {
            source: AttackSource::Local,
            actor,
            activation_serial: combat.activation_serial,
        };
        combat.active_attack = Some(ActiveAttack {
            id,
            ability_id: spec.id.clone(),
            cursor: ActionTick(0),
            active_windows: Default::default(),
        });
        if spec.cooldown.0 > 0 {
            let until = next
                .clock
                .tick
                .0
                .checked_add(u64::from(spec.cooldown.0))
                .ok_or(GameplayError::Overflow)?;
            combat.cooldowns.insert(spec.id.clone(), ActorTick(until));
        }
        sim::bump(&mut next.revision)?;
        Ok(match old {
            Some(previous) => TransitionOutcome::Cancelled { previous, next: id },
            None => TransitionOutcome::Started(id),
        })
    }

    pub(crate) fn transitions(
        &mut self,
        requests: Vec<&TransitionRequest>,
        index: &mut input_buffer::InputIndex,
    ) -> Result<(), GameplayError> {
        // Keep the host's order between independent inputs. Choose one route per token
        // against the common pre-transition state, without spending any losing costs.
        let mut winners = BTreeMap::<_, (Option<_>, _, _)>::new();
        for request in &requests {
            if self.frozen.contains(&request.actor) {
                continue;
            }
            if let Some(candidate) = eligible(index, self.catalog, &self.state, request)? {
                let rank = candidate.rank.map(|(p, i)| (p, &request.ability_id, i));
                let key = (request.actor, request.input_token);
                if winners
                    .get(&key)
                    .is_none_or(|(old, _, _)| rank.is_some() && (old.is_none() || rank < *old))
                {
                    winners.insert(key, (rank, *request, candidate));
                }
            }
        }
        let mut started = BTreeSet::new();
        for request in requests {
            let actor = request.actor;
            let outcome = if !started.contains(&actor)
                && let Some((_, winner, candidate)) = winners.remove(&(actor, request.input_token))
            {
                started.insert(actor);
                let press = candidate.press;
                let outcome = self.start_attack(winner, candidate)?;
                if let Some(press) = press {
                    index.spend(press);
                }
                outcome
            } else {
                TransitionOutcome::Rejected
            };
            self.output
                .events
                .push(GameplayEvent::Transition { actor, outcome });
        }
        for actor in self.state.actors.values_mut() {
            if !self.frozen.contains(&actor.key) {
                actor.combat.stagger_remaining.0 =
                    actor.combat.stagger_remaining.0.saturating_sub(1);
            }
        }
        Ok(())
    }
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
        let plan = plan_transition(&catalog, &state, &request).unwrap();
        commit_transition(&catalog, &mut state, plan).unwrap();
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
                source: AttackSource::Local,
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

#[cfg(test)]
mod arbitration {
    use super::*;
    use fixture::*;
    #[test]
    fn priority_beats_submission_order_and_cancellation_exits_open_windows() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        let target = *state.actors.keys().next_back().unwrap();
        let request = |name: &str| TransitionRequest {
            actor,
            ability_id: name.into(),
            input_token: None,
        };
        let strike = &mut catalog.spec.abilities[0];
        strike.windows[0].start = ActionTick(0);
        strike.windows.push(ActionWindow {
            id: "guard".into(),
            start: ActionTick(0),
            end: ActionTick(3),
            ordinal: 2,
            kind: WindowKind::SuperArmor,
        });
        let mut next = strike.clone();
        next.windows.clear();
        for (name, priority) in [("weak", 10), ("winner", 20), ("z", 20)] {
            catalog.spec.abilities[0].combos.push(ComboTransition {
                action_id: "chain".into(),
                target: name.into(),
                start: ActionTick(1),
                end: ActionTick(3),
                priority,
                requires: None,
            });
            catalog.spec.abilities.push(AbilitySpec {
                id: name.into(),
                ..next.clone()
            });
        }
        catalog.recompile();
        let seat = InputSeatId::PRIMARY;
        let mut input = GameplayTickInput {
            commands: vec![GameplayCommand::Transition(request("strike"))],
            ..Default::default()
        };
        input.input.seat_bindings.push((seat, actor));
        input.input.edges.push(GameplayInputEdge {
            seat,
            action_id: "chain".into(),
            phase: GameplayInputPhase::Started,
            value: GameplayValue::ONE,
        });
        step_tick(&catalog, &mut state, &input).unwrap();
        let old = state.actors[&actor]
            .combat
            .active_attack
            .as_ref()
            .unwrap()
            .id;
        state
            .actors
            .get_mut(&actor)
            .unwrap()
            .combat
            .consumed_hits
            .insert(HitKey {
                attack: old,
                group: HitGroupId(1),
                pulse: 0,
                target,
            });
        let route = |name: &str| TransitionRequest {
            input_token: Some(InputToken(0)),
            ..request(name)
        };
        let plan = plan_transition(&catalog, &state, &route("winner")).unwrap();
        for change_input in [true, false] {
            let mut branch = state.clone();
            if change_input {
                branch.input.seats.get_mut(&seat).unwrap()[0].value = GameplayValue::ZERO;
            } else {
                branch.actors.get_mut(&actor).unwrap().coyote.consumed = true;
            }
            assert_eq!(
                commit_transition(&catalog, &mut branch, plan.clone()),
                Err(GameplayError::StaleRevision)
            );
        }
        let mut previous = None;
        for names in [["weak", "winner", "z"], ["z", "winner", "weak"]] {
            let mut branch = state.clone();
            let out = step_tick(
                &catalog,
                &mut branch,
                &GameplayTickInput {
                    sim_tick: state.sim_tick,
                    commands: names
                        .map(|name| GameplayCommand::Transition(route(name)))
                        .into(),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                branch.actors[&actor]
                    .combat
                    .active_attack
                    .as_ref()
                    .unwrap()
                    .ability_id
                    .as_str(),
                "winner"
            );
            assert_eq!(
                &out.events[..2],
                &[
                    GameplayEvent::WindowExited(old, "swing".into()),
                    GameplayEvent::WindowExited(old, "guard".into())
                ]
            );
            assert!(branch.actors[&actor].combat.consumed_hits.is_empty());
            if let Some(expected) = previous.replace(out.clone()) {
                assert_eq!(out, expected);
            }
        }
    }
    #[test]
    fn aggregate_cost_at_signed_minimum_rejects_without_overflow() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let min = GameplayValue::from_raw(i64::MIN);
        catalog.spec.attributes[0].min = min;
        catalog.spec.abilities[0].costs = vec![
            AttributeDelta {
                attribute_id: "health".into(),
                amount: GameplayValue::from_raw(i64::MAX)
            };
            2
        ];
        let a = state.actors.values_mut().next().unwrap();
        a.attributes.base.insert("health".into(), min);
        a.attributes.current.clone_from(&a.attributes.base);
        let actor = a.key;
        let out = step_tick(
            &catalog,
            &mut state,
            &GameplayTickInput {
                commands: vec![GameplayCommand::Transition(TransitionRequest {
                    actor,
                    ability_id: "strike".into(),
                    input_token: None,
                })],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            out.events,
            [GameplayEvent::Transition {
                actor,
                outcome: TransitionOutcome::Rejected
            }]
        );
        assert_eq!(state.actors[&actor].attributes.base[&"health".into()], min);
    }
}
