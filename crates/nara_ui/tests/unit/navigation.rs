use super::*;
use nara_input::GamepadAxis::LeftStickY;

#[test]
fn stick_enters_and_leaves_diagonals_with_hysteresis() {
    let mut stick = Stick::default();
    assert!(stick.update_vector(Vec2::new(0.8, 0.)));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(!stick.update_vector(Vec2::new(0.8, 0.35)));
    assert!(stick.update_vector(Vec2::new(0.8, 0.5)));
    assert_eq!(stick.direction, Some(NavDirection::UpRight));
    assert!(!stick.update_vector(Vec2::new(0.8, 0.3)));
    assert!(stick.update_vector(Vec2::new(0.8, 0.2)));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(stick.update_vector(Vec2::new(0.8, -0.6)));
    assert_eq!(stick.direction, Some(NavDirection::DownRight));
    assert!(stick.update_vector(Vec2::new(-0.8, -0.6)));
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
        crate::input_route::NavigationInput {
            edge: &InputEdge::new(
                input_window,
                seat,
                InputEdgeKind::Key {
                    key: KeyCode::ArrowDown,
                    phase: Pressed,
                },
            ),
            consumed: false,
            sample: Some(NavigationSample::Button(nara_input::NavigationAction::Down)),
            editing: false,
            now: Duration::ZERO,
            settings
        },
        |_, gamepad| {
            assert_eq!(gamepad, None);
            (consume(), Some(kb_owner))
        },
    ));
    assert!(route.route_edge(
        crate::input_route::NavigationInput {
            edge: &InputEdge::new(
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
            consumed: false,
            sample: Some(NavigationSample::Button(nara_input::NavigationAction::Down)),
            editing: false,
            now: Duration::ZERO,
            settings
        },
        |_, gamepad| {
            assert_eq!(gamepad, Some(7));
            (consume(), Some(pad_owner))
        },
    ));
    assert!(route.route_edge(
        crate::input_route::NavigationInput {
            edge: &InputEdge::new(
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
            consumed: false,
            sample: Some(NavigationSample::Vector(Vec2::new(0., -0.9))),
            editing: false,
            now: Duration::ZERO,
            settings
        },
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

#[test]
fn exact_stick_enter_release_and_long_frame_repeat() {
    let mut stick = Stick::default();
    assert!(!stick.update_vector(Vec2::new(0.549, 0.)));
    assert!(stick.update_vector(Vec2::new(0.55, 0.)));
    assert!(!stick.update_vector(Vec2::new(0.40, 0.)));
    assert!(stick.update_vector(Vec2::new(0.399, 0.)));
    assert_eq!(stick.direction, None);
    let mut route = NavigationRoute::new(WindowId::new(1), InputSeatId::new(3));
    let settings = UiNavigationRepeatSettings::default();
    let edge = InputEdge::new(
        nara_input::InputWindowId::PRIMARY,
        InputSeatId::new(3),
        InputEdgeKind::Key {
            key: KeyCode::KeyJ,
            phase: Pressed,
        },
    );
    assert!(route.route_edge(
        crate::input_route::NavigationInput {
            edge: &edge,
            consumed: false,
            sample: Some(NavigationSample::Button(nara_input::NavigationAction::Down)),
            editing: false,
            now: Duration::ZERO,
            settings
        },
        |event, _| {
            assert!(matches!(
                event,
                InputEvent::Navigate {
                    seat: SeatId(3),
                    device: ActiveInputDevice::Keyboard,
                    direction: NavDirection::Down
                }
            ));
            let mut response = InputResponse::default();
            response.consumed = true;
            (response, Some(UiId(1)))
        }
    ));
    for (ms, expected) in [(399, 0), (400, 1), (479, 0), (480, 1), (2500, 1), (2501, 0)] {
        let mut events = 0;
        route.repeat(Duration::from_millis(ms), settings, |_, _, event| {
            events += usize::from(event.is_some());
            true
        });
        assert_eq!(events, expected);
    }
}

#[test]
fn nonfinite_stick_samples_release_repeat_and_allow_reengagement() {
    let mut route = NavigationRoute::new(WindowId::PRIMARY, InputSeatId::PRIMARY);
    let edge = InputEdge::new(
        nara_input::InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputEdgeKind::Gamepad {
            gamepad: 9,
            kind: GamepadInputKind::Axis {
                axis: LeftStickY,
                value: nara_input::AxisValue::new(0.9).unwrap(),
            },
        },
    );
    let settings = UiNavigationRepeatSettings::default();
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for vector in [Vec2::Y, Vec2::new(bad, 1.), Vec2::new(0., bad)] {
            let mut fired = false;
            route.route_edge(
                NavigationInput {
                    edge: &edge,
                    consumed: false,
                    sample: Some(NavigationSample::Vector(vector)),
                    editing: false,
                    now: Duration::ZERO,
                    settings,
                },
                |_, _| {
                    fired = true;
                    (InputResponse::default(), Some(UiId(1)))
                },
            );
            assert_eq!(fired, vector.is_finite());
        }
        assert_eq!(route.sticks[&9].axes, Vec2::ZERO);
        route.repeat(Duration::from_secs(5), settings, |_, _, _| {
            panic!("phantom repeat")
        });
    }
}
