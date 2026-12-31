#![forbid(unsafe_code)]
use nara_gameplay::{fixture::*, *};

const SEAT: InputSeatId = InputSeatId::PRIMARY;
fn edge(seat: InputSeatId, phase: GameplayInputPhase) -> GameplayInputEdge {
    GameplayInputEdge {
        seat,
        action_id: "use".into(),
        phase,
        value: GameplayValue::ONE,
    }
}
fn projection(actor: ActorKey) -> InteractionActor {
    InteractionActor {
        actor,
        position: Position3::default(),
        facing: FacingQ15::new(1, 0, 0).unwrap(),
    }
}
fn station(target: GameplayEntityKey, x: i32, y: i32) -> InteractionCandidate {
    InteractionCandidate {
        target,
        template: "station".into(),
        volume: HitShape::TwoD(HitShape2d::Circle {
            center: Position2::new(x, y).unwrap(),
            radius: SpatialUnits::new(10).unwrap(),
        }),
        enabled: true,
    }
}
#[test]
fn seat_reset_precedes_edges_and_does_not_restore_coyote_time() {
    let mut state = sample_gameplay_state();
    let actors: Vec<_> = state.actors.keys().copied().collect();
    let [a, b] = [actors[0], actors[1]];
    let other = InputSeatId::new(7);
    let coyote = &mut state.actors.get_mut(&a).unwrap().coyote;
    coyote.observe_grounded(true, ActorTick(0));
    assert!(coyote.try_consume(ActorTick(0), TickSpan(2)));
    let start = GameplayInputPhase::Started;
    let mut frame = GameplayInputFrame {
        seat_bindings: vec![(SEAT, a), (other, b)],
        edges: vec![edge(SEAT, start), edge(other, start)],
        ..Default::default()
    };
    input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL).unwrap();
    state.interactions.holds.insert(
        SEAT,
        InteractionHold {
            template_id: "station".into(),
            seat: SEAT,
            actor: a,
            target: b.entity,
            action_id: "use".into(),
            held_ticks: TickSpan(29),
        },
    );
    state
        .interactions
        .release_latches
        .insert((SEAT, "use".into()));
    frame.reset_seats.push(SEAT);
    frame.edges = vec![edge(SEAT, GameplayInputPhase::Released), edge(SEAT, start)];
    input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL).unwrap();
    assert!(state.interactions.holds.is_empty() && state.interactions.release_latches.is_empty());
    assert_eq!(state.input.seats[&SEAT].len(), 2);
    assert_eq!(state.input.seats[&other].len(), 1);
    assert!(state.input.held.contains_key(&(SEAT, "use".into())));
    let plan = plan_tick(
        &sample_catalog_asset(),
        &state,
        &GameplayTickInput::default(),
    )
    .unwrap();
    input_buffer::apply_buffer_reset(&mut state, true, &[]).unwrap();
    assert_eq!(
        commit_tick(&mut state, plan),
        Err(GameplayError::StaleRevision)
    );
    assert!(state.input.seats.is_empty());
    let coyote = &mut state.actors.get_mut(&a).unwrap().coyote;
    assert!(!coyote.try_consume(ActorTick(1), TickSpan(2)));
    coyote.observe_grounded(true, ActorTick(2));
    assert!(coyote.try_consume(ActorTick(2), TickSpan(2)));
}

#[test]
fn overflow_is_atomic_and_actor_ttl_cannot_cross_respawn() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let a = *state.actors.keys().next().unwrap();
    let before = state.clone();
    let mut frame = GameplayInputFrame {
        seat_bindings: vec![(SEAT, a)],
        edges: vec![edge(SEAT, GameplayInputPhase::Changed); 33],
        ..Default::default()
    };
    assert!(matches!(
        input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL),
        Err(GameplayError::LimitExceeded {
            limit: 32,
            actual: 33,
            ..
        })
    ));
    assert_eq!(state, before);
    frame.edges.pop();
    input_buffer::ingest(&mut state, &frame, NonZeroTickSpan::new(1).unwrap()).unwrap();
    state.actors.get_mut(&a).unwrap().clock.pending_freeze = TickSpan(1);
    step_tick(&catalog, &mut state, &GameplayTickInput::default()).unwrap();
    assert_eq!(state.input.seats[&SEAT].len(), 32);
    step_tick(
        &catalog,
        &mut state,
        &GameplayTickInput {
            sim_tick: SimTick(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(state.input.seats.is_empty());
    input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL).unwrap();
    let respawn = ActorKey {
        incarnation: 2,
        ..a
    };
    state
        .actors
        .insert(respawn, GameplayActor::new(respawn, &catalog));
    frame.edges.clear();
    frame.seat_bindings = vec![(SEAT, respawn)];
    input_buffer::ingest(&mut state, &frame, DEFAULT_INPUT_TTL).unwrap();
    assert!(state.input.seats.is_empty());
}

#[test]
fn distance_beats_exact_facing_and_ties_use_stable_identity_after_filtering() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let keys: Vec<_> = state.actors.keys().copied().collect();
    let actor = keys[0];
    let (a, b) = (actor.entity, keys[1].entity);
    let mut frame = InteractionFrame {
        actors: vec![projection(actor)],
        candidates: vec![station(b, 4, 0), station(a, 1, 1)],
    };
    let focus = |s: &GameplayState, f: &InteractionFrame| {
        interaction::plan_interactions(&catalog, s, f)
            .unwrap()
            .prompts[0]
            .target
    };
    assert_eq!(focus(&state, &frame), a);
    frame.candidates[1] = station(a, 0, 4);
    assert_eq!(focus(&state, &frame), b);
    frame.candidates[1] = station(a, 4, 0);
    assert_eq!(focus(&state, &frame), a);
    frame.candidates.reverse();
    assert_eq!(focus(&state, &frame), a);
    state.interactions.cooldowns.insert(
        InteractionKey {
            target: a,
            actor: None,
        },
        SimTick(1),
    );
    assert_eq!(focus(&state, &frame), b);
    frame.candidates = vec![station(a, 0, 0); 4097];
    assert!(matches!(
        interaction::plan_interactions(&catalog, &state, &frame),
        Err(GameplayError::LimitExceeded { limit: 4096, .. })
    ));
}

#[test]
fn hold_checkpoint_and_shared_claim_follow_actor_order_not_input_order() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let keys: Vec<_> = state.actors.keys().copied().collect();
    let (a, b) = (keys[0], keys[1]);
    let other = InputSeatId::new(1);
    let mut frame = GameplayTickInput {
        interaction: InteractionFrame {
            actors: vec![projection(b), projection(a)],
            candidates: vec![station(b.entity, 0, 0)],
        },
        input: GameplayInputFrame {
            seat_bindings: vec![(other, b), (SEAT, a)],
            held: [other, SEAT]
                .map(|seat| GameplayHeldInput {
                    seat,
                    action_id: "use".into(),
                    value: GameplayValue::ONE,
                })
                .to_vec(),
            ..Default::default()
        },
        ..Default::default()
    };
    for tick in 0..29 {
        frame.sim_tick = SimTick(tick);
        let result = step_tick(&catalog, &mut state, &frame).unwrap();
        assert_eq!(result.prompts[0].held_ticks, TickSpan(tick as u32 + 1));
        assert!(result.events.is_empty());
    }
    let mut branch = state.clone();
    frame.sim_tick = SimTick(29);
    let result = step_tick(&catalog, &mut state, &frame).unwrap();
    assert_eq!(
        result.events[0],
        GameplayEvent::Interaction {
            actor: a,
            target: b.entity
        }
    );
    assert_eq!(state.interactions.consumed_one_shots.len(), 1);
    assert!(
        interaction::plan_interactions(&catalog, &state, &frame.interaction)
            .unwrap()
            .prompts
            .is_empty()
    );
    frame.input.reset_all = true;
    let restarted = step_tick(&catalog, &mut branch, &frame).unwrap();
    assert!(restarted.events.is_empty());
    assert_eq!(restarted.prompts[0].held_ticks, TickSpan(1));
}
