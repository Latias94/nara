use std::time::Duration;

use nara_app::App;
use nara_ecs::bevy_ecs::{hierarchy::ChildOf, message::Messages};
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    InputEdge, InputPlugin, InputPointerId, InputSeatId, InputWindowEvent, InputWindowId,
};

use crate::{
    FontFace, UiLayer, UiPlugin, UiRoot, UiSize, UiStyle, UiSurfaceContentTransform,
    UiSurfaceEndpoint, UiSurfaceId, UiSurfaceSlot, UiWidgetEvent, install_ui_surface,
    kernel::UiPaintPrimitive,
    presentation::{clear_presented_ui_frame, publish_presented_frame, ui_surface_window_input},
    set_ui_fallback_fonts, ui_candidate_frame, update_ui_surface_slot,
};

use super::*;

const WINDOW: InputWindowId = InputWindowId::PRIMARY;

fn surface() -> UiSurfaceId {
    UiSurfaceId::new(1).unwrap()
}

fn setup(value: &str) -> (App, Entity, FontFace) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, UiPlugin::default())).unwrap();
    let world = app.world_mut().unwrap();
    let transform =
        UiSurfaceContentTransform::direct(UiSize::new(240.0, 100.0).unwrap(), 1.0).unwrap();
    let endpoint = UiSurfaceEndpoint::new(WINDOW, InputSeatId::PRIMARY, InputPointerId::PRIMARY);
    install_ui_surface(
        world,
        UiSurfaceSlot::new(surface(), endpoint, transform).unwrap(),
    )
    .unwrap();
    let fallback = FontFace::from_bytes(
        include_bytes!("../../tests/text/fixtures/NotoSansSC-subset.otf").to_vec(),
        0,
    )
    .unwrap();
    set_ui_fallback_fonts(world, vec![fallback.clone()]).unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let field = world
        .spawn((
            ChildOf(root),
            UiNode::new(UiStyle::absolute(8.0, 8.0, 200.0, 32.0)),
            UiTextInput {
                value: value.into(),
                placeholder: "Name".into(),
                max_chars: Some(5),
                enabled: true,
            },
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    present(&mut app, 1);
    drive(
        &mut app,
        [Pressed, Released].map(|phase| InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: MouseButton::Left,
            phase,
            position: Some([10.0, 12.0].into()),
        }),
    );
    (app, field, fallback)
}

fn drive(app: &mut App, edges: impl IntoIterator<Item = InputEdgeKind>) {
    for kind in edges {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::new(WINDOW, InputSeatId::PRIMARY, kind));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
}

fn present(app: &mut App, epoch: u64) {
    let frame = ui_candidate_frame(app.world(), surface()).unwrap().unwrap();
    publish_presented_frame(app.world_mut().unwrap(), &frame, epoch).unwrap();
}

fn editor(app: &App, field: Entity) -> &TextEditor {
    app.world()
        .get::<TextInputState>(field)
        .unwrap()
        .editor
        .as_ref()
        .unwrap()
}

fn preedit(text: &str) -> InputEdgeKind {
    InputEdgeKind::Ime(ImeEventKind::Preedit {
        text: text.to_owned(),
        cursor: Some((text.len(), text.len())),
    })
}

fn key(key: KeyCode) -> [InputEdgeKind; 2] {
    [Pressed, Released].map(|phase| InputEdgeKind::Key { key, phase })
}

#[test]
fn preedit_uses_the_configured_fallback_and_commit_adds_the_text_once() {
    let (mut app, field, fallback) = setup("");
    drive(&mut app, [preedit("中文")]);
    assert_eq!(editor(&app, field).display_text(), "中文");
    assert_eq!(editor(&app, field).text(), "");
    assert_eq!(editor(&app, field).composition_rects().len(), 1);
    let frame = ui_candidate_frame(app.world(), surface()).unwrap().unwrap();
    assert!(frame.paint().iter().any(|paint| {
        matches!(paint, UiPaintPrimitive::Text { layout, .. }
        if layout.glyphs().len() == 2 && layout.glyphs().iter().all(|glyph| {
            glyph.key().face_id() == fallback.id() && glyph.key().glyph_id() != 0
        }))
    }));
    present(&mut app, 2);
    let intent = ui_surface_window_input(app.world(), surface()).unwrap();
    assert!(intent.ime_enabled && intent.ime_candidate_rect.is_some());
    drive(
        &mut app,
        [
            InputEdgeKind::Text("中文".into()),
            InputEdgeKind::Ime(ImeEventKind::Commit("中文".into())),
        ],
    );
    assert_eq!(app.world().get::<UiTextInput>(field).unwrap().value, "中文");
    assert!(!editor(&app, field).is_composing());
}

#[test]
fn altgr_text_is_inserted_without_running_control_shortcuts() {
    let (mut app, field, _) = setup("Fly");
    let modifier = |key, phase| InputEdgeKind::Key { key, phase };
    drive(
        &mut app,
        key(KeyCode::End)
            .into_iter()
            .chain([
                modifier(KeyCode::ControlLeft, Pressed),
                modifier(KeyCode::AltRight, Pressed),
            ])
            .chain([
                modifier(KeyCode::KeyA, Pressed),
                InputEdgeKind::Text("ą".into()),
                modifier(KeyCode::KeyA, Released),
                modifier(KeyCode::AltRight, Released),
                modifier(KeyCode::ControlLeft, Released),
            ]),
    );
    assert_eq!(app.world().get::<UiTextInput>(field).unwrap().value, "Flyą");

    drive(
        &mut app,
        [modifier(KeyCode::ControlLeft, Pressed)]
            .into_iter()
            .chain(key(KeyCode::KeyA))
            .chain([modifier(KeyCode::ControlLeft, Released)]),
    );
    assert_eq!(editor(&app, field).selection_bytes(), 0.."Flyą".len());
}

#[test]
fn resize_and_display_retry_keep_composition_routable_without_a_presented_caret() {
    let (mut app, field, _) = setup("Fly");
    drive(
        &mut app,
        key(KeyCode::End).into_iter().chain([preedit("中")]),
    );
    present(&mut app, 2);
    let intent = |app: &App| ui_surface_window_input(app.world(), surface()).unwrap();
    assert!(intent(&app).ime_candidate_rect.is_some());

    let transform =
        UiSurfaceContentTransform::direct(UiSize::new(220.0, 100.0).unwrap(), 1.5).unwrap();
    let endpoint = UiSurfaceEndpoint::new(WINDOW, InputSeatId::PRIMARY, InputPointerId::PRIMARY);
    update_ui_surface_slot(app.world_mut().unwrap(), surface(), endpoint, transform).unwrap();
    assert!(intent(&app).ime_enabled);
    assert!(intent(&app).ime_candidate_rect.is_none());
    drive(&mut app, [preedit("文")]);
    assert_eq!(editor(&app, field).display_text(), "Fly文");
    assert_eq!(editor(&app, field).text(), "Fly");
    assert!(intent(&app).ime_candidate_rect.is_none());
    present(&mut app, 3);
    assert!(intent(&app).ime_candidate_rect.is_some());

    clear_presented_ui_frame(app.world_mut().unwrap(), surface());
    assert!(intent(&app).ime_enabled);
    assert!(intent(&app).ime_candidate_rect.is_none());
    drive(
        &mut app,
        [InputEdgeKind::Ime(ImeEventKind::Commit("文".into()))],
    );
    assert_eq!(
        app.world().get::<UiTextInput>(field).unwrap().value,
        "Fly文"
    );
    assert!(!editor(&app, field).is_composing());
    assert!(intent(&app).ime_candidate_rect.is_none());
    present(&mut app, 4);
    assert!(intent(&app).ime_candidate_rect.is_some());

    drive(&mut app, [preedit("中")]);
    clear_presented_ui_frame(app.world_mut().unwrap(), surface());
    drive(
        &mut app,
        [InputEdgeKind::Window(InputWindowEvent::Focused(false))],
    );
    assert!(!intent(&app).ime_enabled);
    assert!(!editor(&app, field).is_composing());
    assert_eq!(editor(&app, field).text(), "Fly文");
}

#[test]
fn a_font_change_keeps_the_next_ime_commit_and_undo() {
    let (mut app, field, _) = setup("Fly");
    drive(
        &mut app,
        key(KeyCode::End).into_iter().chain([preedit("中")]),
    );
    set_ui_fallback_fonts(app.world_mut().unwrap(), Vec::new()).unwrap();
    drive(
        &mut app,
        [InputEdgeKind::Ime(ImeEventKind::Commit("中".into()))],
    );
    assert_eq!(editor(&app, field).text(), "Fly中");

    let control = |phase| InputEdgeKind::Key {
        key: KeyCode::ControlLeft,
        phase,
    };
    drive(
        &mut app,
        [control(Pressed)]
            .into_iter()
            .chain(key(KeyCode::KeyZ))
            .chain([control(Released)]),
    );
    assert_eq!(editor(&app, field).text(), "Fly");
}

#[test]
fn a_disabled_ime_restores_the_selection_and_committed_value() {
    let (mut app, field, _) = setup("Relay");
    let control = |phase| InputEdgeKind::Key {
        key: KeyCode::ControlLeft,
        phase,
    };
    drive(
        &mut app,
        [control(Pressed)]
            .into_iter()
            .chain(key(KeyCode::KeyA))
            .chain([control(Released)]),
    );
    drive(&mut app, [preedit("日本")]);
    assert_eq!(editor(&app, field).display_text(), "日本");
    assert_eq!(
        app.world().get::<UiTextInput>(field).unwrap().value,
        "Relay"
    );
    drive(&mut app, [InputEdgeKind::Ime(ImeEventKind::Disabled)]);
    assert_eq!(editor(&app, field).display_text(), "Relay");
    assert_eq!(editor(&app, field).selection_bytes(), 0..5);
    assert!(!editor(&app, field).is_composing());
}

#[test]
fn a_rejected_ime_commit_clears_preedit_without_overwriting_the_value() {
    let (mut app, field, _) = setup("Relay");
    drive(&mut app, key(KeyCode::End));
    drive(&mut app, [preedit("中文")]);
    assert_eq!(editor(&app, field).display_text(), "Relay中文");
    drive(
        &mut app,
        [InputEdgeKind::Ime(ImeEventKind::Commit("中文".into()))],
    );
    assert_eq!(editor(&app, field).display_text(), "Relay");
    assert_eq!(
        app.world().get::<UiTextInput>(field).unwrap().value,
        "Relay"
    );
    assert!(!editor(&app, field).is_composing());
}

#[test]
fn accepting_a_modal_cancels_the_old_fields_composition() {
    let (mut app, field, _) = setup("Relay");
    drive(&mut app, [preedit("中文")]);
    assert!(editor(&app, field).is_composing());
    app.world_mut().unwrap().spawn(UiRoot::new(UiLayer::Modal));
    drive(&mut app, []);
    assert!(editor(&app, field).is_composing());
    present(&mut app, 2);
    assert!(!editor(&app, field).is_composing());
    assert_eq!(
        app.world().get::<UiTextInput>(field).unwrap().value,
        "Relay"
    );
    assert!(
        !ui_surface_window_input(app.world(), surface())
            .unwrap()
            .ime_enabled
    );
}

#[test]
fn keyboard_edit_history_and_controller_submission_use_the_live_ecs_value() {
    let (mut app, field, _) = setup("Relay");
    drive(
        &mut app,
        key(KeyCode::Home).into_iter().chain(key(KeyCode::Delete)),
    );
    assert_eq!(app.world().get::<UiTextInput>(field).unwrap().value, "elay");
    let ctrl = |phase| InputEdgeKind::Key {
        key: KeyCode::ControlLeft,
        phase,
    };
    for (shortcut, expected) in [(KeyCode::KeyZ, "Relay"), (KeyCode::KeyY, "elay")] {
        drive(
            &mut app,
            [ctrl(Pressed)]
                .into_iter()
                .chain(key(shortcut))
                .chain([ctrl(Released)]),
        );
        assert_eq!(
            app.world().get::<UiTextInput>(field).unwrap().value,
            expected
        );
    }
    let mut observed = app
        .world()
        .resource::<Messages<UiWidgetEvent>>()
        .get_cursor_current();
    drive(
        &mut app,
        [Pressed, Released].map(|phase| InputEdgeKind::Gamepad {
            gamepad: 5,
            kind: GamepadInputKind::Button {
                button: GamepadButton::South,
                phase,
            },
        }),
    );
    assert!(observed.read(app.world().resource::<Messages<UiWidgetEvent>>()).any(|event| {
        matches!(event, UiWidgetEvent::TextSubmitted { target, value, .. } if *target == field && value == "elay")
    }));
}
