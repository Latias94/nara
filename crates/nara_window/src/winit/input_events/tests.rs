use std::time::{Duration, Instant};

use crate::{Window, WindowPlugin, WindowSafeAreaInsets};
use nara_app::{App, RuntimeInstance, RuntimeState};
use nara_ecs::bevy_ecs::message::{Message, Messages};
use nara_input::{ImeEvent, InputEdge, InputPlugin, InputWindowId, TextInput, TouchInput};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{DeviceId, Force, RawKeyEvent, Touch},
    keyboard::{KeyCode as WinitKeyCode, PhysicalKey},
};

use super::*;
use crate::winit::{
    DEFAULT_NATIVE_RETIREMENT_BUDGET, NoPresentationDriver, WinitControlFlow, WinitShutdownState,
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

#[test]
fn mapped_callbacks_request_frames_and_deliver_typed_input_through_the_runtime() {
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
