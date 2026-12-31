use std::sync::Arc;

use nara::{
    app::App,
    asset::AssetPlugin,
    audio::{AudioBusId, AudioMixer, AudioPlugin},
    ecs::bevy_ecs::{
        message::Messages,
        schedule::{IntoScheduleConfigs, Schedule},
    },
    input::InputPlugin,
    ui::{
        UiActionEvent, UiPlugin,
        core::{
            ActiveInputDevice, ChangeSource, EditMode, EditPhase, InputEvent, KeyCode, KeyStroke,
            Modifiers, NavDirection, PointerButton, PointerId, PseudoState, SeatId, UiAction,
            Utf16Range, layout::ViewportMetrics, semantics::SemanticsRole, text::Blob,
        },
    },
};

use crate::{
    audio::{ARRIVAL_BUS, MENU_BUS, MenuSounds},
    campaign::Campaign,
    desktop::{
        menu::{MenuFlow, MenuOrigin, Screen, route},
        settings as game_settings,
    },
};

use super::*;

fn prepare(document: &mut UiDocument) {
    document
        .prepare(ViewportMetrics::new([768.0, 480.0]), 1.5, 0.0)
        .unwrap();
}

fn node(document: &UiDocument, key: &str) -> NodeId {
    document
        .tree()
        .find_by_key(document.root(), key)
        .unwrap_or_else(|| panic!("missing {key}"))
}

fn pointer_button(document: &UiDocument, key: &str, fraction: f32, pressed: bool) -> InputEvent {
    let bounds = document.tree().visual_bounds(node(document, key)).unwrap();
    let point = [
        bounds.x + bounds.width * fraction,
        bounds.y + bounds.height * 0.5,
    ];
    if pressed {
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
    }
}

fn button(document: &mut UiDocument, key: &str, fraction: f32, pressed: bool) -> bool {
    let event = pointer_button(document, key, fraction, pressed);
    document.dispatch(event).consumed
}

fn click(document: &mut UiDocument, key: &str, fraction: f32) {
    assert!(button(document, key, fraction, true));
    assert!(button(document, key, fraction, false));
}

fn gamepad_confirm(seat: SeatId) -> InputEvent {
    InputEvent::Confirm {
        device: ActiveInputDevice::Gamepad,
        seat,
    }
}

fn gamepad_cancel(seat: SeatId) -> InputEvent {
    InputEvent::Cancel {
        device: ActiveInputDevice::Gamepad,
        seat,
    }
}

fn gamepad_navigate(seat: SeatId, direction: NavDirection) -> InputEvent {
    InputEvent::Navigate {
        direction,
        device: ActiveInputDevice::Gamepad,
        seat,
    }
}

fn key_down(key: KeyCode) -> InputEvent {
    InputEvent::KeyDown {
        stroke: KeyStroke::logical(key, Modifiers::default()),
        repeat: false,
    }
}

#[test]
fn title_sector_picker_commits_only_unlocked_choices() {
    for unlocked in [false, true] {
        let mut world = World::new();
        world.insert_non_send(Ui::default());
        world.init_resource::<Campaign>();
        if unlocked {
            world.resource_mut::<Campaign>().progress.sector_one_best_ms = Some(3_175);
        }
        let title = View::mount(
            &mut world,
            Page::Title,
            &Settings::default(),
            unlocked,
            0,
            "",
        )
        .unwrap();
        let id = title.id();
        let picker = title.node(&world, "sector-picker").unwrap();
        let mut flow = MenuFlow::new();
        flow.view = Some(title);
        for (key, expected) in [
            ("picker-next", usize::from(unlocked)),
            ("picker-previous", 0),
        ] {
            let edits = {
                let mut ui = world.non_send_mut::<Ui>();
                let mut document = ui.document_mut(id).unwrap();
                prepare(&mut document);
                assert_eq!(document.tree().visual_bounds(picker).unwrap().height, 38.0);
                assert_eq!(
                    document.tree().semantic_node(picker).unwrap().role,
                    SemanticsRole::ListBox
                );
                for key in ["continue", "picker-next"] {
                    assert_eq!(
                        document
                            .tree()
                            .pseudo_state(node(&document, key))
                            .contains(PseudoState::DISABLED),
                        !unlocked
                    );
                }
                if key == "picker-next" && !unlocked {
                    button(&mut document, key, 0.5, true);
                    button(&mut document, key, 0.5, false);
                    assert!(!document.drain_actions().iter().any(|action| {
                        matches!(
                            action,
                            UiAction::SetPath {
                                mode: EditMode::Absolute(UiValue::I64(1)),
                                ..
                            }
                        )
                    }));
                    continue;
                }
                click(&mut document, key, 0.5);
                assert_eq!(document.tree().focused(), Some(picker));
                document.drain_actions()
            };
            for action in edits
                .into_iter()
                .filter(|action| matches!(action, UiAction::SetPath { .. }))
            {
                flow.action(
                    &mut world,
                    UiActionEvent {
                        ui: id,
                        name: Some(SECTOR_PATH.into()),
                        action,
                    },
                )
                .unwrap();
            }
            assert_eq!(
                flow.view.as_ref().unwrap().selected_sector(&world),
                expected
            );
        }
        flow.view.take().unwrap().unmount(&mut world);
        assert!(world.non_send::<Ui>().document(id).is_none());
    }
}

#[test]
fn recovered_campaign_unlocks_continue_on_the_mounted_title() {
    use crate::desktop::menu::sync_title_progress;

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
fn conditional_focus_targets_exist_before_first_presentation() {
    let mut world = World::new();
    world.insert_non_send(Ui::default());
    for (page, key) in [
        (Page::Title, "continue"),
        (Page::Result { cleared: false }, "retry"),
        (Page::Result { cleared: true }, "title"),
    ] {
        let view = View::mount(&mut world, page, &Settings::default(), true, 0, "").unwrap();
        let doc = view.document(&world).unwrap();
        let order = doc
            .tree()
            .sequential_focus_order(doc.root(), SeatId::PRIMARY);
        assert!(order.contains(&node(&doc, key)));
        drop(doc);
        view.unmount(&mut world);
    }
}

#[test]
fn pause_page_leaves_default_and_rebound_resume_keys_for_action_resolution() {
    let mut doc = View::build(Page::Paused, &Settings::default(), false, 0, "").unwrap();
    prepare(&mut doc);
    doc.set_focus(Some(node(&doc, "settings")));
    for event in [
        key_down(KeyCode::Character("p".into())),
        InputEvent::Cancel {
            device: ActiveInputDevice::Keyboard,
            seat: SeatId::PRIMARY,
        },
    ] {
        assert!(!doc.dispatch(event).consumed);
    }
    assert!(doc.dispatch(gamepad_confirm(SeatId::PRIMARY)).consumed);
    assert!(has_trigger(&mut doc, "settings"));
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
fn settings_commit_native_edits_and_preserve_scroll_on_sync() {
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
    let thumb = node(&document, "master-thumb");
    assert_eq!(
        document.tree().semantic_node(thumb).unwrap().role,
        SemanticsRole::Slider
    );
    assert!(button(&mut document, "master", 0.36, true));
    document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point: [bounds.x + bounds.width * 0.62, bounds.y - 50.0],
        delta: [30.0, -60.0],
    });
    let mut drag = document.drain_actions();
    assert!(drag.iter().any(|action| matches!(
        action,
        UiAction::SetPath {
            phase: EditPhase::Live,
            ..
        }
    )));
    assert!(drag.iter().all(|action| !matches!(
        action,
        UiAction::SetPath {
            phase: EditPhase::Commit,
            ..
        }
    )));
    assert!(button(&mut document, "master", 0.49, false));
    drag.extend(document.drain_actions());
    let transactions: Vec<_> = drag
        .iter()
        .filter_map(|action| match action {
            UiAction::SetPath { phase, tx, .. } => Some((*phase, *tx)),
            _ => None,
        })
        .collect();
    let Some(&(EditPhase::Begin, tx)) = transactions.first() else {
        panic!("slider published no Begin: {transactions:?}");
    };
    assert!(transactions.iter().all(|&(_, observed)| observed == tx));
    assert_eq!(
        accept_edits(&mut document, drag),
        [("settings.master".into(), UiValue::F64(0.5))]
    );
    assert_eq!(document.tree().focused(), Some(thumb));

    assert!(
        document
            .dispatch(key_down(KeyCode::Arrow(NavDirection::Left)))
            .consumed
    );
    assert_eq!(
        host_edits(&mut document),
        [("settings.master".into(), UiValue::F64(0.45))]
    );
    assert!(document.dispatch(gamepad_confirm(SeatId::PRIMARY)).consumed);
    assert!(
        document
            .dispatch(gamepad_navigate(SeatId::PRIMARY, NavDirection::Up))
            .consumed
    );
    assert_eq!(
        host_edits(&mut document),
        [("settings.master".into(), UiValue::F64(0.5))]
    );
    assert!(document.dispatch(gamepad_cancel(SeatId::PRIMARY)).consumed);
    assert!(!has_trigger(&mut document, "back"));
    assert_eq!(document.tree().focused(), Some(thumb));

    click(&mut document, "picker-next", 0.5);
    let muted = node(&document, "muted");
    assert_eq!(
        document.tree().semantic_node(muted).unwrap().role,
        SemanticsRole::Switch
    );
    document.set_focus(Some(muted));
    assert!(document.dispatch(gamepad_confirm(SeatId::PRIMARY)).consumed);
    assert_eq!(
        host_edits(&mut document),
        [
            ("settings.window_mode".into(), UiValue::I64(1)),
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
fn gamepad_diagonals_route_spatially_until_a_seat_engages_a_control() {
    let seat = SeatId(7);
    let mut title = View::build(Page::Title, &Settings::default(), true, 0, "").unwrap();
    prepare(&mut title);
    let new_run = node(&title, "new-run");
    title.set_focus(Some(new_run));
    assert!(
        title
            .dispatch(gamepad_navigate(seat, NavDirection::DownLeft))
            .consumed
    );
    assert_eq!(
        title.tree().input_navigation(),
        Some(NavDirection::DownLeft)
    );
    assert_ne!(title.tree().focused_for_seat(seat), Some(new_run));
    assert!(host_edits(&mut title).is_empty());

    use NavDirection::{DownLeft, DownRight, UpLeft, UpRight};
    for (direction, expected) in [
        (UpLeft, 0.45),
        (DownLeft, 0.45),
        (UpRight, 0.55),
        (DownRight, 0.55),
    ] {
        let mut settings = Settings::default();
        settings.master = 0.5;
        let mut document = View::build(Page::Settings, &settings, false, 0, "").unwrap();
        prepare(&mut document);
        let thumb = node(&document, "master-thumb");
        document.set_focus(Some(thumb));
        assert!(document.dispatch(gamepad_confirm(seat)).consumed);
        assert!(document.tree().gamepad_engaged_for_seat(seat));
        assert!(host_edits(&mut document).is_empty());

        assert!(
            document
                .dispatch(gamepad_navigate(seat, direction))
                .consumed
        );
        assert_eq!(document.tree().focused_for_seat(seat), Some(thumb));
        let actions = document.drain_actions();
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, UiAction::SetPath {
            seat: origin, surface, source_kind: ChangeSource::Gamepad, phase: EditPhase::Commit, ..
        } if *origin == seat && surface.root == document.root()))
        );
        assert_eq!(
            accept_edits(&mut document, actions),
            [("settings.master".into(), UiValue::F64(expected))]
        );
        assert!(document.dispatch(gamepad_cancel(seat)).consumed);
        assert!(!document.tree().gamepad_engaged_for_seat(seat));
        assert!(!has_trigger(&mut document, "back"));
        assert!(document.dispatch(gamepad_cancel(seat)).consumed);
        assert!(has_trigger(&mut document, "back"));
    }
}

#[test]
fn diagonal_sector_selection_respects_the_locked_option() {
    use NavDirection::{DownLeft, UpRight};

    let seat = SeatId::PRIMARY;
    for unlocked in [false, true] {
        let mut document = View::build(Page::Title, &Settings::default(), unlocked, 0, "").unwrap();
        prepare(&mut document);
        let picker = node(&document, "sector-picker");
        document.set_focus(Some(picker));
        assert!(document.dispatch(gamepad_confirm(seat)).consumed);
        assert!(document.tree().gamepad_engaged_for_seat(seat));
        assert!(host_edits(&mut document).is_empty());

        assert!(document.dispatch(gamepad_navigate(seat, UpRight)).consumed);
        let edits = host_edits(&mut document);
        if unlocked {
            assert_eq!(edits, [(SECTOR_PATH.into(), UiValue::I64(1))]);
            assert!(document.dispatch(gamepad_navigate(seat, DownLeft)).consumed);
            assert_eq!(
                host_edits(&mut document),
                [(SECTOR_PATH.into(), UiValue::I64(0))]
            );
        } else {
            assert!(edits.is_empty());
        }
        assert_eq!(document.tree().focused_for_seat(seat), Some(picker));
    }
}

#[test]
fn keyboard_volume_steps_from_a_saved_off_grid_value() {
    let mut settings = Settings::default();
    settings.master = 0.38;
    let mut document = View::build(Page::Settings, &settings, false, 0, "").unwrap();
    prepare(&mut document);
    let thumb = node(&document, "master-thumb");
    document.set_focus(Some(thumb));
    assert!(
        document
            .dispatch(key_down(KeyCode::Arrow(NavDirection::Right)))
            .consumed
    );
    assert_eq!(
        host_edits(&mut document),
        [("settings.master".into(), UiValue::F64(0.4))]
    );
    assert!(
        document
            .dispatch(key_down(KeyCode::Arrow(NavDirection::Down)))
            .consumed
    );
    assert_ne!(document.tree().focused(), Some(thumb));
    assert!(host_edits(&mut document).is_empty());
}

#[test]
fn callsign_text_commits_in_the_same_batch_apply_in_order() {
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    let commits = publish_input_batch(world, id, |document| {
        scroll_settings(document, 1_000.0);
        prepare(document);
        click(document, "callsign", 0.5);
        vec![
            InputEvent::KeyDown {
                stroke: KeyStroke::logical(
                    KeyCode::Character("a".into()),
                    Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                ),
                repeat: false,
            },
            InputEvent::TextCommit("NIGHT".into()),
            InputEvent::TextCommit(" RELAY".into()),
        ]
    });
    assert_eq!(
        commits,
        [
            UiValue::Str("NIGHT".into()),
            UiValue::Str("NIGHT RELAY".into())
        ]
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().callsign, "NIGHT RELAY");
    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(id).unwrap();
    prepare(&mut document);
    assert_eq!(
        document
            .tree()
            .text_edit(node(&document, "callsign"))
            .unwrap()
            .draft(),
        "NIGHT RELAY"
    );
}

#[test]
fn volume_arrow_adjustments_in_the_same_batch_apply_in_order() {
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    let commits = publish_input_batch(world, id, |document| {
        document.set_focus(Some(node(document, "master-thumb")));
        vec![key_down(KeyCode::Arrow(NavDirection::Right)); 2]
    });
    assert_eq!(commits, [UiValue::F64(0.55), UiValue::F64(0.60)]);
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().master, 0.60);
    assert_volume(world, id, "master", &[AudioBusId::MASTER], 0.60, "60%");
}

#[test]
fn volume_drag_previews_mixer_and_readout_then_restores_or_commits() {
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    let buses = [
        AudioBusId::SFX,
        AudioBusId::new(ARRIVAL_BUS),
        AudioBusId::new(MENU_BUS),
    ];
    assert_volume(world, id, "sfx", &buses, 0.5, "50%");

    assert!(
        publish_input_batch(world, id, |document| {
            vec![pointer_button(document, "sfx", 0.25, true)]
        })
        .is_empty()
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().sfx, 0.5);
    assert_volume(world, id, "sfx", &buses, 0.25, "25%");

    assert!(
        publish_input_batch(world, id, |document| {
            let bounds = document
                .tree()
                .visual_bounds(node(document, "sfx"))
                .unwrap();
            vec![InputEvent::PointerMove {
                id: PointerId::Mouse,
                point: [
                    bounds.x + bounds.width * 0.4,
                    bounds.y + bounds.height * 0.5,
                ],
                delta: [bounds.width * 0.15, 0.0],
            }]
        })
        .is_empty()
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().sfx, 0.5);
    assert_volume(world, id, "sfx", &buses, 0.4, "40%");

    assert!(
        publish_input_batch(world, id, |_| {
            vec![InputEvent::PointerCancel {
                id: PointerId::Mouse,
            }]
        })
        .is_empty()
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().sfx, 0.5);
    assert_volume(world, id, "sfx", &buses, 0.5, "50%");

    assert!(
        publish_input_batch(world, id, |document| {
            vec![pointer_button(document, "sfx", 0.75, true)]
        })
        .is_empty()
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().sfx, 0.5);
    assert_volume(world, id, "sfx", &buses, 0.75, "75%");

    assert_eq!(
        publish_input_batch(world, id, |document| {
            vec![pointer_button(document, "sfx", 0.75, false)]
        }),
        [UiValue::F64(0.75)]
    );
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().sfx, 0.75);
    assert_volume(world, id, "sfx", &buses, 0.75, "75%");
}

fn settings_menu() -> (App, UiId, Schedule) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock(), InputPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.init_resource::<Campaign>();
    let mut mixer = world.resource_mut::<AudioMixer>();
    for name in [ARRIVAL_BUS, MENU_BUS] {
        mixer.add_bus(AudioBusId::new(name)).unwrap();
    }
    let sounds = MenuSounds::register(world).unwrap();
    world.insert_resource(sounds);
    game_settings::install(world, None).unwrap();
    let mut settings = world.resource::<Settings>().clone();
    settings.master = 0.5;
    settings.sfx = 0.5;
    world.insert_resource(settings.clone());
    game_settings::apply(world).unwrap();
    let view = View::mount(world, Page::Settings, &settings, false, 0, "").unwrap();
    let id = view.id();
    let mut flow = MenuFlow::new();
    flow.screen = Screen::Settings(MenuOrigin::Title);
    flow.view = Some(view);
    world.insert_resource(flow);
    let mut schedule = Schedule::default();
    schedule.add_systems((route, game_settings::apply).chain());
    (app, id, schedule)
}

fn publish_input_batch(
    world: &mut World,
    id: UiId,
    inputs: impl FnOnce(&mut UiDocument) -> Vec<InputEvent>,
) -> Vec<UiValue> {
    let mut actions = Vec::new();
    let mut commits = Vec::new();
    {
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(id).unwrap();
        prepare(&mut document);
        for event in inputs(&mut document) {
            document.dispatch(event);
            for action in document.drain_actions() {
                let name = match &action {
                    UiAction::SetPath {
                        path, mode, phase, ..
                    } => {
                        if let (EditMode::Absolute(value), EditPhase::Commit) = (mode, phase) {
                            commits.push(value.clone());
                        }
                        document.data().resolve_path(*path)
                    }
                    UiAction::Trigger { action, .. } => {
                        document.data().action_interner().resolve(*action)
                    }
                    _ => None,
                };
                actions.push(UiActionEvent {
                    ui: id,
                    name: name.map(Into::into),
                    action,
                });
            }
        }
    }
    world
        .resource_mut::<Messages<UiActionEvent>>()
        .write_batch(actions);
    commits
}

fn assert_volume(
    world: &mut World,
    id: UiId,
    key: &str,
    buses: &[AudioBusId],
    gain: f32,
    readout: &str,
) {
    let mixer = world.resource::<AudioMixer>();
    for bus in buses {
        assert_eq!(mixer.bus_settings(bus).unwrap().volume, gain);
    }
    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(id).unwrap();
    prepare(&mut document);
    let tree = document.tree();
    let row = tree.parent(node(&document, key)).unwrap();
    let readout_node = tree.children(row).last().copied().unwrap();
    assert!(
        tree.text_content(readout_node)
            .is_some_and(|text| text.as_str() == readout)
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

    let committed = "夜航".repeat(crate::desktop::settings::CALLSIGN_MAX_CHARS / 2);
    document.dispatch(InputEvent::TextCommit(
        format!("\u{7}{committed}\u{2028}余り").into(),
    ));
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
    assert!(document.dispatch(key_down(KeyCode::Escape)).consumed);
    assert!(!has_trigger(&mut document, "back"));
    assert_eq!(document.tree().marked_range_utf16(callsign), None);
    assert_eq!(
        document.tree().text_edit(callsign).unwrap().draft(),
        committed
    );
    assert!(host_edits(&mut document).is_empty());

    document.dispatch(key_down(KeyCode::Enter));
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
    let actions = document.drain_actions();
    accept_edits(document, actions)
}

fn accept_edits(document: &mut UiDocument, actions: Vec<UiAction>) -> Vec<(String, UiValue)> {
    actions
        .into_iter()
        .filter_map(|action| {
            let UiAction::SetPath {
                path,
                mode: EditMode::Absolute(value),
                phase: EditPhase::Commit,
                ..
            } = &action
            else {
                return None;
            };
            let name = document.data().resolve_path(*path).unwrap().to_owned();
            publish_write(document, &action, &name, value.clone());
            Some((name, value.clone()))
        })
        .collect()
}

fn has_trigger(document: &mut UiDocument, expected: &str) -> bool {
    document.drain_actions().into_iter().any(|action| {
        matches!(action, UiAction::Trigger { action, .. } if document.data().action_interner().resolve(action) == Some(expected))
    })
}

#[test]
fn gamepad_adjusts_vibration_independently_of_audio_and_toggles_reduced_motion() {
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    let commits = publish_input_batch(world, id, |document| {
        document.set_focus(Some(node(document, "intensity-thumb")));
        vec![
            gamepad_confirm(SeatId::PRIMARY),
            gamepad_navigate(SeatId::PRIMARY, NavDirection::Left),
            gamepad_cancel(SeatId::PRIMARY),
        ]
    });
    assert_eq!(commits, [UiValue::F64(0.95)]);
    schedule.run(world);
    let commits = publish_input_batch(world, id, |document| {
        document.set_focus(Some(node(document, "reduce-motion")));
        vec![gamepad_confirm(SeatId::PRIMARY)]
    });
    assert_eq!(commits, [UiValue::Bool(true)]);
    schedule.run(world);
    let settings = world.resource::<Settings>();
    assert_eq!(settings.rumble_intensity, 0.95);
    assert!(settings.reduce_motion && settings.shake);
    assert_eq!((settings.master, settings.sfx), (0.5, 0.5));
}

#[test]
fn quality_picker_applies_each_tier_before_leaving_settings() {
    use nara::render_data::RenderQualityTier;
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    for (direction, expected) in [
        (NavDirection::Right, RenderQualityTier::Ultra),
        (NavDirection::Left, RenderQualityTier::High),
        (NavDirection::Left, RenderQualityTier::Medium),
        (NavDirection::Left, RenderQualityTier::Low),
    ] {
        let commits = publish_input_batch(world, id, |document| {
            document.set_focus(Some(node(document, "quality")));
            vec![
                gamepad_confirm(SeatId::PRIMARY),
                gamepad_navigate(SeatId::PRIMARY, direction),
                gamepad_cancel(SeatId::PRIMARY),
            ]
        });
        assert_eq!(commits, [UiValue::I64(expected as i64)]);
        schedule.run(world);
        assert_eq!(world.resource::<Settings>().quality, expected);
        assert_eq!(*world.resource::<RenderQualityTier>(), expected);
    }
}

#[test]
fn retry_save_click_persists_both_live_snapshots_and_clears_only_settled_warnings() {
    use crate::{
        campaign::{PROGRESS_SLOT, SaveSnapshot, progress_config},
        desktop::storage,
    };
    use nara::{
        render_data::RenderQualityTier,
        save::{MemorySaveBackend, MemorySaveFault, prelude::*},
    };
    use std::time::Duration;

    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = || SaveStore::in_dir(directory.path());
    game_settings::install(world, Some(store())).unwrap();
    world.insert_resource(Campaign::load(store(), PROGRESS_SLOT).unwrap());
    world
        .resource_mut::<Campaign>()
        .clear(Duration::from_secs(9));
    world.resource_mut::<Settings>().quality = RenderQualityTier::Low;

    // Feed real terminal failures from the fault-injectable backend into the file-slot UI.
    let backend = MemorySaveBackend::default();
    let mut progress = ManagedSaveSlot::with_store_blocking(
        progress_config(PROGRESS_SLOT).unwrap(),
        SaveStore::with_backend(backend.clone()),
    );
    let mut settings = ManagedSaveSlot::with_store_blocking(
        game_settings::save_config().unwrap(),
        SaveStore::with_backend(backend.clone()),
    );
    backend
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    assert!(matches!(
        progress.checkpoint_blocking(world.resource::<Campaign>().progress),
        Err(SaveError::QuotaExceeded { .. })
    ));
    backend
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    assert!(matches!(
        settings.checkpoint_blocking(game_settings::SettingsSnapshot::from(
            world.resource::<Settings>()
        )),
        Err(SaveError::QuotaExceeded { .. })
    ));
    let mut warnings = storage::SaveWarnings::default();
    warnings.observe(&mut progress);
    warnings.observe(&mut settings);
    world.insert_resource(warnings);
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().quality, RenderQualityTier::Low);
    assert_eq!(
        world.resource::<Campaign>().progress.sector_one_best_ms,
        Some(9000)
    );
    world.resource_mut::<Settings>().set_callsign("夜间中继");
    world
        .resource_mut::<Campaign>()
        .clear(Duration::from_secs(5));
    publish_input_batch(world, id, |document| {
        let expected = "Progress storage is full.\nSettings storage is full.\nFree up space, then select Retry Save.";
        assert_eq!(
            value(document.data(), "menu.save_notice"),
            Some(&UiValue::Str(expected.into()))
        );
        [true, false]
            .map(|pressed| pointer_button(document, "retry-save", 0.5, pressed))
            .into()
    });
    schedule.run(world);
    world
        .resource_mut::<Campaign>()
        .save
        .as_mut()
        .unwrap()
        .flush_blocking()
        .unwrap();
    storage::refresh(world);
    assert_eq!(
        world.resource::<storage::SaveWarnings>().message(),
        "Settings storage is full.\nFree up space, then select Retry Save."
    );
    world
        .resource_mut::<ManagedSaveSlot<game_settings::SettingsSnapshot>>()
        .flush_blocking()
        .unwrap();
    world.init_resource::<nara::prelude::RealTime>();
    crate::desktop::poll_saves(world).unwrap();
    schedule.run(world);
    let saved = store()
        .load::<game_settings::SettingsSnapshot>(game_settings::SAVE_SLOT)
        .unwrap()
        .into_settings();
    assert_eq!(saved.callsign, "夜间中继");
    assert_eq!(saved.quality, RenderQualityTier::Low);
    assert_eq!(
        store()
            .load::<SaveSnapshot>(PROGRESS_SLOT)
            .unwrap()
            .sector_one_best_ms,
        Some(5000)
    );
    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(id).unwrap();
    prepare(&mut document);
    assert_eq!(
        value(document.data(), "menu.save_notice"),
        Some(&UiValue::Str("".into()))
    );
    assert!(
        document
            .tree()
            .find_by_key(document.root(), "retry-save")
            .is_none()
    );
}

#[test]
fn same_batch_quality_steps_read_back_each_committed_index() {
    use NavDirection::{Left, Right};
    use nara::render_data::RenderQualityTier;
    for pad in [false, true] {
        for (second, expected) in [
            (Left, RenderQualityTier::Low),
            (Right, RenderQualityTier::High),
        ] {
            let (mut app, id, mut schedule) = settings_menu();
            let world = app.world_mut().unwrap();
            let commits = publish_input_batch(world, id, |doc| {
                doc.set_focus(Some(node(doc, "quality")));
                if pad {
                    vec![
                        gamepad_confirm(SeatId::PRIMARY),
                        gamepad_navigate(SeatId::PRIMARY, Left),
                        gamepad_navigate(SeatId::PRIMARY, second),
                        gamepad_cancel(SeatId::PRIMARY),
                    ]
                } else {
                    vec![
                        key_down(KeyCode::Arrow(Left)),
                        key_down(KeyCode::Arrow(second)),
                    ]
                }
            });
            assert_eq!(commits, [UiValue::I64(1), UiValue::I64(expected as i64)]);
            schedule.run(world);
            assert_eq!(world.resource::<Settings>().quality, expected);
            assert_eq!(*world.resource::<RenderQualityTier>(), expected);
        }
    }
}

#[test]
fn remote_quality_refreshes_the_mounted_picker_without_input() {
    use nara::{render_data::RenderQualityTier, save::prelude::*};
    let (mut app, id, mut schedule) = settings_menu();
    let world = app.world_mut().unwrap();
    schedule.run(world);
    let offset = {
        let mut ui = world.non_send_mut::<Ui>();
        let mut doc = ui.document_mut(id).unwrap();
        prepare(&mut doc);
        scroll_settings(&mut doc, 1500.0);
        prepare(&mut doc);
        click(&mut doc, "callsign", 0.5);
        doc.dispatch(InputEvent::ImePreedit {
            text: "relay".into(),
            selection_utf16: Some(Utf16Range::new(5, 5)),
        });
        prepare(&mut doc);
        assert!(
            doc.tree()
                .marked_range_utf16(node(&doc, "callsign"))
                .is_some()
        );
        assert_eq!(
            value(doc.data(), "settings.quality"),
            Some(&UiValue::I64(2))
        );
        doc.tree().scroll_offset(node(&doc, "settings-scroll"))
    };
    let directory = tempfile::tempdir().unwrap();
    let store = SaveStore::in_dir(directory.path());
    let mut remote = world.resource::<Settings>().clone();
    remote.quality = RenderQualityTier::Ultra;
    store
        .save(
            game_settings::SAVE_SLOT,
            &game_settings::SettingsSnapshot::from(&remote),
        )
        .unwrap();
    world.insert_resource(ManagedSaveSlot::with_store(
        game_settings::save_config().unwrap(),
        store,
    ));
    world.init_resource::<nara::prelude::RealTime>();
    let start = std::time::Instant::now();
    while world.resource::<Settings>().quality != remote.quality {
        game_settings::poll_save(world).unwrap();
        assert!(start.elapsed().as_secs() < 5);
        std::thread::yield_now();
    }
    schedule.run(world);
    assert_eq!(world.resource::<Settings>().master, 0.5);
    let mut ui = world.non_send_mut::<Ui>();
    let mut doc = ui.document_mut(id).unwrap();
    prepare(&mut doc);
    assert_eq!(
        value(doc.data(), "settings.quality"),
        Some(&UiValue::I64(3))
    );
    assert_eq!(doc.tree().focused(), Some(node(&doc, "callsign")));
    assert!(
        doc.tree()
            .marked_range_utf16(node(&doc, "callsign"))
            .is_some()
    );
    assert_eq!(
        doc.tree().scroll_offset(node(&doc, "settings-scroll")),
        offset
    );
}

#[test]
fn short_windows_keep_retry_visible_navigable_and_restore_focus() {
    use crate::desktop::storage::SaveWarnings;
    for extent in [[640., 420.], [800., 480.]] {
        for (page, start) in [(Page::Title, "new-run"), (Page::Settings, "back")] {
            let mut world = World::new();
            world.insert_non_send(Ui::default());
            let settings = Settings::default();
            let view = View::mount(&mut world, page, &settings, false, 0, "").unwrap();
            let warnings = SaveWarnings::dual_quota();
            assert_eq!(warnings.message().lines().count(), 5);
            world.insert_resource(warnings);
            view.sync(&mut world, &settings, "", None).unwrap();
            {
                let mut ui = world.non_send_mut::<Ui>();
                let mut doc = ui.document_mut(view.id()).unwrap();
                doc.prepare(ViewportMetrics::new(extent), 1., 0.).unwrap();
                let retry = node(&doc, "retry-save");
                let bounds = doc.tree().visual_bounds(retry).unwrap();
                assert!(
                    bounds.x >= 0.
                        && bounds.y >= 0.
                        && bounds.x + bounds.width <= extent[0]
                        && bounds.y + bounds.height <= extent[1]
                        && bounds.height >= 36.,
                    "{page:?} {extent:?}: {bounds:?}"
                );
                for event in [
                    key_down(KeyCode::Tab),
                    gamepad_navigate(SeatId::PRIMARY, NavDirection::Down),
                ] {
                    let from = node(&doc, start);
                    doc.set_focus(Some(from));
                    doc.dispatch(event);
                    assert_eq!(doc.tree().focused(), Some(retry), "{page:?} {extent:?}");
                    assert!(
                        doc.tree()
                            .pseudo_state(retry)
                            .contains(PseudoState::FOCUS_VISIBLE)
                    );
                }
                doc.prepare(ViewportMetrics::new(extent), 1., 0.).unwrap();
                assert!(doc.draw_list().commands().iter().any(|cmd| matches!(cmd,
                    nara::ui::render::DrawCmd::SdfQuad { bounds: quad, border_width, .. }
                        if *quad == bounds && border_width.0 == [3.; 4]
                )));
                doc.dispatch(gamepad_confirm(SeatId::PRIMARY));
                assert!(has_trigger(&mut doc, "retry-save"));
            }
            world.insert_resource(SaveWarnings::default());
            view.sync(&mut world, &settings, "", None).unwrap();
            let mut ui = world.non_send_mut::<Ui>();
            let mut doc = ui.document_mut(view.id()).unwrap();
            doc.prepare(ViewportMetrics::new(extent), 1., 0.).unwrap();
            assert_eq!(doc.tree().focused(), Some(node(&doc, start)));
            assert!(doc.tree().find_by_key(doc.root(), "retry-save").is_none());
        }
    }
}
