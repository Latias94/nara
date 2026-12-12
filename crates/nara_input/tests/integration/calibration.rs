use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedTime, FrameCleanup, FrameIntent, RuntimeControl,
    RuntimeControlRequestResult, RuntimeInstance,
};
use nara_core::Vec2;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, ScheduleLabel, World};
use nara_input::{
    ActionBinding, ActionId, ActionMap, ActionMaps, ActionState, AxisDeadZone, AxisValue,
    CalibratedInput, DeadZoneShape, DeviceCalibrationKey, DeviceCalibrationProfile,
    DeviceCalibrations, GamepadAxis, GamepadInputKind, InputDeviceKind, InputEdge, InputEdgeKind,
    InputPlugin, InputPointerId, InputSeatId, InputSet, MouseAxis, PointerCalibration,
    PointerState, StickCalibration, StickCalibrationSession, TriggerCalibration,
};

#[test]
fn stick_calibration_shapes_drift_curve_inversion_and_nan_safety() {
    let base = StickCalibration {
        inner_deadzone: 0.2,
        outer_deadzone: 0.9,
        curve: 1.0,
        shape: DeadZoneShape::Radial,
        center_bias: Vec2::new(0.1, -0.05),
        sensitivity: 1.0,
        invert_x: false,
        invert_y: false,
    };

    // Sample right at drifted neutral yields zero; NaN/Inf yield zero.
    assert_eq!(base.apply(Vec2::new(0.1, -0.05)), Vec2::ZERO);
    assert_eq!(base.apply(Vec2::new(f32::NAN, 0.5)), Vec2::ZERO);
    assert_eq!(base.apply(Vec2::new(f32::INFINITY, 0.0)), Vec2::ZERO);

    // Radial deadzone preserves unit-disk bound and direction.
    let radial_mid = base.apply(Vec2::new(0.65, -0.05));
    assert!(
        radial_mid.x > 0.4 && radial_mid.y.abs() < 1e-5,
        "{radial_mid}"
    );
    let radial_max = base.apply(Vec2::new(1.0, 1.0));
    assert!(radial_max.length() <= 1.0 + 1e-5, "{radial_max}");

    // Axial applies deadzone per-axis independently (allows corner (1, 1)).
    let axial = StickCalibration {
        shape: DeadZoneShape::Axial,
        center_bias: Vec2::ZERO,
        ..base
    };
    let axial_only_x = axial.apply(Vec2::new(0.55, 0.15));
    assert!(
        axial_only_x.x > 0.4 && axial_only_x.y == 0.0,
        "{axial_only_x}"
    );
    let axial_corner = axial.apply(Vec2::new(0.95, 0.95));
    assert!((axial_corner.x - 1.0).abs() < 1e-5 && (axial_corner.y - 1.0).abs() < 1e-5);

    // ScaledRadial and CrossAxial suppress minor axis near cardinals and stay in unit disk.
    let scaled = StickCalibration {
        shape: DeadZoneShape::ScaledRadial,
        center_bias: Vec2::ZERO,
        ..base
    };
    let cross = StickCalibration {
        shape: DeadZoneShape::CrossAxial {
            axial_threshold: 0.25,
        },
        center_bias: Vec2::ZERO,
        ..base
    };
    let minor_suppressed = cross.apply(Vec2::new(0.7, 0.1));
    assert!(
        minor_suppressed.x > 0.5 && minor_suppressed.y == 0.0,
        "{minor_suppressed}"
    );
    assert!(scaled.apply(Vec2::new(0.95, 0.95)).length() <= 1.0 + 1e-5);

    // Inversion + curve + sensitivity clamp.
    let curved = StickCalibration {
        inner_deadzone: 0.1,
        outer_deadzone: 1.0,
        curve: 2.0,
        sensitivity: 1.5,
        invert_x: true,
        invert_y: true,
        center_bias: Vec2::ZERO,
        shape: DeadZoneShape::Radial,
    };
    let out = curved.apply(Vec2::new(0.55, 0.0));
    assert!(out.x < 0.0 && out.x.abs() < 0.5, "{out}");

    // Center bias clamps to [-0.4, 0.4].
    let clamped = StickCalibration {
        center_bias: Vec2::new(0.9, -0.8),
        ..Default::default()
    }
    .validated()
    .unwrap();
    assert_eq!(clamped.center_bias, Vec2::new(0.4, -0.4));
    assert!(
        StickCalibration {
            inner_deadzone: 0.8,
            outer_deadzone: 0.5,
            ..Default::default()
        }
        .validated()
        .is_err()
    );
}

#[test]
fn trigger_and_pointer_calibration_validate_and_scale_deterministically() {
    let trigger = TriggerCalibration {
        threshold: 0.1,
        ceiling: 0.9,
        curve: 2.0,
    };
    assert_eq!(trigger.apply(0.05), 0.0);
    assert!((trigger.apply(0.5) - 0.25).abs() < 1e-5);
    assert_eq!(trigger.apply(0.95), 1.0);
    assert_eq!(trigger.apply(f32::NAN), 0.0);

    let pointer = PointerCalibration {
        sensitivity: Vec2::new(2.0, 0.5),
        invert_x: false,
        invert_y: true,
        acceleration: 0.01,
        max_multiplier: 3.0,
    };
    let base = pointer.apply_delta(Vec2::new(10.0, 4.0), 0.0);
    assert_eq!(base, Vec2::new(20.0, -2.0));
    let fast = pointer.apply_delta(Vec2::new(100.0, 0.0), 0.01);
    assert!((fast.x - 600.0).abs() < 1e-3, "capped at 3x: {fast}");
    assert_eq!(
        pointer.apply_delta(Vec2::new(f32::NAN, 1.0), 0.016),
        Vec2::ZERO
    );
}

#[test]
fn stick_calibration_session_estimates_drift_deadzone_and_range() {
    let mut session = StickCalibrationSession::new();
    assert_eq!(session.neutral_sample_count(), 0);
    assert_eq!(session.range_sample_count(), 0);
    assert!(session.finish().is_err());

    // Record drifted neutral cluster around (0.08, -0.06) with +-0.02 jitter.
    for (dx, dy) in [
        (0.0, 0.0),
        (0.02, 0.01),
        (-0.02, -0.01),
        (0.01, -0.02),
        (-0.01, 0.02),
        (0.015, 0.015),
        (-0.015, -0.015),
        (0.0, 0.01),
    ] {
        session.record_neutral(Vec2::new(0.08 + dx, -0.06 + dy));
    }
    // Record circular outer sweep reaching ~0.88 effective radius around the drifted center.
    for step in 0..16 {
        let angle = (step as f32) * std::f32::consts::TAU / 16.0;
        session.record_range(Vec2::new(
            (0.08 + angle.cos() * 0.85).clamp(-1.0, 1.0),
            (-0.06 + angle.sin() * 0.85).clamp(-1.0, 1.0),
        ));
    }
    let cal = session.finish().unwrap();
    assert!((cal.center_bias.x - 0.08).abs() < 0.02, "{cal:?}");
    assert!((cal.center_bias.y + 0.06).abs() < 0.02, "{cal:?}");
    assert!(
        cal.inner_deadzone >= 0.02 && cal.inner_deadzone < 0.25,
        "{cal:?}"
    );
    assert!(
        cal.outer_deadzone > 0.7 && cal.outer_deadzone <= 1.0,
        "{cal:?}"
    );
    // Neutral jitter samples are absorbed to zero.
    assert_eq!(cal.apply(Vec2::new(0.09, -0.05)), Vec2::ZERO);
}

#[test]
fn device_calibrations_precedence_and_v1_serde_roundtrip() {
    let mut cals = DeviceCalibrations::default();
    let seat = InputSeatId::PRIMARY;
    let mut default_pad = DeviceCalibrationProfile::default();
    default_pad.left_stick.inner_deadzone = 0.10;
    let mut seat_profile = DeviceCalibrationProfile::default();
    seat_profile.left_stick.inner_deadzone = 0.20;
    let mut token_profile = DeviceCalibrationProfile::default();
    token_profile.left_stick.inner_deadzone = 0.30;

    cals.set(DeviceCalibrationKey::DefaultGamepad, default_pad)
        .unwrap();
    assert_eq!(
        cals.resolve_for_seat(seat, InputDeviceKind::Gamepad(42))
            .unwrap()
            .left_stick
            .inner_deadzone,
        0.10
    );
    cals.set(DeviceCalibrationKey::Seat(seat), seat_profile)
        .unwrap();
    assert_eq!(
        cals.resolve_for_seat(seat, InputDeviceKind::Gamepad(42))
            .unwrap()
            .left_stick
            .inner_deadzone,
        0.20
    );
    cals.set(DeviceCalibrationKey::DeviceToken(42), token_profile)
        .unwrap();
    assert_eq!(
        cals.resolve_for_seat(seat, InputDeviceKind::Gamepad(42))
            .unwrap()
            .left_stick
            .inner_deadzone,
        0.30
    );
    assert_eq!(
        cals.resolve_for_seat(seat, InputDeviceKind::Gamepad(99))
            .unwrap()
            .left_stick
            .inner_deadzone,
        0.20
    );

    #[cfg(feature = "serde")]
    {
        // Ephemeral session-scoped DeviceToken keys must be rejected by persisted v1 serialization.
        assert!(ron::to_string(&cals).is_err());

        cals.remove(DeviceCalibrationKey::DeviceToken(42));
        let ron_text = ron::to_string(&cals).unwrap();
        let decoded: DeviceCalibrations = ron::from_str(&ron_text).unwrap();
        assert_eq!(decoded, cals);

        let wrong_version = ron_text.replacen("version:1", "version:2", 1);
        assert!(ron::from_str::<DeviceCalibrations>(&wrong_version).is_err());
    }
}

#[derive(Default, Resource)]
struct ObservedFrame {
    raw_delta: Vec2,
    move_x: f32,
    look_x: f32,
}

#[test]
fn custom_system_can_remap_calibrated_input_before_actions_resolve() {
    fn remap(mut input: ResMut<CalibratedInput>, actions: Res<ActionState>) {
        assert_eq!(actions.axis("look_x"), 0.0);
        input.map_mouse_motion(|seat, delta| {
            assert_eq!(seat, InputSeatId::PRIMARY);
            assert_eq!(delta, Vec2::new(-0.5, 0.125));
            delta * -0.5
        });
    }

    fn setup(schedule: impl ScheduleLabel) -> App {
        let mut app = App::new();
        let map = ActionMap::from_bindings([ActionBinding::mouse_motion_axis(
            ActionId::new("look_x").unwrap(),
            MouseAxis::X,
        )])
        .unwrap();
        app.add_plugin(InputPlugin).unwrap();
        app.insert_resource(ActionMaps::new(map)).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<DeviceCalibrations>()
            .set(
                DeviceCalibrationKey::DefaultPointer,
                DeviceCalibrationProfile {
                    pointer: PointerCalibration {
                        sensitivity: Vec2::new(2.0, 1.0),
                        invert_x: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        world
            .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(0.25, 0.125),
            }))
            .unwrap();
        app.add_systems(
            schedule,
            remap
                .after(InputSet::CalibrateInput)
                .before(InputSet::ResolveActions),
        )
        .unwrap();
        app
    }

    fn assert_resolved(world: &World) {
        assert_eq!(world.resource::<ActionState>().axis("look_x"), 0.25);
    }

    let mut frame = setup(CoreStage::PreUpdate);
    frame.update_with_delta(Duration::ZERO).unwrap();
    assert_resolved(frame.world());

    let mut exact = setup(FrameIntent);
    exact.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_resolved(exact.world());

    let mut paused = RuntimeInstance::start(setup(FrameCleanup)).unwrap();
    assert!(matches!(
        paused.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    paused.drive(Duration::ZERO).unwrap();
    assert_resolved(paused.world());
}

#[test]
fn three_layer_pipeline_calibrates_actions_while_preserving_raw_layer1_state() {
    let move_x = ActionId::new("move_x").unwrap();
    let look_x = ActionId::new("look_x").unwrap();
    let map = ActionMap::from_bindings([
        ActionBinding::gamepad_axis(move_x, GamepadAxis::LeftStickX, AxisDeadZone::NONE, false),
        ActionBinding::mouse_motion_axis(look_x, MouseAxis::X),
    ])
    .unwrap();

    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.init_resource::<ObservedFrame>().unwrap();
    app.add_systems(
        CoreStage::Update,
        |pointer: Res<PointerState>, actions: Res<ActionState>, mut obs: ResMut<ObservedFrame>| {
            obs.raw_delta = pointer.raw_delta();
            obs.move_x = actions.axis("move_x");
            obs.look_x = actions.axis("look_x");
        },
    )
    .unwrap();

    let pad_profile = DeviceCalibrationProfile {
        left_stick: StickCalibration {
            inner_deadzone: 0.15,
            outer_deadzone: 1.0,
            curve: 1.0,
            shape: DeadZoneShape::Axial,
            center_bias: Vec2::new(0.2, 0.0),
            sensitivity: 1.0,
            invert_x: true,
            invert_y: false,
        },
        ..Default::default()
    };
    let ptr_profile = DeviceCalibrationProfile {
        pointer: PointerCalibration {
            sensitivity: Vec2::new(2.0, 1.0),
            invert_x: true,
            invert_y: false,
            acceleration: 0.0,
            max_multiplier: 1.0,
        },
        ..Default::default()
    };
    {
        let mut cals = app
            .world_mut()
            .unwrap()
            .resource_mut::<DeviceCalibrations>();
        cals.set(DeviceCalibrationKey::DeviceToken(7), pad_profile)
            .unwrap();
        cals.set(DeviceCalibrationKey::DefaultPointer, ptr_profile)
            .unwrap();
    }

    // Push raw gamepad stick X = 0.6 (Layer 1) and mouse motion.
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::Gamepad {
            gamepad: 7,
            kind: GamepadInputKind::Axis {
                axis: GamepadAxis::LeftStickX,
                value: AxisValue::new(0.6).unwrap(),
            },
        }));
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: InputPointerId::PRIMARY,
            delta: Vec2::new(0.25, -0.1),
        }));
    app.update_with_delta(Duration::from_millis(16)).unwrap();

    let obs = app.world().resource::<ObservedFrame>();
    // Layer 1 raw pointer motion remains completely unmodified.
    assert_eq!(obs.raw_delta, Vec2::new(0.25, -0.1));
    // Layer 3 ActionState receives calibrated, inverted, drift-compensated negative X!
    assert!(
        obs.move_x < -0.35 && obs.move_x > -0.65,
        "expected calibrated inverted stick action, got {}",
        obs.move_x
    );
    // Layer 3 relative mouse action receives calibrated (2x, inverted) delta = -0.5!
    assert!(
        (obs.look_x - (-0.5)).abs() < 1e-4,
        "expected calibrated inverted pointer action -0.5, got {}",
        obs.look_x
    );

    // Large calibrated deltas clamp cleanly to the normalized AxisValue range [-1, 1].
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: InputPointerId::PRIMARY,
            delta: Vec2::new(5.0, 0.0),
        }));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let obs = app.world().resource::<ObservedFrame>();
    assert_eq!(obs.raw_delta, Vec2::new(5.0, 0.0));
    assert_eq!(obs.look_x, -1.0);
}

#[test]
fn consume_before_calibration_blocks_buttons_and_consumed_deadzone_stick_never_leaks() {
    use nara_input::{ButtonTransitionPhase, InputFrame, KeyCode};

    let fire = ActionId::new("fire").unwrap();
    let move_x = ActionId::new("move_x").unwrap();
    let move_y = ActionId::new("move_y").unwrap();
    let map = ActionMap::from_bindings([
        ActionBinding::key(fire, KeyCode::Space),
        ActionBinding::gamepad_axis(move_x, GamepadAxis::LeftStickX, AxisDeadZone::NONE, false),
        ActionBinding::gamepad_axis(move_y, GamepadAxis::LeftStickY, AxisDeadZone::NONE, false),
    ])
    .unwrap();

    #[derive(Default, Resource)]
    struct Seen {
        fired: bool,
        x: f32,
        y: f32,
    }

    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.init_resource::<Seen>().unwrap();
    // Custom router ordered `.before(InputSet::CalibrateInput)` in PreUpdate consumes Space and
    // LeftStickX, while leaving LeftStickY unconsumed.
    app.add_systems(
        CoreStage::PreUpdate,
        (|mut frame: ResMut<InputFrame>| {
            for index in 0..frame.edges().len() {
                match frame.edges()[index].kind {
                    InputEdgeKind::Key {
                        key: KeyCode::Space,
                        ..
                    }
                    | InputEdgeKind::Gamepad {
                        kind:
                            GamepadInputKind::Axis {
                                axis: GamepadAxis::LeftStickX,
                                ..
                            },
                        ..
                    } => {
                        assert!(frame.consume(index));
                    }
                    _ => {}
                }
            }
        })
        .before(InputSet::CalibrateInput),
    )
    .unwrap();
    app.add_systems(
        CoreStage::Update,
        |actions: Res<ActionState>, mut seen: ResMut<Seen>| {
            seen.fired = actions.pressed("fire");
            seen.x = actions.axis("move_x");
            seen.y = actions.axis("move_y");
        },
    )
    .unwrap();

    let pad_profile = DeviceCalibrationProfile {
        left_stick: StickCalibration {
            inner_deadzone: 0.4,
            outer_deadzone: 1.0,
            shape: DeadZoneShape::Radial,
            ..Default::default()
        },
        ..Default::default()
    };
    app.world_mut()
        .unwrap()
        .resource_mut::<DeviceCalibrations>()
        .set(DeviceCalibrationKey::DefaultGamepad, pad_profile)
        .unwrap();

    // Send Space (consumed before calibration), LeftStickX = 0.3 (consumed inside radial
    // deadzone), and LeftStickY = 0.6 (unconsumed).
    let world = app.world_mut().unwrap();
    world.write_message(InputEdge::primary(InputEdgeKind::Key {
        key: KeyCode::Space,
        phase: ButtonTransitionPhase::Pressed,
    }));
    world.write_message(InputEdge::primary(InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Axis {
            axis: GamepadAxis::LeftStickX,
            value: AxisValue::new(0.3).unwrap(),
        },
    }));
    world.write_message(InputEdge::primary(InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Axis {
            axis: GamepadAxis::LeftStickY,
            value: AxisValue::new(0.6).unwrap(),
        },
    }));
    app.update_with_delta(Duration::from_millis(16)).unwrap();

    let seen = app.world().resource::<Seen>();
    assert!(
        !seen.fired,
        "Space consumed before calibration must not trigger gameplay action"
    );
    assert_eq!(
        seen.x, 0.0,
        "consumed LeftStickX inside deadzone must never leak into gameplay when Y arrives"
    );
    assert!(
        seen.y > 0.25 && seen.y < 0.4,
        "unconsumed LeftStickY must still calibrate cleanly, got {}",
        seen.y
    );
}
