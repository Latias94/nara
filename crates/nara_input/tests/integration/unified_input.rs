use ButtonTransitionPhase::*;
use nara_app::{App, CoreStage, FixedTime, FrameIntent, FrameIntentSet};
use nara_ecs::{IntoScheduleConfigs, ResMut, Resource};
use nara_input::*;
use std::time::Duration;
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const A: InputSeatId = InputSeatId::PRIMARY;
const B: InputSeatId = InputSeatId::new(2);
const W: InputWindowId = InputWindowId::PRIMARY;
fn app() -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app
}
fn send(app: &mut App, seat: InputSeatId, kind: InputEdgeKind) {
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::new(W, seat, kind))
        .unwrap();
}
fn key(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}
fn button(gamepad: u64, button: GamepadButton, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Gamepad {
        gamepad,
        kind: GamepadInputKind::Button { button, phase },
    }
}
fn jump() -> ActionMap {
    ActionMapBuilder::gameplay()
        .bind_key("jump", KeyCode::Space)
        .unwrap()
        .build()
        .unwrap()
}
fn modal(seat: InputSeatId) -> InputContextLayer {
    InputContextLayer::new(ActionContext::navigation(), 300, ModalPolicy::BlockLower).for_seat(seat)
}
fn maps(app: &mut App) -> nara_ecs::Mut<'_, ActionMaps> {
    app.world_mut().unwrap().resource_mut()
}
#[derive(Default, Resource)]
struct Nav(Vec<(InputSeatId, NavigationSample)>);
fn route(mut input: ResMut<InputFrame>, mut seen: ResMut<Nav>) {
    if input.is_resolved() {
        return;
    }
    for i in 0..input.edges().len() {
        if let Some(sample) = input.navigation_sample(i) {
            seen.0.push((input.edges()[i].seat, sample));
            input.consume_by(i, InputConsumptionOwner::Ui);
        }
    }
}
fn routed() -> App {
    let mut app = app();
    app.init_resource::<Nav>()
        .unwrap()
        .add_systems(CoreStage::First, route.in_set(InputSet::RouteUi))
        .unwrap()
        .add_systems(FrameIntent, route.in_set(InputSet::RouteUi))
        .unwrap();
    app
}
#[test]
fn navigation_without_gameplay_survives_replacement_and_shadowed_tokens() {
    let mut app = routed();
    maps(&mut app).remove(A);
    let original = maps(&mut app).evaluator().revision(A);
    let parent = maps(&mut app).push_context(modal(B)).unwrap();
    assert_eq!(original, maps(&mut app).evaluator().revision(A));
    let child = maps(&mut app).push_context(modal(B)).unwrap();
    assert!(maps(&mut app).pop_context(parent));
    send(&mut app, B, key(KeyCode::Enter, Pressed));
    app.step_fixed(STEP).unwrap();
    let gameplay = || {
        ActionMapBuilder::gameplay()
            .bind_key("jump", KeyCode::KeyJ)
            .unwrap()
            .build()
            .unwrap()
    };
    maps(&mut app).insert(A, gameplay()).unwrap();
    maps(&mut app).insert(B, gameplay()).unwrap();
    for seat in [A, B] {
        send(&mut app, seat, key(KeyCode::KeyJ, Pressed));
        send(&mut app, seat, button(3, GamepadButton::South, Pressed));
    }
    app.update_with_delta(STEP).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    assert!(fixed.pressed("jump"));
    assert!(!fixed.for_seat(B).pressed("jump"));
    assert_eq!(
        app.world().resource::<Nav>().0,
        [B, A, B].map(|s| (s, NavigationSample::Button(NavigationAction::Confirm)))
    );
    assert!(maps(&mut app).pop_context(child));
}
#[test]
fn shift_tab_specificity_and_window_seat_isolation() {
    for shift in [KeyCode::ShiftLeft, KeyCode::ShiftRight] {
        let mut app = routed();
        send(&mut app, A, key(shift, Pressed));
        send(&mut app, A, key(KeyCode::Tab, Pressed));
        send(&mut app, B, key(KeyCode::Tab, Pressed));
        app.world_mut().unwrap().write_message(InputEdge::new(
            InputWindowId::new(9),
            A,
            key(KeyCode::Tab, Pressed),
        ));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<Nav>().0,
            [
                (A, NavigationSample::Button(NavigationAction::TabPrevious)),
                (B, NavigationSample::Button(NavigationAction::TabNext)),
                (A, NavigationSample::Button(NavigationAction::TabNext))
            ]
        );
    }
}
#[test]
fn zero_tick_fence_preserves_fresh_presses_and_releases_a_published_hold_once() {
    for published in [true, false] {
        let mut app = app();
        maps(&mut app).set_primary(jump()).unwrap();
        app.insert_resource(ActionBuffer::default().with_window("jump", STEP * 8))
            .unwrap();
        send(&mut app, A, key(KeyCode::Space, Pressed));
        app.update_with_delta(if published { STEP } else { Duration::ZERO })
            .unwrap();
        let token = maps(&mut app).push_context(modal(A)).unwrap();
        assert!(maps(&mut app).pop_context(token));
        send(&mut app, A, key(KeyCode::Space, Released));
        send(&mut app, A, key(KeyCode::Space, Pressed));
        app.step_fixed(STEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        assert_eq!(fixed.just_released("jump"), published);
        assert!(fixed.just_pressed("jump") && fixed.pressed("jump"));
        assert_eq!(fixed.edges().len(), 1 + usize::from(published));
        assert_eq!(fixed.snapshot().buffer_discards(), [A]);
        assert_eq!(
            app.world()
                .resource::<ActionBuffer>()
                .snapshot()
                .presses()
                .count(),
            1
        );
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .edges()
                .is_empty()
        );
    }
}
#[test]
fn standalone_capture_without_pending_and_virtual_pulses_straddle_the_fence() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let token = maps.push_context(modal(A)).unwrap();
    maps.pop_context(token);
    assert_eq!(
        state
            .capture_fixed_input(&maps, None, STEP, 1)
            .unwrap()
            .buffer_discards(),
        [A]
    );
    state.pulse(VirtualActionPulse::new(A, ActionId::new("old").unwrap()));
    let t = maps.push_context(modal(A)).unwrap();
    state.pulse(VirtualActionPulse::new(A, ActionId::new("during").unwrap()));
    maps.pop_context(t);
    state.pulse(VirtualActionPulse::new(A, ActionId::new("fresh").unwrap()));
    let captured = state.capture_fixed_input(&maps, None, STEP * 2, 2).unwrap();
    assert_eq!(captured.edges().len(), 1);
    assert_eq!(captured.edges()[0].action.as_str(), "fresh");
}
#[test]
fn same_frame_replace_before_fixed_cancels_new_and_previously_published_input() {
    for published in [true, false] {
        let mut app = app();
        maps(&mut app).set_primary(jump()).unwrap();
        app.add_systems(
            FrameIntent,
            (move |mut maps: ResMut<ActionMaps>,
                   mut actions: ResMut<ActionState>,
                   mut frame: nara_ecs::Local<usize>| {
                *frame += 1;
                if *frame == 1 + usize::from(published) {
                    let before = maps.evaluator().revision(A);
                    maps.set_primary(jump()).unwrap();
                    actions.invalidate_mappings(&maps);
                    assert!(maps.evaluator().revision(A) > before);
                    assert!(!actions.pressed("jump") && !actions.just_pressed("jump"));
                }
            })
            .in_set(FrameIntentSet::Collect),
        )
        .unwrap();
        send(&mut app, A, key(KeyCode::Space, Pressed));
        if published {
            app.step_fixed(STEP).unwrap();
        }
        app.step_fixed(STEP).unwrap();
        let f = app.world().resource::<FixedActionState>();
        assert!(!f.pressed("jump"));
        assert_eq!(f.just_released("jump"), published);
        assert!(!f.just_pressed("jump"));
    }
}

#[test]
fn confirm_convention_is_atomic_across_prompt_navigation_and_capture() {
    let mut app = routed();
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .bind_gamepad_button("fire", GamepadButton::South)
        .unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    let old = maps(&mut app).evaluator().revision(A);
    maps(&mut app)
        .set_confirm_convention(A, ConfirmConvention::EastConfirm)
        .unwrap();
    send(&mut app, A, button(9, GamepadButton::East, Pressed));
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<Nav>().0,
        [(A, NavigationSample::Button(NavigationAction::Confirm))]
    );
    let world = app.world();
    let devices = world.resource::<ActiveInputDevice>();
    let live = world.resource::<ActionMaps>();
    let resolver = PromptResolver::new(live, devices).with_devices([PromptDevice {
        seat: A,
        gamepad: 9,
        layout: GamepadLayout::Nintendo,
    }]);
    let context = ActionContext::navigation();
    let prompt = resolver.resolve(BindingQuery::new(A, &context, "ui.confirm"), None);
    assert!(prompt.revision > old);
    assert_eq!(prompt.family, PromptFamily::Nintendo);
    assert_eq!(
        prompt.parts,
        [PromptPart::GamepadButton {
            family: prompt.family,
            button: GamepadButton::East
        }]
    );
    assert_eq!(prompt.family.button_label(GamepadButton::East), Some("A"));
    assert_eq!(
        live.primary().unwrap().bindings()[0].input,
        InputBinding::GamepadButton(0)
    );
    assert_eq!(live.confirm_convention(B), ConfirmConvention::SouthConfirm);
    app.world_mut()
        .unwrap()
        .resource_mut::<InputCapture>()
        .begin_button_capture(W, A);
    app.update_with_delta(Duration::ZERO).unwrap();
    maps(&mut app)
        .set_confirm_convention(A, ConfirmConvention::SouthConfirm)
        .unwrap();
    send(&mut app, A, button(9, GamepadButton::South, Pressed));
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .take_result(),
        Some(InputCaptureResult::Cancelled)
    );
    assert!(!app.world().resource::<FixedActionState>().pressed("fire"));
}
#[test]
fn stable_slot_rebind_changes_navigation_and_its_prompt() {
    let mut app = routed();
    let mut builder = ActionMapBuilder::gameplay();
    builder.default_navigation().unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    let mut profiles = DeviceCalibrations::default();
    let mut edit = InputSettingsModel::from_seat(A, &maps(&mut app), &profiles).unwrap();
    for (name, old, new) in [
        ("ui.tab_next", KeyCode::Tab, KeyCode::KeyT),
        ("ui.nav_up", KeyCode::ArrowUp, KeyCode::KeyU),
    ] {
        let id = BindingId::new(format!("{name}.keyboard.primary")).unwrap();
        assert_eq!(
            edit.binding_by_id(&id).unwrap().input,
            Some(InputBinding::Key(old))
        );
        edit.begin_rebind_by_id(&id).unwrap();
        assert_eq!(
            edit.feed_input(InputBinding::Key(new)),
            RebindResult::Applied
        );
        edit.apply(&mut maps(&mut app), &mut profiles).unwrap();
        let prompt = PromptResolver::new(&maps(&mut app), &ActiveInputDevice::default()).resolve(
            BindingQuery::new(A, &ActionContext::navigation(), name),
            None,
        );
        assert_eq!(prompt.parts, [PromptPart::Key(new)]);
        for k in [old, new] {
            send(&mut app, A, key(k, Pressed));
            send(&mut app, A, key(k, Released));
        }
        app.step_fixed(STEP).unwrap();
    }
    assert_eq!(
        app.world().resource::<Nav>().0,
        [
            (A, NavigationSample::Button(NavigationAction::TabNext)),
            (A, NavigationSample::Button(NavigationAction::Up))
        ]
    );
}
#[test]
fn consumed_calibrated_preview_keeps_ui_pair_and_isolates_gameplay_pair() {
    let mut app = app();
    let mut builder = ActionMapBuilder::gameplay();
    builder.gamepad_left_stick("move").unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    let mut profile = DeviceCalibrationProfile::default();
    profile.left_stick.invert_x = true;
    app.world_mut()
        .unwrap()
        .resource_mut::<DeviceCalibrations>()
        .set(DeviceCalibrationKey::DefaultGamepad, profile)
        .unwrap();
    app.add_systems(
        CoreStage::First,
        (|mut f: ResMut<InputFrame>| {
            let Some(NavigationSample::Vector(v)) = f.navigation_sample(1) else {
                panic!()
            };
            assert!(v.x < -0.4 && v.y > 0.4);
            f.consume_by(0, InputConsumptionOwner::Ui);
        })
        .in_set(InputSet::RouteUi),
    )
    .unwrap();
    for axis in [GamepadAxis::LeftStickX, GamepadAxis::LeftStickY] {
        send(
            &mut app,
            A,
            InputEdgeKind::Gamepad {
                gamepad: 4,
                kind: GamepadInputKind::Axis {
                    axis,
                    value: AxisValue::new(0.7).unwrap(),
                },
            },
        );
    }
    app.update_with_delta(STEP).unwrap();
    let v = app.world().resource::<FixedActionState>().axis_2d("move");
    assert_eq!(v.x, 0.);
    assert!(v.y > 0.4);
}
#[test]
fn ledger_correlates_multiple_actions_capture_ui_and_fixed_publication() {
    let mut app = routed();
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .bind_key("jump", KeyCode::KeyJ)
        .unwrap()
        .bind_key("also", KeyCode::KeyJ)
        .unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    assert!(!app.world().resource::<InputTrace>().is_enabled());
    app.insert_resource(InputTrace::with_capacity(24))
        .unwrap()
        .insert_resource(ActionBuffer::default().with_window("jump", STEP * 3))
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = world
        .resource_mut::<InputCorrelationLedger>()
        .allocate()
        .unwrap();
    for k in [KeyCode::KeyJ, KeyCode::Enter] {
        world.write_message(InputEdge::new(W, A, key(k, Pressed)).with_correlation(id));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(STEP).unwrap();
    let records: Vec<_> = app
        .world()
        .resource::<InputCorrelationLedger>()
        .records(id)
        .copied()
        .collect();
    assert_eq!(records.len(), 5);
    assert_eq!(records[0].edge_id, records[1].edge_id);
    assert_ne!(records[1].contribution_id, records[2].contribution_id);
    assert_eq!(records[3].owner, InputConsumptionOwner::Ui);
    let state = app.world().resource::<InputCausalState>();
    let why = state.why(records[0].edge_id).unwrap();
    assert_eq!(why.control, 0, "keyboard discriminants are private");
    assert!(why.fixed_action_emitted);
    assert_eq!(why.fixed_tick, Some(1));
    assert_eq!(state.snapshot().buffers.pending, 1);
    let trace = app.world().resource::<InputTrace>();
    for stage in [
        InputTraceStage::Physical,
        InputTraceStage::Calibrated,
        InputTraceStage::BindingMatched,
        InputTraceStage::ContextSelected,
        InputTraceStage::Triggered,
        InputTraceStage::Consumed,
        InputTraceStage::FixedPublished,
        InputTraceStage::Buffered,
    ] {
        assert!(trace.records().any(|r| r.stage == stage), "{stage:?}");
    }
    let world = app.world_mut().unwrap();
    world.resource_mut::<InputTrace>().enable(1);
    world
        .resource_mut::<InputCapture>()
        .begin_button_capture(W, A);
    world.write_message(InputEdge::new(W, A, key(KeyCode::Escape, Pressed)).with_correlation(id));
    world.write_message(InputEdge::new(W, A, InputEdgeKind::Text("private".into())));
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<InputCorrelationLedger>()
            .records(id)
            .next_back()
            .unwrap()
            .owner,
        InputConsumptionOwner::Capture
    );
    let trace = app.world().resource::<InputTrace>();
    assert_eq!(trace.records().count(), 1);
    assert!(trace.dropped() > 0);
}

#[test]
fn trace_tracks_multiple_parents_then_cancels_a_pending_press_on_rebind() {
    let mut app = app();
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .bind_key("jump", KeyCode::KeyJ)
        .unwrap()
        .bind_key("jump", KeyCode::KeyK)
        .unwrap();
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    app.insert_resource(InputTrace::with_capacity(48)).unwrap();
    for k in [KeyCode::KeyJ, KeyCode::KeyK] {
        send(&mut app, A, key(k, Pressed));
    }
    app.step_fixed(STEP).unwrap();
    let record = app
        .world()
        .resource::<InputTrace>()
        .records()
        .find(|r| r.stage == InputTraceStage::FixedPublished)
        .unwrap();
    assert_eq!(record.parents.len(), 2);
    assert_ne!(record.parents[0], record.parents[1]);
    for k in [KeyCode::KeyJ, KeyCode::KeyK] {
        send(&mut app, A, key(k, Released));
    }
    app.step_fixed(STEP).unwrap();
    send(&mut app, A, key(KeyCode::KeyJ, Pressed));
    app.update_with_delta(Duration::ZERO).unwrap();
    maps(&mut app).set_primary(jump()).unwrap();
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .resource::<InputTrace>()
            .records()
            .any(|r| r.stage == InputTraceStage::Cancelled
                && r.reason == InputTraceReason::StaleBinding)
    );
}
#[test]
fn consume_matched_and_block_lower_isolate_gameplay_when_no_screen_accepts() {
    for policy in [ModalPolicy::ConsumeMatched, ModalPolicy::BlockLower] {
        let mut app = app();
        let mut builder = ActionMapBuilder::gameplay();
        builder
            .bind_key("jump", KeyCode::Space)
            .unwrap()
            .bind_key("other", KeyCode::KeyJ)
            .unwrap();
        maps(&mut app)
            .set_primary(builder.build().unwrap())
            .unwrap();
        maps(&mut app)
            .push_context(InputContextLayer::new(
                ActionContext::navigation(),
                300,
                policy,
            ))
            .unwrap();
        for k in [KeyCode::Space, KeyCode::KeyJ] {
            send(&mut app, A, key(k, Pressed));
        }
        app.step_fixed(STEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        assert!(!fixed.pressed("jump"));
        assert_eq!(
            fixed.pressed("other"),
            policy == ModalPolicy::ConsumeMatched
        );
    }
}

#[test]
fn cancel_edit_retains_an_exit_on_the_same_controller() {
    let mut builder = ActionMapBuilder::default();
    builder.default_navigation().unwrap();
    let mut settings = InputSettingsModel::new(A, builder.compile().unwrap());
    let id = BindingId::new("ui.cancel.gamepad.primary").unwrap();
    let session = settings.begin_rebind_by_id(&id).unwrap();
    let exit = session
        .policy
        .cancel_controls
        .iter()
        .find(|c| matches!(c, InputBinding::GamepadButton(_)))
        .copied()
        .unwrap();
    assert_ne!(
        exit,
        InputBinding::GamepadButton(GamepadButton::East.code())
    );
    assert_eq!(settings.feed_input(exit), RebindResult::Cancelled);
}
#[test]
fn consumed_release_cannot_complete_or_prime_a_double_tap() {
    let mut app = app();
    let binding = ActionBinding::key(ActionId::new("twice").unwrap(), KeyCode::KeyD)
        .with_double_tap(STEP * 4, STEP * 3);
    maps(&mut app)
        .set_primary(ActionMap::from_bindings([binding]).unwrap())
        .unwrap();
    app.add_systems(
        CoreStage::First,
        (|mut f: ResMut<InputFrame>, mut first: nara_ecs::Local<bool>| {
            if !*first {
                assert!(f.consume_by(1, InputConsumptionOwner::Ui));
                *first = true;
            }
        })
        .in_set(InputSet::RouteUi),
    )
    .unwrap();
    for expected in [false, false, true] {
        send(&mut app, A, key(KeyCode::KeyD, Pressed));
        send(&mut app, A, key(KeyCode::KeyD, Released));
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<FixedActionState>()
                .just_pressed("twice"),
            expected
        );
    }
}
#[test]
fn held_chord_modifiers_do_not_cross_windows() {
    let mut app = app();
    let chord = ActionBinding::key(ActionId::new("dash").unwrap(), KeyCode::KeyD)
        .with_chord(&[InputBinding::Key(KeyCode::ShiftLeft)]);
    maps(&mut app)
        .set_primary(ActionMap::from_bindings([chord]).unwrap())
        .unwrap();
    app.world_mut().unwrap().write_message(InputEdge::new(
        InputWindowId::new(7),
        A,
        key(KeyCode::ShiftLeft, Pressed),
    ));
    send(&mut app, A, key(KeyCode::KeyD, Pressed));
    app.step_fixed(STEP).unwrap();
    assert!(!app.world().resource::<FixedActionState>().pressed("dash"));
    send(&mut app, A, key(KeyCode::ShiftLeft, Pressed));
    app.step_fixed(STEP).unwrap();
    assert!(app.world().resource::<FixedActionState>().pressed("dash"));
}
#[test]
fn buffered_gameplay_is_discarded_when_no_new_edges_follow_a_zero_tick_modal() {
    let mut app = app();
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionBuffer>()
        .record("jump", STEP * 5);
    let t = maps(&mut app).push_context(modal(A)).unwrap();
    maps(&mut app).pop_context(t);
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<ActionBuffer>()
            .snapshot()
            .presses()
            .count(),
        0
    );
}

#[test]
fn replacement_rederives_convention_and_keeps_capture_and_prompts_in_sync() {
    let mut maps = ActionMaps::default();
    maps.set_confirm_convention(A, ConfirmConvention::EastConfirm)
        .unwrap();
    let mut builder = ActionMapBuilder::gameplay();
    builder.default_navigation().unwrap();
    maps.set_primary(builder.build().unwrap()).unwrap();
    assert_eq!(maps.confirm_convention(A), ConfirmConvention::SouthConfirm);
    maps.set_confirm_convention(A, ConfirmConvention::EastConfirm)
        .unwrap();
    for _ in 0..2 {
        let cancel = InputBinding::GamepadButton(GamepadButton::South.code());
        assert_eq!(maps.confirm_convention(A), ConfirmConvention::EastConfirm);
        assert_eq!(
            maps.evaluator().navigation_button(A, cancel),
            Some(NavigationAction::Cancel)
        );
        assert!(
            CapturePolicy::for_seat(&maps, A)
                .cancel_controls
                .contains(&cancel)
        );
        let p = PromptResolver::new(&maps, &ActiveInputDevice::default()).resolve(
            BindingQuery::new(A, &ActionContext::navigation(), "ui.cancel"),
            Some(PromptFamily::Xbox),
        );
        assert!(matches!(
            p.parts.as_slice(),
            [PromptPart::GamepadButton {
                button: GamepadButton::South,
                ..
            }]
        ));
        maps.remove(A);
    }
}
#[test]
fn timed_navigation_cannot_be_the_only_remaining_exit() {
    let mut builder = ActionMapBuilder::default();
    builder.default_navigation().unwrap();
    let timed = ActionBinding::key(ActionId::new("ui.cancel").unwrap(), KeyCode::KeyH)
        .with_hold(STEP)
        .with_context(ActionContext::navigation());
    builder.bind(timed).unwrap();
    builder
        .bind(
            ActionBinding::key(ActionId::new("ui.cancel").unwrap(), KeyCode::KeyT)
                .with_tap(STEP)
                .with_context(ActionContext::navigation()),
        )
        .unwrap();
    let d = builder.clone().compile().unwrap();
    let mut saved = InputSettingsModel::new(A, builder.compile().unwrap())
        .overrides()
        .unwrap();
    for slot in ["keyboard", "gamepad"] {
        saved
            .bindings
            .insert(
                BindingId::new(format!("ui.cancel.{slot}.primary")).unwrap(),
                BindingOverride::Unbound,
            )
            .unwrap();
    }
    assert!(InputSettingsModel::from_overrides(&d, saved.clone()).is_err());
    let recovered = InputSettingsModel::recover_overrides(&d, saved).unwrap();
    assert!(
        recovered
            .rejected
            .iter()
            .any(|r| r.reason == OverrideRejection::RequiredActionUnbound)
    );
}
#[test]
fn two_motion_axes_have_one_disposition_and_two_contributions() {
    let mut app = app();
    let bindings = [("look_x", MouseAxis::X), ("look_y", MouseAxis::Y)]
        .map(|(name, axis)| ActionBinding::mouse_motion_axis(ActionId::new(name).unwrap(), axis));
    maps(&mut app)
        .set_primary(ActionMap::from_bindings(bindings).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = world
        .resource_mut::<InputCorrelationLedger>()
        .allocate()
        .unwrap();
    world.write_message(
        InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: InputPointerId::PRIMARY,
            delta: nara_core::Vec2::splat(0.5),
        })
        .with_correlation(id),
    );
    app.step_fixed(STEP).unwrap();
    let records: Vec<_> = app
        .world()
        .resource::<InputCorrelationLedger>()
        .records(id)
        .collect();
    assert_eq!(records.len(), 3);
    assert_eq!(
        records
            .iter()
            .filter(|r| r.contribution_id.is_none())
            .count(),
        1
    );
    assert_ne!(records[1].contribution_id, records[2].contribution_id);
    assert!(
        app.world()
            .resource::<InputCausalState>()
            .why(records[0].edge_id)
            .unwrap()
            .fixed_action_emitted
    );
}

#[test]
fn retired_unbound_seat_fences_only_pre_close_pulses() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let seat = InputSeatId::new(17);
    assert!(maps.get(seat).is_none());
    let token = maps.push_context(modal(seat)).unwrap();
    assert!(state.pulse(VirtualActionPulse::new(seat, ActionId::new("old").unwrap())));
    assert!(maps.pop_context(token));
    assert!(state.pulse(VirtualActionPulse::new(
        seat,
        ActionId::new("fresh").unwrap()
    )));
    let captured = state.capture_fixed_input(&maps, None, STEP, 1).unwrap();
    assert_eq!(captured.edges().len(), 1);
    assert_eq!(captured.edges()[0].action.as_str(), "fresh");
}

#[test]
fn retired_local_modal_spares_other_unbound_seats() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let other = InputSeatId::new(17);
    for seat in [B, other] {
        assert!(state.pulse(VirtualActionPulse::new(
            seat,
            ActionId::new("jump").unwrap()
        )));
    }
    let token = maps.push_context(modal(other)).unwrap();
    assert!(maps.pop_context(token));
    let captured = state.capture_fixed_input(&maps, None, STEP, 1).unwrap();
    assert_eq!(captured.edges().len(), 1);
    assert_eq!(captured.edges()[0].seat, B);
    assert!(!captured.buffer_discards().contains(&B));
}

#[test]
fn global_modal_fences_unbound_seats_without_stack_entries() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let pulse = |seat| VirtualActionPulse::new(seat, ActionId::new("jump").unwrap());
    assert!(state.pulse(pulse(B)));
    let token = maps
        .push_context(InputContextLayer::new(
            ActionContext::navigation(),
            30,
            ModalPolicy::BlockLower,
        ))
        .unwrap();
    assert!(state.pulse(pulse(InputSeatId::new(17))));
    assert!(maps.pop_context(token));
    assert!(state.pulse(pulse(InputSeatId::new(18))));
    let captured = state.capture_fixed_input(&maps, None, STEP, 1).unwrap();
    assert_eq!(captured.edges().len(), 1);
    assert_eq!(captured.edges()[0].seat, InputSeatId::new(18));
}

#[test]
fn secondary_axis_must_recenter_after_rebind() {
    use nara_core::Vec2;
    for calibrated in [false, true] {
        let mut app = app();
        let mut builder = ActionMapBuilder::gameplay();
        builder
            .bind_key("jump", KeyCode::Space)
            .unwrap()
            .bind_axis_2d(
                "move",
                Axis2dBinding::Gamepad {
                    x: GamepadAxis::LeftStickX,
                    y: GamepadAxis::LeftStickY,
                    dead_zone: RadialDeadZone::NONE,
                },
            )
            .unwrap();
        maps(&mut app)
            .set_primary(builder.build().unwrap())
            .unwrap();
        let profile = |app: &mut App, sensitivity| {
            let mut profile = DeviceCalibrationProfile::default();
            profile.left_stick.sensitivity = sensitivity;
            app.world_mut()
                .unwrap()
                .resource_mut::<DeviceCalibrations>()
                .set(DeviceCalibrationKey::DefaultGamepad, profile)
                .unwrap();
        };
        if calibrated {
            profile(&mut app, 1.0);
        }
        let axis = |axis, value| InputEdgeKind::Gamepad {
            gamepad: 1,
            kind: GamepadInputKind::Axis {
                axis,
                value: AxisValue::new(value).unwrap(),
            },
        };
        let movement = |app: &mut App| {
            app.step_fixed(STEP).unwrap();
            app.world().resource::<FixedActionState>().axis_2d("move")
        };
        send(&mut app, A, axis(GamepadAxis::LeftStickX, 0.0));
        send(&mut app, A, axis(GamepadAxis::LeftStickY, 0.8));
        assert_eq!(movement(&mut app), Vec2::new(0.0, 0.8));
        let old = maps(&mut app).primary().unwrap().bindings()[0].clone();
        maps(&mut app)
            .primary_mut()
            .unwrap()
            .rebind(
                0,
                &old,
                InputBinding::Key(KeyCode::KeyJ),
                RebindPolicy::Replace,
            )
            .unwrap();
        send(&mut app, A, axis(GamepadAxis::LeftStickY, 0.7));
        assert_eq!(movement(&mut app), Vec2::ZERO);
        if calibrated {
            profile(&mut app, 0.5);
            assert_eq!(movement(&mut app), Vec2::ZERO);
        }
        send(&mut app, A, axis(GamepadAxis::LeftStickX, 0.4));
        assert_eq!(movement(&mut app).y, 0.0);
        send(&mut app, A, axis(GamepadAxis::LeftStickY, 0.0));
        send(&mut app, A, axis(GamepadAxis::LeftStickY, 0.7));
        assert!(movement(&mut app).y > 0.0);
    }
}

fn navigation_pair() -> (ActionMapBuilder, InputActionKey) {
    let mut builder = ActionMapBuilder::default();
    let context = ActionContext::navigation();
    builder.declare_context(context.clone(), true).unwrap();
    for (name, key) in [
        ("ui.confirm", KeyCode::Enter),
        ("ui.cancel", KeyCode::Escape),
    ] {
        builder
            .bind_with_id(
                BindingId::new(name).unwrap(),
                ActionBinding::key(ActionId::new(name).unwrap(), key).with_context(context.clone()),
            )
            .unwrap();
    }
    (
        builder,
        InputActionKey {
            seat: A,
            context,
            action: ActionId::new("ui.cancel").unwrap(),
        },
    )
}

#[test]
fn single_navigation_reset_rejects_a_collision_after_swap_atomically() {
    let (builder, cancel) = navigation_pair();
    let defaults = builder.clone().compile().unwrap();
    let mut model = InputSettingsModel::new(A, builder.compile().unwrap());
    model.conflict_policy = RebindConflictPolicy::Swap;
    model.begin_rebind(&cancel, RebindSlot::Primary).unwrap();
    assert_eq!(
        model.feed_input(InputBinding::Key(KeyCode::Enter)),
        RebindResult::Applied
    );
    let swapped = model.overrides().unwrap();
    assert!(model.reset_action(&cancel).is_err());
    assert_eq!(model.overrides().unwrap(), swapped);
    InputSettingsModel::from_overrides(&defaults, swapped).unwrap();
}

#[test]
fn sole_navigation_cancel_cannot_use_a_filtered_modifier() {
    let (builder, cancel) = navigation_pair();
    let defaults = builder.clone().compile().unwrap();
    let mut model = InputSettingsModel::new(A, builder.compile().unwrap());
    let input = InputBinding::Key(KeyCode::ControlLeft);
    model.begin_rebind(&cancel, RebindSlot::Primary).unwrap();
    assert_eq!(model.feed_input(input), RebindResult::Rejected);
    let mut map = navigation_pair().0.build().unwrap();
    let slot = defaults
        .binding_slot(&BindingId::new("ui.cancel").unwrap())
        .unwrap();
    assert!(
        map.rebind(
            slot,
            &defaults.bindings()[slot],
            input,
            RebindPolicy::Replace
        )
        .is_err()
    );
    assert_eq!(map.bindings(), defaults.bindings());
    let mut saved = model.overrides().unwrap();
    saved
        .bindings
        .insert(
            BindingId::new("ui.cancel").unwrap(),
            BindingOverride::Input(input),
        )
        .unwrap();
    assert!(InputSettingsModel::from_overrides(&defaults, saved).is_err());
}

#[test]
fn radial_response_preserves_tiny_values_and_clamps_large_inputs() {
    use nara_core::Vec2;
    let tiny = f32::from_bits(1);
    for value in [tiny, -tiny, 1e-30, 1.0, -1.0] {
        let input = Vec2::new(value, 0.0);
        assert_eq!(
            RadialDeadZone::NONE.apply(input).x.to_bits(),
            value.to_bits()
        );
    }
    let zone = RadialDeadZone {
        outer: 1e-30,
        ..RadialDeadZone::NONE
    };
    assert_eq!(zone.apply(Vec2::new(1e-30, 0.0)), Vec2::X);
    assert_eq!(RadialDeadZone::NONE.apply(Vec2::new(1e20, 0.0)), Vec2::X);
    for shape in [
        DeadZoneShape::Radial,
        DeadZoneShape::Axial,
        DeadZoneShape::ScaledRadial,
        DeadZoneShape::CrossAxial {
            axial_threshold: 0.2,
        },
    ] {
        let stick = StickCalibration {
            shape,
            ..Default::default()
        };
        assert_eq!(
            stick.apply(Vec2::new(tiny, 0.0)).x.to_bits(),
            tiny.to_bits()
        );
        let narrow = StickCalibration {
            outer_deadzone: 1e-30,
            ..stick
        };
        assert_eq!(narrow.apply(Vec2::new(1e-30, 0.0)), Vec2::X);
    }
}

#[test]
fn hidden_native_chord_allows_scalar_fallback_but_visible_zero_wins() {
    use nara_core::Vec2;
    let mut app = app();
    let mut builder = ActionMapBuilder::gameplay();
    builder
        .bind_key_axis("move.x", KeyCode::KeyD, AxisDirection::Positive)
        .unwrap();
    for (key, direction) in [
        (KeyCode::ArrowLeft, AxisDirection::Negative),
        (KeyCode::ArrowRight, AxisDirection::Positive),
    ] {
        builder
            .bind(
                ActionBinding {
                    action: ActionId::new("move").unwrap(),
                    context: ActionContext::gameplay(),
                    input: InputBinding::Key(key),
                    transform: ActionTransform::Axis2dButton {
                        axis: MouseAxis::X,
                        direction,
                    },
                }
                .with_chord(&[InputBinding::Key(KeyCode::ShiftLeft)]),
            )
            .unwrap();
    }
    maps(&mut app)
        .set_primary(builder.build().unwrap())
        .unwrap();
    for k in [KeyCode::KeyD, KeyCode::ArrowLeft, KeyCode::ArrowRight] {
        send(&mut app, A, key(k, Pressed));
    }
    for expected in [Vec2::X, Vec2::ZERO] {
        if expected == Vec2::ZERO {
            send(&mut app, A, key(KeyCode::ShiftLeft, Pressed));
        }
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world().resource::<FixedActionState>().axis_2d("move"),
            expected
        );
        assert_eq!(
            app.world().resource::<ActionState>().axis_2d("move"),
            expected
        );
    }
}

#[test]
fn merging_seats_stops_at_the_stream_or_row_budget() {
    let empty = |id| (InputSeatId::new(id), RecordedActions::default());
    assert!(RecordedActions::merge_seats((0..100).map(empty)).is_ok());
    let seats = (0..).map(|id| {
        assert!(id <= MAX_FIXED_EDGES as u32);
        empty(id)
    });
    assert_eq!(
        RecordedActions::merge_seats(seats),
        Err(RecordedActionsError::InvalidSnapshot)
    );
    let discards = (0..).map(|id| {
        assert!(id <= MAX_SEAT_ACTION_MAPS as u32);
        let seat = InputSeatId::new(id);
        (
            seat,
            RecordedActions::default()
                .with_buffer_discards([seat])
                .unwrap(),
        )
    });
    assert_eq!(
        RecordedActions::merge_seats(discards),
        Err(RecordedActionsError::InvalidSnapshot)
    );
}

#[test]
fn global_close_does_not_fence_an_already_unblocked_seat() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let global = maps
        .push_context(InputContextLayer::new(
            ActionContext::navigation(),
            30,
            ModalPolicy::BlockLower,
        ))
        .unwrap();
    let local = maps
        .push_context(
            InputContextLayer::new(ActionContext::navigation(), 10, ModalPolicy::PassThrough)
                .for_seat(B),
        )
        .unwrap();
    assert!(state.pulse(VirtualActionPulse::new(B, ActionId::new("jump").unwrap())));
    assert!(maps.pop_context(global));
    assert!(maps.pop_context(local));
    assert_eq!(
        state
            .capture_fixed_input(&maps, None, STEP, 1)
            .unwrap()
            .edges()
            .len(),
        1
    );
}

#[test]
fn retired_unmapped_seat_discards_buffered_press() {
    let seat = InputSeatId::new(17);
    let pulse = || VirtualActionPulse::new(seat, ActionId::new("jump").unwrap());
    for global in [false, true] {
        let cancel = |maps: &mut ActionMaps| {
            let mut layer =
                InputContextLayer::new(ActionContext::navigation(), 30, ModalPolicy::BlockLower);
            if !global {
                layer = layer.for_seat(seat);
            }
            let token = maps.push_context(layer).unwrap();
            assert!(maps.pop_context(token));
        };
        let mut app = app();
        let mut buffer = ActionBuffer::default().with_window("jump", STEP * 8);
        buffer.record_for_seat(seat, "jump", STEP * 8);
        app.insert_resource(buffer).unwrap();
        cancel(&mut maps(&mut app));
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .snapshot()
                .buffer_discards()
                .contains(&seat)
        );
        assert!(
            !app.world_mut()
                .unwrap()
                .resource_mut::<ActionBuffer>()
                .consume_for_seat(seat, "jump")
        );
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<ActionState>()
                .pulse(pulse())
        );
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .snapshot()
                .buffer_discards()
                .is_empty()
        );
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<ActionBuffer>()
                .consume_for_seat(seat, "jump")
        );

        let mut maps = ActionMaps::default();
        let mut state = ActionState::default();
        assert!(state.pulse(pulse()));
        assert_eq!(
            state
                .capture_fixed_input(&maps, None, STEP, 1)
                .unwrap()
                .edges()
                .len(),
            1
        );
        cancel(&mut maps);
        state.invalidate_mappings(&maps);
        let tick = state.capture_fixed_input(&maps, None, STEP * 2, 2).unwrap();
        assert!(tick.buffer_discards().contains(&seat));
        assert!(state.pulse(pulse()));
        let tick = state.capture_fixed_input(&maps, None, STEP * 3, 3).unwrap();
        assert!(tick.buffer_discards().is_empty());
        assert_eq!(tick.edges().len(), 1);
    }
}

#[test]
fn override_rejects_cancel_shadowed_by_shift_alias() {
    use KeyCode::{Enter, Escape, ShiftLeft, ShiftRight};
    for (swapped, fallback) in [(false, false), (true, false), (false, true)] {
        let mut builder = ActionMapBuilder::default();
        let nav = ActionContext::navigation();
        builder.declare_context(nav.clone(), true).unwrap();
        let mut pair = [
            ("ui.confirm", Enter, ShiftLeft),
            ("ui.cancel", Escape, ShiftRight),
        ];
        if swapped {
            pair.reverse();
        }
        for (name, key, shift) in pair {
            builder
                .bind_with_id(
                    BindingId::new(name).unwrap(),
                    ActionBinding::key(ActionId::new(name).unwrap(), key)
                        .with_chord(&[InputBinding::Key(shift)])
                        .with_context(nav.clone()),
                )
                .unwrap();
        }
        if fallback {
            builder
                .bind_key_in(nav, "ui.cancel", KeyCode::Backspace)
                .unwrap();
        }
        let defaults = builder.clone().compile().unwrap();
        let mut saved = InputSettingsModel::new(A, builder.compile().unwrap())
            .overrides()
            .unwrap();
        saved
            .bindings
            .insert(
                BindingId::new("ui.cancel").unwrap(),
                BindingOverride::Input(InputBinding::Key(Enter)),
            )
            .unwrap();
        let strict = defaults.compile_overrides(&saved.bindings, defaults.limits());
        let mut recovered =
            InputSettingsModel::recover_overrides(&defaults, saved.clone()).unwrap();
        let accepted = swapped || fallback;
        assert_eq!(strict.is_ok(), accepted);
        assert_eq!(
            InputSettingsModel::from_overrides(&defaults, saved).is_ok(),
            accepted
        );
        assert_eq!(recovered.rejected.is_empty(), accepted);
        let mut app = routed();
        recovered
            .model
            .apply(&mut maps(&mut app), &mut DeviceCalibrations::default())
            .unwrap();
        for k in [
            ShiftRight,
            Enter,
            if fallback { KeyCode::Backspace } else { Escape },
        ] {
            send(&mut app, A, key(k, Pressed));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let seen = &app.world().resource::<Nav>().0;
        assert_eq!(
            seen[0].1,
            NavigationSample::Button(if swapped {
                NavigationAction::Cancel
            } else {
                NavigationAction::Confirm
            })
        );
        assert!(seen.contains(&(A, NavigationSample::Button(NavigationAction::Cancel))));
    }
}

#[test]
fn direct_fixed_capture_sees_buffered_seats_without_a_display_frame() {
    let mut app = app();
    let seat = InputSeatId::new(17);
    app.insert_resource(ActionBuffer::default()).unwrap();
    let world = app.world_mut().unwrap();
    for tick in 1..=2 {
        if tick == 2 {
            world.insert_resource(ActionMaps::default());
            world.insert_resource(ActionState::default());
        }
        let mut buffer = world.resource_mut::<ActionBuffer>();
        for id in [seat, B] {
            buffer.record_for_seat(id, "jump", STEP * 4);
        }
        let mut maps = world.resource_mut::<ActionMaps>();
        // B keeps a higher-priority local gameplay layer through the global modal.
        maps.insert(B, jump()).unwrap();
        let local = maps
            .push_context(
                InputContextLayer::new(ActionContext::gameplay(), 40, ModalPolicy::PassThrough)
                    .for_seat(B),
            )
            .unwrap();
        let global = maps
            .push_context(InputContextLayer::new(
                ActionContext::navigation(),
                30,
                ModalPolicy::BlockLower,
            ))
            .unwrap();
        assert!(maps.pop_context(global));
        assert!(maps.pop_context(local));
        let captured = world.resource_scope(|world, mut live: nara_ecs::Mut<ActionState>| {
            live.capture_fixed_input(
                world.resource::<ActionMaps>(),
                world.get_resource::<ActionBuffer>(),
                STEP,
                tick,
            )
            .unwrap()
        });
        assert!(captured.buffer_discards().contains(&seat));
        assert!(!captured.buffer_discards().contains(&B));
        let next = world.resource_scope(|world, mut live: nara_ecs::Mut<ActionState>| {
            live.capture_fixed_input(
                world.resource::<ActionMaps>(),
                world.get_resource::<ActionBuffer>(),
                STEP * 2,
                tick + 1,
            )
            .unwrap()
        });
        assert!(next.buffer_discards().is_empty());
    }
}

#[test]
fn standalone_capture_reads_only_the_supplied_buffer_without_consuming_it() {
    let mut maps = ActionMaps::default();
    let mut state = ActionState::default();
    let mut first = ActionBuffer::default();
    let mut second = ActionBuffer::default();
    let other = InputSeatId::new(17);
    first.record_for_seat(B, "jump", STEP);
    second.record_for_seat(other, "jump", STEP);
    // The global modal always fences the primary seat, even without a buffer.
    for (tick, buffer, expected) in [
        (1_u32, Some(&first), &[A, B][..]),
        (2, None, &[A]),
        (3, Some(&second), &[A, other]),
    ] {
        let token = maps
            .push_context(InputContextLayer::new(
                ActionContext::navigation(),
                30,
                ModalPolicy::BlockLower,
            ))
            .unwrap();
        assert!(maps.pop_context(token));
        let captured = state
            .capture_fixed_input(&maps, buffer, STEP * tick, u64::from(tick))
            .unwrap();
        assert_eq!(captured.buffer_discards(), expected);
    }
    assert!(first.consume_for_seat(B, "jump"));
    assert!(second.consume_for_seat(other, "jump"));
}
