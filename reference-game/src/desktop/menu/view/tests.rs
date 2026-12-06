use std::sync::Arc;

use nara::ui::core::{
    ActiveInputDevice, EditMode, EditPhase, InputEvent, KeyCode, KeyStroke, Modifiers,
    NavDirection, PointerButton, PointerId, PseudoState, SeatId, UiAction, Utf16Range,
    layout::ViewportMetrics, text::Blob,
};

use super::*;

fn prepare(document: &mut UiDocument) {
    document
        .prepare(ViewportMetrics::new([768.0, 480.0]), 1.5, 0.0)
        .unwrap();
}

fn node(document: &UiDocument, key: &str) -> NodeId {
    find_node(document.tree(), document.root(), key).unwrap_or_else(|| panic!("missing {key}"))
}

fn button(document: &mut UiDocument, key: &str, fraction: f32, pressed: bool) {
    let bounds = document.tree().visual_bounds(node(document, key)).unwrap();
    let point = [
        bounds.x + bounds.width * fraction,
        bounds.y + bounds.height * 0.5,
    ];
    let event = if pressed {
        InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        }
    } else {
        InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        }
    };
    assert!(document.dispatch(event).consumed);
}

fn click(document: &mut UiDocument, key: &str, fraction: f32) {
    button(document, key, fraction, true);
    button(document, key, fraction, false);
}

#[test]
fn title_sector_picker_keeps_its_bounds_clicks_and_unlock_rule() {
    let mut world = World::new();
    world.insert_non_send(Ui::default());
    let mut check = |unlocked, initial, results| {
        let title = View::mount(
            &mut world,
            Page::Title,
            &Settings::default(),
            unlocked,
            initial,
            "",
        )
        .unwrap();
        let picker = title.node(&world, "sector-picker").unwrap();
        for (fraction, expected) in results {
            let mut ui = world.non_send_mut::<Ui>();
            let mut document = ui.document_mut(title.id()).unwrap();
            prepare(&mut document);
            assert_eq!(document.tree().visual_bounds(picker).unwrap().height, 38.0);
            let disabled = document
                .tree()
                .pseudo_state(node(&document, "continue"))
                .contains(PseudoState::DISABLED);
            assert_eq!(disabled, !unlocked);
            click(&mut document, "sector-picker", fraction);
            assert_eq!(document.tree().focused(), Some(picker));
            drop(document);
            assert_eq!(title.selected_sector(&world), expected);
        }
        let id = title.id();
        title.unmount(&mut world);
        assert!(world.non_send::<Ui>().document(id).is_none());
    };
    check(true, 0, [(0.9, 1), (0.1, 0)]);
    check(false, 1, [(0.9, 0), (0.1, 0)]);
}

#[test]
fn recovered_campaign_unlocks_continue_on_the_mounted_title() {
    use crate::{
        campaign::Campaign,
        desktop::menu::{MenuFlow, sync_title_progress},
    };

    let mut world = World::new();
    world.insert_non_send(Ui::default());
    world.init_resource::<Campaign>();
    let title = View::mount(&mut world, Page::Title, &Settings::default(), false, 0, "").unwrap();
    let id = title.id();
    let mut flow = MenuFlow::new();
    flow.view = Some(title);
    world.insert_resource(flow);
    let continue_disabled = |world: &mut World| {
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(id).unwrap();
        prepare(&mut document);
        document
            .tree()
            .pseudo_state(node(&document, "continue"))
            .contains(PseudoState::DISABLED)
    };
    assert!(continue_disabled(&mut world));

    world.resource_mut::<Campaign>().progress.sector_one_best_ms = Some(3_175);
    sync_title_progress(&mut world);

    assert_eq!(world.resource::<MenuFlow>().ui_id(), Some(id));
    assert!(!continue_disabled(&mut world));
}

#[test]
fn menu_confirmation_and_cancel_emit_the_page_actions() {
    for (page, event, action) in [
        (
            Page::Paused,
            InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            },
            "resume",
        ),
        (
            Page::Result { cleared: false },
            InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            },
            "retry",
        ),
        (
            Page::Result { cleared: true },
            InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            },
            "title",
        ),
        (
            Page::Settings,
            InputEvent::Cancel {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            },
            "back",
        ),
    ] {
        let mut document = View::build(page, &Settings::default(), false, 0, "").unwrap();
        prepare(&mut document);
        assert!(document.dispatch(event).consumed);
        assert!(has_trigger(&mut document, action));
    }
}

#[test]
fn settings_preserve_gesture_updates_and_retained_scroll_on_sync() {
    let mut settings = Settings::default();
    let mut world = World::new();
    world.insert_non_send(Ui::default());
    let view = View::mount(&mut world, Page::Settings, &settings, false, 0, "").unwrap();
    let scroll = view.node(&world, "settings-scroll").unwrap();
    let master = view.node(&world, "master").unwrap();
    assert!(view.node(&world, "rebind-pause-keyboard").is_some());
    let slot = view.binding("rebind-pause-keyboard").unwrap();
    assert_eq!(
        view.setting("settings.master"),
        Some(SettingControl::Master)
    );
    assert_eq!(view.setting("master"), None);

    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(view.id()).unwrap();
    prepare(&mut document);
    let bounds = document.tree().visual_bounds(master).unwrap();
    assert!(bounds.width > 100.0);
    button(&mut document, "master", 0.36, true);
    document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point: [bounds.x + bounds.width * 0.62, bounds.y - 50.0],
        delta: [30.0, -60.0],
    });
    button(&mut document, "master", 0.49, false);
    document.dispatch(InputEvent::KeyDown {
        stroke: KeyStroke::logical(KeyCode::Arrow(NavDirection::Left), Modifiers::default()),
        repeat: false,
    });
    assert!(
        document
            .dispatch(InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            })
            .consumed
    );
    assert!(
        document
            .dispatch(InputEvent::Navigate {
                direction: NavDirection::Up,
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            })
            .consumed
    );
    assert!(
        document
            .dispatch(InputEvent::Cancel {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            })
            .consumed
    );
    assert_eq!(document.tree().focused(), Some(master));
    click(&mut document, "window-mode", 0.94);
    let muted = node(&document, "muted");
    document.set_focus(Some(muted));
    assert!(
        document
            .dispatch(InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                seat: SeatId::PRIMARY,
            })
            .consumed
    );
    let actions = host_edits(&mut document);
    assert_eq!(
        actions,
        [
            ("settings.master".into(), UiValue::F64(f64::from(0.35_f32))),
            ("settings.master".into(), UiValue::F64(f64::from(0.60_f32))),
            ("settings.master".into(), UiValue::F64(f64::from(0.50_f32))),
            ("settings.master".into(), UiValue::F64(f64::from(0.45_f32))),
            ("settings.master".into(), UiValue::F64(f64::from(0.50_f32))),
            ("settings.window_mode".into(), UiValue::Bool(true)),
            ("settings.muted".into(), UiValue::Bool(true)),
        ]
    );

    let bounds = document.tree().visual_bounds(scroll).unwrap();
    assert!(bounds.height < 350.0 && bounds.height > 200.0, "{bounds:?}");
    scroll_settings(&mut document, 280.0);
    let offset = document.tree().scroll_offset(scroll);
    assert!(offset[1] > 0.0);
    let focused = document.tree().focused();
    drop(document);
    settings.master = 0.50;
    settings.borderless = true;
    settings.muted = true;
    view.sync(&mut world, &settings, "Press a new control.", Some(slot))
        .unwrap();
    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(view.id()).unwrap();
    prepare(&mut document);
    assert_eq!(document.tree().scroll_offset(scroll), offset);
    assert_eq!(document.tree().focused(), focused);
    assert_eq!(node(&document, "settings-scroll"), scroll);
    assert!(
        matches!(value(document.data(), "bindings.pause_keyboard"), Some(UiValue::Str(label)) if label.as_ref() == "Press a key…")
    );
}

#[test]
fn callsign_preedit_stays_local_and_commits_a_bounded_unicode_value() {
    let mut document = View::build(Page::Settings, &Settings::default(), false, 0, "").unwrap();
    let fonts: [&[u8]; 2] = [
        include_bytes!("../../../../assets/fonts/NotoSansSC-Callsign.otf"),
        include_bytes!("../../../../assets/fonts/NotoSansJP-Callsign.otf"),
    ];
    for font in fonts {
        document.register_font(Blob::new(Arc::new(font)));
    }
    prepare(&mut document);
    scroll_settings(&mut document, 1_000.0);
    prepare(&mut document);
    let callsign = node(&document, "callsign");
    click(&mut document, "callsign", 0.5);
    document.dispatch(InputEvent::KeyDown {
        stroke: KeyStroke::logical(
            KeyCode::Character("a".into()),
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        ),
        repeat: false,
    });
    document.dispatch(InputEvent::ImePreedit {
        text: "かな夜航".into(),
        selection_utf16: Some(Utf16Range::new(4, 4)),
    });
    prepare(&mut document);
    let ime = document.ime_query().unwrap();
    assert!(ime.cursor_area.width > 0.0 && ime.cursor_area.height > 0.0);
    assert_eq!(
        document.tree().marked_range_utf16(callsign),
        Some(Utf16Range::new(0, 4))
    );
    assert!(host_edits(&mut document).is_empty());
    assert_eq!(
        value(document.data(), "settings.callsign").and_then(UiValue::as_str),
        Some("PILOT")
    );

    let committed = "夜航".repeat(12);
    document.dispatch(InputEvent::TextCommit(format!("{committed}余り").into()));
    assert_eq!(document.tree().marked_range_utf16(callsign), None);
    assert_eq!(
        host_edits(&mut document),
        [(
            "settings.callsign".into(),
            UiValue::Str(committed.as_str().into())
        )]
    );
    document.dispatch(InputEvent::ImePreedit {
        text: "かな".into(),
        selection_utf16: Some(Utf16Range::new(2, 2)),
    });
    document.dispatch(InputEvent::ImePreedit {
        text: "".into(),
        selection_utf16: None,
    });
    assert_eq!(
        document.tree().text_edit(callsign).unwrap().draft(),
        committed
    );
    assert!(host_edits(&mut document).is_empty());

    document.dispatch(InputEvent::KeyDown {
        stroke: KeyStroke::logical(KeyCode::Enter, Modifiers::default()),
        repeat: false,
    });
    assert!(has_trigger(&mut document, "callsign-submit"));
    assert!(document.tree().is_text_editing(callsign));
}

fn scroll_settings(document: &mut UiDocument, y: f32) {
    let viewport = document
        .tree()
        .visual_bounds(node(document, "settings-scroll"))
        .unwrap();
    assert!(
        document
            .dispatch(InputEvent::Wheel {
                id: PointerId::Mouse,
                point: [
                    viewport.x + viewport.width * 0.5,
                    viewport.y + viewport.height * 0.5
                ],
                delta: [0.0, y],
                modifiers: Modifiers::default(),
            })
            .consumed
    );
}

fn host_edits(document: &mut UiDocument) -> Vec<(String, UiValue)> {
    document
        .drain_actions()
        .into_iter()
        .filter_map(|action| {
            let UiAction::SetPath {
                path,
                mode: EditMode::Absolute(value),
                phase: EditPhase::Commit,
                ..
            } = action
            else {
                return None;
            };
            Some((
                document.data().resolve_path(path).unwrap().to_owned(),
                value,
            ))
        })
        .collect()
}

fn has_trigger(document: &mut UiDocument, expected: &str) -> bool {
    document.drain_actions().into_iter().any(|action| {
        matches!(action, UiAction::Trigger { action, .. } if document.data().action_interner().resolve(action) == Some(expected))
    })
}
