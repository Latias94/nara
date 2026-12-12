use std::time::Duration;

use nara_app::{App, CoreStage, FixedTime};
use nara_core::Vec2;
use nara_ecs::{Res, ResMut, Resource};
use nara_input::prelude::*;

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const SECONDARY: InputSeatId = InputSeatId::new(7);

#[derive(Debug, PartialEq)]
struct Tick {
    jump: [bool; 3],
    movement: Vec2,
    other_jump: bool,
    frame_jump: bool,
}

#[derive(Default, Resource)]
struct Seen(Vec<Tick>);

fn fixture() -> App {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    let mut map = ActionMapBuilder::gameplay();
    map.bind_key("jump", KeyCode::Space)
        .unwrap()
        .wasd("move")
        .unwrap();
    let mut maps = ActionMaps::new(map.build().unwrap());
    let mut other = ActionMapBuilder::gameplay();
    other.bind_key("jump", KeyCode::Space).unwrap();
    maps.insert(SECONDARY, other.build().unwrap()).unwrap();
    app.insert_resource(maps)
        .unwrap()
        .init_resource::<Seen>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |fixed: Res<FixedActionState>, frame: Res<ActionState>, mut seen: ResMut<Seen>| {
                seen.0.push(Tick {
                    jump: [
                        fixed.just_pressed("jump"),
                        fixed.just_released("jump"),
                        fixed.pressed("jump"),
                    ],
                    movement: fixed.axis_2d("move"),
                    other_jump: fixed.for_seat(SECONDARY).just_pressed("jump"),
                    frame_jump: frame.just_pressed("jump"),
                });
            },
        )
        .unwrap();
    app
}

fn send(app: &mut App, seat: InputSeatId, key: KeyCode, phase: ButtonTransitionPhase) {
    let mut edge = InputEdge::primary(InputEdgeKind::Key { key, phase });
    edge.seat = seat;
    app.world_mut().unwrap().write_message(edge).unwrap();
}

#[test]
fn press_and_release_survive_zero_tick_frames_at_144_hz() {
    let mut app = fixture();
    let display = Duration::from_secs_f64(1.0 / 144.0);
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    assert_eq!(
        app.update_with_delta(display).unwrap().status.fixed_steps,
        0
    );
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::Space,
        ButtonTransitionPhase::Released,
    );
    assert_eq!(
        app.update_with_delta(display).unwrap().status.fixed_steps,
        0
    );
    send(
        &mut app,
        SECONDARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    assert_eq!(
        app.update_with_delta(display).unwrap().status.fixed_steps,
        1
    );
    assert_eq!(
        app.world().resource::<Seen>().0,
        [Tick {
            jump: [true, true, false],
            movement: Vec2::ZERO,
            other_jump: true,
            frame_jump: false,
        }]
    );
    app.step_fixed(STEP).unwrap();
    let seen = &app.world().resource::<Seen>().0;
    assert_eq!(seen[1].jump, [false; 3]);
    assert!(!seen[1].other_jump);
}

#[test]
fn hitch_publishes_edges_on_tick_one_and_held_values_on_every_tick() {
    let mut app = fixture();
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::KeyD,
        ButtonTransitionPhase::Pressed,
    );
    assert_eq!(
        app.update_with_delta(STEP * 3).unwrap().status.fixed_steps,
        3
    );
    let seen = &app.world().resource::<Seen>().0;
    assert_eq!(seen[0].jump, [true, false, true]);
    for tick in &seen[1..] {
        assert_eq!(tick.jump, [false, false, true]);
    }
    assert!(
        seen.iter()
            .all(|tick| tick.movement == Vec2::X && tick.frame_jump)
    );
    assert_eq!(
        app.world().resource::<FixedActionState>().value("jump"),
        Some(ActionValue::Button(true))
    );
}

#[test]
fn configured_buffer_survives_no_tick_frames_and_expires_in_simulation_time() {
    let mut app = fixture();
    app.insert_resource(ActionBuffer::default().with_window("jump", STEP * 2))
        .unwrap();
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    send(
        &mut app,
        SECONDARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    app.update_with_delta(STEP / 2).unwrap();
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let mut buffer = app.world_mut().unwrap().resource_mut::<ActionBuffer>();
    assert!(buffer.consume_for_seat(SECONDARY, "jump"));
    assert!(!buffer.consume_for_seat(SECONDARY, "jump"));
    app.step_fixed(STEP).unwrap();
    assert!(
        !app.world_mut()
            .unwrap()
            .resource_mut::<ActionBuffer>()
            .consume("jump")
    );
}

#[test]
fn gameplay_builder_compiles_mixed_device_bindings_and_validates_names() {
    let mut map = ActionMapBuilder::gameplay();
    let gameplay = ActionContext::gameplay();
    map.wasd("move")
        .unwrap()
        .gamepad_left_stick(gameplay.clone(), "move")
        .unwrap()
        .gamepad_dpad(gameplay.clone(), "move")
        .unwrap()
        .bind_gamepad_button(gameplay.clone(), "jump", GamepadButton::South)
        .unwrap();
    assert!(matches!(
        map.bind_key("", KeyCode::Space),
        Err(ActionMapError::InvalidActionId(ActionIdError::Empty))
    ));
    let map = map.build().unwrap();
    assert!(map.is_context_enabled(&gameplay));
    assert_eq!(map.bindings().len(), 10);
}

#[test]
fn paused_dual_axis_relative_motion_coalesces_without_overflow() {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    let mut map = ActionMapBuilder::gameplay();
    map.bind_axis_2d(
        ActionId::new("look").unwrap(),
        Axis2dBinding::MouseMotion {
            x: MouseAxis::X,
            y: MouseAxis::Y,
            dead_zone: RadialDeadZone::NONE,
        },
    )
    .unwrap();
    app.insert_resource(ActionMaps::new(map.build().unwrap()))
        .unwrap();

    // Pause simulation by sending >131,072 alternating X/Y motion events with zero fixed ticks.
    // Use exact power-of-two deltas whose sum stays inside the unit circle (no clamping or rounding).
    let dx = 1.0 / 262_144.0;
    let dy = 2.0 / 262_144.0;
    for _ in 0..70_000 {
        let world = app.world_mut().unwrap();
        world
            .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(dx, 0.0),
            }))
            .unwrap();
        world
            .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(0.0, dy),
            }))
            .unwrap();
    }
    assert_eq!(
        app.update_with_delta(Duration::ZERO)
            .unwrap()
            .status
            .fixed_steps,
        0
    );

    // Stepping fixed simulation must succeed (no queue overflow fault) with exact summed deltas.
    app.step_fixed(STEP).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    assert_eq!(
        fixed.axis_2d("look"),
        Vec2::new(70_000.0 * dx, 70_000.0 * dy)
    );
}
