use crate::{RecordedActions, prelude::*};
use ButtonTransitionPhase::{Pressed, Released};
use ModalPolicy::{BlockLower, ConsumeMatched, PassThrough};
use nara_app::{App, FixedTime};
use nara_core::Vec2;

const ONE: InputSeatId = InputSeatId::PRIMARY;
const TWO: InputSeatId = InputSeatId::new(2);

fn context(name: &str) -> ActionContext {
    ActionContext::new(name).unwrap()
}

fn fixture() -> App {
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .bind_key("jump", KeyCode::Space)
        .unwrap()
        .bind_key("other", KeyCode::Enter)
        .unwrap();
    for name in ["menu", "dialog"] {
        builder
            .declare_context(context(name), false)
            .unwrap()
            .bind_key_in(context(name), "accept", KeyCode::Space)
            .unwrap();
    }
    for ctx in [ActionContext::gameplay(), context("menu")] {
        builder
            .bind(
                ActionBinding::gamepad_axis(
                    ActionId::new("pan").unwrap(),
                    GamepadAxis::LeftStickY,
                    AxisDeadZone::NONE,
                    false,
                )
                .with_context(ctx.clone()),
            )
            .unwrap();
        builder
            .bind(
                ActionBinding::mouse_motion_axis(ActionId::new("look").unwrap(), MouseAxis::X)
                    .with_context(ctx),
            )
            .unwrap();
    }
    let mut maps = ActionMaps::new(builder.build().unwrap());
    maps.insert(TWO, builder.build().unwrap()).unwrap();
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(maps).unwrap();
    app
}

fn maps(app: &mut App) -> nara_ecs::Mut<'_, ActionMaps> {
    app.world_mut().unwrap().resource_mut::<ActionMaps>()
}

fn push(app: &mut App, name: &str, priority: i32, policy: ModalPolicy) -> InputContextToken {
    maps(app)
        .push_context(InputContextLayer::new(context(name), priority, policy))
        .unwrap()
}

fn key(app: &mut App, seat: InputSeatId, key: KeyCode, phase: ButtonTransitionPhase) {
    let edge = InputEdge::new(
        InputWindowId::PRIMARY,
        seat,
        InputEdgeKind::Key { key, phase },
    );
    app.world_mut().unwrap().write_message(edge).unwrap();
}

fn step(app: &mut App) -> &FixedActionState {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.world().resource::<FixedActionState>()
}

#[test]
fn equal_priorities_use_context_names_and_pass_through_preserves_order() {
    let mut app = fixture();
    push(&mut app, "menu", 10, ConsumeMatched);
    push(&mut app, "dialog", 10, PassThrough);
    key(&mut app, ONE, KeyCode::Space, Pressed);
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    let fixed = step(&mut app);
    assert!(
        fixed
            .edges()
            .iter()
            .map(|edge| edge.context.as_str())
            .eq(["dialog", "menu", "gameplay"])
    );
    assert!(!fixed.pressed("jump"));
    assert!(fixed.pressed("other"));
    key(&mut app, ONE, KeyCode::Space, Released);
    step(&mut app);
    push(&mut app, "menu", 11, ConsumeMatched);
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.pressed_in(&context("menu"), "accept"));
    assert!(!fixed.pressed_in(&context("dialog"), "accept"));
}

#[test]
fn modal_releases_once_without_an_input_event_and_isolates_seats() {
    let mut app = fixture();
    for seat in [ONE, TWO] {
        key(&mut app, seat, KeyCode::Space, Pressed);
    }
    assert!(step(&mut app).pressed("jump"));
    let token = maps(&mut app)
        .push_context(InputContextLayer::new(context("dialog"), 20, BlockLower).for_seat(ONE))
        .unwrap();
    let fixed = step(&mut app);
    assert!(fixed.just_released("jump"));
    assert!(!fixed.pressed("jump"));
    assert!(fixed.for_seat(TWO).pressed("jump"));
    assert_eq!(fixed.snapshot().buffer_discards(), &[ONE]);
    assert!(step(&mut app).edges().is_empty());
    key(&mut app, ONE, KeyCode::Space, Released);
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    assert!(!step(&mut app).pressed("other"));
    assert!(maps(&mut app).pop_context(token));
    assert!(step(&mut app).edges().is_empty());
    key(&mut app, ONE, KeyCode::Space, Pressed);
    assert!(step(&mut app).just_pressed("jump"));
}

#[test]
fn removing_tokens_out_of_order_restores_the_underlying_stack() {
    let mut app = fixture();
    let base = push(&mut app, "menu", 5, PassThrough);
    let middle = push(&mut app, "menu", 10, ConsumeMatched);
    let top = push(&mut app, "dialog", 20, BlockLower);
    assert!(maps(&mut app).remove_context(middle));
    assert!(!maps(&mut app).pop_context(middle));
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.pressed_in(&context("dialog"), "accept"));
    assert!(!fixed.pressed_in(&context("menu"), "accept"));
    assert!(maps(&mut app).pop_context(top));
    key(&mut app, ONE, KeyCode::Space, Released);
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.pressed_in(&context("menu"), "accept"));
    assert!(fixed.pressed("jump"));
    assert!(maps(&mut app).pop_context(base));
    assert!(step(&mut app).just_released_in(&context("menu"), "accept"));
    assert!(maps(&mut app).context_stack().is_empty());
}

#[test]
fn recorded_fixed_actions_round_trip_with_a_restored_context_stack() {
    fn run() -> Vec<RecordedActions> {
        let mut app = fixture();
        let menu = push(&mut app, "menu", 10, ConsumeMatched);
        let saved = maps(&mut app).context_stack().clone();
        push(&mut app, "dialog", 40, BlockLower);
        maps(&mut app).restore_context_stack(saved);
        key(&mut app, ONE, KeyCode::Space, Pressed);
        let first = step(&mut app).snapshot();
        assert!(maps(&mut app).pop_context(menu));
        let second = step(&mut app).snapshot();
        vec![first, second]
    }
    let samples = run();
    assert_eq!(samples, run());
    let mut replay = FixedActionState::default();
    for sample in &samples {
        replay.restore(sample);
        assert_eq!(&replay.snapshot(), sample);
    }
    assert!(replay.just_released_in(&context("menu"), "accept"));
}

#[test]
fn consuming_relative_motion_leaves_other_controls_available() {
    let mut app = fixture();
    push(&mut app, "menu", 1, ConsumeMatched);
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: InputPointerId::PRIMARY,
            delta: Vec2::new(0.5, 0.),
        }))
        .unwrap();
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.axis_in(&context("menu"), "look") > 0.);
    assert_eq!(fixed.axis("look"), 0.);
    assert!(fixed.pressed("other"));
}

#[test]
fn a_held_axis_is_cancelled_when_pass_through_becomes_consuming() {
    let mut app = fixture();
    push(&mut app, "menu", 5, PassThrough);
    let axis = |app: &mut App, value| {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickY,
                    value: AxisValue::new(value).unwrap(),
                },
            }))
            .unwrap();
    };
    axis(&mut app, 1.);
    assert!(step(&mut app).axis("pan") > 0.);
    let token = push(&mut app, "menu", 10, ConsumeMatched);
    axis(&mut app, 0.8);
    let fixed = step(&mut app);
    assert_eq!(fixed.axis("pan"), 0.);
    assert!(fixed.just_released("pan"));
    assert!(fixed.axis_in(&context("menu"), "pan") > 0.);
    assert!(maps(&mut app).pop_context(token));
    axis(&mut app, 0.6);
    assert!(step(&mut app).axis("pan") > 0.);
}

#[test]
fn a_modal_cancels_a_press_queued_before_the_first_fixed_tick() {
    let mut app = fixture();
    key(&mut app, ONE, KeyCode::Space, Pressed);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    push(&mut app, "dialog", 10, BlockLower);
    let fixed = step(&mut app);
    assert!(!fixed.pressed("jump"));
    assert!(fixed.edges().is_empty());
}

#[test]
fn discarded_timeline_tokens_cannot_remove_replayed_pushes() {
    let mut app = fixture();
    let saved = maps(&mut app).context_stack().clone();
    let discarded = push(&mut app, "menu", 10, ConsumeMatched);
    maps(&mut app).restore_context_stack(saved);
    let fresh = push(&mut app, "menu", 10, ConsumeMatched);
    assert!(!maps(&mut app).pop_context(discarded));
    assert!(maps(&mut app).pop_context(fresh));
}

#[cfg(feature = "replay")]
#[test]
fn replay_uses_resolved_edges_even_when_live_contexts_differ() {
    use crate::replay::{ReplayObservation, ReplaySampleError};
    fn observe(world: &nara_ecs::World) -> Result<ReplayObservation, ReplaySampleError> {
        let input = world.resource::<FixedActionState>();
        let mut digest = [0; 32];
        digest[0] = u8::from(input.pressed("jump"));
        digest[1] = u8::from(input.pressed_in(&context("menu"), "accept"));
        digest[2] = u8::from(input.just_released_in(&context("menu"), "accept"));
        Ok(ReplayObservation::digest_only(digest))
    }
    let mut record = fixture();
    record.add_plugin(FixedInputReplayPlugin).unwrap();
    record
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(observe);
    push(&mut record, "menu", 10, ConsumeMatched);
    key(&mut record, ONE, KeyCode::Space, Pressed);
    let first = step(&mut record).snapshot();
    push(&mut record, "dialog", 20, BlockLower);
    let second = step(&mut record).snapshot();
    let log = record
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let mut replay = fixture();
    replay.add_plugin(FixedInputReplayPlugin).unwrap();
    replay
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_playback(log, observe)
        .unwrap();
    assert_eq!(step(&mut replay).snapshot(), first);
    assert_eq!(step(&mut replay).snapshot(), second);
    assert_eq!(
        replay
            .world()
            .resource::<FixedInputReplay>()
            .playback_progress(),
        Some((2, 2))
    );
}

#[test]
fn opening_a_consuming_menu_cancels_only_the_matching_held_control() {
    let mut app = fixture();
    key(&mut app, ONE, KeyCode::Space, Pressed);
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    assert!(step(&mut app).pressed("jump"));
    push(&mut app, "menu", 1, ConsumeMatched);
    let fixed = step(&mut app);
    assert!(fixed.just_released("jump"));
    assert!(fixed.pressed("other"));
    assert!(!fixed.pressed_in(&context("menu"), "accept"));
}

#[test]
fn crossing_action_and_context_names_round_trip_in_one_order() {
    let held = |a, c| {
        (
            ONE,
            ActionId::new(a).unwrap(),
            context(c),
            ActionValue::Button(true),
        )
    };
    let rows = [held("a", "z"), held("z", "a")];
    let progress = rows.clone().map(|(s, a, c, _)| (s, a, c, 0.5));
    let snapshot = RecordedActions::from_parts(rows.clone(), [], progress)
        .unwrap()
        .with_continuous([rows[0].clone()])
        .unwrap();
    let mut state = FixedActionState::default();
    state.restore(&snapshot);
    assert_eq!(snapshot, state.snapshot());
    let mut merged = RecordedActions::merge_seats(snapshot.split_by_seat()).unwrap();
    merged.replace_seat(ONE, &snapshot).unwrap();
    assert_eq!(merged, snapshot);
}
#[test]
fn layered_candidates_reuse_indices_until_routing_or_mapping_changes() {
    let mut app = fixture();
    push(&mut app, "menu", 10, PassThrough);
    let first = |m: &ActionMaps| {
        m.evaluator()
            .candidates(
                ONE,
                InputBinding::Key(KeyCode::Space),
                crate::BindingPurpose::Gameplay,
            )
            .next()
            .unwrap()
            .binding
            .context
            .clone()
    };
    let index = |m: &ActionMaps| m.get(ONE).unwrap().routing.get().map(|i| i.slots.as_ptr());
    {
        let m = maps(&mut app);
        assert_eq!(first(&m), context("menu"));
        let original = index(&m).unwrap();
        assert_eq!(first(&m), context("menu"));
        assert_eq!(index(&m), Some(original));
    }
    push(&mut app, "dialog", 20, PassThrough);
    let mut m = maps(&mut app);
    assert!(index(&m).is_none());
    assert_eq!(first(&m), context("dialog"));
    let bindings = m.get(ONE).unwrap().bindings_handle();
    m.get_mut(ONE).unwrap().replace_bindings(bindings);
    assert!(index(&m).is_none());
}

#[test]
fn swapping_cached_maps_obeys_the_destination_context_stack() {
    let mut a = fixture();
    let mut b = fixture();
    for (app, priority) in [(&mut a, 10), (&mut b, 30)] {
        push(app, "menu", priority, ConsumeMatched);
        push(app, "dialog", 20, ConsumeMatched);
    }
    let first = |m: &ActionMaps| {
        m.evaluator()
            .candidates(
                ONE,
                InputBinding::Key(KeyCode::Space),
                crate::BindingPurpose::Gameplay,
            )
            .next()
            .unwrap()
            .binding
            .context
            .clone()
    };

    let (mut left, mut right) = (maps(&mut a), maps(&mut b));
    assert_eq!(first(&left), context("dialog"));
    assert_eq!(first(&right), context("menu"));
    std::mem::swap(left.primary_mut().unwrap(), right.primary_mut().unwrap());
    assert_eq!(first(&left), context("dialog"));
    assert_eq!(first(&right), context("menu"));
}
#[cfg(all(feature = "serde", feature = "replay"))]
#[test]
fn legacy_unsorted_progress_round_trips_without_zeroes() {
    let held = |seat, a| {
        (
            seat,
            ActionId::new(a).unwrap(),
            context("menu"),
            ActionValue::Button(true),
        )
    };
    let rows = [held(TWO, "z"), held(ONE, "a"), held(ONE, "b")];
    let progress = rows
        .clone()
        .map(|(s, a, c, _)| (s, a, c, if s == TWO { 0. } else { 0.5 }));
    let expected = RecordedActions::from_parts(rows.clone(), [], progress.clone()).unwrap();
    assert_eq!(expected.progress().len(), 2);
    let old = RecordedActions {
        held: rows.into(),
        progress: progress.into(),
        ..Default::default()
    };
    let restored: RecordedActions =
        serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
    assert_eq!(restored, expected);
    let mut state = FixedActionState::default();
    state.restore(&restored);
    assert_eq!(state.snapshot(), expected);
}

#[test]
fn full_routing_permutations_fit_the_original_reservation_on_each_seat() {
    let mut builder = ActionMapBuilder::gameplay();
    for i in 0..crate::MAX_ACTION_BINDINGS {
        builder
            .bind(
                ActionBinding::gamepad_button_raw(
                    ActionId::new(format!("action{i}")).unwrap(),
                    i as u16,
                )
                .with_chord(&[InputBinding::GamepadButton(i as u16 + 2048)]),
            )
            .unwrap();
    }
    let bindings = builder.compile().unwrap().into_bindings();
    let limit = nara_core::ByteLimit::new(ActionMap::required_state_bytes()).unwrap();
    let mut maps = ActionMaps::default();
    for seat in [ONE, TWO] {
        maps.insert(seat, ActionMap::new(bindings.clone(), limit).unwrap())
            .unwrap();
    }
    maps.push_context(InputContextLayer::new(
        ActionContext::gameplay(),
        10,
        PassThrough,
    ))
    .unwrap();
    for seat in [ONE, TWO] {
        assert_eq!(
            maps.evaluator()
                .candidates(
                    seat,
                    InputBinding::GamepadButton(2048),
                    crate::BindingPurpose::Gameplay
                )
                .count(),
            1
        );
        let cache = maps.get(seat).unwrap().routing.get().unwrap();
        assert_eq!(cache.rank.len(), crate::MAX_ACTION_BINDINGS);
        assert_eq!(cache.slots.len(), crate::MAX_ACTION_BINDINGS);
        assert!(
            (cache.rank.capacity() + cache.slots.capacity()) * size_of::<usize>()
                + size_of_val(&**cache)
                + size_of::<ActionMap>()
                <= limit.get()
        );
    }
}

#[test]
fn context_tokens_and_snapshots_are_owner_scoped() {
    let mut a = fixture();
    let mut b = fixture();
    let old = push(&mut a, "menu", 1, PassThrough);
    let current = push(&mut b, "dialog", 1, BlockLower);
    let snapshot = maps(&mut a).context_stack().clone();
    assert!(!maps(&mut b).pop_context(old));
    assert!(!maps(&mut b).restore_context_stack(snapshot));
    assert!(maps(&mut b).pop_context(current));
}
#[test]
fn overlay_blocks_held_and_new_live_actions_but_not_recorded_input() {
    use nara_app::{PauseOwnerId, PausePolicy, PauseReason, PauseReasonSet, SessionPauseMode};
    let mut app = fixture();
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let recorded = step(&mut app).snapshot();
    let world = app.world_mut().unwrap();
    world.resource_mut::<PausePolicy>().mode = SessionPauseMode::MultiplayerKeepSim;
    world
        .resource_mut::<PauseReasonSet>()
        .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    key(&mut app, TWO, KeyCode::Space, Pressed);
    let state = step(&mut app);
    assert!(state.for_seat(TWO).just_pressed("jump"));
    assert!(state.just_released("jump"));
    assert!(!state.pressed("other"));
    let live = app.world().resource::<ActionState>();
    assert!(!live.pressed("other"));
    assert!(!live.just_pressed("other"));
    assert!(!live.pressed("jump"));
    assert!(live.for_seat(TWO).pressed("jump"));
    let state = step(&mut app);
    assert!(!state.pressed("jump"));
    assert!(state.for_seat(TWO).pressed("jump"));
    app.world_mut()
        .unwrap()
        .insert_resource(crate::FixedInputOverride::new(4, recorded.clone()).unwrap());
    assert_eq!(step(&mut app).snapshot(), recorded);
}

#[test]
fn overlay_fences_unlayered_live_controls_until_neutral() {
    use nara_app::{PauseOwnerId, PausePolicy, PauseReason, PauseReasonSet, SessionPauseMode};
    let mut app = fixture();
    let axis = |app: &mut App, v| {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickY,
                    value: AxisValue::new(v).unwrap(),
                },
            }))
            .unwrap();
    };
    let world = app.world_mut().unwrap();
    world.resource_mut::<PausePolicy>().mode = SessionPauseMode::MultiplayerKeepSim;
    world
        .resource_mut::<PauseReasonSet>()
        .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
    world
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: InputPointerId::PRIMARY,
            delta: Vec2::new(0.5, 0.),
        }))
        .unwrap();
    axis(&mut app, 1.);
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let live = app.world().resource::<ActionState>();
    assert!(!live.pressed("other"));
    assert_eq!(live.axis("look"), 0.);
    assert_eq!(live.axis("pan"), 0.);
    app.world_mut()
        .unwrap()
        .resource_mut::<PauseReasonSet>()
        .release(PauseReason::PlatformOverlay, PauseOwnerId(1));
    axis(&mut app, 0.7);
    step(&mut app);
    let live = app.world().resource::<ActionState>();
    assert!(!live.pressed("other"));
    assert_eq!(live.axis("pan"), 0.);
    axis(&mut app, 0.);
    key(&mut app, ONE, KeyCode::Enter, Released);
    step(&mut app);
    axis(&mut app, 1.);
    key(&mut app, ONE, KeyCode::Enter, Pressed);
    step(&mut app);
    let live = app.world().resource::<ActionState>();
    assert!(live.pressed("other"));
    assert!(live.axis("pan") > 0.);
}

#[test]
fn suppressed_release_ends_the_hold_above_a_modal() {
    let mut app = fixture();
    push(&mut app, "menu", 30, PassThrough);
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.pressed("jump"));
    assert!(fixed.pressed_in(&context("menu"), "accept"));
    push(&mut app, "dialog", 20, BlockLower);
    let fixed = step(&mut app);
    assert!(fixed.just_released("jump"));
    assert!(fixed.pressed_in(&context("menu"), "accept"));
    key(&mut app, ONE, KeyCode::Space, Released);
    let fixed = step(&mut app);
    assert!(fixed.just_released_in(&context("menu"), "accept"));
    assert!(!fixed.pressed_in(&context("menu"), "accept"));
    assert!(step(&mut app).edges().is_empty());
}

#[test]
fn shadowed_block_lower_stops_blocking_until_revealed() {
    let mut app = fixture();
    push(&mut app, "menu", 30, BlockLower);
    let pass = push(&mut app, "menu", 10, PassThrough);
    key(&mut app, ONE, KeyCode::Space, Pressed);
    let fixed = step(&mut app);
    assert!(fixed.pressed_in(&context("menu"), "accept"));
    assert!(fixed.pressed("jump"));
    assert!(maps(&mut app).pop_context(pass));
    assert!(step(&mut app).just_released("jump"));
}

#[test]
fn suppressed_buttons_only_release_their_own_chords_and_never_finish_taps() {
    let mut app = fixture();
    let menu = context("menu");
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .declare_context(menu.clone(), false)
        .unwrap()
        .declare_context(context("dialog"), false)
        .unwrap()
        .bind_key("jump", KeyCode::Space)
        .unwrap();
    let bind = |name, key| {
        ActionBinding::key(ActionId::new(name).unwrap(), key).with_context(menu.clone())
    };
    let deadline = FixedTime::DEFAULT_TIMESTEP * 10;
    builder
        .bind(bind("chord", KeyCode::KeyD).with_chord(&[InputBinding::Key(KeyCode::Space)]))
        .unwrap()
        .bind(bind("tap", KeyCode::Space).with_tap(deadline))
        .unwrap()
        .bind(bind("twice", KeyCode::Space).with_double_tap(deadline, deadline))
        .unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    push(&mut app, "menu", 30, PassThrough);
    for k in [KeyCode::Space, KeyCode::KeyD, KeyCode::Enter] {
        key(&mut app, ONE, k, Pressed);
    }
    assert!(step(&mut app).pressed_in(&menu, "chord"));
    push(&mut app, "dialog", 20, BlockLower);
    key(&mut app, ONE, KeyCode::Enter, Released);
    assert!(step(&mut app).pressed_in(&menu, "chord"));
    key(&mut app, ONE, KeyCode::Space, Released);
    let fixed = step(&mut app);
    assert!(fixed.just_released_in(&menu, "chord"));
    assert!(!fixed.just_pressed_in(&menu, "tap"));
    key(&mut app, ONE, KeyCode::Space, Pressed);
    key(&mut app, ONE, KeyCode::Space, Released);
    let fixed = step(&mut app);
    assert!(fixed.just_pressed_in(&menu, "tap"));
    assert!(!fixed.just_pressed_in(&menu, "twice"));
    assert!(!fixed.just_pressed_in(&menu, "chord"));
}

#[test]
fn nested_navigation_consumes_matches_and_keeps_its_seat_modal_until_parent_closes() {
    let mut app = fixture();
    let navigation = ActionContext::navigation();
    let layer = |priority, policy| {
        InputContextLayer::new(navigation.clone(), priority, policy).for_seat(ONE)
    };
    let parent = maps(&mut app)
        .push_context_if(layer(20, BlockLower), || true)
        .unwrap()
        .unwrap();
    maps(&mut app)
        .push_context_if(layer(30, ConsumeMatched), || true)
        .unwrap()
        .unwrap();
    let mut maps = maps(&mut app);
    assert!(maps.consumes(ONE, &navigation));
    assert!(maps.blocked(ONE, &ActionContext::gameplay()));
    assert!(!maps.blocked(TWO, &ActionContext::gameplay()));
    assert!(maps.pop_context(parent));
    assert!(maps.consumes(ONE, &navigation));
    assert!(!maps.blocked(ONE, &ActionContext::gameplay()));
}

#[test]
fn ordinary_navigation_overrides_do_not_create_nested_focus_scopes() {
    let mut maps = ActionMaps::default();
    let navigation = ActionContext::navigation();
    for policy in [BlockLower, ConsumeMatched] {
        maps.push_context(InputContextLayer::new(navigation.clone(), 20, policy).for_seat(ONE))
            .unwrap();
    }
    assert!(maps.consumes(ONE, &navigation));
    assert!(!maps.blocked(ONE, &ActionContext::gameplay()));
}

#[test]
fn custom_menu_context_inherits_parent_modal_until_parent_closes() {
    for nested in [true, false] {
        let mut app = fixture();
        let mut maps = maps(&mut app);
        let mut push = |priority, policy| {
            let layer = InputContextLayer::new(context("menu"), priority, policy).for_seat(ONE);
            if nested {
                maps.push_context_if(layer, || true).unwrap().unwrap()
            } else {
                maps.push_context(layer).unwrap()
            }
        };
        let parent = push(30, BlockLower);
        let child = push(40, ConsumeMatched);
        assert_eq!(maps.blocked(ONE, &ActionContext::gameplay()), nested);
        assert!(maps.pop_context(child));
        assert!(maps.blocked(ONE, &ActionContext::gameplay()));
        assert!(maps.pop_context(parent));
        assert!(!maps.blocked(ONE, &ActionContext::gameplay()));
    }
}
