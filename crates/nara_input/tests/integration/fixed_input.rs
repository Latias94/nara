use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_core::{ByteLimit, Vec2};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_input::{
    ActionBinding, ActionContext, ActionEdge, ActionId, ActionMap, ActionMapBuilder,
    ActionMapLimits, ActionMaps, ActionPhase, ActionState, Axis2dBinding, AxisDeadZone, AxisValue,
    ButtonTransitionPhase, GamepadAxis, GamepadInputKind, InputBinding, InputEdge, InputEdgeKind,
    InputPlugin, InputPointerId, InputSeatId, KeyCode, MouseAxis, MouseWheelUnit, RadialDeadZone,
    RebindPolicy, TouchPhase,
    replay::{
        FixedActionState, FixedInputReplay, FixedInputReplayPlugin, RecordedActions, ReplayLog,
        ReplayObservation, ReplaySampleError, run_app_replay,
    },
};

const STEP: std::time::Duration = FixedTime::DEFAULT_TIMESTEP;
const POINTER: InputPointerId = InputPointerId::PRIMARY;

#[derive(Debug, PartialEq)]
struct TickInput {
    tapped: bool,
    released: bool,
    held: bool,
    pulses: [bool; 2],
    look: Vec2,
    wheel: f32,
    steer: f32,
    edges: Vec<ActionEdge>,
    actions: RecordedActions,
}

#[derive(Default, Resource)]
struct Seen(Vec<TickInput>);

fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let input = world.resource::<Seen>().0.last().unwrap();
    let mut digest = [0; 32];
    for (bytes, sample) in digest.as_chunks_mut::<4>().0.iter_mut().zip([
        input.look.x,
        input.look.y,
        input.wheel,
        input.steer,
    ]) {
        bytes.copy_from_slice(&sample.to_le_bytes());
    }
    digest[16..19].copy_from_slice(&[
        u8::from(input.tapped),
        u8::from(input.released),
        u8::from(input.held),
    ]);
    Ok(ReplayObservation::digest_only(digest))
}

fn fixture() -> App {
    let action = |name: &str| ActionId::new(name).unwrap();
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    for binding in [
        ActionBinding::key(action("tap"), KeyCode::Space),
        ActionBinding::key(action("held"), KeyCode::KeyW),
        ActionBinding::mouse_wheel_axis(action("wheel"), MouseAxis::Y),
        ActionBinding::mouse_motion_axis(action("steer"), MouseAxis::X),
        ActionBinding::gamepad_axis(
            action("steer"),
            GamepadAxis::LeftStickX,
            AxisDeadZone::NONE,
            false,
        ),
    ] {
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
    let map = ActionMap::new(
        builder.compile().unwrap().into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();

    app_with_map(map)
}

fn app_with_map(map: ActionMap) -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.init_resource::<Seen>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|input: Res<FixedActionState>, mut seen: ResMut<Seen>| {
            seen.0.push(TickInput {
                tapped: input.just_pressed("tap"),
                released: input.just_released("tap"),
                held: input.button("held"),
                pulses: [input.button("single"), input.button("double")],
                look: input.axis_2d("look"),
                wheel: input.axis("wheel"),
                steer: input.axis("steer"),
                edges: input.edges().to_vec(),
                actions: RecordedActions::from_state(&input),
            });
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    app
}

fn send(app: &mut App, samples: impl IntoIterator<Item = InputEdgeKind>) {
    let world = app.world_mut().unwrap();
    for sample in samples {
        world.write_message(InputEdge::primary(sample)).unwrap();
    }
}

#[test]
fn fixed_axis_replays_mouse_motion_before_the_later_gamepad_sample() {
    let mut app = fixture();
    send(
        &mut app,
        [
            InputEdgeKind::MouseMotion {
                pointer: POINTER,
                delta: Vec2::new(0.25, 0.0),
            },
            InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    value: AxisValue::new(1.0).unwrap(),
                },
            },
        ],
    );
    app.update_with_delta(STEP).unwrap();
    let tick = &app.world().resource::<Seen>().0[0];
    let edges: Vec<_> = tick
        .edges
        .iter()
        .filter(|edge| edge.action.as_str() == "steer")
        .map(|edge| (edge.binding, edge.phase, edge.value))
        .collect();
    assert_eq!(
        edges,
        [
            (
                Some(InputBinding::MouseMotionAxis(MouseAxis::X)),
                ActionPhase::Started,
                nara_input::ActionValue::Axis(AxisValue::new(0.25).unwrap())
            ),
            (
                Some(InputBinding::GamepadAxis(GamepadAxis::LeftStickX.code())),
                ActionPhase::Changed,
                nara_input::ActionValue::Axis(AxisValue::new(1.0).unwrap())
            ),
        ]
    );
    assert_eq!(tick.steer, 1.0);
}

fn drive(app: &mut App, catch_up: bool) {
    let axis = |value| InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Axis {
            axis: GamepadAxis::LeftStickX,
            value: AxisValue::new(value).unwrap(),
        },
    };
    let motion = |x, y| InputEdgeKind::MouseMotion {
        pointer: POINTER,
        delta: Vec2::new(x, y),
    };
    let wheel = |y| InputEdgeKind::Wheel {
        pointer: POINTER,
        delta: Vec2::new(0.0, y),
        unit: MouseWheelUnit::Lines,
        phase: TouchPhase::Moved,
        position: None,
    };
    send(
        app,
        [
            InputEdgeKind::Key {
                key: KeyCode::Space,
                phase: ButtonTransitionPhase::Pressed,
            },
            InputEdgeKind::Key {
                key: KeyCode::KeyW,
                phase: ButtonTransitionPhase::Pressed,
            },
            axis(-0.25),
            motion(2.0, 0.25),
            wheel(-2.0),
        ],
    );
    if catch_up {
        app.update_with_delta(STEP / 2).unwrap();
        assert!(app.world().resource::<Seen>().0.is_empty());
    }
    send(
        app,
        [
            InputEdgeKind::Key {
                key: KeyCode::Space,
                phase: ButtonTransitionPhase::Released,
            },
            axis(0.5),
            motion(-1.75, 0.25),
            wheel(1.5),
        ],
    );
    if catch_up {
        app.update_with_delta(STEP * 3 - STEP / 2).unwrap();
    } else {
        for _ in 0..3 {
            app.update_with_delta(STEP).unwrap();
        }
    }
}

#[test]
fn fixed_input_is_equivalent_across_render_frame_groups() {
    let mut single_steps = fixture();
    drive(&mut single_steps, false);
    let mut catch_up = fixture();
    drive(&mut catch_up, true);

    let seen = &catch_up.world().resource::<Seen>().0;
    assert_eq!(seen.len(), 3);
    assert!(seen[0].tapped && seen[0].released);
    assert!(
        seen[0]
            .edges
            .iter()
            .filter(|edge| edge.action.as_str() == "tap")
            .map(|edge| edge.phase)
            .eq([ActionPhase::Started, ActionPhase::Released])
    );
    assert_eq!(seen[0].look, Vec2::new(0.25, 0.5));
    assert_eq!(seen[0].wheel, -0.5);
    assert_eq!(seen[0].steer, 0.75);
    assert!(seen.iter().all(|tick| tick.held));
    for tick in &seen[1..] {
        assert!(tick.edges.is_empty());
        assert_eq!(tick.look, Vec2::ZERO);
        assert_eq!(tick.wheel, 0.0);
        assert_eq!(tick.steer, 0.5);
    }
    assert_eq!(seen, &single_steps.world().resource::<Seen>().0);
}

#[test]
fn recording_and_both_replay_drivers_round_trip_accumulated_input() {
    let mut recorder = fixture();
    recorder
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(observe);
    drive(&mut recorder, true);
    let log: ReplayLog = recorder
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    assert!(
        log.ticks()
            .iter()
            .map(|tick| tick.same_frame_continuation)
            .eq([false, true, true])
    );
    #[cfg(feature = "serde")]
    let log: ReplayLog = serde_json::from_str(&serde_json::to_string(&log).unwrap()).unwrap();

    let expected = &recorder.world().resource::<Seen>().0;
    let mut playback = fixture();
    send(
        &mut playback,
        [InputEdgeKind::MouseMotion {
            pointer: POINTER,
            delta: Vec2::Y,
        }],
    );
    playback
        .update_with_delta(std::time::Duration::ZERO)
        .unwrap();
    playback
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_playback(log.clone(), observe)
        .unwrap();
    send(
        &mut playback,
        [InputEdgeKind::MouseMotion {
            pointer: POINTER,
            delta: Vec2::X,
        }],
    );
    for _ in log.ticks() {
        playback.step_fixed(STEP).unwrap();
    }
    assert_eq!(
        playback
            .world()
            .resource::<FixedInputReplay>()
            .playback_progress(),
        Some((3, 3))
    );
    assert_eq!(&playback.world().resource::<Seen>().0, expected);
    playback.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    playback.step_fixed(STEP).unwrap();
    assert!(
        playback
            .world()
            .resource::<Seen>()
            .0
            .last()
            .unwrap()
            .edges
            .is_empty()
    );

    let mut headless = fixture();
    let reproduced =
        run_app_replay(&mut headless, log.clone(), log.metadata().clone(), observe).unwrap();
    assert_eq!(reproduced, log);
    assert_eq!(&headless.world().resource::<Seen>().0, expected);
}

fn key(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}

fn wheel_y(y: f32) -> InputEdgeKind {
    InputEdgeKind::Wheel {
        pointer: POINTER,
        delta: Vec2::new(0.0, y),
        unit: MouseWheelUnit::Lines,
        phase: TouchPhase::Moved,
        position: None,
    }
}

#[test]
fn pending_wheel_keeps_its_binding_and_precedes_a_later_digital_edge() {
    for rebind in [false, true] {
        let mut app = fixture();
        app.world_mut()
            .unwrap()
            .resource_mut::<FixedInputReplay>()
            .start_recording(observe);
        send(&mut app, [wheel_y(0.75)]);
        app.update_with_delta(STEP / 2).unwrap();
        if rebind {
            let mut maps = app.world_mut().unwrap().resource_mut::<ActionMaps>();
            let map = maps.get_mut(InputSeatId::PRIMARY).unwrap();
            let (slot, binding) = map
                .bindings()
                .iter()
                .enumerate()
                .find(|(_, binding)| binding.action.as_str() == "wheel")
                .unwrap();
            let binding = binding.clone();
            map.rebind(
                slot,
                &binding,
                InputBinding::MouseWheelAxis(MouseAxis::X),
                RebindPolicy::Replace,
            )
            .unwrap();
            send(
                &mut app,
                [
                    wheel_y(1.0),
                    InputEdgeKind::Wheel {
                        pointer: POINTER,
                        delta: Vec2::new(0.25, 0.),
                        unit: MouseWheelUnit::Lines,
                        phase: TouchPhase::Moved,
                        position: None,
                    },
                ],
            );
        }
        send(
            &mut app,
            [key(KeyCode::Space, ButtonTransitionPhase::Pressed)],
        );
        app.update_with_delta(STEP - STEP / 2).unwrap();
        let tick = &app.world().resource::<Seen>().0[0];
        assert_eq!(tick.wheel, if rebind { 0.25 } else { 0.75 });
        let tick_value = tick.wheel;
        let live = tick.edges.clone();
        let log = app
            .world_mut()
            .unwrap()
            .resource_mut::<FixedInputReplay>()
            .finish_recording()
            .unwrap();
        let mut recorded = ActionState::default();
        log.ticks()[0].load_input(&mut recorded);
        for edges in [live.as_slice(), recorded.edges()] {
            assert!(
                edges
                    .iter()
                    .map(|edge| edge.action.as_str())
                    .eq(["wheel", "tap"])
            );
            assert_eq!(edges[0].value.as_axis().unwrap().get(), tick_value);
            assert_eq!(
                edges[0].binding,
                Some(InputBinding::MouseWheelAxis(if rebind {
                    MouseAxis::X
                } else {
                    MouseAxis::Y
                }))
            );
        }
    }
}

#[test]
fn pending_relative_chord_uses_the_modifier_state_at_arrival() {
    let wheel = ActionBinding::mouse_wheel_axis(ActionId::new("wheel").unwrap(), MouseAxis::Y)
        .with_chord(&[InputBinding::Key(KeyCode::ShiftLeft)]);
    let mut app = app_with_map(ActionMap::from_bindings([wheel]).unwrap());
    send(
        &mut app,
        [
            key(KeyCode::ShiftLeft, ButtonTransitionPhase::Pressed),
            wheel_y(0.25),
        ],
    );
    app.update_with_delta(STEP / 2).unwrap();
    send(
        &mut app,
        [
            key(KeyCode::ShiftLeft, ButtonTransitionPhase::Released),
            wheel_y(0.5),
        ],
    );
    app.update_with_delta(STEP - STEP / 2).unwrap();
    let tick = &app.world().resource::<Seen>().0[0];
    assert_eq!(tick.wheel, 0.25);
    assert!(
        tick.edges
            .iter()
            .map(|edge| edge.action.as_str())
            .eq(["wheel"])
    );
}

#[test]
fn frame_and_fixed_wheel_use_the_same_arrival_chord() {
    let wheel = ActionBinding::mouse_wheel_axis(ActionId::new("wheel").unwrap(), MouseAxis::Y)
        .with_chord(&[InputBinding::Key(KeyCode::ShiftLeft)]);
    let mut app = app_with_map(ActionMap::from_bindings([wheel]).unwrap());
    app.add_systems(
        CoreStage::FixedUpdate,
        (|frame: Res<ActionState>, fixed: Res<FixedActionState>| {
            assert_eq!(frame.axis("wheel"), 0.25);
            assert_eq!(frame.axis("wheel"), fixed.axis("wheel"));
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    send(
        &mut app,
        [
            wheel_y(0.375),
            key(KeyCode::ShiftLeft, ButtonTransitionPhase::Pressed),
            wheel_y(0.125),
            wheel_y(0.125),
            key(KeyCode::ShiftLeft, ButtonTransitionPhase::Released),
            wheel_y(0.5),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().resource::<Seen>().0[0].wheel, 0.25);
}

#[test]
fn a_button_edge_separates_fixed_relative_batches_without_changing_the_total() {
    let mut app = fixture();
    send(
        &mut app,
        [
            wheel_y(1.5),
            key(KeyCode::Space, ButtonTransitionPhase::Pressed),
            wheel_y(-0.5),
            wheel_y(-0.25),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    let tick = &app.world().resource::<Seen>().0[0];
    assert_eq!(tick.wheel, 0.75);
    assert!(
        tick.edges
            .iter()
            .map(|edge| (edge.action.as_str(), edge.phase))
            .eq([
                ("wheel", ActionPhase::Started),
                ("tap", ActionPhase::Started),
                ("wheel", ActionPhase::Changed),
            ])
    );
}

#[test]
fn cursor_delta_in_one_frame_survives_raw_motion_in_the_next() {
    let mut app = fixture();
    let position = |x| InputEdgeKind::PointerMoved {
        pointer: POINTER,
        position: Vec2::new(x, 0.0),
    };
    send(&mut app, [position(10.0), position(10.25)]);
    app.update_with_delta(STEP / 2).unwrap();
    send(
        &mut app,
        [
            position(50.0),
            InputEdgeKind::MouseMotion {
                pointer: POINTER,
                delta: Vec2::new(0.5, 0.0),
            },
        ],
    );
    app.update_with_delta(STEP - STEP / 2).unwrap();
    assert_eq!(
        app.world().resource::<Seen>().0[0].look,
        Vec2::new(0.75, 0.0)
    );
}

#[test]
fn tap_and_double_tap_are_consumed_on_the_first_catch_up_tick() {
    let single =
        ActionBinding::key(ActionId::new("single").unwrap(), KeyCode::Space).with_tap(STEP * 4);
    let double = ActionBinding::key(ActionId::new("double").unwrap(), KeyCode::KeyE)
        .with_double_tap(STEP * 4, STEP * 4);
    let mut app = app_with_map(ActionMap::from_bindings([single, double]).unwrap());
    let tap = |code| {
        [
            key(code, ButtonTransitionPhase::Pressed),
            key(code, ButtonTransitionPhase::Released),
        ]
    };
    send(&mut app, tap(KeyCode::KeyE));
    app.update_with_delta(STEP / 2).unwrap();
    send(
        &mut app,
        tap(KeyCode::Space).into_iter().chain(tap(KeyCode::KeyE)),
    );
    app.update_with_delta(STEP * 3 - STEP / 2).unwrap();
    let seen = &app.world().resource::<Seen>().0;
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].pulses, [true, true]);
    assert!(
        seen[0]
            .edges
            .iter()
            .map(|edge| edge.action.as_str())
            .eq(["single", "double"])
    );
    assert!(
        seen[1..]
            .iter()
            .all(|tick| tick.pulses == [false, false] && tick.edges.is_empty())
    );
}
