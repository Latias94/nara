use super::*;
use nara_input::{
    ActionContext, ActionEdge, ActionPhase, ActionValue, FixedActionState, InputPlugin,
    RecordedActions, replay::*,
};
use nara_reflect::Schema;
use nara_save::{MemorySaveBackend, SaveStore, decode_typed_snapshot};
const A: InputSeatId = InputSeatId::PRIMARY;
const B: InputSeatId = InputSeatId::new(1);
pub(super) fn dash(seat: InputSeatId, phase: ActionPhase) -> ActionEdge {
    ActionEdge {
        seat,
        phase,
        action: nara_input::ActionId::new("dash").unwrap(),
        context: ActionContext::gameplay(),
        value: ActionValue::Button(phase != ActionPhase::Released),
        binding: None,
    }
}
pub(super) fn project(fixed: &FixedActionState) -> GameplayInputFrame {
    let reset = fixed.buffer_reset();
    GameplayInputFrame {
        reset_all: reset.all,
        reset_seats: reset.seats.to_vec(),
        seat_bindings: vec![(A, actor(1)), (B, actor(2))],
        edges: fixed
            .edges()
            .iter()
            .map(|edge| GameplayInputEdge {
                seat: edge.seat,
                action_id: edge.action.as_str().into(),
                value: if edge.phase == ActionPhase::Released {
                    GameplayValue::ZERO
                } else {
                    GameplayValue::ONE
                },
                phase: match edge.phase {
                    ActionPhase::Started => GameplayInputPhase::Started,
                    ActionPhase::Changed => GameplayInputPhase::Changed,
                    ActionPhase::Released => GameplayInputPhase::Released,
                },
            })
            .collect(),
        held: fixed
            .snapshot()
            .held()
            .iter()
            .map(|(seat, id, _, _)| GameplayHeldInput {
                seat: *seat,
                action_id: id.as_str().into(),
                value: GameplayValue::ONE,
            })
            .collect(),
    }
}
fn sample(
    edges: impl IntoIterator<Item = ActionEdge>,
    reset: &[InputSeatId],
) -> GameplayInputFrame {
    let recorded = RecordedActions::from_parts([], edges, [])
        .unwrap()
        .with_buffer_discards(reset.iter().copied())
        .unwrap();
    let mut fixed = FixedActionState::default();
    fixed.restore(&recorded);
    project(&fixed)
}
fn playback() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app
}
fn digest(w: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&w.resource::<FixedTime>().tick().to_le_bytes());
    Ok(ReplayObservation::digest_only(hash))
}
fn resume(early: bool, fault: bool) -> GameplayInputFrame {
    let dt = FixedTime::DEFAULT_TIMESTEP;
    let mut rec = playback();
    rec.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(digest);
    for _ in 0..2 {
        rec.step_fixed(dt).unwrap();
    }
    let log = rec
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let mut app = playback();
    if fault {
        app.add_systems(
            CoreStage::FixedUpdate,
            |input: Res<FixedActionState>| -> Result<(), nara_ecs::error::BevyError> {
                if input.buffer_reset().all {
                    return Err(nara_ecs::error::BevyError::error(std::io::Error::other(
                        "failed live step",
                    )));
                }
                Ok(())
            },
        )
        .unwrap();
    }
    if early {
        app.world_mut()
            .unwrap()
            .resource_mut::<FixedInputReplay>()
            .start_playback(log, digest)
            .unwrap();
        app.step_fixed(dt).unwrap();
        app.world_mut().unwrap().resource_scope(
            |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
                assert_eq!(replay.playback_progress(), Some((1, 2)));
                replay.stop(&mut world.resource_mut::<FixedActionState>());
            },
        );
    } else {
        assert_eq!(
            run_app_replay(&mut app, log, ReplayMetadata::default(), digest)
                .unwrap()
                .ticks()
                .len(),
            2
        );
    }
    if fault {
        assert!(app.step_fixed(dt).is_err());
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .buffer_reset()
                .all
        );
        let replay = app
            .world_mut()
            .unwrap()
            .remove_resource::<FixedInputReplay>()
            .unwrap();
        assert!(replay.buffer_clear_pending());
        app = playback();
        app.insert_resource(replay).unwrap();
    }
    let fresh = RecordedActions::from_parts([], [dash(A, ActionPhase::Started)], []).unwrap();
    let tick = app.world().resource::<FixedTime>().tick() + 1;
    app.insert_resource(nara_input::FixedInputOverride::new(tick, fresh).unwrap())
        .unwrap();
    app.step_fixed(dt).unwrap();
    app.world_mut()
        .unwrap()
        .remove_resource::<nara_input::FixedInputOverride>();
    let frame = project(app.world().resource());
    assert!(frame.reset_all);
    app.step_fixed(dt).unwrap();
    assert!(
        !app.world()
            .resource::<FixedActionState>()
            .buffer_reset()
            .all
    );
    frame
}
fn buffered() -> GameplayState {
    let mut s = sample_gameplay_state();
    let mut frame = tick(&s);
    frame.input = sample([A, B].map(|seat| dash(seat, ActionPhase::Started)), &[]);
    frame.commands.push(GameplayCommand::Grounded {
        actor: actor(1),
        grounded: true,
    });
    step_tick(&sample_catalog_asset(), &mut s, &frame).unwrap();
    let player = s.actors.get_mut(&actor(1)).unwrap();
    player.coyote.observe_grounded(false, player.clock.tick);
    assert!(player.coyote.try_consume(player.clock.tick, TickSpan(6)));
    assert_eq!(s.input.seats.len(), 2);
    s
}
#[test]
fn replay_resets_clear_both_seats_even_after_failure_and_never_restore_jump() {
    for (early, fault) in [(false, false), (true, false), (true, true)] {
        let mut s = buffered();
        let mut frame = tick(&s);
        let stale = [A, B].map(|seat| s.input.seats[&seat][0].token);
        let fresh = s.input.next_token;
        frame.input = resume(early, fault);
        assert_eq!(frame.input.edges.len(), 1);
        step_tick(&sample_catalog_asset(), &mut s, &frame).unwrap();
        assert_eq!(s.input.seats.len(), 1);
        let queue = &s.input.seats[&A];
        assert_eq!(queue.len(), 1);
        assert_eq!(
            (queue[0].token, queue[0].phase),
            (fresh, GameplayInputPhase::Started)
        );
        assert!(!stale.contains(&queue[0].token));
        assert!(!s.input.seats.contains_key(&B));
        let player = s.actors.get_mut(&actor(1)).unwrap();
        assert!(player.coyote.consumed);
        assert!(!player.coyote.try_consume(player.clock.tick, TickSpan(6)));
        let mut landing = tick(&s);
        landing.commands.push(GameplayCommand::Grounded {
            actor: actor(1),
            grounded: true,
        });
        step_tick(&sample_catalog_asset(), &mut s, &landing).unwrap();
        let player = s.actors.get_mut(&actor(1)).unwrap();
        assert!(player.coyote.try_consume(player.clock.tick, TickSpan(6)));
    }
    let mut s = buffered();
    let other = s.input.seats[&B].clone();
    let old = s.input.seats[&A][0].token;
    let mut frame = tick(&s);
    frame.input = sample(
        [
            dash(A, ActionPhase::Released),
            dash(A, ActionPhase::Started),
        ],
        &[A],
    );
    step_tick(&sample_catalog_asset(), &mut s, &frame).unwrap();
    assert_eq!(s.input.seats[&B], other);
    let q = &s.input.seats[&A];
    assert_eq!(q.len(), 2);
    assert!(q.iter().all(|i| i.token != old));
    assert_eq!(
        (q[0].phase, q[1].phase),
        (GameplayInputPhase::Released, GameplayInputPhase::Started)
    );
    assert!(s.actors[&actor(1)].coyote.consumed);
}
#[derive(Clone, Debug, PartialEq, Eq, Schema)]
#[schema(crate = "nara_reflect", id = "game.StationSave", version = 1)]
struct StationSave {
    gameplay: GameplaySnapshot,
}
fn hold(
    catalog: &GameplayCatalogAsset,
    s: &mut GameplayState,
    reverse: bool,
) -> GameplayTickOutput {
    let mut frame = tick(s);
    if s.sim_tick == SimTick(0) {
        frame.commands.push(transition(actor(2), "strike", None));
    }
    frame.input.seat_bindings.push((A, actor(1)));
    frame.input.held.push(GameplayHeldInput {
        seat: A,
        action_id: "use".into(),
        value: GameplayValue::ONE,
    });
    frame.interaction.actors.push(InteractionActor {
        actor: actor(1),
        position: Position3::default(),
        facing: FacingQ15::new(0, 32767, 0).unwrap(),
    });
    for (id, x) in [(4, -3072), (3, 3072)] {
        frame.interaction.candidates.push(InteractionCandidate {
            target: actor(id).entity,
            template: "station".into(),
            enabled: true,
            volume: HitShape::TwoD(HitShape2d::Circle {
                center: Position2::new(x, 4096).unwrap(),
                radius: SpatialUnits::new(5120).unwrap(),
            }),
        });
    }
    if reverse {
        frame.interaction.candidates.reverse();
    }
    step_tick(catalog, s, &frame).unwrap()
}
#[test]
fn equidistant_station_survives_nsav_on_a_fresh_timeline() {
    let mut host = super::rollback::Host::default();
    let catalog = compile_catalog(&sword()).unwrap();
    let mut state = GameplayState::new(catalog.binding());
    for a in [actor(1), actor(2)] {
        state.actors.insert(a, GameplayActor::new(a, &catalog));
    }
    let target = actor(3).entity;
    for n in 1..=29 {
        let mut reversed = state.clone();
        let out = hold(&catalog, &mut state, false);
        assert_eq!(out, hold(&catalog, &mut reversed, true));
        assert_eq!(state, reversed);
        host.record_before_save(&state, &out);
        assert_eq!(out.prompts.len(), 1);
        let p = &out.prompts[0];
        assert_eq!(
            (p.target, p.held_ticks, p.required_ticks),
            (target, TickSpan(n), TickSpan(30))
        );
        assert!(
            !out.events
                .iter()
                .any(|e| matches!(e, GameplayEvent::Interaction { .. }))
        );
    }
    let root = StationSave {
        gameplay: capture_snapshot(&state, &catalog).unwrap(),
    };
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    store.save("station", &root).unwrap();
    let saved: StationSave = store.load("station").unwrap();
    assert_eq!(saved, root);
    let mut bytes = SaveStore::<MemorySaveBackend>::encode_snapshot(&saved).unwrap();
    assert_eq!(&bytes[..6], b"NSAV\x01\x00");
    *bytes.last_mut().unwrap() ^= 1;
    assert!(decode_typed_snapshot::<StationSave>(&bytes).is_err());
    assert!(matches!(
        host.reload(&saved.gameplay, &sample_catalog_asset()),
        Err(GameplayError::CatalogMismatch { .. })
    ));
    assert_eq!(host.history(), (Some(28), 2, 2));
    assert_eq!(state.pending_settled_effects.len(), 2);
    let mut restored = host.reload(&saved.gameplay, &catalog).unwrap();
    assert_eq!(host.history(), (None, 0, 0));
    assert!(restored.pending_settled_effects.is_empty());
    assert_eq!(restored.revision, 0);
    assert_eq!(
        restored.interactions.previous_inside,
        state.interactions.previous_inside
    );
    assert_eq!(restored.interactions.holds[&A].held_ticks, TickSpan(29));
    let out = hold(&catalog, &mut restored, true);
    assert_eq!(out.prompts[0].held_ticks, TickSpan(30));
    let triggered = |o: &GameplayTickOutput| {
        o.events
            .iter()
            .filter(|e| matches!(e, GameplayEvent::Interaction { .. }))
            .count()
    };
    assert_eq!(triggered(&out), 1);
    assert!(out.events.contains(&GameplayEvent::Interaction {
        actor: actor(1),
        target
    }));
    assert_eq!(restored.interactions.consumed_one_shots.len(), 1);
    for _ in 0..31 {
        assert_eq!(triggered(&hold(&catalog, &mut restored, false)), 0);
    }
}

#[test]
fn intents_expiring_on_this_tick_do_not_block_new_edges() {
    let mut state = sample_gameplay_state();
    let mut first = tick(&state);
    first.input = sample(
        std::iter::repeat_n(
            dash(A, ActionPhase::Started),
            GameplayLimits::MAX.max_buffer_per_seat,
        ),
        &[],
    );
    let catalog = sample_catalog_asset();
    step_tick(&catalog, &mut state, &first).unwrap();
    let expiry = state.input.seats[&A][0].expires_at;
    while state.actors[&actor(1)].clock.tick.0 + 1 < expiry.0 {
        let frame = tick(&state);
        step_tick(&catalog, &mut state, &frame).unwrap();
    }
    let mut frame = tick(&state);
    frame.input = sample([dash(A, ActionPhase::Started)], &[]);
    step_tick(&catalog, &mut state, &frame).unwrap();
    assert_eq!(state.input.seats[&A].len(), 1);
    assert!(state.input.seats[&A][0].expires_at > expiry);
}

#[test]
fn inside_pairs_survive_save_and_portable_without_reentering() {
    let mut spec = sample_catalog_spec();
    let station = &mut spec.interactables[0];
    station.mode = InteractionMode::OnEnter;
    station.one_shot = false;
    station.cooldown = TickSpan(0);
    station.effects.clear();
    let catalog = compile_catalog(&spec).unwrap();
    let mut state = GameplayState::new(catalog.binding());
    let mut frame = tick(&state);
    for key in (1..=64).map(actor) {
        state.actors.insert(key, GameplayActor::new(key, &catalog));
        frame.interaction.actors.push(InteractionActor {
            actor: key,
            position: Position3::default(),
            facing: FacingQ15::new(0, 0, 0).unwrap(),
        });
    }
    for id in 65..=129 {
        frame.interaction.candidates.push(InteractionCandidate {
            target: actor(id).entity,
            template: "station".into(),
            volume: catalog.interactables[0].volume,
            enabled: true,
        });
    }
    let events = step_tick(&catalog, &mut state, &frame).unwrap().events;
    assert_eq!(events.len(), 64 * 65);
    assert_eq!(
        import_portable(&export_portable(&state, &catalog).unwrap(), &catalog).unwrap(),
        state
    );
    let snapshot = capture_snapshot(&state, &catalog).unwrap();
    let mut restored = restore_snapshot(&snapshot, &catalog).unwrap();
    assert_eq!(restored.interactions, state.interactions);
    frame.sim_tick = restored.sim_tick;
    assert!(
        step_tick(&catalog, &mut restored, &frame)
            .unwrap()
            .events
            .is_empty()
    );
}

#[test]
fn nearer_station_beats_better_facing_in_both_orders() {
    let catalog = sample_catalog_asset();
    let state = sample_gameplay_state();
    let mut frame = InteractionFrame::default();
    frame.actors.push(InteractionActor {
        actor: actor(1),
        position: Position3::default(),
        facing: FacingQ15::new(32767, 0, 0).unwrap(),
    });
    for (id, x, y) in [(3, 4, 0), (4, 1, 1)] {
        frame.candidates.push(InteractionCandidate {
            target: actor(id).entity,
            template: "station".into(),
            enabled: true,
            volume: HitShape::TwoD(HitShape2d::Circle {
                center: Position2::new(x, y).unwrap(),
                radius: SpatialUnits::new(10).unwrap(),
            }),
        });
    }
    for _ in 0..2 {
        assert_eq!(
            interaction::plan_interactions(&catalog, &state, &frame)
                .unwrap()
                .prompts[0]
                .target,
            actor(4).entity
        );
        frame.candidates.reverse();
    }
}
