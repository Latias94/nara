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
            .capture_fixed_input(&maps, STEP, 1)
            .unwrap()
            .buffer_discards(),
        [A]
    );
    state.pulse(VirtualActionPulse::new(A, ActionId::new("old").unwrap()));
    let t = maps.push_context(modal(A)).unwrap();
    state.pulse(VirtualActionPulse::new(A, ActionId::new("during").unwrap()));
    maps.pop_context(t);
    state.pulse(VirtualActionPulse::new(A, ActionId::new("fresh").unwrap()));
    let captured = state.capture_fixed_input(&maps, STEP * 2, 2).unwrap();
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
    let captured = state.capture_fixed_input(&maps, STEP, 1).unwrap();
    assert_eq!(captured.edges().len(), 1);
    assert_eq!(captured.edges()[0].action.as_str(), "fresh");
}
