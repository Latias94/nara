use fret_core::SeatId;
use fret_core::{
    ActiveInputDevice, NavDirection,
    input::{HapticKind, KeyCode as FretKey, KeyStroke, Modifiers},
};
use nara_input::GamepadInputKind;
use nara_input::{
    ButtonTransitionPhase, GamepadButton, GamepadRumble, InputWindowId, MouseButton, MouseWheelUnit,
};
use nara_window::CursorIcon;

use super::*;

const WINDOW: WindowId = WindowId::new(7);
const INPUT_WINDOW: InputWindowId = InputWindowId::new(WINDOW.get());
const SEAT: InputSeatId = InputSeatId::new(9);
const POINT: Vec2 = Vec2::new(20.0, 15.0);

fn route_state() -> RouteState {
    let mut route = RouteState::default();
    route.reset(SEAT, true);
    route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(1, 1, 1))));
    route
}

fn edge(kind: InputEdgeKind) -> InputEdge {
    InputEdge::new(INPUT_WINDOW, SEAT, kind)
}

fn motion() -> InputEdgeKind {
    InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position: POINT,
    }
}

fn key(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}

fn paired_text(key: KeyCode, text: &str) -> InputEdge {
    edge(InputEdgeKind::Text(text.into()))
        .with_keyboard_context(KeyboardContext::TextFromPress(key))
}

fn touch(phase: TouchPhase) -> InputEdgeKind {
    InputEdgeKind::Touch {
        id: 11,
        phase,
        position: POINT,
        force: None,
    }
}

fn route_events(route: &mut RouteState, edge: &InputEdge) -> Vec<InputEvent> {
    let mut events = Vec::new();
    assert!(!route.route_edge(edge, false, None, |event, _| {
        events.push(event);
        (InputResponse::default(), FretCursor::Default)
    }));
    events
}

#[test]
fn loss_of_screen_geometry_retains_the_focused_keyboard_and_ime_route() {
    let mut route = route_state();
    let mut cancelled = Vec::new();
    route.invalidate_geometry(WINDOW, |event| cancelled.push(event));
    route.invalidate_geometry(WINDOW, |event| cancelled.push(event));
    assert!(matches!(
        cancelled.as_slice(),
        [InputEvent::PointerCancel {
            id: PointerId::Mouse
        }]
    ));
    assert!(route_events(&mut route, &edge(motion())).is_empty());
    assert!(matches!(
        route_events(
            &mut route,
            &edge(InputEdgeKind::Ime(ImeEventKind::Commit("text".into())))
        )
        .as_slice(),
        [InputEvent::TextCommit(_)]
    ));
    route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(2, 1, 1))));
    assert!(matches!(
        route_events(&mut route, &edge(motion())).as_slice(),
        [InputEvent::PointerMove { .. }]
    ));
}

#[test]
fn filters_device_edges_and_delivers_window_focus_in_order() {
    let mut route = route_state();
    let another_seat = InputSeatId::PRIMARY;
    assert!(
        route_events(
            &mut route,
            &InputEdge::new(INPUT_WINDOW, another_seat, motion())
        )
        .is_empty()
    );
    assert!(
        route_events(
            &mut route,
            &InputEdge::new(InputWindowId::PRIMARY, SEAT, motion())
        )
        .is_empty()
    );

    for focused in [false, true] {
        let focus = InputEdge::new(
            INPUT_WINDOW,
            another_seat,
            InputEdgeKind::Window(InputWindowEvent::Focused(focused)),
        );
        assert_eq!(
            route_events(&mut route, &focus),
            [InputEvent::WindowFocus(focused)]
        );
        assert_eq!(
            route_events(&mut route, &edge(motion())).len(),
            usize::from(focused)
        );
    }
    route.reset(another_seat, true);
    assert!(
        route_events(
            &mut route,
            &InputEdge::new(INPUT_WINDOW, another_seat, motion())
        )
        .is_empty()
    );
}

#[test]
fn geometry_changes_cancel_pointers_until_the_next_presentation() {
    for change in [
        InputWindowEvent::Resized {
            logical_size: POINT,
        },
        InputWindowEvent::ScaleFactorChanged { scale_factor: 2.0 },
    ] {
        let mut route = route_state();
        route_events(&mut route, &edge(motion()));
        route_events(&mut route, &edge(touch(TouchPhase::Started)));
        assert_eq!(
            route_events(&mut route, &edge(InputEdgeKind::Window(change))),
            [
                InputEvent::PointerCancel {
                    id: PointerId::Mouse
                },
                InputEvent::PointerCancel {
                    id: PointerId::Touch(11)
                },
            ]
        );
        assert_eq!(route.take_cursor(), Some(WindowCursorHint::Inherit));
        route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(1, 1, 1))));
        assert!(route_events(&mut route, &edge(motion())).is_empty());

        route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(2, 1, 1))));
        assert_eq!(route_events(&mut route, &edge(motion())).len(), 1);
        assert!(route_events(&mut route, &edge(touch(TouchPhase::Ended))).is_empty());
    }
}

#[test]
fn consumed_or_positionless_releases_cancel_only_their_own_capture() {
    let mut route = route_state();
    let owner = Some(PointerButton::Secondary);
    for (button, position, consumed, cancels) in [
        (MouseButton::Left, Some(POINT), true, false),
        (MouseButton::Middle, None, false, false),
        (MouseButton::Right, Some(POINT), true, true),
        (MouseButton::Right, None, false, true),
    ] {
        let release = edge(InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button,
            phase: Released,
            position,
        });
        let mut events = Vec::new();
        assert!(!route.route_edge(&release, consumed, owner, |event, _| {
            events.push(event);
            (InputResponse::default(), FretCursor::Default)
        }));
        assert_eq!(events.len(), usize::from(cancels));
        if cancels {
            assert_eq!(
                events,
                [InputEvent::PointerCancel {
                    id: PointerId::Mouse
                }]
            );
        }
    }

    route_events(&mut route, &edge(touch(TouchPhase::Started)));
    let mut cancelled = false;
    assert!(
        !route.route_edge(&edge(touch(TouchPhase::Ended)), true, owner, |event, _| {
            assert_eq!(
                event,
                InputEvent::PointerCancel {
                    id: PointerId::Touch(11)
                }
            );
            cancelled = true;
            (InputResponse::default(), FretCursor::Default)
        })
    );
    assert!(cancelled);
}

#[test]
fn motion_claimed_by_an_upper_overlay_leaves_the_previous_hover_once() {
    let mut route = route_state();
    route_events(&mut route, &edge(motion()));
    let mut events = Vec::new();
    for _ in 0..2 {
        assert!(!route.route_edge(&edge(motion()), true, None, |event, _| {
            events.push(event);
            (InputResponse::default(), FretCursor::Default)
        }));
    }
    assert_eq!(
        events,
        [InputEvent::PointerLeave {
            id: PointerId::Mouse
        }]
    );
    assert_eq!(route.take_cursor(), Some(WindowCursorHint::Inherit));
}

#[test]
fn paired_text_uses_the_press_decision_within_its_batch() {
    let mut route = route_state();
    let press = edge(key(KeyCode::KeyK, Pressed));
    let text = paired_text(KeyCode::KeyK, "k");
    route_events(&mut route, &press);
    assert!(route_events(&mut route, &text).is_empty());

    route_events(&mut route, &press);
    route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(1, 1, 1))));
    assert_eq!(
        route_events(&mut route, &text),
        [InputEvent::TextCommit("k".into())]
    );

    assert!(!route.route_edge(&press, true, None, |_, _| panic!("consumed key dispatched")));
    assert!(route_events(&mut route, &text).is_empty());

    assert!(route.route_edge(&press, false, None, |_, _| (
        InputResponse::default().with(|response| {
            response.accepts_text = true;
            response.consumed = true;
        }),
        FretCursor::Default,
    )));
    assert_eq!(
        route_events(&mut route, &text),
        [InputEvent::TextCommit("k".into())]
    );
}

#[test]
fn alt_graph_allows_text_without_masking_other_modifiers() {
    let mut route = route_state();
    let alt_graph =
        edge(key(KeyCode::AltRight, Pressed)).with_keyboard_context(KeyboardContext::AltGraph);
    route_events(&mut route, &alt_graph);
    let text = edge(InputEdgeKind::Text("ą\t\u{7}".into()));
    assert_eq!(
        route_events(&mut route, &text),
        [InputEvent::TextCommit("ą".into())]
    );

    route_events(&mut route, &edge(key(KeyCode::ControlLeft, Pressed)));
    assert!(route_events(&mut route, &text).is_empty());
    route_events(&mut route, &edge(key(KeyCode::ControlLeft, Released)));
    assert_eq!(
        route_events(&mut route, &edge(key(KeyCode::AltRight, Released))),
        [InputEvent::KeyUp {
            stroke: KeyStroke::logical(FretKey::Modifier, Modifiers::default()),
        }]
    );
}

#[test]
fn wheel_preserves_event_position_and_ime_uses_utf16_selection() {
    let mut route = route_state();
    for (unit, delta) in [
        (MouseWheelUnit::Pixels, [-1.0, 0.5]),
        (MouseWheelUnit::Lines, [-36.0, 18.0]),
    ] {
        let wheel = edge(InputEdgeKind::Wheel {
            pointer: InputPointerId::PRIMARY,
            delta: Vec2::new(1.0, -0.5),
            unit,
            phase: TouchPhase::Moved,
            position: Some(POINT),
        });
        assert_eq!(
            route_events(&mut route, &wheel),
            [InputEvent::Wheel {
                id: PointerId::Mouse,
                point: POINT.to_array(),
                delta,
                modifiers: Modifiers::default(),
            }]
        );
    }

    for (cursor, selection_utf16) in [
        (Some((5, 1)), Some(Utf16Range::new(1, 3))),
        (Some((2, 5)), None),
    ] {
        let text = "A🦊漢";
        let preedit = edge(InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: text.into(),
            cursor,
        }));
        assert_eq!(
            route_events(&mut route, &preedit),
            [InputEvent::ImePreedit {
                text: text.into(),
                selection_utf16,
            }]
        );
    }
    for cancel in [ImeEventKind::Commit(String::new()), ImeEventKind::Disabled] {
        assert_eq!(
            route_events(&mut route, &edge(InputEdgeKind::Ime(cancel))),
            [InputEvent::ImePreedit {
                text: "".into(),
                selection_utf16: None,
            }]
        );
    }
}

#[test]
fn all_fret_cursors_map_to_host_hint_layers() {
    use WindowCursorHint::{Fallback, Hide, Inherit, Override};
    let mut route = route_state();
    for (cursor, hint) in [
        (FretCursor::Default, Inherit),
        (FretCursor::None, Hide),
        (FretCursor::Pointer, Fallback(CursorIcon::Pointer)),
        (FretCursor::Text, Override(CursorIcon::Text)),
        (FretCursor::Crosshair, Override(CursorIcon::Crosshair)),
        (FretCursor::Grab, Override(CursorIcon::Grab)),
        (FretCursor::Grabbing, Override(CursorIcon::Grabbing)),
        (FretCursor::EwResize, Override(CursorIcon::EwResize)),
        (FretCursor::NsResize, Override(CursorIcon::NsResize)),
        (FretCursor::NeswResize, Override(CursorIcon::NeswResize)),
        (FretCursor::NwseResize, Override(CursorIcon::NwseResize)),
        (FretCursor::ColResize, Override(CursorIcon::ColResize)),
        (FretCursor::RowResize, Override(CursorIcon::RowResize)),
        (FretCursor::Move, Override(CursorIcon::Move)),
        (FretCursor::NwResize, Override(CursorIcon::NwResize)),
        (FretCursor::NeResize, Override(CursorIcon::NeResize)),
        (FretCursor::SwResize, Override(CursorIcon::SwResize)),
        (FretCursor::SeResize, Override(CursorIcon::SeResize)),
        (FretCursor::NResize, Override(CursorIcon::NResize)),
        (FretCursor::SResize, Override(CursorIcon::SResize)),
        (FretCursor::EResize, Override(CursorIcon::EResize)),
        (FretCursor::WResize, Override(CursorIcon::WResize)),
        (FretCursor::Cell, Override(CursorIcon::Cell)),
        (FretCursor::Alias, Override(CursorIcon::Alias)),
        (FretCursor::NoDrop, Override(CursorIcon::NoDrop)),
        (FretCursor::ContextMenu, Override(CursorIcon::ContextMenu)),
        (FretCursor::AllScroll, Override(CursorIcon::AllScroll)),
        (FretCursor::NotAllowed, Override(CursorIcon::NotAllowed)),
        (FretCursor::Wait, Override(CursorIcon::Wait)),
        (FretCursor::Progress, Override(CursorIcon::Progress)),
        (FretCursor::Help, Override(CursorIcon::Help)),
        (FretCursor::Copy, Override(CursorIcon::Copy)),
        (FretCursor::ZoomIn, Override(CursorIcon::ZoomIn)),
        (FretCursor::ZoomOut, Override(CursorIcon::ZoomOut)),
    ] {
        route.route_edge(&edge(motion()), false, None, |_, _| {
            (InputResponse::default(), cursor)
        });
        assert_eq!(route.take_cursor(), Some(hint));
        assert_eq!(route.take_cursor(), None);
    }
}

#[test]
fn gamepad_press_carries_its_device_for_targeted_haptics() {
    let mut route = NavigationRoute::new(WINDOW, SEAT);
    let maps = nara_input::ActionMaps::default();
    let sample = |button: GamepadButton| {
        maps.evaluator()
            .navigation_button(SEAT, nara_input::InputBinding::GamepadButton(button.code()))
            .map(nara_input::NavigationSample::Button)
    };
    let gamepad = 91;
    let button_edge = |button, phase| {
        edge(InputEdgeKind::Gamepad {
            gamepad,
            kind: GamepadInputKind::Button { button, phase },
        })
    };
    let device = ActiveInputDevice::Gamepad;
    let seat = SeatId(SEAT.get());
    for (button, expected) in [
        (
            GamepadButton::DPadRight,
            InputEvent::Navigate {
                direction: NavDirection::Right,
                device,
                seat,
            },
        ),
        (GamepadButton::South, InputEvent::Confirm { device, seat }),
        (GamepadButton::East, InputEvent::Cancel { device, seat }),
    ] {
        assert!(route.route_edge(
            crate::input_route::NavigationInput {
                edge: &button_edge(button, Pressed),
                consumed: false,
                sample: sample(button),
                editing: false,
                now: Duration::ZERO,
                settings: Default::default()
            },
            |event, source| {
                assert_eq!(event, expected);
                assert_eq!(
                    source.and_then(|id| haptic_pulse(id, HapticKind::Light)),
                    Some(GamepadRumble::Pulse {
                        gamepad: Some(gamepad),
                        strong: 0.0,
                        weak: 0.25,
                        duration: Duration::from_millis(60),
                    })
                );
                (
                    InputResponse::default().with(|response| {
                        response.consumed = true;
                    }),
                    None,
                )
            }
        ));
        assert!(!route.route_edge(
            crate::input_route::NavigationInput {
                edge: &button_edge(button, Released),
                consumed: false,
                sample: None,
                editing: false,
                now: Duration::ZERO,
                settings: Default::default()
            },
            |_, _| panic!()
        ));
    }
    assert!(!route.route_edge(
        crate::input_route::NavigationInput {
            edge: &button_edge(GamepadButton::West, Pressed),
            consumed: false,
            sample: sample(GamepadButton::West),
            editing: false,
            now: Duration::ZERO,
            settings: Default::default()
        },
        |_, _| panic!()
    ));
    assert_eq!(haptic_pulse(gamepad, HapticKind::None), None);
}

#[test]
fn lock_modifiers_toggle_once_per_press_and_survive_blur() {
    let mut state = ModifierState::default();
    assert!(state.update(KeyCode::CapsLock, Pressed, false, false));
    assert!(state.update(KeyCode::CapsLock, Pressed, false, false));
    assert!(state.update(KeyCode::NumLock, Pressed, false, false));
    state.clear_held();
    assert!(state.current().caps_lock);
    assert!(state.current().num_lock);
    assert!(state.update(KeyCode::CapsLock, Pressed, false, false));
    assert!(!state.current().caps_lock);
}

#[test]
fn zero_extent_and_unbind_restore_input_on_fresh_presentation() {
    for resize in [true, false] {
        let mut route = route_state();
        route_events(
            &mut route,
            &edge(InputEdgeKind::Window(InputWindowEvent::SurfaceRetired)),
        );
        if resize {
            route_events(
                &mut route,
                &edge(InputEdgeKind::Window(InputWindowEvent::Resized {
                    logical_size: POINT,
                })),
            );
        }
        route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(1, 1, 1))));
        assert!(!route.restore_endpoint(true));
        assert!(route_events(&mut route, &edge(motion())).is_empty());
        route.begin_batch((WINDOW, Some(ScreenReceipt::fixture(2, 1, 1))));
        assert!(route.restore_endpoint(true));
        assert!(!route_events(&mut route, &edge(motion())).is_empty());
        assert!(!route_events(&mut route, &edge(key(KeyCode::Backspace, Pressed))).is_empty());
    }
}

#[test]
fn rebind_first_receipt_precedes_delayed_retirement_in_one_poll() {
    let mut route = route_state();
    let mut receipt = ScreenReceipt::fixture(2, 1, 1);
    receipt.native = Some(nara_window::WindowPresentationStamp {
        surface: nara_window::WindowSurfaceStamp::offscreen(WINDOW, 2, 1),
        gpu_epoch: std::num::NonZeroU64::MIN,
        frame_index: 2,
        presentation_sequence: 2,
        external_texture_revision: None,
    });
    route.begin_batch((WINDOW, Some(receipt)));
    let retired = edge(InputEdgeKind::Window(InputWindowEvent::SurfaceRetired))
        .with_correlation(nara_input::InputCorrelationId(1));
    route_events(&mut route, &retired);
    assert!(route.endpoint_available());
    assert!(!route_events(&mut route, &edge(motion())).is_empty());
    assert!(!route_events(&mut route, &edge(key(KeyCode::Backspace, Pressed))).is_empty());
}

#[test]
fn invalid_coordinates_leave_mouse_and_touch_history_intact() {
    let mut route = route_state();
    route_events(&mut route, &edge(motion()));
    route_events(&mut route, &edge(touch(TouchPhase::Started)));
    let pointer = InputPointerId::PRIMARY;
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let position = Vec2::new(bad, 1.);
        for kind in [
            InputEdgeKind::PointerMoved { pointer, position },
            InputEdgeKind::PointerButton {
                pointer,
                button: MouseButton::Left,
                phase: Pressed,
                position: Some(position),
            },
            InputEdgeKind::Wheel {
                pointer,
                position: Some(position),
                delta: Vec2::Y,
                unit: MouseWheelUnit::Lines,
                phase: TouchPhase::Moved,
            },
            InputEdgeKind::Wheel {
                pointer,
                position: Some(Vec2::ZERO),
                delta: position,
                unit: MouseWheelUnit::Pixels,
                phase: TouchPhase::Moved,
            },
        ] {
            assert!(route_events(&mut route, &edge(kind)).is_empty());
        }
        for phase in [TouchPhase::Started, TouchPhase::Moved, TouchPhase::Ended] {
            let event = edge(InputEdgeKind::Touch {
                id: 11,
                position,
                phase,
                force: None,
            });
            assert!(route_events(&mut route, &event).is_empty());
        }
        assert_eq!(route.mouse, Some(POINT));
        assert_eq!(route.touches.get(&11), Some(&POINT));
        // Coordinate-free TouchPhase::Cancelled must still release touch capture cleanly.
        let cancel = edge(InputEdgeKind::Touch {
            id: 11,
            position,
            phase: TouchPhase::Cancelled,
            force: None,
        });
        assert_eq!(
            route_events(&mut route, &cancel),
            vec![InputEvent::PointerCancel {
                id: PointerId::Touch(11)
            }]
        );
        assert!(route.touches.is_empty());
        // Restore active touch 11 for the next invalid-coordinate sample.
        let _ = route_events(
            &mut route,
            &edge(InputEdgeKind::Touch {
                id: 11,
                position: POINT,
                phase: TouchPhase::Started,
                force: None,
            }),
        );
        assert_eq!(route.touches.get(&11), Some(&POINT));
    }
}
