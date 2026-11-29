use std::{cell::RefCell, rc::Rc};

use fret_core::{
    ActionId, NodeId, NodeKind, NodeStyle, PointerEvents, UiTree,
    input::{CueTrigger, DragKindId, DragPayload, PointerCapture},
};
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
use crate::{BridgeUi, hud::mouse_capture_button};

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
    mouse_edge(MouseButton::Left, phase, position)
}

fn mouse_edge(
    button: MouseButton,
    phase: ButtonTransitionPhase,
    position: Option<Vec2>,
) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button,
        phase,
        position,
    }
}

fn key_press(key: KeyCode) -> InputEdgeKind {
    InputEdgeKind::Key {
        key,
        phase: Pressed,
    }
}

fn native_text(text: &str) -> InputEdgeKind {
    InputEdgeKind::Text(text.to_owned())
}

fn paired_text(key: KeyCode, text: &str) -> InputEdge {
    edge(native_text(text)).with_keyboard_context(KeyboardContext::TextFromPress(key))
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
        self.route_edge(frame, edge(kind), false)
    }

    fn route_edge(&mut self, frame: u64, edge: InputEdge, consumed: bool) -> bool {
        self.state.route_edge(
            presented(frame),
            &edge,
            consumed,
            mouse_capture_button(&self.tree),
            |event, _| self.tree.dispatch_input(self.root, event),
        )
    }

    fn focus_editor(&mut self, text: &str) -> NodeId {
        let editor = self.tree.spawn(
            NodeKind::Text(text.into()),
            NodeStyle {
                focusable: true,
                ..Default::default()
            },
        );
        self.tree.append_child(self.root, editor).unwrap();
        self.tree.set_text_input(editor, true);
        self.tree.set_focus(Some(editor));
        editor
    }
}

#[test]
fn projected_press_and_release_hit_their_own_positions_before_later_motion() {
    let mut ui = TestUi::new();
    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert!(ui.route(1, mouse_click(Released, Some(CENTER))));
    assert_eq!(
        ui.state.cursor,
        Some(WindowCursorHint::Fallback(CursorIcon::Pointer))
    );
    assert!(!ui.route(
        1,
        InputEdgeKind::PointerMoved {
            pointer: InputPointerId::PRIMARY,
            position: Vec2::splat(80.0),
        }
    ));
    assert_eq!(ui.state.cursor, Some(WindowCursorHint::Inherit));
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
    assert!(!ui.route(1, InputEdgeKind::Window(InputWindowEvent::Focused(false))));
    assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
    assert!(!ui.route(1, mouse_click(Released, None)));
    assert!(!ui.route(1, mouse_click(Pressed, Some(CENTER))));
    assert_eq!(ui.state.cursor, Some(WindowCursorHint::Inherit));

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
fn consumed_and_positionless_releases_cancel_capture_for_every_mouse_button() {
    for button in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::Other(4),
    ] {
        for (position, consumed) in [(Some(CENTER), true), (None, false)] {
            let mut ui = TestUi::new();
            assert!(ui.route(1, mouse_edge(button, Pressed, Some(CENTER))));
            assert!(ui.tree.capture_pointer(PointerCapture {
                id: PointerId::Mouse,
                button: mouse_button(button),
                target: ui.button,
                pointer_lock: false,
                cancel_on_escape: false,
            }));
            ui.route_edge(1, edge(mouse_edge(button, Released, position)), consumed);
            assert!(
                ui.tree.pointer_capture(PointerId::Mouse).is_none(),
                "capture survived {button:?} release, position={position:?}, consumed={consumed}"
            );
            assert_eq!(ui.state.cursor, Some(WindowCursorHint::Inherit));
            assert!(ui.tree.drain_actions().next().is_none());
        }
    }
}

#[test]
fn unrelated_consumed_release_preserves_the_left_click_capture() {
    for (position, consumed) in [(Some(CENTER), true), (None, false)] {
        let mut ui = TestUi::new();
        ui.tree
            .set_event_actions(ui.button, &[("pointer-up".into(), ActionId(2))]);
        ui.tree.set_click_action(ui.button, ActionId(1));
        assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
        assert!(ui.route(1, mouse_edge(MouseButton::Right, Pressed, Some(CENTER))));
        let capture = ui.tree.pointer_capture(PointerId::Mouse).unwrap();
        assert_eq!(capture.button, PointerButton::Primary);
        let cursor = ui.state.cursor;

        assert!(!ui.route_edge(
            1,
            edge(mouse_edge(MouseButton::Right, Released, position)),
            consumed,
        ));
        assert_eq!(ui.tree.pointer_capture(PointerId::Mouse), Some(capture));
        assert_eq!(ui.state.cursor, cursor);
        assert!(ui.tree.drain_actions().next().is_none());

        assert!(ui.route(1, mouse_click(Released, Some(CENTER))));
        assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
        assert!(ui.tree.drain_actions().any(|action| matches!(
            action,
            UiAction::Trigger {
                action: ActionId(1),
                ..
            }
        )));
    }
}

#[test]
fn unrelated_release_preserves_drag_ownership_after_capture_ends() {
    let mut ui = TestUi::new();
    ui.tree.set_drag_source(
        ui.button,
        Some(DragPayload {
            kind: DragKindId(1),
            handle: 1,
            text: None,
        }),
    );
    assert!(ui.route(1, mouse_click(Pressed, Some(CENTER))));
    ui.route(
        1,
        InputEdgeKind::PointerMoved {
            pointer: InputPointerId::PRIMARY,
            position: Vec2::splat(60.0),
        },
    );
    assert!(ui.tree.pointer_capture(PointerId::Mouse).is_none());
    assert!(ui.tree.drag_session().is_some());

    assert!(!ui.route_edge(
        1,
        edge(mouse_edge(MouseButton::Right, Released, Some(CENTER))),
        true,
    ));
    assert!(ui.tree.drag_session().is_some());
    ui.route_edge(1, edge(mouse_click(Released, Some(CENTER))), true);
    assert!(ui.tree.drag_session().is_none());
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
        assert!(
            !state.route_edge(presented(1), &edge, false, None, |_, _| panic!(
                "unexpected dispatch"
            ))
        );
    }
    let focus = edge(InputEdgeKind::Window(InputWindowEvent::Focused(false)));
    assert!(
        !state.route_edge(presented(1), &focus, false, None, |event, _| {
            assert_eq!(event, InputEvent::WindowFocus(false));
            InputResponse::default()
        })
    );
    assert!(!state.focused);
}

#[test]
fn editing_keys_use_the_command_without_committing_paired_text() {
    for (key, text, expected) in [
        (KeyCode::Backspace, "\u{8}", "bc"),
        (KeyCode::Delete, "\u{7f}", "ac"),
    ] {
        let mut ui = TestUi::new();
        let editor = ui.focus_editor("abc");
        assert!(ui.tree.set_text_selection_utf16(editor, [1, 1]));
        assert!(ui.route(1, key_press(key)));
        assert!(!ui.route_edge(1, paired_text(key, text), false));
        assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), expected);
    }

    for (modifier, text) in [(KeyCode::ControlLeft, "\u{1}"), (KeyCode::MetaLeft, "a")] {
        let mut ui = TestUi::new();
        let editor = ui.focus_editor("abc");
        ui.route(1, key_press(modifier));
        assert!(ui.route(1, key_press(KeyCode::KeyA)));
        assert!(!ui.route_edge(1, paired_text(KeyCode::KeyA, text), false));
        assert!(!ui.route(1, native_text("a")));
        assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "abc");
        assert_eq!(ui.tree.selected_range_utf16(editor), Some(0..3));
    }
}

#[test]
fn handled_key_suppresses_only_its_paired_text_and_repeats_keep_printable_characters() {
    let mut ui = TestUi::new();
    let editor = ui.focus_editor("");
    ui.tree
        .set_event_actions(editor, &[("key-down".into(), ActionId(2))]);

    assert!(ui.route(1, key_press(KeyCode::KeyK)));
    assert!(!ui.route_edge(1, paired_text(KeyCode::KeyK, "k"), false));
    assert!(ui.route(1, native_text("\u{7f}é\na\u{85}")));
    assert!(!ui.route(1, native_text("\0\r\u{85}")));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "éa");

    assert!(!ui.route_edge(1, edge(key_press(KeyCode::KeyX)), true));
    assert!(!ui.route_edge(1, paired_text(KeyCode::KeyX, "x"), false));
    assert!(ui.route(1, native_text("x")));

    assert!(ui.route(1, key_press(KeyCode::KeyK)));
    ui.route(1, InputEdgeKind::Window(InputWindowEvent::Focused(true)));
    assert!(ui.route_edge(1, paired_text(KeyCode::KeyK, "k"), false));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "éaxk");
}

#[test]
fn standalone_repeat_after_home_and_text_from_another_key_are_accepted() {
    let mut ui = TestUi::new();
    let editor = ui.focus_editor("abc");
    assert!(ui.route(1, key_press(KeyCode::KeyR)));
    assert!(ui.route_edge(1, paired_text(KeyCode::KeyR, "r"), false));
    assert!(ui.route(1, key_press(KeyCode::Home)));
    assert_eq!(ui.tree.selected_range_utf16(editor), Some(0..0));
    assert!(ui.route(1, native_text("r")));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "rabcr");

    assert!(ui.route(1, key_press(KeyCode::End)));
    assert!(ui.route_edge(1, paired_text(KeyCode::KeyX, "x"), false));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "rabcrx");
}

#[test]
fn true_alt_graph_accepts_text_and_preserves_other_held_modifiers() {
    let mut ui = TestUi::new();
    let editor = ui.focus_editor("relay");
    ui.route_edge(
        1,
        edge(key_press(KeyCode::AltRight)).with_keyboard_context(KeyboardContext::AltGraph),
        false,
    );
    ui.route(1, key_press(KeyCode::KeyA));
    assert!(ui.route_edge(1, paired_text(KeyCode::KeyA, "ą"), false));
    ui.route(1, key_press(KeyCode::ShiftRight));
    assert!(ui.route(1, native_text("Ą")));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "relayąĄ");

    ui.route(1, key_press(KeyCode::ControlLeft));
    assert!(ui.route(1, key_press(KeyCode::KeyA)));
    assert!(!ui.route_edge(1, paired_text(KeyCode::KeyA, "ą"), false));
    assert_eq!(ui.tree.selected_range_utf16(editor), Some(0..7));

    ui.route_edge(
        1,
        edge(InputEdgeKind::Key {
            key: KeyCode::AltRight,
            phase: Released,
        })
        .with_keyboard_context(KeyboardContext::AltGraph),
        false,
    );
    assert!(ui.state.key_modifiers().ctrl);
    assert!(!ui.state.key_modifiers().alt);
    ui.route(1, key_press(KeyCode::AltRight));
    assert!(ui.state.key_modifiers().alt);
}

#[test]
fn alt_graph_release_matches_the_physical_key_when_its_logical_role_changes() {
    let mut state = RouteState::default();
    let press = edge(key_press(KeyCode::KeyK)).with_keyboard_context(KeyboardContext::AltGraph);
    let release = |key| {
        edge(InputEdgeKind::Key {
            key,
            phase: Released,
        })
    };
    assert!(matches!(
        state.translate(&press, false, true, None),
        Some(InputEvent::KeyDown {
            stroke: KeyStroke {
                key: FretKey::Modifier,
                ..
            },
            ..
        })
    ));
    for (physical_key, fret_key) in [
        (KeyCode::KeyX, FretKey::Character("x".into())),
        (KeyCode::KeyK, FretKey::Modifier),
    ] {
        assert_eq!(
            state.translate(&release(physical_key), false, true, None),
            Some(InputEvent::KeyUp {
                stroke: KeyStroke {
                    key: fret_key,
                    modifiers: Modifiers::default()
                }
            })
        );
    }
    assert!(state.alt_graph_keys.is_empty());
}

#[test]
fn right_alt_preserves_control_and_option_is_platform_specific() {
    let mut ui = TestUi::new();
    let editor = ui.focus_editor("relay");
    ui.route(1, key_press(KeyCode::ControlLeft));
    ui.route(1, key_press(KeyCode::AltRight));
    assert!(ui.route(1, key_press(KeyCode::KeyA)));
    assert!(!ui.route(1, native_text("a")));
    assert_eq!(ui.tree.selected_range_utf16(editor), Some(0..5));

    for modifier in [KeyCode::AltLeft, KeyCode::AltRight] {
        let mut ui = TestUi::new();
        let editor = ui.focus_editor("");
        ui.route(1, key_press(modifier));
        assert!(ui.state.key_modifiers().alt);
        ui.route(1, key_press(KeyCode::KeyE));
        let option_text = cfg!(target_os = "macos");
        assert_eq!(
            ui.route_edge(1, paired_text(KeyCode::KeyE, "é"), false),
            option_text
        );
        assert_eq!(
            ui.tree.text_edit(editor).unwrap().draft(),
            if option_text { "é" } else { "" }
        );
    }
}

#[test]
fn empty_ime_commit_cancels_preedit_without_deleting_the_selection() {
    let mut ui = TestUi::new();
    let editor = ui.focus_editor("abc");
    let commit = |text: &str| InputEdgeKind::Ime(ImeEventKind::Commit(text.into()));
    assert!(ui.tree.set_text_selection_utf16(editor, [1, 2]));
    assert!(!ui.route(1, commit("")));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "abc");

    assert!(ui.route(
        1,
        InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: "中继".into(),
            cursor: Some((3, 3)),
        })
    ));
    assert_eq!(ui.tree.marked_range_utf16(editor), Some(1..3));
    ui.route(1, key_press(KeyCode::MetaLeft));
    assert!(ui.route(1, key_press(KeyCode::KeyA)));
    assert!(ui.route(1, commit("")));
    assert_eq!(ui.tree.marked_range_utf16(editor), None);
    assert_eq!(ui.tree.selected_range_utf16(editor), Some(1..2));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "abc");

    assert!(ui.route(1, commit("航路")));
    assert_eq!(ui.tree.text_edit(editor).unwrap().draft(), "a航路c");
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
            state.translate(&edge(wheel(unit)), false, true, None),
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
            state.translate(&edge(preedit(cursor)), false, true, None),
            Some(InputEvent::ImePreedit {
                text: text.into(),
                selection_utf16,
            })
        );
    }
    assert_eq!(
        state.translate(
            &edge(InputEdgeKind::Ime(ImeEventKind::Commit(text.to_owned()))),
            false,
            true,
            None,
        ),
        Some(InputEvent::TextCommit(text.into()))
    );
}

#[test]
fn shortcuts_track_each_modifier_and_leave_unsupported_controls_available() {
    let mut state = RouteState::default();
    state.key_event(KeyCode::ShiftLeft, Pressed, false, false, true);
    state.key_event(KeyCode::ShiftRight, Pressed, false, false, true);
    state.key_event(KeyCode::ShiftLeft, Released, false, true, true);
    state.key_event(KeyCode::ControlLeft, Pressed, false, true, true);

    assert_eq!(
        state.key_event(KeyCode::Tab, Pressed, false, false, true),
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
            .key_event(KeyCode::MediaStop, Pressed, false, false, true)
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
    hud.prepare(
        UiSurface::ScreenOverlay {
            width: 480.0,
            height: 320.0,
            scale_factor: 2.0,
        },
        None,
    )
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
