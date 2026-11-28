use std::time::Duration;

use nara_app::{App, CoreStage, FrameIntent, RuntimeInstance};
use nara_core::Vec2;
use nara_ecs::{
    Res, ResMut, Resource, World, bevy_ecs::message::Messages, schedule::IntoScheduleConfigs,
};
use nara_input::{
    ActionBinding, ActionBuffer, ActionContext, ActionEdge, ActionId, ActionMap, ActionMaps,
    ActionPhase, ActionState, ActiveInputDevice, AxisDeadZone, AxisDirection, AxisValue,
    ButtonInput, ButtonTransitionPhase, GamepadAxis, GamepadButton, GamepadInputKind, ImeEvent,
    ImeEventKind, InputBinding, InputCapture, InputCaptureResult, InputDeviceKind, InputEdge,
    InputEdgeKind, InputFrame, InputPlugin, InputPointerId, InputSeatId, InputSet,
    InputWindowEvent, InputWindowId, KeyCode, MouseButton, RadialDeadZone, TextInput,
};

#[derive(Default, Resource)]
struct Seen {
    input: Vec<InputEdge>,
    actions: Vec<ActionEdge>,
    movement: Vec<Vec2>,
}

fn key(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}

fn action(name: &str) -> ActionId {
    ActionId::new(name).unwrap()
}

fn test_app(bindings: impl IntoIterator<Item = ActionBinding>) -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(ActionMap::from_bindings(bindings).unwrap()))
        .unwrap();
    app.init_resource::<Seen>().unwrap();
    let route = |mut input: ResMut<InputFrame>, mut seen: ResMut<Seen>| {
        if input.is_resolved() {
            return;
        }
        seen.input.extend_from_slice(input.edges());
        for index in 0..input.edges().len() {
            if matches!(
                input.edges()[index].kind,
                InputEdgeKind::PointerButton {
                    button: MouseButton::Left,
                    ..
                } | InputEdgeKind::PointerButton {
                    phase: ButtonTransitionPhase::Released,
                    ..
                }
            ) {
                assert!(input.consume(index));
            }
        }
    };
    app.add_systems(CoreStage::First, route.in_set(InputSet::RouteUi))
        .unwrap();
    app.add_systems(FrameIntent, route.in_set(InputSet::RouteUi))
        .unwrap();
    app.add_systems(
        CoreStage::PreUpdate,
        keep_actions.after(InputSet::ResolveActions),
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        |actions: Res<ActionState>, mut seen: ResMut<Seen>| {
            seen.movement.push(actions.axis_2d("move"));
        },
    )
    .unwrap();
    app
}

fn keep_actions(actions: Res<ActionState>, mut seen: ResMut<Seen>) {
    seen.actions.extend_from_slice(actions.edges());
}

fn write(runtime: &mut RuntimeInstance, operation: impl FnOnce(&mut World)) {
    let outcome = runtime
        .with_driver_scope(|scope| scope.with_world_mut(operation))
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
}

#[test]
fn mixed_edges_keep_arrival_positions_and_ui_consumes_mouse_without_hiding_physical_edges() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut app = test_app([
        ActionBinding::key(action("key"), KeyCode::Space),
        ActionBinding::mouse(action("click"), MouseButton::Left),
        ActionBinding::mouse(action("aim"), MouseButton::Right),
    ]);
    let pointer = InputPointerId::PRIMARY;
    let at_press = Vec2::new(3.0, 5.0);
    let at_release = Vec2::new(21.0, 13.0);
    let click = |button, phase| InputEdgeKind::PointerButton {
        pointer,
        button,
        phase,
        position: None,
    };
    for kind in [
        InputEdgeKind::PointerMoved {
            pointer,
            position: at_press,
        },
        click(MouseButton::Left, Pressed),
        key(KeyCode::Space, Pressed),
        InputEdgeKind::PointerMoved {
            pointer,
            position: at_release,
        },
        click(MouseButton::Left, Released),
        key(KeyCode::Space, Released),
        click(MouseButton::Right, Pressed),
        click(MouseButton::Right, Released),
    ] {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(kind));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let seen = app.world().resource::<Seen>();
    assert_eq!(seen.input.len(), 8);
    assert_eq!(
        seen.input[1].kind,
        InputEdgeKind::PointerButton {
            pointer,
            button: MouseButton::Left,
            phase: Pressed,
            position: Some(at_press),
        }
    );
    assert_eq!(
        seen.input[4].kind,
        InputEdgeKind::PointerButton {
            pointer,
            button: MouseButton::Left,
            phase: Released,
            position: Some(at_release),
        }
    );
    assert_eq!(
        seen.actions
            .iter()
            .map(|edge| (edge.action.as_str(), edge.phase))
            .collect::<Vec<_>>(),
        [
            ("key", ActionPhase::Started),
            ("key", ActionPhase::Released),
            ("aim", ActionPhase::Started),
            ("aim", ActionPhase::Released),
        ]
    );
    assert!(app.world().resource::<InputFrame>().edges().is_empty());
}

#[test]
fn exact_and_ordinary_fixed_steps_share_held_axis_values() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut app = test_app([
        ActionBinding::key_axis(action("move.x"), KeyCode::KeyD, AxisDirection::Positive),
        ActionBinding::key_axis(action("move.x"), KeyCode::KeyA, AxisDirection::Negative),
        ActionBinding::key_axis(action("move.y"), KeyCode::KeyW, AxisDirection::Positive),
    ]);
    for code in [KeyCode::KeyD, KeyCode::KeyW] {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(key(code, Pressed)));
    }
    app.step_fixed(Duration::from_millis(16)).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    write(&mut runtime, |world| {
        world.write_message(InputEdge::primary(key(KeyCode::KeyA, Pressed)));
    });
    runtime.drive(Duration::from_millis(50)).unwrap();
    assert_eq!(
        runtime.world().resource::<ActionState>().axis("move.x"),
        0.0
    );
    write(&mut runtime, |world| {
        world.write_message(InputEdge::primary(key(KeyCode::KeyD, Released)));
    });
    runtime.drive(Duration::from_millis(20)).unwrap();
    let seen = runtime.world().resource::<Seen>();
    assert_eq!(seen.movement[..2], [Vec2::ONE; 2]);
    assert!(seen.movement[2..seen.movement.len() - 1].contains(&Vec2::Y));
    assert_eq!(seen.movement.last(), Some(&Vec2::new(-1.0, 1.0)));
    assert_eq!(seen.input.len(), 4);
    runtime.finish().unwrap();
}

#[test]
fn focus_loss_and_gamepad_disconnect_clear_only_matching_controls() {
    use ButtonTransitionPhase::Pressed;
    let mut app = test_app([
        ActionBinding::key(action("confirm"), KeyCode::Enter),
        ActionBinding::gamepad_button(action("confirm"), GamepadButton::South.code()),
    ]);
    let seat = InputSeatId::new(1);
    let window = InputWindowId::new(7);
    let world = app.world_mut().unwrap();
    let map =
        ActionMap::from_bindings([ActionBinding::key(action("confirm"), KeyCode::Enter)]).unwrap();
    world
        .resource_mut::<ActionMaps>()
        .insert(seat, map)
        .unwrap();
    world.write_message(InputEdge::new(window, seat, key(KeyCode::Enter, Pressed)));
    world.write_message(InputEdge::primary(key(KeyCode::Enter, Pressed)));
    world.write_message(InputEdge::primary(InputEdgeKind::Gamepad {
        gamepad: 42,
        kind: GamepadInputKind::Button {
            button: GamepadButton::South,
            phase: Pressed,
        },
    }));
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert!(
        runtime
            .world()
            .resource::<ActionState>()
            .for_seat(seat)
            .button("confirm")
    );
    write(&mut runtime, |world| {
        world.write_message(InputEdge::new(
            window,
            InputSeatId::PRIMARY,
            InputEdgeKind::Window(InputWindowEvent::Focused(false)),
        ));
        world.write_message(InputEdge::primary(key(
            KeyCode::Enter,
            ButtonTransitionPhase::Released,
        )));
    });
    runtime.drive(Duration::ZERO).unwrap();
    let state = runtime.world().resource::<ActionState>();
    assert!(!state.for_seat(seat).button("confirm"));
    assert!(state.button("confirm"));
    assert!(
        !runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::Enter)
    );
    let edges = &runtime.world().resource::<Seen>().input;
    assert!(matches!(
        edges[3].kind,
        InputEdgeKind::Window(InputWindowEvent::Focused(false))
    ));
    assert_eq!(
        edges[4].kind,
        key(KeyCode::Enter, ButtonTransitionPhase::Released)
    );
    assert_eq!(edges[4].seat, seat);
    write(&mut runtime, |world| {
        world.write_message(InputEdge::primary(InputEdgeKind::Gamepad {
            gamepad: 42,
            kind: GamepadInputKind::Disconnected,
        }));
    });
    runtime.drive(Duration::ZERO).unwrap();
    assert!(!runtime.world().resource::<ActionState>().button("confirm"));
    runtime.finish().unwrap();
}

#[test]
fn replacing_a_map_or_restarting_its_context_clears_old_holds() {
    let bindings = [ActionBinding::key(action("pause"), KeyCode::Escape)];
    let mut app = test_app(bindings);
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(key(
            KeyCode::Escape,
            ButtonTransitionPhase::Pressed,
        )));
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert!(runtime.world().resource::<ActionState>().button("pause"));
    write(&mut runtime, |world| {
        let mut maps = world.resource_mut::<ActionMaps>();
        let map = maps.get_mut(InputSeatId::PRIMARY).unwrap();
        let context = ActionContext::gameplay();
        map.disable_context(&context).unwrap();
        map.enable_context(&context).unwrap();
    });
    runtime.drive(Duration::ZERO).unwrap();
    assert!(!runtime.world().resource::<ActionState>().button("pause"));
    assert_eq!(
        runtime
            .world()
            .resource::<Seen>()
            .actions
            .last()
            .unwrap()
            .phase,
        ActionPhase::Released
    );
    runtime.finish().unwrap();
}

fn send(app: &mut App, seat: InputSeatId, kinds: impl IntoIterator<Item = InputEdgeKind>) {
    let world = app.world_mut().unwrap();
    for kind in kinds {
        world.write_message(InputEdge::new(InputWindowId::PRIMARY, seat, kind));
    }
}

fn pad_axis(gamepad: u64, value: f32) -> InputEdgeKind {
    gamepad_axis(gamepad, GamepadAxis::LeftStickX, value)
}

fn gamepad_axis(gamepad: u64, axis: GamepadAxis, value: f32) -> InputEdgeKind {
    InputEdgeKind::Gamepad {
        gamepad,
        kind: GamepadInputKind::Axis {
            axis,
            value: AxisValue::new(value).unwrap(),
        },
    }
}

#[test]
fn capture_waits_for_the_opening_control_and_consumes_text_for_the_whole_batch() {
    use ButtonTransitionPhase::{Pressed, Released};
    let primary = InputSeatId::PRIMARY;
    let secondary = InputSeatId::new(2);
    let window = InputWindowId::PRIMARY;
    let bindings = [
        ActionBinding::key(action("open"), KeyCode::Enter),
        ActionBinding::key(action("move"), KeyCode::KeyD),
    ];
    let mut app = test_app(bindings.clone());
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionMaps>()
        .insert(secondary, ActionMap::from_bindings(bindings).unwrap())
        .unwrap();
    send(
        &mut app,
        primary,
        [
            key(KeyCode::Enter, Pressed),
            InputEdgeKind::Ime(ImeEventKind::Preedit {
                text: "未".into(),
                cursor: None,
            }),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ActionState>().button("open"));

    app.world_mut()
        .unwrap()
        .resource_mut::<InputCapture>()
        .begin_button_capture(window, primary);
    send(&mut app, primary, [key(KeyCode::KeyA, Pressed)]);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(app.world().resource::<InputCapture>().blocks_ime(window));
    assert!(!app.world().resource::<ActionState>().button("open"));
    let ime = app.world().resource::<Messages<ImeEvent>>();
    assert!(
        ime.get_cursor()
            .read(ime)
            .any(|event| { event.seat == primary && event.kind == ImeEventKind::Disabled })
    );

    send(
        &mut app,
        primary,
        [
            InputEdgeKind::Text("before".into()),
            key(KeyCode::Enter, Released),
            key(KeyCode::KeyD, Pressed),
            InputEdgeKind::Ime(ImeEventKind::Commit("after".into())),
        ],
    );
    send(
        &mut app,
        secondary,
        [
            key(KeyCode::KeyD, Pressed),
            InputEdgeKind::Text("other seat".into()),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    let actions = app.world().resource::<ActionState>();
    assert!(!actions.button("move"));
    assert!(actions.for_seat(secondary).button("move"));
    let text = app.world().resource::<Messages<TextInput>>();
    assert_eq!(
        text.get_cursor()
            .read(text)
            .map(|event| (event.seat, event.text.as_str()))
            .collect::<Vec<_>>(),
        [(secondary, "other seat")],
    );
    let mut capture = app.world_mut().unwrap().resource_mut::<InputCapture>();
    assert_eq!(
        capture.take_result(),
        Some(InputCaptureResult::Captured(InputBinding::Key(
            KeyCode::KeyD
        ))),
    );
    assert!(!capture.blocks_ime(window));
}

#[test]
fn button_capture_waits_for_the_opening_button_through_analog_drift() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut app = test_app([]);
    let seat = InputSeatId::PRIMARY;
    let trigger = |phase| InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Button {
            button: GamepadButton::LeftTrigger,
            phase,
        },
    };
    send(
        &mut app,
        seat,
        [
            trigger(Pressed),
            gamepad_axis(1, GamepadAxis::LeftZ, 0.8),
            pad_axis(1, -0.6),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<InputCapture>()
        .begin_button_capture(InputWindowId::PRIMARY, seat);
    send(
        &mut app,
        seat,
        [
            gamepad_axis(1, GamepadAxis::LeftZ, 0.23),
            key(KeyCode::KeyA, Pressed),
            trigger(Released),
            key(KeyCode::KeyD, Pressed),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .take_result(),
        Some(InputCaptureResult::Captured(InputBinding::Key(
            KeyCode::KeyD,
        )))
    );
}

#[test]
fn axis_capture_requires_a_fresh_activation_only_on_the_selected_axis() {
    let mut app = test_app([]);
    let seat = InputSeatId::PRIMARY;
    let window = InputWindowId::PRIMARY;
    send(
        &mut app,
        seat,
        [gamepad_axis(1, GamepadAxis::LeftZ, 0.7), pad_axis(1, 0.8)],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<InputCapture>()
        .begin_axis_capture(window, seat);
    send(&mut app, seat, [pad_axis(1, 0.9)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<InputCapture>().blocks_ime(window));

    send(&mut app, seat, [pad_axis(1, 0.23), pad_axis(1, 0.85)]);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .take_result(),
        Some(InputCaptureResult::Captured(InputBinding::GamepadAxis(
            GamepadAxis::LeftStickX.code(),
        )))
    );
}

#[test]
fn captured_axis_stays_consumed_until_recenter_or_disconnect() {
    let seat = InputSeatId::PRIMARY;
    let mut app = test_app([ActionBinding::gamepad_axis(
        action("move.x"),
        GamepadAxis::LeftStickX.code(),
        AxisDeadZone::NONE,
        false,
    )]);
    for recenter in [
        pad_axis(1, 0.12),
        InputEdgeKind::Gamepad {
            gamepad: 1,
            kind: GamepadInputKind::Disconnected,
        },
    ] {
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .begin_axis_capture(InputWindowId::PRIMARY, seat);
        send(&mut app, seat, [pad_axis(1, 0.35), pad_axis(1, 0.85)]);
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(
            app.world_mut()
                .unwrap()
                .resource_mut::<InputCapture>()
                .take_result(),
            Some(InputCaptureResult::Captured(InputBinding::GamepadAxis(
                GamepadAxis::LeftStickX.code(),
            ))),
        );
        send(&mut app, seat, [pad_axis(1, 0.65), pad_axis(1, 0.23)]);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<ActionState>().axis("move.x"), 0.0);
        send(&mut app, seat, [recenter, pad_axis(1, 0.7)]);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<ActionState>().axis("move.x"), 0.7);
        send(&mut app, seat, [pad_axis(1, 0.0)]);
        app.update_with_delta(Duration::ZERO).unwrap();
    }
}

#[test]
fn capture_consumes_escape_and_cancels_on_window_focus_loss() {
    use ButtonTransitionPhase::Pressed;
    let seat = InputSeatId::PRIMARY;
    let window = InputWindowId::PRIMARY;
    let mut app = test_app([ActionBinding::key(action("pause"), KeyCode::Escape)]);
    for kind in [
        key(KeyCode::Escape, Pressed),
        InputEdgeKind::Window(InputWindowEvent::Focused(false)),
    ] {
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .begin_button_capture(window, seat);
        send(&mut app, seat, [kind]);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(!app.world().resource::<ActionState>().button("pause"));
        assert_eq!(
            app.world_mut()
                .unwrap()
                .resource_mut::<InputCapture>()
                .take_result(),
            Some(InputCaptureResult::Cancelled),
        );
    }
    send(
        &mut app,
        seat,
        [
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
            key(KeyCode::Escape, Pressed),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ActionState>().button("pause"));
}

#[test]
fn focus_loss_cancels_the_capture_candidate_and_fences_its_frame_edges() {
    use ButtonTransitionPhase::Pressed;
    let mut app = test_app([
        ActionBinding::key(action("candidate"), KeyCode::KeyD),
        ActionBinding::key(action("continue"), KeyCode::KeyW),
    ]);
    let seat = InputSeatId::PRIMARY;
    let window = InputWindowId::PRIMARY;
    app.world_mut()
        .unwrap()
        .resource_mut::<InputCapture>()
        .begin_button_capture(window, seat);
    send(
        &mut app,
        seat,
        [
            key(KeyCode::KeyD, Pressed),
            key(KeyCode::KeyW, Pressed),
            InputEdgeKind::Window(InputWindowEvent::Focused(false)),
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
            key(KeyCode::KeyW, Pressed),
        ],
    );
    app.update_with_delta(Duration::ZERO).unwrap();

    assert_eq!(
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .take_result(),
        Some(InputCaptureResult::Cancelled)
    );
    let world = app.world();
    assert!(!world.resource::<InputCapture>().blocks_ime(window));
    assert!(world.resource::<ActionState>().button("continue"));
    assert_eq!(
        world
            .resource::<Seen>()
            .actions
            .iter()
            .map(|edge| (edge.action.as_str(), edge.phase))
            .collect::<Vec<_>>(),
        [("continue", ActionPhase::Started)]
    );
}

#[test]
fn active_device_uses_meaningful_pointer_and_stick_motion_per_seat() {
    let primary = InputSeatId::PRIMARY;
    let secondary = InputSeatId::new(2);
    let pointer = |x| InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position: Vec2::new(x, 0.0),
    };
    let mut app = test_app([]);
    send(&mut app, primary, [pointer(100.0), pad_axis(7, 0.6)]);
    send(&mut app, secondary, [pad_axis(8, 0.5)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<ActiveInputDevice>().primary(),
        InputDeviceKind::Gamepad(7)
    );
    send(
        &mut app,
        primary,
        [pointer(101.0), pointer(102.0), pad_axis(7, 0.62)],
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<ActiveInputDevice>().primary(),
        InputDeviceKind::Gamepad(7)
    );
    send(&mut app, primary, [pointer(104.0), pad_axis(7, 0.64)]);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let device = app.world().resource::<ActiveInputDevice>();
    assert_eq!(device.primary(), InputDeviceKind::KeyboardMouse);
    assert_eq!(device.for_seat(secondary), InputDeviceKind::Gamepad(8));
    send(&mut app, primary, [pad_axis(7, 0.03), pad_axis(7, 0.1)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<ActiveInputDevice>().primary(),
        InputDeviceKind::KeyboardMouse
    );
}

#[test]
fn stick_recentering_does_not_take_back_the_active_device() {
    use ButtonTransitionPhase::Pressed;
    let mut app = test_app([]);
    let seat = InputSeatId::PRIMARY;
    send(&mut app, seat, [pad_axis(7, 0.9)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    send(
        &mut app,
        seat,
        [key(KeyCode::Space, Pressed), pad_axis(7, 0.65)],
    );
    for value in [0.4, 0.2, 0.14, 0.16] {
        send(&mut app, seat, [pad_axis(7, value)]);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<ActiveInputDevice>().primary(),
            InputDeviceKind::KeyboardMouse
        );
    }
    send(&mut app, seat, [pad_axis(7, -0.6)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<ActiveInputDevice>().primary(),
        InputDeviceKind::Gamepad(7)
    );
}

#[test]
fn gamepad_takeover_rebases_pointer_motion_at_the_latest_position() {
    let mut app = test_app([]);
    let seat = InputSeatId::PRIMARY;
    let pointer = |x| InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position: Vec2::new(x, 0.0),
    };
    send(
        &mut app,
        seat,
        [pointer(100.0), pointer(103.0), pad_axis(7, 0.7)],
    );
    for x in [104.0, 102.0, 106.0] {
        send(&mut app, seat, [pointer(x)]);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<ActiveInputDevice>().primary(),
            InputDeviceKind::Gamepad(7)
        );
    }
    send(&mut app, seat, [pointer(107.0)]);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<ActiveInputDevice>().primary(),
        InputDeviceKind::KeyboardMouse
    );
}

#[test]
fn radial_response_and_action_buffer_have_deterministic_boundaries() {
    let dead_zone = RadialDeadZone {
        inner: 0.125,
        outer: 0.875,
        curve: 2.0,
    };
    assert_eq!(dead_zone.apply(Vec2::new(0.125, 0.0)), Vec2::ZERO);
    assert_eq!(dead_zone.apply(Vec2::new(0.0, -0.5)), Vec2::new(0.0, -0.25));
    let diagonal = dead_zone.apply(Vec2::ONE);
    assert!((diagonal.length() - 1.0).abs() < 1e-6 && diagonal.x == diagonal.y);

    let mut buffer = ActionBuffer::default();
    buffer.record("jump", Duration::from_millis(100));
    buffer.record("dash", Duration::from_millis(50));
    buffer.tick(Duration::from_millis(50));
    assert!(!buffer.consume("dash"));
    assert!(buffer.consume("jump"));
    assert!(!buffer.consume("jump"));
}
