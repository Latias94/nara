use std::{cell::RefCell, rc::Rc};

use fret_core::{ActionId, NodeId, NodeKind, NodeStyle, PointerEvents, UiTree, input::CueTrigger};
use fret_render::{Rect, UiSurface};
use nara::{
    app::CoreStage::PreUpdate,
    ecs::bevy_ecs::message::Messages,
    input::{
        ActionBinding, ActionId as GameActionId, ActionMap, ActionMaps, ActionState, InputPlugin,
        InputWindowId,
    },
    window::CursorOptions,
};

use super::*;
use crate::BridgeUi;

const CENTER: Vec2 = Vec2::new(20.0, 15.0);

fn presented(frame_index: u64) -> PresentedFrame {
    PresentedFrame {
        window: WindowId::PRIMARY,
        frame_index,
        work: Default::default(),
    }
}

fn edge(kind: InputEdgeKind) -> InputEdge {
    InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)
}

fn mouse_click(phase: ButtonTransitionPhase, position: Option<Vec2>) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button: MouseButton::Left,
        phase,
        position,
    }
}

struct TestUi {
    tree: UiTree,
    root: NodeId,
    button: NodeId,
    state: RouteState,
}

impl TestUi {
    fn new() -> Self {
        let mut tree = UiTree::new();
        let root = tree.spawn(
            NodeKind::Box,
            NodeStyle {
                pointer_events: PointerEvents::BoxNone,
                ..Default::default()
            },
        );
        let button = tree.spawn(
            NodeKind::Box,
            NodeStyle {
                focusable: true,
                ..Default::default()
            },
        );
        tree.set_bounds(root, Rect::new(0.0, 0.0, 100.0, 100.0));
        tree.set_bounds(button, Rect::new(10.0, 10.0, 30.0, 20.0));
        tree.append_child(root, button).unwrap();
        tree.set_click_action(button, ActionId(1));
        Self {
            root,
            button,
            tree,
            state: RouteState {
                focused: true,
                ..Default::default()
            },
        }
    }

    fn route(&mut self, frame: u64, kind: InputEdgeKind) -> bool {
        self.state
            .route_edge(presented(frame), &edge(kind), false, |event, _| {
                self.tree.dispatch_input(self.root, event)
            })
    }
}

#[test]
fn projected_press_and_release_hit_their_own_positions_before_later_motion() {
    let mut ui = TestUi::new();
    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert!(ui.route(1, mouse_click(Released, Some(CENTER))));
    assert_eq!(
        ui.state.cursor,
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );
    assert!(!ui.route(
        1,
        InputEdgeKind::PointerMoved {
            pointer: InputPointerId::PRIMARY,
            position: Vec2::splat(80.0),
        }
    ));
    assert_eq!(ui.state.cursor, WindowCursorHint::Inherit);
    assert!(ui.tree.drain_actions().eq([UiAction::Trigger {
        source: ui.button,
        action: ActionId(1),
        source_kind: ChangeSource::Mouse,
    }]));
}

#[test]
fn focus_geometry_and_capture_loss_cancel_in_flight_pointer_input() {
    let mut ui = TestUi::new();
    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));

    let release = edge(mouse_click(Released, Some(CENTER)));
    ui.state
        .route_edge(presented(1), &release, true, |event, _| {
            ui.tree.dispatch_input(ui.root, event)
        });
    assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
    assert!(ui.tree.drain_actions().next().is_none());

    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert!(!ui.route(1, InputEdgeKind::Window(InputWindowEvent::Focused(false))));
    assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
    assert!(!ui.route(1, mouse_click(Released, None)));
    assert!(!ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert_eq!(ui.state.cursor, WindowCursorHint::Inherit);

    assert!(!ui.route(1, InputEdgeKind::Window(InputWindowEvent::Focused(true))));
    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert!(!ui.route(
        1,
        InputEdgeKind::Window(InputWindowEvent::ScaleFactorChanged { scale_factor: 2.0 })
    ));
    assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
    assert!(!ui.route(1, mouse_click(Released, None)));
    assert!(!ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert!(ui.tree.drain_actions().next().is_none());

    assert!(ui.route(2, mouse_click(Pressed, Some(CENTER))));
    assert!(ui.route(2, mouse_click(Released, Some(CENTER))));
    assert_eq!(ui.tree.drain_actions().count(), 1);
}

#[test]
fn ignores_other_seats_and_windows_preserving_window_wide_focus() {
    let mut state = RouteState {
        focused: true,
        seat: InputSeatId::new(17),
        ..Default::default()
    };
    let click = mouse_click(Pressed, Some(CENTER));
    for edge in [
        edge(click.clone()),
        InputEdge::new(InputWindowId::new(2), state.seat, click),
    ] {
        assert!(!state.route_edge(presented(1), &edge, false, |_, _| panic!(
            "unexpected dispatch"
        )));
    }
    let focus = edge(InputEdgeKind::Window(InputWindowEvent::Focused(false)));
    assert!(!state.route_edge(presented(1), &focus, false, |event, _| {
        assert_eq!(event, InputEvent::WindowFocus(false));
        InputResponse::default()
    }));
    assert!(!state.focused);
}

#[test]
fn preserves_wheel_units_event_positions_and_ime_selection() {
    let mut state = RouteState::default();
    let wheel = |unit| InputEdgeKind::Wheel {
        pointer: InputPointerId::PRIMARY,
        delta: Vec2::new(1.0, -0.5),
        unit,
        position: Some(CENTER),
        phase: TouchPhase::Moved,
    };
    for (unit, delta) in [
        (MouseWheelUnit::Pixels, [-1.0, 0.5]),
        (MouseWheelUnit::Lines, [-36.0, 18.0]),
    ] {
        assert_eq!(
            state.translate(&wheel(unit), false, true),
            Some(InputEvent::Wheel {
                id: PointerId::Mouse,
                x: CENTER.x,
                y: CENTER.y,
                delta,
            })
        );
    }

    let text = "A🦊漢";
    let preedit = |cursor| {
        InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: text.to_owned(),
            cursor,
        })
    };
    for (cursor, selection_utf16) in [
        (Some((1, 5)), Some(1..3)),
        (Some((5, 1)), Some(1..3)),
        (Some((2, 5)), None),
        (None, None),
    ] {
        assert_eq!(
            state.translate(&preedit(cursor), false, true),
            Some(InputEvent::ImePreedit {
                text: text.into(),
                selection_utf16,
            })
        );
    }
    assert_eq!(
        state.translate(
            &InputEdgeKind::Ime(ImeEventKind::Commit(text.to_owned())),
            false,
            true
        ),
        Some(InputEvent::TextCommit(text.into()))
    );
}

#[test]
fn shortcuts_track_each_modifier_and_leave_unsupported_controls_available() {
    let mut state = RouteState::default();
    state.key_event(KeyCode::ShiftLeft, Pressed, false, true);
    state.key_event(KeyCode::ShiftRight, Pressed, false, true);
    state.key_event(KeyCode::ShiftLeft, Released, true, true);
    state.key_event(KeyCode::ControlLeft, Pressed, true, true);

    assert_eq!(
        state.key_event(KeyCode::Tab, Pressed, false, true),
        Some(InputEvent::KeyDown {
            stroke: KeyStroke {
                key: FretKey::Tab,
                modifiers: Modifiers {
                    shift: true,
                    ..Default::default()
                },
            },
            repeat: false,
        })
    );
    assert!(
        state
            .key_event(KeyCode::MediaStop, Pressed, false, true)
            .is_none()
    );
    assert!(gamepad_event(GamepadButton::West).is_none());
    assert_eq!(
        gamepad_event(GamepadButton::DPadDown),
        Some(InputEvent::Navigate {
            direction: NavDirection::Down,
            device: ActiveInputDevice::Gamepad,
        })
    );
}

#[test]
fn maps_each_fret_cursor_to_the_host_hint_layer() {
    use WindowCursorHint::{Fallback, Inherit, Override};
    for (fret, hint) in [
        (FretCursor::Default, Inherit),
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
        (FretCursor::NotAllowed, Override(CursorIcon::NotAllowed)),
        (FretCursor::Wait, Override(CursorIcon::Wait)),
        (FretCursor::Progress, Override(CursorIcon::Progress)),
        (FretCursor::Help, Override(CursorIcon::Help)),
        (FretCursor::Copy, Override(CursorIcon::Copy)),
        (FretCursor::ZoomIn, Override(CursorIcon::ZoomIn)),
        (FretCursor::ZoomOut, Override(CursorIcon::ZoomOut)),
    ] {
        assert_eq!(cursor_hint(fret), hint);
    }
}

#[test]
fn quiet_click_decodes_and_plays_through_the_mixer_and_haptics_target_the_pad() {
    let clip = AudioClip::from_bytes(quiet_click_wav()).unwrap();
    assert_eq!(clip.duration(), Duration::from_millis(30));
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    mixer.advance_mock(Duration::from_millis(3));
    let peak = mixer.meter_snapshot()[&AudioBusId::SFX].peak_left;
    assert!(0.0 < peak && peak < 0.1, "SFX peak was {peak}");

    assert_eq!(haptic_pulse(91, HapticKind::None), None);
    assert_eq!(
        haptic_pulse(91, HapticKind::Light),
        Some(GamepadRumble::Pulse {
            gamepad: Some(91),
            strong: 0.0,
            weak: 0.25,
            duration: Duration::from_millis(60),
        })
    );
}

#[derive(Default, Resource)]
struct StartedActions {
    click: bool,
    game_key: bool,
}

#[test]
fn installed_route_respects_presentations_and_publishes_fret_messages_in_app_schedules() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    install(&mut app).unwrap();
    let game_map = ActionMap::from_bindings([
        ActionBinding::mouse(GameActionId::new("click").unwrap(), MouseButton::Left),
        ActionBinding::key(GameActionId::new("game_key").unwrap(), KeyCode::F10),
    ])
    .unwrap();
    app.insert_resource(ActionMaps::new(game_map)).unwrap();
    app.insert_resource(AudioMixer::mock().unwrap()).unwrap();
    app.init_resource::<StartedActions>().unwrap();
    app.add_systems(
        PreUpdate,
        (|actions: Res<ActionState>, mut started: ResMut<StartedActions>| {
            started.click = actions.just_pressed("click");
            started.game_key = actions.just_pressed("game_key");
        })
        .after(InputSet::ResolveActions),
    )
    .unwrap();

    let mut hud = Hud::new(None).unwrap();
    hud.prepare(UiSurface::ScreenOverlay {
        width: 480.0,
        height: 320.0,
        scale_factor: 2.0,
    })
    .unwrap();
    let shared = Rc::new(RefCell::new(BridgeUi {
        hud,
        presented: None,
        last_work: Default::default(),
    }));
    let game_cursor = CursorOptions {
        icon: CursorIcon::ZoomOut,
        visible: false,
    };
    let world = app.world_mut().unwrap();
    world.insert_non_send(shared.clone());
    let window = world.spawn((Window::default(), game_cursor)).id();
    let mut actions = world.resource::<Messages<FretUiAction>>().get_cursor();
    let mut cues = world.resource::<Messages<FretUiCue>>().get_cursor();
    let mut rumble = world.resource::<Messages<GamepadRumble>>().get_cursor();

    let pulse = Vec2::new(72.0, 100.0);
    let click = [
        InputEdgeKind::PointerMoved {
            pointer: InputPointerId::PRIMARY,
            position: pulse,
        },
        mouse_click(Pressed, None),
        mouse_click(Released, None),
    ];
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>()
        .write_batch(click.clone().map(edge));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<StartedActions>().click);
    assert!(
        actions
            .read(app.world().resource::<Messages<FretUiAction>>())
            .next()
            .is_none()
    );

    shared.borrow_mut().presented = Some(presented(1));
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>()
        .write_batch(
            click
                .into_iter()
                .chain([
                    InputEdgeKind::Key {
                        key: KeyCode::F10,
                        phase: Pressed,
                    },
                    InputEdgeKind::Key {
                        key: KeyCode::F10,
                        phase: Released,
                    },
                ])
                .map(edge),
        );
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(!world.resource::<StartedActions>().click);
    assert!(world.resource::<StartedActions>().game_key);
    assert_eq!(world.get::<CursorOptions>(window), Some(&game_cursor));
    assert_eq!(
        world.get::<WindowCursorHint>(window),
        Some(&WindowCursorHint::Fallback(CursorIcon::Pointer))
    );
    let mouse = actions
        .read(world.resource::<Messages<FretUiAction>>())
        .collect::<Vec<_>>();
    assert!(matches!(mouse.as_slice(), [message]
        if message.name.as_deref() == Some("hud.pulse")
        && matches!(message.action, UiAction::Trigger { source_kind: ChangeSource::Mouse, .. })
    ));
    assert!(
        cues.read(world.resource::<Messages<FretUiCue>>())
            .any(|message| message.cue.trigger == CueTrigger::Click && message.audio_started)
    );
    assert!(
        rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .next()
            .is_none()
    );

    const PAD: u64 = 17;
    app.world_mut()
        .unwrap()
        .write_message(edge(InputEdgeKind::Gamepad {
            gamepad: PAD,
            kind: GamepadInputKind::Button {
                button: GamepadButton::South,
                phase: Pressed,
            },
        }))
        .expect("input ingress");
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let world = app.world();
    let controller = actions
        .read(world.resource::<Messages<FretUiAction>>())
        .collect::<Vec<_>>();
    assert!(matches!(controller.as_slice(), [message]
        if message.name.as_deref() == Some("hud.pulse")
        && matches!(message.action, UiAction::Trigger { source_kind: ChangeSource::Gamepad, .. })
    ));
    assert!(
        cues.read(world.resource::<Messages<FretUiCue>>())
            .any(
                |message| message.cue.source_kind == ChangeSource::Gamepad && message.audio_started
            )
    );
    assert!(
        rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .copied()
            .eq(haptic_pulse(PAD, HapticKind::Light))
    );

    shared.borrow_mut().presented = None;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<CursorOptions>(window), Some(&game_cursor));
    assert_eq!(
        app.world().get::<WindowCursorHint>(window),
        Some(&WindowCursorHint::Inherit)
    );
}
