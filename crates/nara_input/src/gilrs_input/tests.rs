use std::{sync::atomic::AtomicUsize, time::Duration};

use super::*;
use crate::{ButtonInput, GamepadInput, GamepadRumble, InputPlugin, KeyCode};

#[test]
fn failed_native_start_keeps_keyboard_and_synthetic_gamepad_input() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = starts.clone();
    GilrsInputPlugin::process_owned(true)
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
            phase: ButtonTransitionPhase::Pressed,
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
        let devices = app.world().resource::<GilrsDevices>();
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
    for _ in 0..2 {
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        app.add_plugin(GilrsInputPlugin::default()).unwrap();
        let native = app.world().get_non_send::<NativeGilrs>().unwrap().clone();
        let polls = || native.0.borrow().gilrs.as_ref().map(Gilrs::counter);
        assert_eq!(polls(), None);

        app.update_with_delta(Duration::ZERO).unwrap();
        let devices = app.world().resource::<GilrsDevices>();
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
