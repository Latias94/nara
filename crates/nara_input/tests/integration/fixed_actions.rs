use std::time::Duration;

use nara_app::{App, CoreStage, FixedTime, RuntimeTimeSettings, SimClock};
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
    let menu = ActionContext::new("menu").unwrap();
    map.declare_context(menu.clone(), true).unwrap();
    map.wasd("move")
        .unwrap()
        .gamepad_left_stick("move")
        .unwrap()
        .gamepad_dpad("move")
        .unwrap()
        .bind_gamepad_button("jump", GamepadButton::South)
        .unwrap()
        .gamepad_right_stick("look")
        .unwrap()
        .bind_gamepad_axis("throttle", GamepadAxis::RightZ, AxisDeadZone::NONE, false)
        .unwrap()
        .gamepad_left_stick_in(menu.clone(), "navigate")
        .unwrap()
        .gamepad_right_stick_in(menu.clone(), "scroll")
        .unwrap()
        .gamepad_dpad_in(menu.clone(), "navigate")
        .unwrap()
        .bind_gamepad_button_in(menu.clone(), "confirm", GamepadButton::South)
        .unwrap()
        .bind_gamepad_axis_in(
            menu.clone(),
            "zoom",
            GamepadAxis::RightZ,
            AxisDeadZone::NONE,
            true,
        )
        .unwrap();
    assert!(matches!(
        map.bind_key("", KeyCode::Space),
        Err(ActionMapError::InvalidActionId(ActionIdError::Empty))
    ));
    let map = map.build().unwrap();
    assert!(map.is_context_enabled(&gameplay));
    assert!(
        map.bindings()[..12]
            .iter()
            .all(|binding| binding.context == gameplay)
    );
    assert_eq!(map.bindings()[12..].len(), 8);
    assert!(
        map.bindings()[12..]
            .iter()
            .all(|binding| binding.context == menu)
    );
}

fn charging_app(policy: PausePolicy, clock: SimClock) -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let mut map = ActionMapBuilder::gameplay();
    map.set_pause_policy(&ActionContext::gameplay(), policy)
        .unwrap()
        .bind_key("jump", KeyCode::Space)
        .unwrap()
        .bind(
            ActionBinding::key(ActionId::new("charge").unwrap(), KeyCode::KeyH)
                .with_hold_on(STEP * 3, clock),
        )
        .unwrap();
    app.insert_resource(ActionMaps::new(map.build().unwrap()))
        .unwrap()
        .insert_resource(ActionBuffer::default().with_window("jump", STEP * 2))
        .unwrap();
    app
}

fn charge_partially(app: &mut App) {
    for key in [KeyCode::KeyH, KeyCode::Space] {
        send(
            app,
            InputSeatId::PRIMARY,
            key,
            ButtonTransitionPhase::Pressed,
        );
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(STEP).unwrap();
}

#[test]
fn freeze_preserves_partial_charge_and_jump_buffer_across_pause() {
    for clock in [SimClock::Real, SimClock::Virtual, SimClock::Fixed] {
        let mut app = charging_app(PausePolicy::Freeze, clock);
        charge_partially(&mut app);
        assert_eq!(
            app.world()
                .resource::<ActionState>()
                .trigger_progress("charge"),
            1.0 / 3.0
        );
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        send(
            &mut app,
            InputSeatId::PRIMARY,
            KeyCode::Space,
            ButtonTransitionPhase::Released,
        );
        assert_eq!(
            app.update_with_delta(STEP * 10).unwrap().status.fixed_steps,
            0
        );
        let actions = app.world().resource::<ActionState>();
        assert_eq!(actions.trigger_progress("charge"), 1.0 / 3.0);
        assert!(!actions.pressed("charge"));
        assert!(!actions.pressed("jump"));

        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
        app.update_with_delta(STEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        assert!(!fixed.just_pressed("jump"));
        assert!(!fixed.pressed("charge"));
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<ActionBuffer>()
                .consume("jump")
        );
        app.update_with_delta(STEP).unwrap();
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .just_pressed("charge")
        );
    }
}

#[test]
fn pause_can_continue_real_triggers_or_discard_gameplay_input() {
    for policy in [PausePolicy::Continue, PausePolicy::Discard] {
        let mut app = charging_app(policy, SimClock::Real);
        charge_partially(&mut app);
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        app.update_with_delta(STEP * 10).unwrap();
        assert_eq!(
            app.world().resource::<ActionState>().pressed("charge"),
            policy == PausePolicy::Continue
        );
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<FixedActionState>()
                .just_pressed("charge"),
            policy == PausePolicy::Continue
        );
        assert_eq!(
            app.world_mut()
                .unwrap()
                .resource_mut::<ActionBuffer>()
                .consume("jump"),
            policy == PausePolicy::Continue
        );
    }
}

#[test]
fn fixed_hold_crosses_threshold_inside_a_catch_up_frame() {
    let mut app = charging_app(PausePolicy::Freeze, SimClock::Fixed);
    #[derive(Default, Resource)]
    struct ChargeTicks(Vec<(u64, bool)>);
    app.init_resource::<ChargeTicks>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>, input: Res<FixedActionState>, mut ticks: ResMut<ChargeTicks>| {
                ticks.0.push((time.tick(), input.just_pressed("charge")));
            },
        )
        .unwrap();
    charge_partially(&mut app);
    app.update_with_delta(STEP * 3).unwrap();
    assert_eq!(
        app.world().resource::<ChargeTicks>().0,
        [(1, false), (2, false), (3, true), (4, false)]
    );
}

fn mouse_motion_app() -> App {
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

    app
}

#[test]
fn large_motion_preserves_direction_within_and_between_display_frames() {
    let mut app = mouse_motion_app();
    for y in [f32::MAX, 0.] {
        for delta in [Vec2::new(f32::MAX, y), Vec2::new(f32::MAX, 0.)] {
            app.world_mut()
                .unwrap()
                .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
                    pointer: InputPointerId::PRIMARY,
                    delta,
                }))
                .unwrap();
        }
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    app.step_fixed(STEP).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    assert!(
        fixed
            .axis_2d("look")
            .abs_diff_eq(Vec2::new(4., 1.).normalize(), 1e-6)
    );
    fixed.snapshot().validate().unwrap();
}

#[test]
fn paused_dual_axis_relative_motion_coalesces_without_overflow() {
    let mut app = mouse_motion_app();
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

#[test]
fn exact_buffer_deadline_ages_before_recording_each_tick() {
    let mut app = fixture();
    app.insert_resource(ActionBuffer::default().with_window("jump", STEP * 5))
        .unwrap();
    let remaining = |app: &App| {
        app.world()
            .resource::<ActionBuffer>()
            .snapshot()
            .presses()
            .next()
            .map(|p| p.2)
    };
    send(
        &mut app,
        InputSeatId::PRIMARY,
        KeyCode::Space,
        ButtonTransitionPhase::Pressed,
    );
    assert_eq!(
        app.update_with_delta(Duration::ZERO)
            .unwrap()
            .status
            .fixed_steps,
        0
    );
    assert_eq!(remaining(&app), None);
    app.step_fixed(STEP).unwrap();
    assert_eq!(remaining(&app), Some(STEP * 5));
    assert_eq!(
        app.update_with_delta(STEP * 4).unwrap().status.fixed_steps,
        4
    );
    assert_eq!(remaining(&app), Some(STEP));
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.)
        .unwrap();
    assert_eq!(
        app.update_with_delta(STEP * 10).unwrap().status.fixed_steps,
        0
    );
    assert_eq!(remaining(&app), Some(STEP));
    app.step_fixed(STEP).unwrap();
    assert_eq!(remaining(&app), None);
}
#[test]
fn exact_pause_discard_is_published_before_the_next_press() {
    for policy in [PausePolicy::Discard, PausePolicy::Freeze] {
        let mut app = charging_app(policy, SimClock::Real);
        charge_partially(&mut app);
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        app.update_with_delta(STEP * 8).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<ActionBuffer>()
                .snapshot()
                .presses()
                .next()
                .map(|p| p.2),
            (policy == PausePolicy::Freeze).then_some(STEP)
        );
    }
}
