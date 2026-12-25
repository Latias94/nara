use super::*;
use GamepadAxis::{LeftStickX, LeftStickY};

#[test]
fn stick_enters_and_leaves_diagonals_with_hysteresis() {
    let mut stick = Stick::default();
    assert!(stick.update(LeftStickX, 0.8));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(!stick.update(LeftStickY, 0.35));
    assert!(stick.update(LeftStickY, 0.5));
    assert_eq!(stick.direction, Some(NavDirection::UpRight));
    assert!(!stick.update(LeftStickY, 0.3));
    assert!(stick.update(LeftStickY, 0.2));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(stick.update(LeftStickY, -0.6));
    assert_eq!(stick.direction, Some(NavDirection::DownRight));
    assert!(stick.update(LeftStickX, -0.8));
    assert_eq!(stick.direction, Some(NavDirection::DownLeft));
}

#[test]
fn repeat_threads_source_polarity_and_cancels_each_control_independently() {
    use nara_input::{AxisValue, InputWindowId};

    let window = WindowId::new(1);
    let input_window = InputWindowId::new(1);
    let seat = InputSeatId::PRIMARY;
    let settings = UiNavigationRepeatSettings {
        initial_delay: Duration::from_millis(40),
        repeat_interval: Duration::from_millis(20),
    };
    let mut route = NavigationRoute::new(window, seat);
    let kb_owner = UiId(1);
    let pad_owner = UiId(2);
    let stick_owner = UiId(3);
    let consume = || {
        let mut response = InputResponse::default();
        response.consumed = true;
        response
    };

    assert!(route.route_edge(
        &InputEdge::new(
            input_window,
            seat,
            InputEdgeKind::Key {
                key: KeyCode::ArrowDown,
                phase: Pressed,
            },
        ),
        false,
        Duration::ZERO,
        settings,
        |_, gamepad| {
            assert_eq!(gamepad, None);
            (consume(), Some(kb_owner))
        },
    ));
    assert!(route.route_edge(
        &InputEdge::new(
            input_window,
            seat,
            InputEdgeKind::Gamepad {
                gamepad: 7,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::DPadDown,
                    phase: Pressed,
                },
            },
        ),
        false,
        Duration::ZERO,
        settings,
        |_, gamepad| {
            assert_eq!(gamepad, Some(7));
            (consume(), Some(pad_owner))
        },
    ));
    assert!(route.route_edge(
        &InputEdge::new(
            input_window,
            seat,
            InputEdgeKind::Gamepad {
                gamepad: 9,
                kind: GamepadInputKind::Axis {
                    axis: LeftStickY,
                    value: AxisValue::new(-0.9).unwrap(),
                },
            },
        ),
        false,
        Duration::ZERO,
        settings,
        |_, gamepad| {
            assert_eq!(gamepad, Some(9));
            (consume(), Some(stick_owner))
        },
    ));

    // Before initial_delay: polarity is threaded even when no event fires yet.
    let mut seen = Vec::new();
    route.repeat(
        Duration::from_millis(10),
        settings,
        |owner, is_gamepad, event| {
            seen.push((owner, is_gamepad, event.is_some()));
            true
        },
    );
    assert_eq!(
        seen,
        vec![
            (kb_owner, false, false),
            (pad_owner, true, false),
            (stick_owner, true, false),
        ]
    );

    // At initial_delay: rejecting gamepad controls keeps keyboard repeat alive.
    let mut fired = Vec::new();
    route.repeat(
        Duration::from_millis(40),
        settings,
        |owner, is_gamepad, event| {
            if is_gamepad {
                return false;
            }
            fired.push((owner, is_gamepad, event.map(|(_, pad)| pad)));
            true
        },
    );
    assert_eq!(fired, vec![(kb_owner, false, Some(None))]);

    // Next repeat interval: only keyboard remains held.
    fired.clear();
    route.repeat(
        Duration::from_millis(60),
        settings,
        |owner, is_gamepad, event| {
            fired.push((owner, is_gamepad, event.map(|(_, pad)| pad)));
            true
        },
    );
    assert_eq!(fired, vec![(kb_owner, false, Some(None))]);
}
