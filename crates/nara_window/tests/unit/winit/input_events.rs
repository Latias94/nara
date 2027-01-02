use std::time::{Duration, Instant};

use crate::{Window, WindowPlugin, WindowSafeAreaInsets};
use nara_app::{App, CoreStage, RuntimeInstance, RuntimeState};
use nara_ecs::message::{Message, Messages};
use nara_ecs::{Res, ResMut, Resource};
use nara_input::{
    ButtonInput, ButtonTransitionPhase, ImeEvent, InputEdge, InputFrame, InputPlugin,
    InputWindowId, TextInput, TouchInput,
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{DeviceId, Force, RawKeyEvent, Touch},
    keyboard::{KeyCode as WinitKeyCode, PhysicalKey},
};

use super::*;
use crate::winit::{
    DEFAULT_NATIVE_RETIREMENT_BUDGET, NoPresentationDriver, WinitControlFlow, WinitShutdownState,
    pointer_lock::PointerLockState,
};

fn messages<T: Message + Clone>(app: &WinitApp) -> Vec<T> {
    app.runtime
        .world()
        .resource::<Messages<T>>()
        .get_cursor()
        .read(app.runtime.world().resource::<Messages<T>>())
        .cloned()
        .collect()
}

#[derive(Default, Resource)]
struct PointerObservations {
    edges: Vec<InputEdge>,
    just_released: bool,
}

#[test]
fn pointer_lock_handoff_preserves_drag_until_real_capture_loss() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    let token = app.window_input_state(window).lifecycle.capture().unwrap();
    let mut lock = PointerLockState::default();
    let request = lock.request(false).unwrap();
    assert_eq!(lock.pending(), Some(request));
    assert_eq!(lock.capture_lost(token, false, false), None);
    assert_eq!(lock.lock_changed(true, Some(token)), (None, false));
    assert_eq!(lock.capture_lost(token, false, true), None);
    assert_eq!(lock.settled(request, true), None);
    assert_eq!(
        app.window_input_state(window).lifecycle.capture(),
        Some(token)
    );
    assert!(
        app.window_input_state(window)
            .mouse
            .as_ref()
            .unwrap()
            .buttons
            .contains(&MouseButton::Left)
    );
    app.apply_mouse_release(window, token, MouseButton::Left)
        .unwrap();
    assert!(app.window_input_state(window).mouse.is_none());

    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    let token = app.window_input_state(window).lifecycle.capture().unwrap();
    assert_eq!(lock.capture_lost(token, true, true), Some(token));
    assert!(app.cancel_mouse_capture(window, token).unwrap());
    assert!(app.window_input_state(window).mouse.is_none());
}

#[test]
fn failed_pointer_lock_delivers_deferred_external_capture_loss() {
    let mut lifecycle = WindowInputLifecycle::new(WindowId::PRIMARY);
    lifecycle.set_focused(true);
    let token = lifecycle.begin_capture().unwrap();
    let mut lock = PointerLockState::default();
    assert_eq!(lock.capture_lost(token, false, false), Some(token));
    let request = lock.request(false).unwrap();
    assert_eq!(lock.capture_lost(token, false, false), None);
    assert_eq!(lock.settled(request, false), Some(token));
    assert_eq!(lock.pending(), None);
}

#[test]
fn late_pointer_lock_respects_release_and_ignores_stale_completions() {
    let mut lock = PointerLockState::default();
    let old = lock.request(false).unwrap();
    lock.release();
    assert!(!lock.begin_unlock(false, None)); // Another element may own the document lock.
    assert_eq!(lock.lock_changed(true, None), (None, false));
    assert!(lock.begin_unlock(true, None));
    assert_eq!(lock.lock_changed(false, None), (None, false));
    let fresh = lock.request(false).unwrap();
    assert_ne!(old, fresh);
    assert_eq!(lock.settled(old, true), None);
    assert_eq!(lock.pending(), Some(fresh));
    lock.release();
    assert_eq!(lock.settled(fresh, true), None);
    assert!(lock.begin_unlock(true, None));
    assert!(!lock.begin_unlock(false, None));
}

#[test]
fn pointer_unlock_cancels_the_handed_off_capture_and_allows_a_fresh_click() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    let token = app.window_input_state(window).lifecycle.capture().unwrap();
    let mut lock = PointerLockState::default();
    lock.request(false).unwrap();
    assert_eq!(lock.lock_changed(true, Some(token)), (None, false));
    assert_eq!(lock.capture_lost(token, false, false), None);
    let (lost, relock) = lock.lock_changed(false, Some(token));
    assert!(!relock); // Escape leaves the canvas unlocked.
    assert!(app.cancel_mouse_capture(window, lost.unwrap()).unwrap());
    app.run_frame_transition(Duration::ZERO);
    assert!(app.window_input_state(window).mouse.is_none());
    assert!(
        !app.runtime
            .world()
            .resource::<ButtonInput<MouseButton>>()
            .pressed(MouseButton::Left)
    );

    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    assert!(!app.cancel_mouse_capture(window, token).unwrap());
    assert!(app.window_input_state(window).mouse.is_some());
    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Released)
        .unwrap();
    assert!(app.window_input_state(window).mouse.is_none());
}

#[test]
fn cancelled_mouse_capture_suppresses_old_releases_but_allows_a_fresh_click() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    config.init_resource::<PointerObservations>().unwrap();
    config
        .add_systems(
            CoreStage::Update,
            |frame: Res<InputFrame>,
             buttons: Res<ButtonInput<MouseButton>>,
             mut seen: ResMut<PointerObservations>| {
                seen.edges = frame.edges().to_vec();
                seen.just_released = buttons.just_released(MouseButton::Left);
            },
        )
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Pressed,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    let old = app.window_input_state(window).lifecycle.capture().unwrap();
    app.handle_mapped_window_event(window, WinitWindowEvent::CursorLeft { device_id: device })
        .unwrap();
    assert_eq!(
        app.window_input_state(window).lifecycle.capture(),
        Some(old)
    );
    let mut lock = PointerLockState::default();
    lock.lock_changed(true, Some(old));
    assert!(lock.begin_unlock(true, Some(old)));
    assert!(app.cancel_pointer_capture(window).unwrap());
    assert!(!app.cancel_pointer_capture(window).unwrap());
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Released,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Pressed,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    let active = app.window_input_state(window).lifecycle.capture().unwrap();
    assert_ne!(old, active);
    let (lost, _) = lock.lock_changed(false, Some(active));
    assert_eq!(lost, Some(old));
    assert!(!app.cancel_mouse_capture(window, lost.unwrap()).unwrap());
    app.apply_mouse_release(window, old, MouseButton::Left)
        .unwrap();
    app.apply_mouse_release(WindowId::new(2), active, MouseButton::Left)
        .unwrap();
    assert_eq!(
        app.window_input_state(window).lifecycle.capture(),
        Some(active)
    );
    app.run_frame_transition(Duration::ZERO);
    let seen = app.runtime.world().resource::<PointerObservations>();
    assert_eq!(
        seen.edges
            .iter()
            .filter(|edge| matches!(edge.kind, InputEdgeKind::PointerCaptureLost { .. }))
            .count(),
        1
    );
    assert!(!seen.edges.iter().any(|edge| matches!(
        edge.kind,
        InputEdgeKind::PointerButton {
            phase: ButtonTransitionPhase::Released,
            ..
        }
    )));
    assert!(!seen.just_released);
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Released,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    assert!(app.window_input_state(window).lifecycle.capture().is_none());
    app.apply_mouse_release(window, active, MouseButton::Left)
        .unwrap();
    app.run_frame_transition(Duration::ZERO);
    let seen = app.runtime.world().resource::<PointerObservations>();
    assert_eq!(
        seen.edges
            .iter()
            .filter(|edge| matches!(
                edge.kind,
                InputEdgeKind::PointerButton {
                    phase: ButtonTransitionPhase::Released,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(seen.just_released);
}

#[test]
fn winit_keeps_ime_session_on_resize_and_cancels_reused_touch_contacts() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let first = WindowImeClient::allocate();
    let second = WindowImeClient::allocate();
    app.sync_ime_client(window, first).unwrap();
    let event = |phase| {
        WinitWindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            id: 3,
            phase,
            location: PhysicalPosition::new(8.0, 9.0),
            force: None,
        })
    };
    for sample in [
        WinitWindowEvent::Ime(Ime::Enabled),
        WinitWindowEvent::Ime(Ime::Preedit("a".into(), None)),
        event(WinitTouchPhase::Started),
    ] {
        app.handle_mapped_window_event(window, sample).unwrap();
    }
    app.cancel_pointer_capture(window).unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::Resized(PhysicalSize::new(640, 480)),
    )
    .unwrap();
    app.handle_mapped_window_event(window, WinitWindowEvent::Ime(Ime::Commit("kept".into())))
        .unwrap();
    app.handle_mapped_window_event(window, event(WinitTouchPhase::Started))
        .unwrap();
    app.handle_mapped_window_event(window, event(WinitTouchPhase::Ended))
        .unwrap();
    assert!(app.window_input_state(window).touches.is_empty());
    let old = app
        .window_input_state(window)
        .lifecycle
        .ime_focus()
        .unwrap()
        .next_composition()
        .unwrap();
    app.apply_tagged_ime(window, old, ImeEventKind::Enabled)
        .unwrap();
    app.sync_ime_client(window, second).unwrap();
    app.apply_tagged_ime(window, old, ImeEventKind::Commit("stale".into()))
        .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::Ime(Ime::Commit("stale native".into())),
    )
    .unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert_eq!(
        messages::<TextInput>(&app)
            .into_iter()
            .map(|event| event.text)
            .collect::<Vec<_>>(),
        ["kept"]
    );
    let touches = messages::<TouchInput>(&app);
    assert_eq!(
        touches.iter().map(|event| event.phase).collect::<Vec<_>>(),
        [
            TouchPhase::Started,
            TouchPhase::Cancelled,
            TouchPhase::Started,
            TouchPhase::Ended
        ]
    );
    assert_eq!(touches[0].id, touches[1].id);
    assert_eq!(touches[2].id, touches[3].id);
    assert_ne!(touches[0].id, touches[2].id);
}

#[test]
fn tagged_dom_text_only_reaches_the_current_ime_client() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    app.sync_ime_client(window, WindowImeClient::allocate())
        .unwrap();
    let previous = app
        .window_input_state(window)
        .lifecycle
        .ime_focus()
        .unwrap();
    app.sync_ime_client(window, WindowImeClient::allocate())
        .unwrap();
    let current = app
        .window_input_state(window)
        .lifecycle
        .ime_focus()
        .unwrap();
    app.apply_tagged_text(window, previous, "stale", None)
        .unwrap();
    app.apply_tagged_text(window, current, "current", Some(KeyCode::KeyA))
        .unwrap();
    app.apply_focus_driver_event(window, false).unwrap();
    app.apply_focus_driver_event(window, true).unwrap();
    app.apply_tagged_text(window, current, "pre-blur", None)
        .unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert_eq!(
        messages::<TextInput>(&app)
            .into_iter()
            .map(|event| event.text)
            .collect::<Vec<_>>(),
        ["current"]
    );
}

#[test]
fn touch_cancel_and_stale_completions_preserve_the_other_finger_and_reused_contact() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let device_id = DeviceId::dummy();
    let first = Touch {
        device_id,
        phase: WinitTouchPhase::Started,
        location: PhysicalPosition::new(8.0, 9.0),
        force: None,
        id: 3,
    };
    let second = Touch { id: 4, ..first };
    for touch in [first, second] {
        app.handle_mapped_window_event(window, WinitWindowEvent::Touch(touch))
            .unwrap();
    }
    let old = app.window_input_state(window).touches[&(device_id, first.id)].token;
    for touch in [
        Touch {
            phase: WinitTouchPhase::Cancelled,
            ..first
        },
        first,
    ] {
        app.handle_mapped_window_event(window, WinitWindowEvent::Touch(touch))
            .unwrap();
    }
    for phase in [
        WinitTouchPhase::Moved,
        WinitTouchPhase::Ended,
        WinitTouchPhase::Cancelled,
    ] {
        app.apply_touch_sample(
            window,
            Some(old),
            Touch {
                phase,
                location: PhysicalPosition::new(90.0, 90.0),
                ..first
            },
        )
        .unwrap();
    }
    for touch in [second, first] {
        for phase in [WinitTouchPhase::Moved, WinitTouchPhase::Ended] {
            app.handle_mapped_window_event(
                window,
                WinitWindowEvent::Touch(Touch {
                    phase,
                    location: PhysicalPosition::new(11.0, 12.0),
                    ..touch
                }),
            )
            .unwrap();
        }
    }
    app.run_frame_transition(Duration::ZERO);
    let touches = messages::<TouchInput>(&app);
    use TouchPhase::{Cancelled, Ended, Moved, Started};
    assert_eq!(
        touches.iter().map(|event| event.phase).collect::<Vec<_>>(),
        [
            Started, Started, Cancelled, Started, Moved, Ended, Moved, Ended
        ]
    );
    let [retired, other, reused] = [touches[0].id, touches[1].id, touches[3].id];
    assert_ne!(retired, other);
    assert_ne!(retired, reused);
    assert_ne!(other, reused);
    assert_eq!(touches[2].id, retired);
    assert!(touches[4..6].iter().all(|event| event.id == other));
    assert!(touches[6..].iter().all(|event| event.id == reused));
    assert!(
        touches[4..]
            .iter()
            .all(|event| event.position == Vec2::new(11.0, 12.0))
    );
}

#[test]
fn a1_deferred_ime_samples_cannot_cross_a_composition_or_focus_transition() {
    let first = WindowId::PRIMARY;
    let second = WindowId::new(2);
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    config
        .world_mut()
        .unwrap()
        .spawn(Window::default().with_id(second));
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    app.apply_focus_driver_event(first, true).unwrap();
    let focus = app.window_input_state(first).lifecycle.ime_focus().unwrap();
    let superseded = focus.next_composition().unwrap();
    let unfocused = focus.next_composition().unwrap();
    for token in [superseded, unfocused] {
        app.apply_tagged_ime(first, token, ImeEventKind::Enabled)
            .unwrap();
    }
    let preedit = |text: &str| ImeEventKind::Preedit {
        text: text.into(),
        cursor: None,
    };
    let commit = |text: &str| ImeEventKind::Commit(text.into());
    app.apply_tagged_ime(first, superseded, preedit("stale"))
        .unwrap();
    app.apply_tagged_ime(first, superseded, commit("stale"))
        .unwrap();
    app.apply_focus_driver_event(second, true).unwrap();
    app.apply_tagged_ime(first, unfocused, commit("blurred"))
        .unwrap();
    app.apply_tagged_ime(second, unfocused, commit("wrong window"))
        .unwrap();
    app.apply_focus_driver_event(first, true).unwrap();
    app.apply_tagged_ime(first, unfocused, ImeEventKind::Enabled)
        .unwrap();
    app.apply_tagged_ime(first, unfocused, preedit("old focus"))
        .unwrap();
    for event in [
        Ime::Enabled,
        Ime::Preedit(String::new(), None),
        Ime::Commit("文".into()),
        Ime::Commit("duplicate".into()),
    ] {
        app.handle_mapped_window_event(first, WinitWindowEvent::Ime(event))
            .unwrap();
    }
    app.run_frame_transition(Duration::ZERO);
    let text = messages::<TextInput>(&app);
    assert_eq!(
        text.iter()
            .map(|text| text.text.as_str())
            .collect::<Vec<_>>(),
        ["文"]
    );
    let ime = messages::<ImeEvent>(&app);
    assert!(ime.iter().all(
        |event| !matches!(&event.kind, ImeEventKind::Preedit { text, .. } if !text.is_empty())
    ));
    assert_eq!(
        ime.iter()
            .filter(|event| matches!(event.kind, ImeEventKind::Commit(_)))
            .count(),
        1
    );
}

fn resumed_input_app() -> WinitApp {
    let mut config = App::new();
    config.add_plugin(WindowPlugin::default()).unwrap();
    config.add_plugin(InputPlugin).unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    app
}

#[test]
fn invalid_samples_never_publish_edges_or_capture_touches() {
    let mut app = resumed_input_app();
    let window = WindowId::PRIMARY;
    let device_id = DeviceId::dummy();
    assert!(app.accepts_device_input(window));
    let before = messages::<InputEdge>(&app).len();
    for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::MAX] {
        let position = PhysicalPosition::new(1.0, bad);
        let contact = Touch {
            device_id,
            phase: WinitTouchPhase::Started,
            location: position,
            force: None,
            id: 7,
        };
        for event in [
            WinitWindowEvent::CursorMoved {
                device_id,
                position,
            },
            WinitWindowEvent::Touch(contact),
            WinitWindowEvent::Touch(Touch {
                location: PhysicalPosition::new(1.0, 2.0),
                force: Some(Force::Normalized(bad)),
                ..contact
            }),
            WinitWindowEvent::MouseWheel {
                device_id,
                delta: MouseScrollDelta::PixelDelta(position),
                phase: WinitTouchPhase::Moved,
            },
            WinitWindowEvent::MouseWheel {
                device_id,
                delta: MouseScrollDelta::LineDelta(bad as f32, 1.0),
                phase: WinitTouchPhase::Moved,
            },
        ] {
            app.handle_mapped_window_event(window, event).unwrap();
        }
    }
    assert!(app.window_input_state(window).touches.is_empty());
    assert_eq!(messages::<InputEdge>(&app).len(), before);
}

#[test]
fn invalid_dpi_uses_physical_units_for_positions_and_resizes() {
    use nara_input::InputWindowEvent;
    let mut app = resumed_input_app();
    for (index, scale_factor) in [0.0, -2.0, f64::NAN, f64::INFINITY].into_iter().enumerate() {
        let width = 100 + index as u32;
        let resolution = crate::WindowResolution {
            scale_factor,
            ..crate::WindowResolution::new(width, 50)
        };
        let expected = Vec2::new(width as f32, 50.0);
        assert_eq!(
            logical_position(PhysicalPosition::new(f64::from(width), 50.0), scale_factor),
            expected
        );
        app.publish_window_resize(WindowId::PRIMARY, resolution)
            .unwrap();
        assert!(messages::<InputEdge>(&app).iter().any(|edge| matches!(
            edge.kind,
            InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }) if logical_size == expected
        )));
    }
}

#[test]
fn mapped_callbacks_request_frames_and_deliver_typed_input_through_the_runtime() {
    let mut app = resumed_input_app();
    let window = WindowId::PRIMARY;
    let input_window = InputWindowId::new(window.get());
    let device_id = DeviceId::dummy();
    app.handle_mapped_window_event(window, WinitWindowEvent::Focused(true))
        .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(22.0, 39.0),
        },
    )
    .unwrap();
    for (state, text, synthetic) in [
        (ElementState::Pressed, "é", false),
        (ElementState::Pressed, "é", false),
        (ElementState::Released, "released", false),
        (ElementState::Pressed, "synthetic", true),
    ] {
        app.apply_text_input(window, state, Some(text), synthetic, None)
            .unwrap();
    }
    let contact = Touch {
        device_id,
        phase: WinitTouchPhase::Started,
        location: PhysicalPosition::new(3.0, 6.0),
        force: Some(Force::Normalized(0.5)),
        id: 27,
    };
    for event in [
        WinitWindowEvent::Ime(Ime::Enabled),
        WinitWindowEvent::Ime(Ime::Preedit("文".into(), Some((3, 3)))),
        WinitWindowEvent::Ime(Ime::Commit("文".into())),
        WinitWindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::LineDelta(1.0, -2.0),
            phase: WinitTouchPhase::Moved,
        },
        WinitWindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::PixelDelta(PhysicalPosition::new(4.0, 8.0)),
            phase: WinitTouchPhase::Ended,
        },
        WinitWindowEvent::Touch(contact),
    ] {
        app.frame_requested = false;
        app.handle_mapped_window_event(window, event).unwrap();
        assert!(app.frame_requested);
    }
    app.handle_mapped_window_event(window, WinitWindowEvent::Focused(false))
        .unwrap();
    app.apply_text_input(
        window,
        ElementState::Pressed,
        Some("unfocused"),
        false,
        None,
    )
    .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::Touch(Touch {
            phase: WinitTouchPhase::Ended,
            ..contact
        }),
    )
    .unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert!(app.is_healthy_live());

    let text = messages::<TextInput>(&app);
    assert_eq!(
        text.iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>(),
        ["é", "é", "文"]
    );
    assert!(text.iter().all(|input| input.window == input_window));
    let ime = messages::<ImeEvent>(&app);
    assert_eq!(
        ime[1].kind,
        ImeEventKind::Preedit {
            text: "文".into(),
            cursor: Some((3, 3)),
        }
    );
    assert_eq!(ime.last().unwrap().kind, ImeEventKind::Disabled);
    let wheel = messages::<nara_input::MouseWheel>(&app);
    assert_eq!(wheel.len(), 2);
    assert_eq!(wheel[0].position, Some(Vec2::new(22.0, 39.0)));
    assert_eq!(wheel[0].delta, Vec2::new(1.0, -2.0));
    assert_eq!(wheel[0].unit, MouseWheelUnit::Lines);
    assert_eq!(wheel[1].delta, Vec2::new(4.0, 8.0));
    assert_eq!(wheel[1].unit, MouseWheelUnit::Pixels);
    assert_eq!(wheel[1].phase, TouchPhase::Ended);
    let touch = messages::<TouchInput>(&app);
    assert_eq!(touch.len(), 2);
    assert_eq!(touch[0].phase, TouchPhase::Started);
    assert_eq!(
        touch[1],
        TouchInput {
            phase: TouchPhase::Cancelled,
            ..touch[0]
        }
    );
    assert_eq!(touch[0].position, Vec2::new(3.0, 6.0));
    assert_eq!(touch[0].force, Some(0.5));

    app.begin_shutdown_transition(Instant::now());
    for _ in 0..8 {
        if app.shutdown == WinitShutdownState::Complete {
            break;
        }
        app.poll_native_shutdown_once(Instant::now());
    }
    assert_eq!(app.runtime.state(), RuntimeState::Stopped);
}

#[test]
fn physical_samples_scale_fractional_coordinates_to_logical_units() {
    assert_eq!(
        logical_position(PhysicalPosition::new(-15.0, 7.5), 1.5),
        Vec2::new(-10.0, 5.0)
    );
}

#[test]
fn raw_key_metadata_pairs_text_only_with_an_emitted_press() {
    let mut config = App::new();
    config.add_plugin(WindowPlugin::default()).unwrap();
    config.add_plugin(InputPlugin).unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    let window = WindowId::PRIMARY;
    let key = |physical_key| RawKeyEvent {
        physical_key: PhysicalKey::Code(physical_key),
        state: ElementState::Pressed,
    };
    app.apply_keyboard_event_with_origin(window, key(WinitKeyCode::AltRight), false, false, true)
        .unwrap();
    for repeat in [false, true] {
        let paired = app
            .apply_keyboard_event_with_origin(window, key(WinitKeyCode::KeyE), repeat, false, false)
            .unwrap();
        app.apply_text_input(window, ElementState::Pressed, Some("é"), false, paired)
            .unwrap();
    }
    let edges = messages::<InputEdge>(&app);
    assert_eq!(edges.len(), 4);
    assert_eq!(edges[0].keyboard_context, Some(KeyboardContext::AltGraph));
    assert_eq!(edges[1].keyboard_context, None);
    assert_eq!(
        edges[2].keyboard_context,
        Some(KeyboardContext::TextFromPress(KeyCode::KeyE))
    );
    assert_eq!(edges[2].kind, InputEdgeKind::Text("é".into()));
    assert_eq!(edges[3].kind, edges[2].kind);
    assert_eq!(edges[3].keyboard_context, None);
}

#[test]
fn native_resize_preserves_configured_safe_area() {
    let insets = WindowSafeAreaInsets::new(12.0, 32.0, 8.0, 3.0).unwrap();
    let mut window = Window::default();
    window.resolution = window.resolution.with_safe_area_insets(insets);
    let window_id = window.id;
    let mut config = App::new();
    config
        .add_plugin(WindowPlugin {
            primary_window: Some(window),
        })
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.handle_mapped_window_event(
        window_id,
        WinitWindowEvent::Resized(PhysicalSize::new(960, 640)),
    )
    .unwrap();
    app.run_frame_transition(Duration::ZERO);
    let window = super::super::configured_primary_window(&app.runtime).unwrap();
    assert_eq!(window.resolution.physical_width, 960);
    assert_eq!(window.resolution.physical_height, 640);
    assert_eq!(window.resolution.safe_area_insets, insets);
}

#[test]
fn releasing_capture_after_cursor_left_emits_pointer_left_before_release() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Pressed,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    app.handle_mapped_window_event(window, WinitWindowEvent::CursorLeft { device_id: device })
        .unwrap();
    assert!(app.window_input_state(window).lifecycle.capture().is_some());
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Released,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    let edges = messages::<InputEdge>(&app);
    assert_eq!(edges.len(), 3);
    assert!(matches!(
        edges[0].kind,
        InputEdgeKind::PointerButton {
            phase: ButtonTransitionPhase::Pressed,
            ..
        }
    ));
    assert!(matches!(edges[1].kind, InputEdgeKind::PointerLeft { .. }));
    assert!(matches!(
        edges[2].kind,
        InputEdgeKind::PointerButton {
            phase: ButtonTransitionPhase::Released,
            ..
        }
    ));

    // Re-entering the window before release clears the outside flag and does not emit PointerLeft.
    app.run_frame_transition(Duration::ZERO);
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Pressed,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    app.handle_mapped_window_event(window, WinitWindowEvent::CursorLeft { device_id: device })
        .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::CursorEntered { device_id: device },
    )
    .unwrap();
    app.handle_mapped_window_event(
        window,
        WinitWindowEvent::MouseInput {
            device_id: device,
            state: ElementState::Released,
            button: winit::event::MouseButton::Left,
        },
    )
    .unwrap();
    let second_edges = messages::<InputEdge>(&app);
    assert_eq!(second_edges.len(), 2);
    assert!(
        !second_edges
            .iter()
            .any(|edge| matches!(edge.kind, InputEdgeKind::PointerLeft { .. }))
    );
}

#[test]
fn suspend_fences_samples_and_delivers_cancellation_in_order_once() {
    use nara_app::{PlatformLifecycleBridge, PlatformLifecycleKind};
    use nara_input::InputWindowEvent;
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    config.init_resource::<PlatformLifecycleBridge>().unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let id = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.apply_mouse_button(id, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    let contact = Touch {
        device_id: device,
        id: 0,
        phase: WinitTouchPhase::Started,
        location: PhysicalPosition::new(10., 20.),
        force: None,
    };
    app.apply_touch(id, contact).unwrap();
    let token = app.window_input_state(id).touches[&(device, 0)].token;
    app.apply_winit_ime(id, Ime::Enabled).unwrap();
    app.apply_winit_ime(id, Ime::Preedit("文".into(), None))
        .unwrap();
    let start = messages::<InputEdge>(&app).len();
    app.update_suspended_input().unwrap();
    app.update_suspended_input().unwrap();
    app.apply_touch(id, contact).unwrap();
    app.apply_winit_ime(id, Ime::Commit("late".into())).unwrap();
    let edges = messages::<InputEdge>(&app);
    let kinds = edges[start..].iter().map(|e| &e.kind).collect::<Vec<_>>();
    assert!(matches!(
        kinds.as_slice(),
        [
            InputEdgeKind::PointerCaptureLost { .. },
            InputEdgeKind::Touch {
                phase: TouchPhase::Cancelled,
                ..
            },
            InputEdgeKind::Ime(ImeEventKind::Disabled),
            InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended)
        ]
    ));
    app.set_native_resumed(true);
    app.apply_focus_driver_event(id, true).unwrap();
    app.apply_touch(id, contact).unwrap();
    let current = app.window_input_state(id).touches[&(device, 0)].token;
    assert_ne!(current.generation, token.generation);
    app.apply_touch_sample(
        id,
        Some(token),
        Touch {
            phase: WinitTouchPhase::Ended,
            ..contact
        },
    )
    .unwrap();
    assert_eq!(
        app.window_input_state(id).touches[&(device, 0)].token,
        current
    );
    app.with_driver_scope(|s| {
        s.with_world_mut(|world| {
            let mut b = world.resource_mut::<PlatformLifecycleBridge>();
            for (i, kind) in [
                PlatformLifecycleKind::ApplicationResumed,
                PlatformLifecycleKind::ApplicationSuspended,
                PlatformLifecycleKind::ApplicationResumed,
            ]
            .into_iter()
            .enumerate()
            {
                let fact = b.pop_platform().unwrap();
                assert_eq!((fact.sequence, fact.kind), (i as u64 + 1, kind));
            }
            assert_eq!(b.pop_platform(), None);
            Ok::<_, std::convert::Infallible>(())
        })
    })
    .unwrap();
}

#[test]
fn viewport_edge_preserves_composition_until_blur() {
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let id = WindowId::PRIMARY;
    app.backend_windows
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let client = WindowImeClient::allocate();
    app.sync_ime_client(id, client).unwrap();
    app.apply_winit_ime(id, Ime::Enabled).unwrap();
    app.apply_winit_ime(id, Ime::Preedit("文".into(), None))
        .unwrap();
    let input = &mut app.window_input_state(id).lifecycle;
    let token = input.composition().unwrap();
    assert!(input.set_candidate_rect(client, Some(Default::default())));
    let mut sample = app.backend_windows.viewport_metrics(id).unwrap();
    sample.visible_rect.max[1] = 350.;
    app.backend_windows.update_viewport(id, sample).unwrap();
    app.sync_surface_input().unwrap();
    app.sync_surface_input().unwrap();
    assert_eq!(
        messages::<InputEdge>(&app)
            .iter()
            .filter(|e| matches!(
                e.kind,
                InputEdgeKind::Window(nara_input::InputWindowEvent::ViewportMetricsChanged { .. })
            ))
            .count(),
        1
    );
    app.backend_windows
        .update_geometry(id, sample.resolution.with_scale_factor(2.))
        .unwrap();
    app.sync_surface_input().unwrap();
    let input = &app.window_input_state(id).lifecycle;
    assert!(input.accepts_preedit(token));
    assert!(input.candidate_rect().is_none());
    app.apply_focus_driver_event(id, false).unwrap();
    assert!(!app.window_input_state(id).lifecycle.accepts_preedit(token));
}

#[test]
fn held_movement_survives_resize_but_not_zero_extent_or_rebinding() {
    for zero in [true, false] {
        let mut config = App::new();
        config
            .add_plugins((WindowPlugin::default(), InputPlugin))
            .unwrap();
        let mut app = WinitApp::new(
            RuntimeInstance::start(config).unwrap(),
            Box::new(NoPresentationDriver),
            WinitControlFlow::Wait,
            DEFAULT_NATIVE_RETIREMENT_BUDGET,
        );
        app.set_native_resumed(true);
        let id = WindowId::PRIMARY;
        app.backend_windows
            .insert(id, crate::runtime::tests::provider())
            .unwrap();
        let binding = app.backend_windows.acquire_surface(id).unwrap();
        app.apply_keyboard_event_with_origin(
            id,
            RawKeyEvent {
                physical_key: PhysicalKey::Code(WinitKeyCode::KeyW),
                state: ElementState::Pressed,
            },
            false,
            false,
            false,
        )
        .unwrap();
        let held = |app: &WinitApp| {
            app.runtime
                .world()
                .resource::<ButtonInput<KeyCode>>()
                .pressed(KeyCode::KeyW)
        };
        app.run_frame_transition(Duration::ZERO);
        assert!(held(&app));
        app.backend_windows
            .update_geometry(id, crate::WindowResolution::new(640, 480))
            .unwrap();
        app.sync_surface_input().unwrap();
        app.run_frame_transition(Duration::ZERO);
        assert!(held(&app));
        let _replacement = if zero {
            app.backend_windows
                .update_geometry(id, crate::WindowResolution::new(0, 0))
                .unwrap();
            None
        } else {
            drop(binding);
            Some(app.backend_windows.acquire_surface(id).unwrap())
        };
        app.sync_surface_input().unwrap();
        app.run_frame_transition(Duration::ZERO);
        assert!(!held(&app));
    }
}

#[test]
fn wasm_canvas_and_textarea_share_aggregate_held_keys() {
    use crate::winit::app_events::KeyEventDisposition;
    let mut keys = HeldKeys::default();
    assert!(keys.window_transition(true, Some(1u8), KeyCode::KeyW, ElementState::Pressed));
    assert!(!keys.window_transition(true, None, KeyCode::KeyW, ElementState::Pressed));
    assert!(keys.window_transition(true, None, KeyCode::KeyW, ElementState::Released));
    assert!(!keys.window_transition(true, Some(1u8), KeyCode::KeyW, ElementState::Released));
    assert!(keys.window_transition(true, Some(1u8), KeyCode::KeyW, ElementState::Pressed));
    assert!(keys.window_transition(true, None, KeyCode::KeyA, ElementState::Pressed));
    assert!(keys.window_transition(true, Some(1u8), KeyCode::KeyA, ElementState::Released));
    assert!(!keys.window_transition(true, None, KeyCode::KeyA, ElementState::Released));

    let mut app = resumed_input_app();
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    app.window_input_state(window).aggregate_keyboard = true;
    let pressed = |app: &WinitApp, key| {
        app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(key)
    };
    let raw = |physical_key, state| RawKeyEvent {
        physical_key: PhysicalKey::Code(physical_key),
        state,
    };

    // Canvas press -> textarea duplicate press suppressed -> textarea release -> canvas re-press.
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(WinitKeyCode::KeyW, ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyW)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(pressed(&app, KeyCode::KeyW));

    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            None,
            raw(WinitKeyCode::KeyW, ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Suppressed
    ));

    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            None,
            raw(WinitKeyCode::KeyW, ElementState::Released),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyW)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(!pressed(&app, KeyCode::KeyW));

    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(WinitKeyCode::KeyW, ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyW)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(pressed(&app, KeyCode::KeyW));

    // Textarea press -> canvas release -> orphan textarea release suppressed.
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            None,
            raw(WinitKeyCode::KeyA, ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyA)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(pressed(&app, KeyCode::KeyA));

    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(WinitKeyCode::KeyA, ElementState::Released),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyA)
        }
    ));
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            None,
            raw(WinitKeyCode::KeyA, ElementState::Released),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Suppressed
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(!pressed(&app, KeyCode::KeyA));
}

#[test]
fn canceled_close_requested_clears_held_keys_without_dead_keys() {
    use crate::WindowCloseRequests;
    use crate::winit::app_events::{KeyEventDisposition, configured_window_target};
    use crate::winit::window_controls::NativeWindowControls;
    let mut config = App::new();
    config
        .add_plugins((WindowPlugin::default(), InputPlugin))
        .unwrap();
    config
        .add_systems(
            CoreStage::Update,
            |mut close: ResMut<WindowCloseRequests>| close.cancel(WindowId::PRIMARY),
        )
        .unwrap();
    let mut app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    let (entity, win) = configured_window_target(&app.runtime).unwrap();
    let window = win.id;
    app.window_controls = Some(NativeWindowControls::new(win, entity, None, 1.0));
    let device = DeviceId::dummy();
    let raw = |state| RawKeyEvent {
        physical_key: PhysicalKey::Code(WinitKeyCode::KeyW),
        state,
    };

    // Hold KeyW before CloseRequested arrives.
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyW)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(
        app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );

    // CloseRequested clears HeldKeys while preserving lifecycle focus for finish_canceled_close.
    app.handle_mapped_window_event(window, WinitWindowEvent::CloseRequested)
        .unwrap();
    assert!(app.window_close_pending(window));
    assert!(app.is_window_focused(window));

    // A release during close_pending is fenced out.
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(ElementState::Released),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver { paired_key: None }
    ));

    // A full frame that stays live cancels the close request and restores focused input.
    app.run_frame_transition(Duration::ZERO);
    assert!(!app.window_close_pending(window));
    assert!(app.is_window_focused(window));
    assert!(
        !app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );

    // Orphan release after canceled close is suppressed; next press works immediately.
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(ElementState::Released),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Suppressed
    ));
    assert!(matches!(
        app.apply_window_keyboard_event(
            window,
            Some(device),
            raw(ElementState::Pressed),
            false,
            false,
            false,
        )
        .unwrap(),
        KeyEventDisposition::Deliver {
            paired_key: Some(KeyCode::KeyW)
        }
    ));
    app.run_frame_transition(Duration::ZERO);
    assert!(
        app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );
}

#[test]
fn set_activity_resume_probes_platform_focus_without_spurious_blur_or_ime_loss() {
    use nara_input::InputWindowEvent;
    let window = WindowId::PRIMARY;
    let mut app = resumed_input_app();
    let window_focused = |app: &WinitApp| {
        super::super::configured_primary_window(&app.runtime)
            .unwrap()
            .focused
    };
    let lifecycle_focused = |app: &WinitApp| {
        app.runtime
            .world()
            .resource::<crate::LifecycleStateMachine>()
            .window(window)
            .unwrap()
            .focused
    };
    let focus_edges_since = |app: &WinitApp, start: usize| -> Vec<bool> {
        messages::<InputEdge>(app)[start..]
            .iter()
            .filter_map(|edge| match edge.kind {
                InputEdgeKind::Window(InputWindowEvent::Focused(focused)) => Some(focused),
                _ => None,
            })
            .collect()
    };

    // 1. Unfocused before suspend -> unfocused on resume: zero spurious blur.
    app.apply_focus_driver_event(window, false).unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert!(!window_focused(&app));
    assert!(!lifecycle_focused(&app));
    app.update_suspended_input().unwrap();
    assert!(!app.is_window_focused(window));
    app.test_platform_focus.insert(window, false);
    let edge_start = messages::<InputEdge>(&app).len();
    app.set_activity(true).unwrap();
    assert!(!app.is_window_focused(window));
    assert!(focus_edges_since(&app, edge_start).is_empty());
    app.run_frame_transition(Duration::ZERO);
    assert!(!window_focused(&app));
    assert!(!lifecycle_focused(&app));

    // 2. Focused before suspend -> unfocused on resume: reconciles Window.focused,
    //    LifecycleStateMachine, and PhysicalInput.blurred cleanly once.
    app.apply_focus_driver_event(window, true).unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert!(window_focused(&app));
    assert!(lifecycle_focused(&app));
    app.update_suspended_input().unwrap();
    assert!(!app.is_window_focused(window));
    app.test_platform_focus.insert(window, false);
    let edge_start = messages::<InputEdge>(&app).len();
    app.set_activity(true).unwrap();
    assert!(!app.is_window_focused(window));
    assert_eq!(focus_edges_since(&app, edge_start), [false]);
    app.run_frame_transition(Duration::ZERO);
    assert!(!window_focused(&app));
    assert!(!lifecycle_focused(&app));
    // Directly submit a raw key edge to verify PhysicalInput.blurred rejects it.
    app.submit_input(
        window,
        InputEdgeKind::Key {
            key: KeyCode::KeyW,
            phase: ButtonTransitionPhase::Pressed,
        },
    )
    .unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert!(
        !app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );
    // A subsequent suspend -> unfocused resume does not emit another blur.
    app.update_suspended_input().unwrap();
    let edge_start = messages::<InputEdge>(&app).len();
    app.set_activity(true).unwrap();
    assert!(focus_edges_since(&app, edge_start).is_empty());

    // 3. Focused before suspend -> focused on resume: reconciles to true once without blur bounce.
    app.apply_focus_driver_event(window, true).unwrap();
    app.run_frame_transition(Duration::ZERO);
    app.update_suspended_input().unwrap();
    app.test_platform_focus.insert(window, true);
    let edge_start = messages::<InputEdge>(&app).len();
    app.set_activity(true).unwrap();
    assert!(app.is_window_focused(window));
    assert_eq!(focus_edges_since(&app, edge_start), [true]);
    assert!(
        !messages::<InputEdge>(&app)[edge_start..]
            .iter()
            .any(|edge| matches!(edge.kind, InputEdgeKind::Ime(ImeEventKind::Disabled)))
    );
    app.run_frame_transition(Duration::ZERO);
    assert!(window_focused(&app));
    assert!(lifecycle_focused(&app));
    app.submit_input(
        window,
        InputEdgeKind::Key {
            key: KeyCode::KeyW,
            phase: ButtonTransitionPhase::Pressed,
        },
    )
    .unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert!(
        app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );

    // 4. Active IME composition survives an actual `set_activity(true)` transition
    //    (native_resumed: false -> true) without phantom blur or IME cancellation.
    let mut config = App::new();
    config.add_plugin(WindowPlugin::default()).unwrap();
    config.add_plugin(InputPlugin).unwrap();
    let mut ime_app = WinitApp::new(
        RuntimeInstance::start(config).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    assert!(!ime_app.native_resumed);
    ime_app.apply_focus_driver_event(window, true).unwrap();
    let client = WindowImeClient::allocate();
    ime_app.sync_ime_client(window, client).unwrap();
    ime_app.apply_winit_ime(window, Ime::Enabled).unwrap();
    ime_app
        .apply_winit_ime(window, Ime::Preedit("かな".into(), None))
        .unwrap();
    let composition = ime_app
        .window_input_state(window)
        .lifecycle
        .composition()
        .unwrap();
    ime_app.test_platform_focus.insert(window, true);
    let edge_start = messages::<InputEdge>(&ime_app).len();
    ime_app.set_activity(true).unwrap();
    assert!(ime_app.native_resumed);
    assert!(
        ime_app
            .window_input_state(window)
            .lifecycle
            .accepts_preedit(composition)
    );
    assert!(messages::<InputEdge>(&ime_app)[edge_start..].is_empty());
    ime_app
        .apply_winit_ime(window, Ime::Commit("かな".into()))
        .unwrap();
    ime_app.run_frame_transition(Duration::ZERO);
    assert_eq!(
        messages::<TextInput>(&ime_app)
            .into_iter()
            .map(|event| event.text)
            .collect::<Vec<_>>(),
        ["かな"]
    );
}

#[test]
fn escape_releases_pointer_capture_only_when_focused_and_non_repeat() {
    let mut app = resumed_input_app();
    let window = WindowId::PRIMARY;
    let device = DeviceId::dummy();
    let client = WindowImeClient::allocate();
    app.sync_ime_client(window, client).unwrap();
    app.window_input_state(window)
        .lifecycle
        .set_candidate_rect(client, Some(Default::default()));

    // Establish mouse capture, active touch contact, active IME composition, and held KeyW.
    app.apply_mouse_button(window, device, MouseButton::Left, ElementState::Pressed)
        .unwrap();
    let contact = Touch {
        device_id: device,
        id: 11,
        phase: WinitTouchPhase::Started,
        location: PhysicalPosition::new(12.0, 18.0),
        force: None,
    };
    app.handle_mapped_window_event(window, WinitWindowEvent::Touch(contact))
        .unwrap();
    app.apply_winit_ime(window, Ime::Enabled).unwrap();
    app.apply_winit_ime(window, Ime::Preedit("漢".into(), None))
        .unwrap();
    app.apply_window_keyboard_event(
        window,
        Some(device),
        RawKeyEvent {
            physical_key: PhysicalKey::Code(WinitKeyCode::KeyW),
            state: ElementState::Pressed,
        },
        false,
        false,
        false,
    )
    .unwrap();
    let capture = app.window_input_state(window).lifecycle.capture().unwrap();
    let composition = app
        .window_input_state(window)
        .lifecycle
        .composition()
        .unwrap();
    let escape = RawKeyEvent {
        physical_key: PhysicalKey::Code(WinitKeyCode::Escape),
        state: ElementState::Pressed,
    };

    // Repeat Escape and synthetic Escape must NOT revoke pointer capture.
    app.apply_window_keyboard_event(window, Some(device), escape.clone(), true, false, false)
        .unwrap();
    app.apply_window_keyboard_event(window, Some(device), escape.clone(), false, true, false)
        .unwrap();
    assert_eq!(
        app.window_input_state(window).lifecycle.capture(),
        Some(capture)
    );

    // Unfocused/fenced Escape must NOT revoke pointer capture.
    app.suspended_at = Some(bevy_platform::time::Instant::now());
    assert!(!app.accepts_focused_input(window));
    app.apply_window_keyboard_event(window, Some(device), escape.clone(), false, false, false)
        .unwrap();
    assert_eq!(
        app.window_input_state(window).lifecycle.capture(),
        Some(capture)
    );
    app.suspended_at = None;
    assert!(app.accepts_focused_input(window));

    // Focused, non-repeat Escape releases pointer capture ONLY:
    // touch contacts, IME composition, candidate rect, and held keys remain intact.
    let edge_start = messages::<InputEdge>(&app).len();
    app.apply_window_keyboard_event(window, Some(device), escape, false, false, false)
        .unwrap();
    let input = app.window_input_state(window);
    assert!(input.lifecycle.capture().is_none());
    assert!(input.mouse.is_none());
    assert_eq!(input.touches.len(), 1);
    assert!(input.lifecycle.accepts_preedit(composition));
    assert!(input.lifecycle.candidate_rect().is_some());

    let emitted = &messages::<InputEdge>(&app)[edge_start..];
    assert!(
        emitted
            .iter()
            .any(|e| matches!(e.kind, InputEdgeKind::PointerCaptureLost { .. }))
    );
    assert!(!emitted.iter().any(|e| matches!(
        e.kind,
        InputEdgeKind::Touch {
            phase: TouchPhase::Cancelled,
            ..
        }
    )));
    assert!(
        !emitted
            .iter()
            .any(|e| matches!(e.kind, InputEdgeKind::Ime(ImeEventKind::Disabled)))
    );

    // KeyW remained held in HeldKeys across Escape capture release.
    app.run_frame_transition(Duration::ZERO);
    assert!(
        app.runtime
            .world()
            .resource::<ButtonInput<KeyCode>>()
            .pressed(KeyCode::KeyW)
    );
}
