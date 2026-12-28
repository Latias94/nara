use std::time::Duration;

use nara_app::{App, CoreStage, FrameIntent, FrameIntentSet};
use nara_core::{ByteLimit, Vec2};
use nara_ecs::{IntoScheduleConfigs, Local, Res, ResMut, Resource};
use nara_input::{
    ActionBinding, ActionBuffer, ActionContext, ActionEdge, ActionId, ActionMap, ActionMapBuilder,
    ActionMapLimits, ActionMaps, ActionPhase, ActionState, Axis2dBinding, AxisDeadZone,
    AxisDirection, AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadInputKind, InputBinding,
    InputCapture, InputCaptureResult, InputEdge, InputEdgeKind, InputFrame, InputPlugin,
    InputPointerId, InputSeatId, InputSet, InputWindowEvent, InputWindowId, KeyCode, MouseAxis,
    MouseWheelUnit, RadialDeadZone, TouchPhase,
};

const PLAYER_TWO: InputSeatId = InputSeatId::new(2);
const POINTER: InputPointerId = InputPointerId::PRIMARY;
const UI: &str = "inventory";

#[derive(Default, Resource)]
struct Observed {
    edges: Vec<ActionEdge>,
    look: Vec2,
    motion_y: f32,
    scroll: Vec2,
    hold_progress: f32,
    other_hold_progress: f32,
    inventory_confirm: bool,
    inventory_started: bool,
}

fn observe(actions: Res<ActionState>, mut observed: ResMut<Observed>) {
    let ui = ActionContext::new(UI).unwrap();
    *observed = Observed {
        edges: actions.edges().to_vec(),
        look: actions.axis_2d("look"),
        motion_y: actions.axis("motion-y"),
        scroll: Vec2::new(actions.axis("wheel-x"), actions.axis("wheel-y")),
        hold_progress: actions.trigger_progress("hold"),
        other_hold_progress: actions.for_seat(PLAYER_TWO).trigger_progress("hold"),
        inventory_confirm: actions.pressed_in(&ui, "confirm"),
        inventory_started: actions.just_pressed_in(&ui, "confirm"),
    };
}

fn app_with(map: ActionMap) -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.init_resource::<Observed>().unwrap();
    app.add_systems(FrameIntent, observe.in_set(FrameIntentSet::Collect))
        .unwrap();
    app
}

fn action(name: &str) -> ActionId {
    ActionId::new(name).unwrap()
}

fn compile(builder: ActionMapBuilder) -> ActionMap {
    ActionMap::new(
        builder.compile().unwrap().into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap()
}

fn key(key: KeyCode, pressed: bool) -> InputEdgeKind {
    InputEdgeKind::Key {
        key,
        phase: if pressed {
            ButtonTransitionPhase::Pressed
        } else {
            ButtonTransitionPhase::Released
        },
    }
}

fn send(app: &mut App, seat: InputSeatId, kinds: impl IntoIterator<Item = InputEdgeKind>) {
    let world = app.world_mut().unwrap();
    for kind in kinds {
        assert!(
            world
                .write_message(InputEdge::new(InputWindowId::PRIMARY, seat, kind))
                .is_some()
        );
    }
}

fn advance(app: &mut App, millis: u64) -> &Observed {
    app.update_with_delta(Duration::from_millis(millis))
        .unwrap();
    app.world().resource::<Observed>()
}

fn phases(observed: &Observed, seat: InputSeatId, name: &str) -> Vec<ActionPhase> {
    observed
        .edges
        .iter()
        .filter_map(|edge| {
            (edge.seat == seat && edge.action.as_str() == name).then_some(edge.phase)
        })
        .collect()
}

fn wheel(x: f32, y: f32) -> InputEdgeKind {
    InputEdgeKind::Wheel {
        pointer: POINTER,
        delta: Vec2::new(x, y),
        unit: MouseWheelUnit::Lines,
        phase: TouchPhase::Moved,
        position: None,
    }
}

#[test]
fn frame_relative_chord_counts_only_motion_while_the_modifier_is_held() {
    let binding = ActionBinding::mouse_motion_axis(action("motion-y"), MouseAxis::Y)
        .with_chord(&[InputBinding::Key(KeyCode::ShiftLeft)]);
    let mut app = app_with(ActionMap::from_bindings([binding]).unwrap());
    let motion = |delta| InputEdgeKind::MouseMotion {
        pointer: POINTER,
        delta: Vec2::new(0.0, delta),
    };
    send(
        &mut app,
        InputSeatId::PRIMARY,
        [
            motion(0.5),
            key(KeyCode::ShiftLeft, true),
            motion(0.25),
            key(KeyCode::ShiftLeft, false),
            motion(0.125),
        ],
    );
    assert_eq!(advance(&mut app, 16).motion_y, 0.25);
    assert_eq!(advance(&mut app, 16).motion_y, 0.0);
}

#[test]
fn relative_actions_prefer_raw_input_and_reset_each_frame() {
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    builder
        .bind_axis_2d(
            action("look"),
            Axis2dBinding::MouseMotion {
                x: MouseAxis::X,
                y: MouseAxis::Y,
                dead_zone: RadialDeadZone::NONE,
            },
        )
        .unwrap();
    for (name, axis) in [("wheel-x", MouseAxis::X), ("wheel-y", MouseAxis::Y)] {
        builder
            .bind(ActionBinding::mouse_wheel_axis(action(name), axis))
            .unwrap();
    }
    builder
        .bind(ActionBinding::mouse_motion_axis(
            action("motion-y"),
            MouseAxis::Y,
        ))
        .unwrap();
    let mut app = app_with(compile(builder));
    let seat = InputSeatId::PRIMARY;
    let position = |x, y| InputEdgeKind::PointerMoved {
        pointer: POINTER,
        position: Vec2::new(x, y),
    };
    send(&mut app, seat, [position(10.0, 10.0)]);
    assert_eq!(advance(&mut app, 0).look, Vec2::ZERO);
    send(
        &mut app,
        seat,
        [position(10.5, 9.75), wheel(0.5, -0.75), wheel(-0.25, 0.25)],
    );
    let state = advance(&mut app, 16);
    assert_eq!(state.look, Vec2::new(0.5, -0.25));
    assert_eq!(state.motion_y, -0.25);
    assert_eq!(state.scroll, Vec2::new(0.25, -0.5));

    send(
        &mut app,
        seat,
        [
            position(50.0, 100.0),
            InputEdgeKind::MouseMotion {
                pointer: POINTER,
                delta: Vec2::new(4.0, -2.0),
            },
        ],
    );
    let state = advance(&mut app, 16);
    assert!(
        state
            .look
            .abs_diff_eq(Vec2::new(4.0, -2.0).normalize(), 1e-6)
    );
    assert_eq!(state.scroll, Vec2::ZERO);
    assert_eq!(state.motion_y, -1.0);
    let state = advance(&mut app, 16);
    assert_eq!(state.look, Vec2::ZERO);
    assert_eq!(state.motion_y, 0.0);
}

#[test]
fn consumption_and_axis_capture_fence_relative_input() {
    let mut app = app_with(
        ActionMap::from_bindings([
            ActionBinding::mouse_wheel_axis(action("wheel-y"), MouseAxis::Y),
            ActionBinding::mouse_motion_axis(action("motion"), MouseAxis::X),
        ])
        .unwrap(),
    );
    app.add_systems(CoreStage::First, (|mut frame: ResMut<InputFrame>| {
        for i in 0..frame.edges().len() {
            if !frame.is_consumed(i) && matches!(frame.edges()[i].kind, InputEdgeKind::Wheel { delta, .. } if delta.y > 0.0) {
                assert!(frame.consume(i));
            }
        }
    }).in_set(InputSet::RouteUi)).unwrap();
    let seat = InputSeatId::PRIMARY;
    send(&mut app, seat, [wheel(0.0, 0.75), wheel(0.0, -0.25)]);
    assert_eq!(advance(&mut app, 0).scroll.y, -0.25);

    for (input, expected) in [
        (wheel(0.0, 1.0), InputBinding::MouseWheelAxis(MouseAxis::Y)),
        (
            InputEdgeKind::MouseMotion {
                pointer: POINTER,
                delta: Vec2::new(-8.0, 2.0),
            },
            InputBinding::MouseMotionAxis(MouseAxis::X),
        ),
    ] {
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .begin_axis_capture(InputWindowId::PRIMARY, seat);
        send(&mut app, seat, [input]);
        let state = advance(&mut app, 0);
        assert!(
            state
                .edges
                .iter()
                .all(|edge| edge.phase == ActionPhase::Released)
        );
        assert_eq!(
            app.world_mut()
                .unwrap()
                .resource_mut::<InputCapture>()
                .take_result(),
            Some(InputCaptureResult::Captured(expected))
        );
    }
}

#[test]
fn hold_progress_and_edges_follow_frame_time_once_per_seat() {
    let hold =
        ActionBinding::key(action("hold"), KeyCode::Space).with_hold(Duration::from_millis(100));
    let mut app = app_with(ActionMap::from_bindings([hold.clone()]).unwrap());
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionMaps>()
        .insert(PLAYER_TWO, ActionMap::from_bindings([hold]).unwrap())
        .unwrap();
    let primary = InputSeatId::PRIMARY;
    send(&mut app, primary, [key(KeyCode::Space, true)]);
    assert_eq!(advance(&mut app, 0).hold_progress, 0.0);
    send(&mut app, PLAYER_TWO, [key(KeyCode::Space, true)]);
    let state = advance(&mut app, 40);
    assert_eq!(state.hold_progress, 0.4);
    assert_eq!(state.other_hold_progress, 0.0);

    app.step_fixed(Duration::from_millis(60)).unwrap();
    let state = app.world().resource::<Observed>();
    assert_eq!(state.hold_progress, 1.0);
    assert_eq!(state.other_hold_progress, 0.6);
    assert_eq!(phases(state, primary, "hold"), [ActionPhase::Started]);
    let state = advance(&mut app, 40);
    assert!(phases(state, primary, "hold").is_empty());
    assert_eq!(phases(state, PLAYER_TWO, "hold"), [ActionPhase::Started]);

    send(&mut app, primary, [key(KeyCode::Space, false)]);
    let state = advance(&mut app, 0);
    assert_eq!(state.hold_progress, 0.0);
    assert_eq!(phases(state, primary, "hold"), [ActionPhase::Released]);
    assert_eq!(state.other_hold_progress, 1.0);
}

#[test]
fn tap_uses_release_time_and_ignores_synthetic_releases_on_loss() {
    let seat = InputSeatId::PRIMARY;
    let mut app = app_with(
        ActionMap::from_bindings([
            ActionBinding::key(action("tap"), KeyCode::Space).with_tap(Duration::from_millis(50))
        ])
        .unwrap(),
    );
    send(&mut app, seat, [key(KeyCode::Space, true)]);
    assert!(advance(&mut app, 0).edges.is_empty());
    send(&mut app, seat, [key(KeyCode::Space, false)]);
    assert_eq!(
        phases(advance(&mut app, 50), seat, "tap"),
        [ActionPhase::Started]
    );
    assert_eq!(
        phases(advance(&mut app, 0), seat, "tap"),
        [ActionPhase::Released]
    );
    send(&mut app, seat, [key(KeyCode::Space, true)]);
    advance(&mut app, 0);
    send(&mut app, seat, [key(KeyCode::Space, false)]);
    assert!(advance(&mut app, 51).edges.is_empty());
    send(
        &mut app,
        seat,
        [
            key(KeyCode::Space, true),
            InputEdgeKind::Window(InputWindowEvent::Focused(false)),
        ],
    );
    assert!(advance(&mut app, 0).edges.is_empty());
}

#[test]
fn double_tap_checks_both_tap_lengths_and_the_gap_before_the_second_press() {
    let seat = InputSeatId::PRIMARY;
    let mut app = app_with(
        ActionMap::from_bindings([ActionBinding::key(action("dash"), KeyCode::Space)
            .with_double_tap(Duration::from_millis(90), Duration::from_millis(30))])
        .unwrap(),
    );
    let mut edge = |pressed, millis| {
        send(&mut app, seat, [key(KeyCode::Space, pressed)]);
        phases(advance(&mut app, millis), seat, "dash")
    };
    assert!(edge(true, 0).is_empty());
    assert!(edge(false, 30).is_empty());
    assert!(edge(true, 90).is_empty());
    assert_eq!(edge(false, 30), [ActionPhase::Started]);
    assert_eq!(edge(true, 0), [ActionPhase::Released]);
    assert!(edge(false, 31).is_empty());
    assert!(edge(true, 5).is_empty());
    assert!(edge(false, 3).is_empty());
    assert!(edge(true, 91).is_empty());
    assert!(edge(false, 3).is_empty());
}

#[test]
fn chord_reacts_to_each_modifier_and_never_uses_other_seats_or_consumed_presses() {
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    let context = ActionContext::new(UI).unwrap();
    builder.declare_context(context.clone(), true).unwrap();
    builder
        .bind(
            ActionBinding::key(action("confirm"), KeyCode::Enter)
                .with_context(context.clone())
                .with_chord(&[
                    InputBinding::Key(KeyCode::ControlLeft),
                    InputBinding::Key(KeyCode::ShiftLeft),
                ]),
        )
        .unwrap();
    builder
        .bind(
            ActionBinding::key_axis(
                action("scroll"),
                KeyCode::ArrowDown,
                AxisDirection::Negative,
            )
            .with_context(context.clone()),
        )
        .unwrap();
    builder
        .bind_axis_2d_in(
            context.clone(),
            action("select"),
            Axis2dBinding::Digital {
                left: InputBinding::Key(KeyCode::ArrowLeft),
                right: InputBinding::Key(KeyCode::ArrowRight),
                up: InputBinding::Key(KeyCode::ArrowUp),
                down: InputBinding::Key(KeyCode::ArrowDown),
            },
        )
        .unwrap();
    let mut app = app_with(compile(builder));
    app.add_systems(
        CoreStage::First,
        (|mut frame: ResMut<InputFrame>, mut consumed_primary: Local<bool>| {
            for i in 0..frame.edges().len() {
                if matches!(
                    frame.edges()[i].kind,
                    InputEdgeKind::Key {
                        key: KeyCode::ShiftLeft,
                        phase: ButtonTransitionPhase::Pressed,
                    }
                ) && frame.edges()[i].seat == InputSeatId::PRIMARY
                    && !*consumed_primary
                {
                    frame.consume(i);
                    *consumed_primary = true;
                }
            }
        })
        .in_set(InputSet::RouteUi),
    )
    .unwrap();
    let seat = InputSeatId::PRIMARY;
    send(&mut app, PLAYER_TWO, [key(KeyCode::ShiftLeft, true)]);
    send(
        &mut app,
        seat,
        [key(KeyCode::ControlLeft, true), key(KeyCode::Enter, true)],
    );
    assert!(!advance(&mut app, 0).inventory_confirm);
    send(&mut app, seat, [key(KeyCode::ShiftLeft, true)]);
    assert!(!advance(&mut app, 0).inventory_confirm);
    send(
        &mut app,
        seat,
        [
            key(KeyCode::ShiftLeft, false),
            key(KeyCode::ShiftLeft, true),
            key(KeyCode::ArrowDown, true),
        ],
    );
    let state = advance(&mut app, 0);
    assert!(state.inventory_confirm && state.inventory_started);
    let actions = app.world().resource::<ActionState>();
    assert!(!actions.pressed("confirm"));
    assert_eq!(actions.axis_in(&context, "scroll"), -1.0);
    assert_eq!(actions.axis_2d_in(&context, "select"), Vec2::NEG_Y);
    assert_eq!(actions.axis_2d("select"), Vec2::ZERO);
    send(&mut app, seat, [key(KeyCode::ControlLeft, false)]);
    let state = advance(&mut app, 0);
    assert!(!state.inventory_confirm);
    assert_eq!(phases(state, seat, "confirm"), [ActionPhase::Released]);
}

#[test]
fn plugin_expires_buffer_entries_on_fixed_ticks_independently_per_seat() {
    let step = nara_app::FixedTime::DEFAULT_TIMESTEP;
    let mut app = app_with(ActionMap::default());
    let world = app.world_mut().unwrap();
    let mut buffer = world.resource_mut::<ActionBuffer>();
    buffer.record("jump", step * 2);
    buffer.record_for_seat(PLAYER_TWO, "jump", step * 3);
    buffer.record_for_seat(PLAYER_TWO, "dash", step * 3);
    app.update_with_delta(step).unwrap();
    app.step_fixed(step).unwrap();
    let mut buffer = app.world_mut().unwrap().resource_mut::<ActionBuffer>();
    assert!(!buffer.consume("jump"));
    assert!(buffer.consume_for_seat(PLAYER_TWO, "jump"));
    assert!(!buffer.consume_for_seat(PLAYER_TWO, "jump"));
    app.step_fixed(step).unwrap();
    assert!(
        !app.world_mut()
            .unwrap()
            .resource_mut::<ActionBuffer>()
            .consume_for_seat(PLAYER_TWO, "dash")
    );
}

#[test]
fn native_vectors_use_digital_diagonals_with_radial_gamepad_input() {
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    builder
        .wasd(action("move"))
        .unwrap()
        .arrow_keys(action("move"))
        .unwrap()
        .bind_key(action("jump"), KeyCode::Space)
        .unwrap();
    builder
        .bind_axis_2d(
            action("move"),
            Axis2dBinding::Gamepad {
                x: GamepadAxis::LeftStickX,
                y: GamepadAxis::LeftStickY,
                dead_zone: RadialDeadZone {
                    inner: 0.25,
                    ..RadialDeadZone::NONE
                },
            },
        )
        .unwrap();
    builder
        .bind(ActionBinding::gamepad_axis(
            action("scalar"),
            GamepadAxis::RightStickY,
            AxisDeadZone::NONE,
            false,
        ))
        .unwrap();
    let mut app = app_with(builder.build().unwrap());
    let seat = InputSeatId::PRIMARY;
    send(
        &mut app,
        seat,
        [key(KeyCode::KeyD, true), key(KeyCode::KeyW, true)],
    );
    advance(&mut app, 0);
    let vector = |app: &App| app.world().resource::<ActionState>().axis_2d("move");
    assert!(vector(&app).abs_diff_eq(Vec2::ONE.normalize(), 1e-6));
    send(
        &mut app,
        seat,
        [
            key(KeyCode::KeyD, false),
            key(KeyCode::KeyW, false),
            key(KeyCode::ArrowLeft, true),
            key(KeyCode::ArrowDown, true),
            key(KeyCode::Space, true),
        ],
    );
    advance(&mut app, 0);
    assert!(vector(&app).abs_diff_eq(Vec2::NEG_ONE.normalize(), 1e-6));
    assert!(app.world().resource::<ActionState>().button("jump"));

    let axis = |axis, value| InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Axis {
            axis,
            value: AxisValue::new(value).unwrap(),
        },
    };
    send(
        &mut app,
        seat,
        [
            key(KeyCode::ArrowLeft, false),
            key(KeyCode::ArrowDown, false),
            axis(GamepadAxis::LeftStickY, 0.2),
        ],
    );
    advance(&mut app, 0);
    assert_eq!(vector(&app), Vec2::ZERO);
    send(&mut app, seat, [axis(GamepadAxis::LeftStickX, 0.4)]);
    advance(&mut app, 0);
    let expected = Vec2::new(0.4, 0.2);
    assert!(vector(&app).abs_diff_eq(
        expected.normalize() * ((expected.length() - 0.25) / 0.75),
        1e-6
    ));
    send(
        &mut app,
        seat,
        [InputEdgeKind::Gamepad {
            gamepad: 1,
            kind: GamepadInputKind::Disconnected,
        }],
    );
    advance(&mut app, 0);
    assert_eq!(vector(&app), Vec2::ZERO);
}

#[cfg(feature = "serde")]
#[test]
fn definitions_round_trip_trigger_and_native_axis_bindings() {
    use nara_app::SimClock;
    use nara_input::{
        ActionMapDefinition, ActionTrigger, ActionValueKind, GamepadButton, PausePolicy,
    };

    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context_with_pause(ActionContext::gameplay(), true, PausePolicy::Continue)
        .unwrap();
    let bindings = [
        ActionBinding::gamepad_button(action("confirm"), GamepadButton::South).with_chord(&[
            InputBinding::GamepadButton(GamepadButton::LeftShoulder.code()),
        ]),
        ActionBinding::key(action("evade"), KeyCode::Space).with_double_tap_on(
            Duration::from_millis(250),
            Duration::from_millis(150),
            SimClock::Fixed,
        ),
        ActionBinding::mouse_motion_axis(action("look-x"), MouseAxis::X),
        ActionBinding::mouse_wheel_axis(action("zoom"), MouseAxis::Y),
    ];
    for binding in bindings {
        builder.bind(binding).unwrap();
    }
    builder
        .bind_axis_2d(
            action("look"),
            Axis2dBinding::MouseMotion {
                x: MouseAxis::X,
                y: MouseAxis::Y,
                dead_zone: RadialDeadZone::NONE,
            },
        )
        .unwrap();
    let definition = builder.compile().unwrap();
    let ron = ron::to_string(&definition).unwrap();
    assert!(ron.contains("trigger:Chord"));
    assert!(ron.contains("trigger:DoubleTap"));
    let decoded: ActionMapDefinition = ron::from_str(&ron).unwrap();
    assert_eq!(decoded.bindings(), definition.bindings());
    assert_eq!(decoded.contexts(), definition.contexts());
    assert_eq!(
        decoded.bindings()[1].trigger().clock(),
        Some(SimClock::Fixed)
    );
    assert_eq!(decoded.bindings()[2].trigger(), &ActionTrigger::Down);
    assert_eq!(
        decoded.value_kind(&action("look"), &ActionContext::gameplay()),
        Some(ActionValueKind::Axis2d)
    );
    let json = serde_json::to_string(&definition).unwrap();
    let decoded: ActionMapDefinition = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.bindings(), definition.bindings());
    assert_eq!(decoded.contexts(), definition.contexts());
}

#[test]
fn tap_respects_a_consumed_release_and_context_changes_cancel_timing() {
    let seat = InputSeatId::PRIMARY;
    let mut app = app_with(
        ActionMap::from_bindings([
            ActionBinding::key(action("tap"), KeyCode::Space).with_tap(Duration::from_millis(100)),
            ActionBinding::key(action("hold"), KeyCode::KeyH).with_hold(Duration::from_millis(100)),
        ])
        .unwrap(),
    );
    app.add_systems(
        CoreStage::First,
        (|mut frame: ResMut<InputFrame>| {
            for i in 0..frame.edges().len() {
                if matches!(
                    frame.edges()[i].kind,
                    InputEdgeKind::Key {
                        key: KeyCode::Space,
                        phase: ButtonTransitionPhase::Released
                    }
                ) {
                    frame.consume(i);
                }
            }
        })
        .in_set(InputSet::RouteUi),
    )
    .unwrap();
    send(
        &mut app,
        seat,
        [key(KeyCode::Space, true), key(KeyCode::KeyH, true)],
    );
    assert!(advance(&mut app, 0).edges.is_empty());
    send(&mut app, seat, [key(KeyCode::Space, false)]);
    assert!(advance(&mut app, 50).edges.is_empty());
    let mut maps = app.world_mut().unwrap().resource_mut::<ActionMaps>();
    let map = maps.get_mut(seat).unwrap();
    map.disable_context(&ActionContext::gameplay()).unwrap();
    map.enable_context(&ActionContext::gameplay()).unwrap();
    let state = advance(&mut app, 50);
    assert_eq!(state.hold_progress, 0.0);
    assert!(state.edges.is_empty());
}

#[test]
fn nanosecond_hold_and_double_tap_boundaries_are_seat_and_pad_local() {
    use nara_input::GamepadButton;
    let player = InputSeatId::PRIMARY;
    let deadline = Duration::from_millis(10);
    for dt in [
        deadline - Duration::from_nanos(1),
        deadline,
        deadline + Duration::from_nanos(1),
    ] {
        let build = || {
            ActionMap::from_bindings([
                ActionBinding::key(action("hold"), KeyCode::KeyH).with_hold(deadline),
                ActionBinding::gamepad_button(action("twice"), GamepadButton::West)
                    .with_double_tap(deadline, deadline),
            ])
            .unwrap()
        };
        let mut app = app_with(build());
        app.world_mut()
            .unwrap()
            .resource_mut::<ActionMaps>()
            .insert(PLAYER_TWO, build())
            .unwrap();
        let tap = |gamepad| {
            [
                ButtonTransitionPhase::Pressed,
                ButtonTransitionPhase::Released,
            ]
            .map(|phase| InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::West,
                    phase,
                },
            })
        };
        send(&mut app, player, [key(KeyCode::KeyH, true)]);
        send(&mut app, player, tap(1));
        advance(&mut app, 0);
        send(&mut app, PLAYER_TWO, tap(1));
        send(&mut app, PLAYER_TWO, [key(KeyCode::KeyH, true)]);
        send(&mut app, player, tap(2));
        app.update_with_delta(dt).unwrap();
        let seen = app.world().resource::<Observed>();
        assert_eq!(
            phases(seen, player, "hold").len(),
            usize::from(dt >= deadline)
        );
        assert_eq!(seen.other_hold_progress, 0.);
        assert!(phases(seen, player, "twice").is_empty());
        assert!(phases(seen, PLAYER_TWO, "twice").is_empty());
        send(&mut app, player, tap(1));
        let seen = advance(&mut app, 0);
        assert_eq!(
            phases(seen, player, "twice").len(),
            usize::from(dt <= deadline)
        );
    }
}
#[test]
fn lifecycle_revocations_release_once_without_completing_a_gesture() {
    use nara_input::GamepadButton;
    for loss in [
        InputEdgeKind::Window(InputWindowEvent::Focused(false)),
        InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended),
        InputEdgeKind::Window(InputWindowEvent::CloseRequested),
        InputEdgeKind::Gamepad {
            gamepad: 17,
            kind: GamepadInputKind::Disconnected,
        },
    ] {
        let mut app = app_with(
            ActionMap::from_bindings([
                ActionBinding::gamepad_button(action("held"), GamepadButton::South),
                ActionBinding::gamepad_button(action("tap"), GamepadButton::South)
                    .with_tap(Duration::from_secs(1)),
            ])
            .unwrap(),
        );
        let seat = InputSeatId::PRIMARY;
        send(
            &mut app,
            seat,
            [InputEdgeKind::Gamepad {
                gamepad: 17,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase: ButtonTransitionPhase::Pressed,
                },
            }],
        );
        assert_eq!(
            phases(advance(&mut app, 0), seat, "held"),
            [ActionPhase::Started]
        );
        send(&mut app, seat, [loss]);
        let seen = advance(&mut app, 1);
        assert_eq!(phases(seen, seat, "held"), [ActionPhase::Released]);
        assert!(phases(seen, seat, "tap").is_empty());
        assert!(advance(&mut app, 1).edges.is_empty());
    }
}
