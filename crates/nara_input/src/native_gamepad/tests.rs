use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use super::*;
use crate::{ButtonInput, GamepadInput, GamepadRumble, InputPlugin, KeyCode};

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn reannounced_gilrs_route_starts_with_non_neutral_samples() {
    use crate::{AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadButton};
    use ::gilrs::{Axis, Button};

    let old = PRIMARY_ROUTE;
    let new = GamepadRoute::new(old.window, InputSeatId::new(1));
    let mut output = Messages::default();
    let snapshot = gilrs::snapshot_samples(
        |button| button == Button::South,
        |axis| match axis {
            Axis::LeftStickX => Some((0.25, false)),
            Axis::LeftStickY => Some((0.0, false)),
            Axis::LeftZ => Some((-1.0, true)),
            Axis::RightZ => Some((0.0, true)),
            _ => None,
        },
    );
    send(&mut output, old, 42, GamepadInputKind::Disconnected);
    announce_route(&mut output, new, 42, snapshot);
    let observed: Vec<_> = output.drain().map(|edge| (edge.seat, edge.kind)).collect();
    let event = |seat, kind| (seat, InputEdgeKind::Gamepad { gamepad: 42, kind });
    assert_eq!(
        observed,
        [
            event(old.seat, GamepadInputKind::Disconnected),
            event(new.seat, GamepadInputKind::Connected),
            event(
                new.seat,
                GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase: ButtonTransitionPhase::Pressed,
                }
            ),
            event(
                new.seat,
                GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    value: AxisValue::new(0.25).unwrap(),
                }
            ),
            event(
                new.seat,
                GamepadInputKind::Axis {
                    axis: GamepadAxis::RightZ,
                    value: AxisValue::new(0.5).unwrap(),
                }
            ),
        ]
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_analog_triggers_publish_zero_at_rest_and_keep_their_full_range() {
    use ::gilrs::{Axis, EventType};

    use crate::{AxisValue, GamepadAxis};

    let code = ::gilrs::Button::LeftTrigger.to_nec().unwrap();
    for (axis, mapped) in [
        (Axis::LeftZ, GamepadAxis::LeftZ),
        (Axis::RightZ, GamepadAxis::RightZ),
    ] {
        for (raw, expected) in [
            (-1.0, 0.0),
            (-127.0 / 128.0, 0.0),
            (-63.0 / 64.0, 1.0 / 128.0),
            (0.0, 0.5),
            (1.0, 1.0),
        ] {
            assert_eq!(
                gilrs::gamepad_sample(EventType::AxisChanged(axis, raw, code), true),
                Some(GamepadInputKind::Axis {
                    axis: mapped,
                    value: AxisValue::new(expected).unwrap(),
                })
            );
        }
        assert_eq!(
            gilrs::gamepad_sample(EventType::AxisChanged(axis, 0.0, code), false),
            Some(GamepadInputKind::Axis {
                axis: mapped,
                value: AxisValue::ZERO,
            })
        );
    }
}

#[test]
fn failed_native_start_keeps_keyboard_and_synthetic_gamepad_input() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = starts.clone();
    GamepadPlugin::process_owned(true)
        .install(&mut app, move |_| {
            observed_starts.fetch_add(1, Ordering::Relaxed);
            Err("simulated native initialization error".into())
        })
        .unwrap();
    assert_eq!(starts.load(Ordering::Relaxed), 0);

    let mut gamepads = app
        .world()
        .resource::<Messages<GamepadInput>>()
        .get_cursor();
    for (key, gamepad, exact) in [(KeyCode::Space, 42, false), (KeyCode::KeyA, 43, true)] {
        let world = app.world_mut().unwrap();
        world.write_message(InputEdge::primary(InputEdgeKind::Key {
            key,
            phase: crate::ButtonTransitionPhase::Pressed,
        }));
        world.write_message(InputEdge::primary(InputEdgeKind::Gamepad {
            gamepad,
            kind: GamepadInputKind::Connected,
        }));
        world.write_message(GamepadRumble::Stop {
            gamepad: Some(gamepad),
        });
        if exact {
            app.step_fixed(Duration::from_millis(16)).unwrap();
        } else {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        assert!(app.world().resource::<ButtonInput<KeyCode>>().pressed(key));
        assert!(
            gamepads
                .read(app.world().resource::<Messages<GamepadInput>>())
                .any(|input| input.gamepad == gamepad && input.kind == GamepadInputKind::Connected)
        );
        let devices = app.world().resource::<GamepadDevices>();
        assert!(!devices.is_available());
        assert!(devices.connected().is_empty());
    }
    assert_eq!(starts.load(Ordering::Relaxed), 1);
    assert!(app.finish().unwrap().is_empty());
}

#[cfg(windows)]
#[test]
#[ignore = "requires Windows Gaming Input on the host, with or without controllers"]
fn native_gilrs_initializes_and_closes_on_its_owner() {
    for plugin in [
        GamepadPlugin::default(),
        GamepadPlugin::process_owned(false),
        GamepadPlugin::process_owned(false),
    ] {
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        app.add_plugin(plugin).unwrap();
        let native = app
            .world()
            .get_non_send::<NativeGamepads>()
            .unwrap()
            .clone();
        let polls = || {
            native
                .0
                .borrow()
                .backend
                .as_ref()
                .map(|backend| backend.gilrs.counter())
        };
        assert_eq!(polls(), None);

        app.update_with_delta(Duration::ZERO).unwrap();
        let devices = app.world().resource::<GamepadDevices>();
        assert!(devices.is_available());
        assert!(
            devices
                .connected()
                .iter()
                .all(|device| !device.supports_rumble())
        );
        assert_eq!(polls(), Some(1));

        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(polls(), Some(2));

        assert!(app.finish().unwrap().is_empty());
        assert_eq!(polls(), None);
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an evdev gamepad that sends South press/release and then disconnects"]
fn native_evdev_preserves_button_edges_through_disconnect() {
    use std::time::Instant;

    use crate::{ButtonTransitionPhase, GamepadButton};

    let name = std::env::var("NARA_TEST_GAMEPAD_NAME").unwrap();
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let mut plugin = GamepadPlugin::process_owned(false);
    plugin.max_events_per_frame = 1;
    app.add_plugin(plugin).unwrap();
    let mut messages = app
        .world()
        .resource::<Messages<GamepadInput>>()
        .get_cursor();
    let deadline = Instant::now() + Duration::from_secs(12);
    let assigned_seat = InputSeatId::new(1);
    let mut selected = None;
    let mut routed = false;
    let mut observed = Vec::new();
    let mut delay = Duration::ZERO;
    while Instant::now() < deadline {
        std::thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = (delay + Duration::from_millis(1)).min(Duration::from_millis(2));
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let devices = app.world().resource::<GamepadDevices>();
        assert!(devices.is_available());
        if selected.is_none() {
            selected = devices
                .connected()
                .iter()
                .find(|device| device.name() == name)
                .map(|device| (device.id(), device.token()));
        }
        let Some((id, token)) = &selected else {
            continue;
        };
        let mut assign = false;
        for input in messages.read(app.world().resource::<Messages<GamepadInput>>()) {
            delay = Duration::ZERO;
            if *id != input.gamepad {
                continue;
            }
            assert_eq!(input.window, PRIMARY_ROUTE.window);
            match input.kind {
                GamepadInputKind::Connected if input.seat == assigned_seat => routed = true,
                GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase,
                } => {
                    match phase {
                        ButtonTransitionPhase::Pressed => {
                            if routed {
                                assert_eq!(input.seat, assigned_seat);
                            } else {
                                assert_eq!(input.seat, PRIMARY_ROUTE.seat);
                                assign = true;
                            }
                        }
                        ButtonTransitionPhase::Released => {
                            assert!(routed);
                            assert_eq!(input.seat, assigned_seat);
                        }
                    }
                    observed.push(phase);
                }
                GamepadInputKind::Disconnected if input.seat == assigned_seat => {
                    assert!(routed);
                    assert_eq!(
                        observed,
                        [
                            ButtonTransitionPhase::Pressed,
                            ButtonTransitionPhase::Pressed,
                            ButtonTransitionPhase::Released
                        ]
                    );
                    assert!(
                        app.world()
                            .resource::<GamepadDevices>()
                            .connected()
                            .iter()
                            .all(|device| device.id() != *id)
                    );
                    assert!(app.finish().unwrap().is_empty());
                    return;
                }
                _ => (),
            }
        }
        if assign {
            app.world_mut()
                .unwrap()
                .resource_mut::<GamepadDevices>()
                .assign(
                    token,
                    GamepadRoute::new(PRIMARY_ROUTE.window, assigned_seat),
                )
                .unwrap();
        }
    }
    panic!(
        "evdev gamepad {name:?} did not complete the sequence, ID {selected:?}, edges {observed:?}"
    );
}
