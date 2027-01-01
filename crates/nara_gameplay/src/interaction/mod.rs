//! Focus uses the volume center (AABB midpoint truncated toward zero).
//! Proximity triggers run independently of the manual press/hold focus.
use crate::*;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

struct Focus<'a> {
    spec: &'a InteractableSpec,
    target: GameplayEntityKey,
    distance: u128,
    facing: FacingRank,
}
impl Focus<'_> {
    fn compare(&self, other: &Self) -> Ordering {
        self.spec
            .priority
            .cmp(&other.spec.priority)
            .then_with(|| other.distance.cmp(&self.distance))
            .then_with(|| self.facing.compare(other.facing))
            .then_with(|| other.target.cmp(&self.target))
    }
}

fn key(actor: ActorKey, target: GameplayEntityKey, spec: &InteractableSpec) -> InteractionKey {
    InteractionKey {
        target,
        actor: (spec.cooldown_scope == CooldownScope::PerActor).then_some(actor),
    }
}
fn available(
    state: &GameplayState,
    actor: ActorKey,
    target: GameplayEntityKey,
    spec: &InteractableSpec,
) -> Result<bool, GameplayError> {
    let key = key(actor, target, spec);
    Ok(!state.interactions.consumed_one_shots.contains(&key)
        && state
            .interactions
            .cooldowns
            .get(&key)
            .is_none_or(|&until| until <= state.sim_tick)
        && tags::satisfies(&state.actors[&actor].tags, &spec.requires)?)
}
fn later(now: SimTick, span: u32) -> Result<SimTick, GameplayError> {
    now.0
        .checked_add(u64::from(span))
        .map(SimTick)
        .ok_or(GameplayError::Overflow)
}
fn template<'a>(
    catalog: &'a GameplayCatalogAsset,
    id: &InteractableTemplateId,
) -> Result<&'a InteractableSpec, GameplayError> {
    catalog
        .interactable(id)
        .ok_or_else(|| GameplayError::UnknownReference {
            domain: "interactable",
            id: id.0.clone(),
        })
}

fn manual(
    index: &input_buffer::InputIndex,
    state: &GameplayState,
    plan: &mut InteractionPlan,
    actor: ActorKey,
    focus: Focus<'_>,
) {
    let Focus { spec, target, .. } = focus;
    let action = &spec.action_id;
    let required_ticks = TickSpan(if spec.mode == InteractionMode::Hold {
        spec.required_ticks.get()
    } else {
        1
    });
    let mut held_ticks = TickSpan(0);
    let mut trigger = false;
    if spec.mode == InteractionMode::Press {
        if let Some(press) = index.press(actor, action) {
            plan.presses.insert((actor, target), press);
            trigger = true;
        }
    } else if let Some(seat) = index
        .held(actor, action)
        .find(|seat| !plan.next.release_latches.contains(&(*seat, action.clone())))
    {
        let old = state.interactions.holds.get(&seat).filter(|h| {
            h.actor == actor
                && h.target == target
                && h.template_id == spec.id
                && h.action_id == *action
        });
        held_ticks = TickSpan(old.map_or(1, |h| h.held_ticks.0.saturating_add(1)));
        if held_ticks >= required_ticks {
            trigger = true;
            plan.next.release_latches.insert((seat, action.clone()));
        } else {
            plan.next.holds.insert(
                seat,
                InteractionHold {
                    template_id: spec.id.clone(),
                    seat,
                    actor,
                    target,
                    action_id: action.clone(),
                    held_ticks,
                },
            );
        }
    }
    plan.prompts.push(InteractionPrompt {
        actor,
        target,
        action_id: action.clone(),
        prompt_key: spec.prompt_key.clone(),
        held_ticks,
        required_ticks,
        enabled: true,
    });
    if trigger {
        plan.triggered.push((actor, target, spec.id.clone()));
    }
}

pub(crate) fn check_frame(frame: &InteractionFrame) -> Result<(), GameplayError> {
    bound(
        "interaction candidates",
        frame.candidates.len(),
        GameplayLimits::MAX.max_interaction_candidates,
    )?;
    bound(
        "interaction actors",
        frame.actors.len(),
        GameplayLimits::MAX.max_records,
    )?;
    Ok(())
}

pub fn plan_interactions(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    frame: &InteractionFrame,
) -> Result<InteractionPlan, GameplayError> {
    check_binding(&state.binding, catalog)?;
    check_frame(frame)?;
    plan_indexed(catalog, state, frame, &input_buffer::InputIndex::new(state))
}
pub(crate) fn plan_indexed(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    frame: &InteractionFrame,
    index: &input_buffer::InputIndex,
) -> Result<InteractionPlan, GameplayError> {
    let mut actors = BTreeMap::new();
    for projection in &frame.actors {
        if !state.actors.contains_key(&projection.actor) {
            return Err(GameplayError::UnknownActor(projection.actor));
        }
        if actors
            .insert(projection.actor, (projection, Vec::new()))
            .is_some()
        {
            return Err(GameplayError::InvalidState);
        }
    }
    let mut candidates = BTreeMap::new();
    for c in &frame.candidates {
        c.volume.validate()?;
        if candidates
            .insert(c.target, (c, template(catalog, &c.template)?))
            .is_some()
        {
            return Err(GameplayError::InvalidState);
        }
    }
    // Index point projections once, then admit whole X ranges before visiting pairs.
    // Keep the original actor/target order for exact tests and prompt arbitration.
    let mut by_x: Vec<_> = actors.values_mut().collect();
    let x = |p: &InteractionActor| i64::from(p.position.x.raw());
    by_x.sort_unstable_by_key(|(actor, _)| x(actor));
    let mut pairs = 0usize;
    for (&target, &(candidate, spec)) in &candidates {
        let (min, max) = match candidate.volume {
            HitShape::TwoD(shape) => shape.x_interval(),
            HitShape::ThreeD(shape) => shape.x_interval(),
        };
        let start = by_x.partition_point(|(actor, _)| x(actor) < min);
        let end = by_x.partition_point(|(actor, _)| x(actor) <= max);
        pairs += end - start;
        bound(
            "interaction pairs",
            pairs,
            GameplayLimits::MAX.max_collision_pairs,
        )?;
        for (_, matches) in &mut by_x[start..end] {
            matches.push((target, candidate, spec));
        }
    }
    let now = state.sim_tick;
    let mut plan = InteractionPlan {
        // Inside and hold rows are rebuilt from projections below. Only
        // carry durable latches, unexpired cooldowns and one-shots forward.
        next: InteractionState {
            release_latches: state.interactions.release_latches.clone(),
            cooldowns: state
                .interactions
                .cooldowns
                .iter()
                .filter_map(|(&key, &until)| (until > now).then_some((key, until)))
                .collect(),
            consumed_one_shots: state.interactions.consumed_one_shots.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    for (&actor, (projection, matches)) in &actors {
        let mut best: Option<Focus<'_>> = None;
        for &(target, candidate, spec) in matches {
            let mut origin = projection.position;
            let center = match candidate.volume {
                HitShape::TwoD(shape) => {
                    origin.z = SpatialUnits::ZERO;
                    if !shape.contains(
                        Position2 {
                            x: origin.x,
                            y: origin.y,
                        },
                        spec.boundary,
                    )? {
                        continue;
                    }
                    Position3::from(shape.center())
                }
                HitShape::ThreeD(shape) => {
                    if !shape.contains(origin, spec.boundary)? {
                        continue;
                    }
                    shape.center()
                }
            };
            let previous = state
                .interactions
                .previous_inside
                .get(&(actor, target))
                .filter(|v| v.template == spec.id);
            bound(
                "inside interactions",
                plan.next.previous_inside.len() + 1,
                GameplayLimits::MAX.max_records,
            )?;
            let inside = plan
                .next
                .previous_inside
                .entry((actor, target))
                .or_insert_with(|| {
                    previous.cloned().unwrap_or_else(|| InsideInteraction {
                        template: spec.id.clone(),
                        entered: now,
                        next_trigger: None,
                    })
                });
            if !candidate.enabled || !available(state, actor, target, spec)? {
                continue;
            }
            let Some(facing) = projection
                .facing
                .rank(origin, center, spec.minimum_facing_q15)?
            else {
                continue;
            };
            let trigger = match spec.mode {
                InteractionMode::OnExit => false,
                InteractionMode::OnEnter => previous.is_none(),
                InteractionMode::WhileInside { interval } => {
                    if inside.next_trigger.is_some_and(|t| t > now) {
                        continue;
                    }
                    inside.next_trigger = Some(later(now, interval.get())?);
                    true
                }
                InteractionMode::Press | InteractionMode::Hold => {
                    let focus = Focus {
                        spec,
                        target,
                        distance: origin.distance_squared(center),
                        facing,
                    };
                    if best.as_ref().is_none_or(|old| focus.compare(old).is_gt()) {
                        best = Some(focus);
                    }
                    false
                }
            };
            if trigger {
                plan.triggered.push((actor, target, spec.id.clone()));
            }
        }
        if let Some(focus) = best {
            manual(index, state, &mut plan, actor, focus);
        }
    }
    for (&(actor, target), previous) in &state.interactions.previous_inside {
        if !state.actors.contains_key(&actor)
            || plan.next.previous_inside.contains_key(&(actor, target))
            || candidates.get(&target).is_some_and(|(c, _)| !c.enabled)
        {
            continue;
        }
        let spec = template(catalog, &previous.template)?;
        if spec.mode == InteractionMode::OnExit && available(state, actor, target, spec)? {
            plan.triggered.push((actor, target, spec.id.clone()));
        }
    }
    // Resolve competing triggers after every actor has sampled the same snapshot.
    plan.triggered.sort_unstable();
    let mut claimed = BTreeSet::new();
    let mut losers = BTreeSet::new();
    let mut lost_holds = BTreeSet::new();
    for (actor, target, id) in std::mem::take(&mut plan.triggered) {
        let spec = template(catalog, &id)?;
        let key = key(actor, target, spec);
        if (spec.one_shot || spec.cooldown.0 != 0) && !claimed.insert(key) {
            losers.insert((actor, target));
            if spec.mode == InteractionMode::Hold {
                lost_holds.insert((actor, spec.action_id.clone()));
            }
            if spec.mode == InteractionMode::Press {
                plan.presses.remove(&(actor, target));
            }
            continue;
        }
        if spec.one_shot {
            plan.next.consumed_one_shots.insert(key);
        }
        if spec.cooldown.0 > 0 {
            plan.next
                .cooldowns
                .insert(key, later(now, spec.cooldown.0)?);
        }
        plan.triggered.push((actor, target, id));
    }
    // Project availability from the arbitration result, including non-triggering bystanders.
    let consumed = |actor, target| {
        let spec = candidates[&target].1;
        plan.next
            .consumed_one_shots
            .contains(&key(actor, target, spec))
    };
    plan.next.holds.retain(|_, h| !consumed(h.actor, h.target));
    plan.next.release_latches.retain(|k| {
        state.interactions.release_latches.contains(k)
            || !state
                .input
                .seat_bindings
                .get(&k.0)
                .is_some_and(|&actor| lost_holds.contains(&(actor, k.1.clone())))
    });
    plan.prompts.retain_mut(|prompt| {
        if losers.contains(&(prompt.actor, prompt.target)) {
            return false;
        }
        if consumed(prompt.actor, prompt.target) {
            prompt.enabled = false;
            if prompt.held_ticks < prompt.required_ticks {
                prompt.held_ticks = TickSpan(0);
            }
        }
        true
    });
    Ok(plan)
}
#[cfg(test)]
mod tests {
    use super::*;
    use fixture::*;
    #[test]
    fn sparse_projection_prunes_pairs_and_dense_input_is_rejected_atomically() {
        let catalog = sample_catalog_asset();
        let mut state = GameplayState::new(catalog.binding());
        let mut input = GameplayTickInput::default();
        let spec = &catalog.interactables[0];
        for id in 1..=1024_u128 {
            let entity =
                GameplayEntityKey::Authored(EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap());
            let actor = ActorKey {
                entity,
                incarnation: 1,
            };
            state
                .actors
                .insert(actor, GameplayActor::new(actor, &catalog));
            input.interaction.actors.push(InteractionActor {
                actor,
                position: Position3::new(4096, 4096, 0).unwrap(),
                facing: FacingQ15::new(1, 0, 0).unwrap(),
            });
            input.interaction.candidates.push(InteractionCandidate {
                target: entity,
                template: spec.id.clone(),
                volume: spec.volume,
                enabled: true,
            });
        }
        assert!(
            plan_interactions(&catalog, &state, &input.interaction)
                .unwrap()
                .next
                .previous_inside
                .is_empty()
        );
        step_tick(&catalog, &mut state.clone(), &input).unwrap();
        for projection in &mut input.interaction.actors {
            projection.position.x = SpatialUnits::ZERO;
        }
        let before = state.clone();
        let expected = plan_interactions(&catalog, &state, &input.interaction).unwrap_err();
        assert!(matches!(
            expected,
            GameplayError::LimitExceeded {
                budget: "interaction pairs",
                ..
            }
        ));
        assert_eq!(
            step_tick(&catalog, &mut state, &input).unwrap_err(),
            expected
        );
        assert_eq!(state, before);
    }

    #[test]
    fn proximity_modes_use_geometric_membership_and_exit_survives_candidate_removal() {
        for (mode, expected) in [
            (InteractionMode::OnExit, vec![3]),
            (InteractionMode::OnEnter, vec![0]),
            (
                InteractionMode::WhileInside {
                    interval: std::num::NonZeroU32::new(2).unwrap(),
                },
                vec![0, 2],
            ),
        ] {
            let mut catalog = sample_catalog_asset();
            let spec = &mut catalog.spec.interactables[0];
            spec.mode = mode;
            spec.one_shot = false;
            spec.cooldown = TickSpan(0);
            let mut state = sample_gameplay_state();
            let actor = *state.actors.keys().next().unwrap();
            let mut frame = InteractionFrame {
                actors: vec![InteractionActor {
                    actor,
                    position: Position3::new(1024, 0, 0).unwrap(),
                    facing: FacingQ15::new(0, 0, 0).unwrap(),
                }],
                candidates: vec![InteractionCandidate {
                    target: actor.entity,
                    template: spec.id.clone(),
                    volume: spec.volume,
                    enabled: true,
                }],
            };
            catalog.spec.interactables[0].boundary = BoundaryPolicy::Exclusive;
            assert!(
                plan_interactions(&catalog, &state, &frame)
                    .unwrap()
                    .next
                    .previous_inside
                    .is_empty()
            );
            catalog.spec.interactables[0].boundary = BoundaryPolicy::Inclusive;
            let mut actual = Vec::new();
            for tick in 0..5 {
                state.sim_tick = SimTick(tick);
                if tick == 3 {
                    frame.candidates.clear();
                }
                let plan = plan_interactions(&catalog, &state, &frame).unwrap();
                if !plan.triggered.is_empty() {
                    actual.push(tick);
                }
                state.interactions = plan.next;
            }
            assert_eq!(actual, expected);
        }
    }
    #[test]
    fn combat_and_interaction_spend_distinct_tokens_in_ingestion_order() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        let spec = &mut catalog.spec.interactables[0];
        spec.mode = InteractionMode::Press;
        spec.action_id = "attack".into();
        let mut input = GameplayTickInput::default();
        for seat in [2, 1, 0].map(InputSeatId::new) {
            input.input.seat_bindings.push((seat, actor));
            input.input.edges.push(GameplayInputEdge {
                seat,
                action_id: spec.action_id.clone(),
                phase: GameplayInputPhase::Started,
                value: GameplayValue::ONE,
            });
        }
        input
            .commands
            .push(GameplayCommand::Transition(TransitionRequest {
                actor,
                ability_id: "strike".into(),
                input_token: Some(state.input.next_token),
            }));
        input.interaction.actors.push(InteractionActor {
            actor,
            position: Position3::default(),
            facing: FacingQ15::new(1, 0, 0).unwrap(),
        });
        input.interaction.candidates.push(InteractionCandidate {
            target: actor.entity,
            template: spec.id.clone(),
            volume: spec.volume,
            enabled: true,
        });
        step_tick(&catalog, &mut state, &input).unwrap();
        assert!(state.actors[&actor].combat.active_attack.is_some());
        assert_eq!(state.interactions.consumed_one_shots.len(), 1);
        assert_eq!(state.input.seats[&InputSeatId::new(0)].len(), 1);
        assert!(state.input.seats[&InputSeatId::new(1)].is_empty());
        assert!(state.input.seats[&InputSeatId::new(2)].is_empty());
    }

    #[test]
    fn per_actor_press_spends_the_winning_token_once() {
        let mut catalog = sample_catalog_asset();
        let mut state = sample_gameplay_state();
        let spec = &mut catalog.spec.interactables[0];
        spec.mode = InteractionMode::Press;
        spec.cooldown_scope = CooldownScope::PerActor;
        let mut input = GameplayTickInput::default();
        for (i, &actor) in state.actors.keys().enumerate() {
            let seat = InputSeatId::new(i as u32);
            input.interaction.actors.push(InteractionActor {
                actor,
                position: Position3::default(),
                facing: FacingQ15::new(1, 0, 0).unwrap(),
            });
            input.input.seat_bindings.push((seat, actor));
            input.input.edges.push(GameplayInputEdge {
                seat,
                action_id: spec.action_id.clone(),
                phase: GameplayInputPhase::Started,
                value: GameplayValue::ONE,
            });
        }
        input.interaction.candidates.push(InteractionCandidate {
            target: input.interaction.actors[0].actor.entity,
            template: spec.id.clone(),
            volume: spec.volume,
            enabled: true,
        });
        let out = step_tick(&catalog, &mut state, &input).unwrap();
        assert_eq!(out.prompts.len(), 2);
        assert!(state.input.seats.values().all(|q| q.is_empty()));
        assert_eq!(state.interactions.consumed_one_shots.len(), 2);
    }

    #[test]
    fn hold_is_template_bound_and_shared_consumption_clears_bystanders() {
        let mut catalog = sample_catalog_asset();
        let mut alt = catalog.spec.interactables[0].clone();
        alt.id = "station_alt".into();
        alt.required_ticks = std::num::NonZeroU32::new(2).unwrap();
        catalog.spec.interactables.push(alt);
        let mut state = sample_gameplay_state();
        let mut frame = InteractionFrame::default();
        let target = state.actors.keys().next().unwrap().entity;
        for (i, &actor) in state.actors.keys().enumerate() {
            let seat = InputSeatId::new(i as u32);
            state.input.seat_bindings.insert(seat, actor);
            state
                .input
                .held
                .insert((seat, "use".into()), GameplayValue::ONE);
            frame.actors.push(InteractionActor {
                actor,
                position: Position3::default(),
                facing: FacingQ15::new(1, 0, 0).unwrap(),
            });
        }
        frame.candidates.push(InteractionCandidate {
            target,
            template: "station".into(),
            volume: catalog.interactables[0].volume,
            enabled: true,
        });
        let plan = plan_interactions(&catalog, &state, &frame).unwrap();
        state.interactions = plan.next;
        frame.candidates[0].template = "station_alt".into();
        let plan = plan_interactions(&catalog, &state, &frame).unwrap();
        assert!(plan.triggered.is_empty());
        assert!(
            plan.next
                .holds
                .values()
                .all(|h| h.held_ticks == TickSpan(1) && h.template_id.as_str() == "station_alt")
        );
        state.interactions = plan.next;
        #[cfg(feature = "rollback")]
        {
            let mut saved = capture_snapshot(&state, &catalog).unwrap();
            saved.holds[0].held_ticks = 2;
            assert_eq!(
                restore_snapshot(&saved, &catalog),
                Err(GameplayError::InvalidState)
            );
            saved.holds[0].template_id = "station".into();
            assert_eq!(
                restore_snapshot(&saved, &catalog),
                Err(GameplayError::InvalidState)
            );
            saved.holds[0].template_id = "missing".into();
            assert_eq!(
                restore_snapshot(&saved, &catalog),
                Err(GameplayError::InvalidState)
            );
        }
        state.interactions.holds.remove(&InputSeatId::new(1));
        let plan = plan_interactions(&catalog, &state, &frame).unwrap();
        assert_eq!(plan.triggered.len(), 1);
        assert!(plan.next.holds.is_empty());
        assert!(!plan.prompts[1].enabled);
        assert_eq!(plan.prompts[1].held_ticks, TickSpan(0));
        state.binding.catalog_digest.0[0] ^= 1;
        assert!(matches!(
            plan_interactions(&catalog, &state, &frame),
            Err(GameplayError::CatalogMismatch { .. })
        ));
    }
}
