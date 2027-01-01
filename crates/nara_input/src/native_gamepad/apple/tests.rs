use super::mapping::{axis_event, button_event};
use super::*;

fn device(id: DeviceId) -> DeviceState {
    DeviceState {
        info: DeviceInfo {
            id,
            name: "Controller".into(),
            layout: crate::GamepadLayout::Generic,
            supports_rumble: false,
            hardware_deadzones: [0.0; 4],
        },
        input: InputState::default(),
    }
}

#[test]
fn a_short_press_keeps_both_edges_in_fifo_order() {
    let mut events = Events::new(2);
    let devices = [device(1)];
    events.seed_inventory([1].into_iter());
    let press = button_event(GamepadButton::South, true);
    let release = button_event(GamepadButton::South, false);
    events.push(BackendEvent::Input(1, press));
    events.push(BackendEvent::Input(1, release));

    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
    );
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn overflow_recovers_a_lost_disconnect_and_connect_in_order() {
    let mut events = Events::new(1);
    events.seed_inventory([1].into_iter());
    let mut devices = [device(2)];
    let press = button_event(GamepadButton::South, true);
    devices[0].input.apply(press);
    events.push(BackendEvent::Input(1, press));
    events.push(BackendEvent::Disconnected(1));
    events.push(BackendEvent::Connected(devices[0].info.clone()));
    events.push(BackendEvent::Input(2, press));

    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );
    assert!(matches!(
        events.next(devices.iter()),
        Some(BackendEvent::Disconnected(1))
    ));
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Connected(info)) if info.id == 2)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(2, kind)) if kind == press)
    );
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn axis_overflow_keeps_a_short_press_queued_in_order() {
    let mut events = Events::new(4);
    let mut devices = [device(1)];
    events.seed_inventory([1].into_iter());
    let final_axis = axis_event(GamepadAxis::LeftStickX, 0.4);
    for value in [0.1, 0.2, 0.3, 0.4] {
        let sample = axis_event(GamepadAxis::LeftStickX, value);
        devices[0].input.apply(sample);
        events.push(BackendEvent::Input(1, sample));
    }
    let press = button_event(GamepadButton::South, true);
    let release = button_event(GamepadButton::South, false);
    events.push(BackendEvent::Input(1, press));
    events.push(BackendEvent::Input(1, release));

    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == final_axis)
    );
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn axis_recovery_delivers_neutral_before_edges_from_later_polls() {
    let mut events = Events::new(2);
    let mut devices = [device(1)];
    events.seed_inventory([1].into_iter());
    let moving = axis_event(GamepadAxis::LeftStickX, 1.0);
    devices[0].input.apply(moving);
    events.push(BackendEvent::Input(1, moving));
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == moving)
    );

    let press = button_event(GamepadButton::South, true);
    let release = button_event(GamepadButton::South, false);
    devices[0].input.apply(press);
    events.push(BackendEvent::Input(1, press));
    for value in [0.75, 0.5, 0.0] {
        let sample = axis_event(GamepadAxis::LeftStickX, value);
        devices[0].input.apply(sample);
        events.push(BackendEvent::Input(1, sample));
    }
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );

    devices[0].input.apply(release);
    events.push(BackendEvent::Input(1, release));
    let neutral = axis_event(GamepadAxis::LeftStickX, 0.0);
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == neutral)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
    );
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn short_press_after_an_overflow_poll_keeps_both_edges() {
    let mut events = Events::new(2);
    let mut devices = [device(1)];
    events.seed_inventory([1].into_iter());
    let press = button_event(GamepadButton::South, true);
    let release = button_event(GamepadButton::South, false);
    for kind in [press, release, press] {
        devices[0].input.apply(kind);
        events.push(BackendEvent::Input(1, kind));
    }
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );

    let later_press = button_event(GamepadButton::East, true);
    let later_release = button_event(GamepadButton::East, false);
    for kind in [later_press, later_release] {
        devices[0].input.apply(kind);
        events.push(BackendEvent::Input(1, kind));
    }
    for expected in [release, press, later_press, later_release] {
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == expected)
        );
    }
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn recovery_keeps_held_buttons_and_delivers_releases_and_neutral_axes() {
    let mut events = Events::new(4);
    let mut devices = [device(1)];
    events.seed_inventory([1].into_iter());
    for kind in [
        button_event(GamepadButton::South, true),
        button_event(GamepadButton::East, true),
        axis_event(GamepadAxis::LeftStickX, 0.75),
    ] {
        devices[0].input.apply(kind);
        events.push(BackendEvent::Input(1, kind));
        assert!(
            matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, observed)) if observed == kind)
        );
    }

    let release = button_event(GamepadButton::East, false);
    let neutral = axis_event(GamepadAxis::LeftStickX, 0.0);
    devices[0].input.apply(release);
    devices[0].input.apply(neutral);
    events.loss = QueueLoss::Edges;
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == release)
    );

    let press = button_event(GamepadButton::East, true);
    devices[0].input.apply(press);
    events.push(BackendEvent::Input(1, press));
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == neutral)
    );
    assert!(
        matches!(events.next(devices.iter()), Some(BackendEvent::Input(1, kind)) if kind == press)
    );
    assert!(events.next(devices.iter()).is_none());
}

#[test]
fn waiting_device_restores_dpad_buttons_and_axes_on_admission() {
    use crate::native_gamepad::{GamepadDevices, InventoryState, admit_device};
    let mut devices = GamepadDevices {
        owner: Arc::new(()),
        devices: Vec::new(),
        state: InventoryState::Active,
        capacity_warned: false,
    };
    let config = GamepadPlugin {
        max_devices: 1,
        ..Default::default()
    };
    let mut next = 1;
    let mut waiting = device(2);
    let samples = [
        button_event(GamepadButton::DPadUp, true),
        axis_event(GamepadAxis::DPadX, -1.),
        axis_event(GamepadAxis::DPadY, 1.),
    ];
    for sample in samples {
        assert!(waiting.input.apply(sample));
    }
    let snapshot = |id| {
        assert_eq!(id, 2);
        waiting.input.changes_since(InputState::default())
    };
    admit_device(&mut devices, &config, &mut next, device(1).info, |_| []).unwrap();
    assert!(
        admit_device(
            &mut devices,
            &config,
            &mut next,
            waiting.info.clone(),
            snapshot
        )
        .unwrap()
        .is_none()
    );
    devices.devices.clear();
    let index = admit_device(&mut devices, &config, &mut next, waiting.info, snapshot)
        .unwrap()
        .unwrap();
    assert_eq!(devices.devices[index].active, samples);
    assert_eq!(devices.devices[index].id(), 2);
}
