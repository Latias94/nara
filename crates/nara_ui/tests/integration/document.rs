#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use std::sync::Arc;

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use fret_core::{
    ChangeSource, EditMode, EditPhase, NavDirection, PointerButton, PointerId, Utf16Range,
    text::Blob,
};
use fret_core::{InputEvent, KeyCode, KeyStroke, layout::ViewportMetrics};
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use fret_data::BlueprintError;
use fret_data::{UiAction, UiValue};
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use nara_ui::parse_blueprint;
use nara_ui::{FretHostBindings, UiAssetError, UiDocument};

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[path = "../support/document.rs"]
mod support;
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
use support::{CALLSIGN_FONT, SOURCE, blueprint, center, metrics};

const CONTROL_RELOAD: &[u8] = include_bytes!("../fixtures/control_reload.fretb");

fn press(key: KeyCode) -> InputEvent {
    InputEvent::KeyDown {
        stroke: KeyStroke::logical(key, Default::default()),
        repeat: false,
    }
}

#[test]
fn binary_patch_keeps_nodes_focus_data_and_queued_actions_on_settlement_failure() {
    use nara_app::{App, CoreStage};
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource,
        fret::FretDocumentAsset,
        reload_asset_product_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_input::InputPlugin;
    use nara_render_core::RenderTarget;
    use nara_ui::{Ui, UiDocumentAsset, UiPlugin, UiSurfaceMode, mount_ui_asset};

    let asset_id = "0193a100-1111-7000-8000-000000000095".parse().unwrap();
    let reference = AssetProductRef::primary(asset_id);
    let source = |bytes: &[u8], bindings| {
        let cooked = FretDocumentAsset::new(
            bytes.into(),
            bindings,
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_id_path(asset_id), cooked.encode_cooked().unwrap())
            .unwrap();
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [(asset_id, NpakEntryKind::FretBundle)],
        )
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    app.set_asset_source(source(
        CONTROL_RELOAD,
        FretHostBindings {
            externs: vec!["rows".into(), "label".into()],
            actions: vec!["hud.pulse".into()],
            ..Default::default()
        },
    ))
    .unwrap();
    let ui_id = mount_ui_asset(
        app.world_mut().unwrap(),
        reference,
        "Hud",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )
    .unwrap();
    let (root, button, rows, label, snapshot) = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = ui.document_mut(ui_id).unwrap();
        let rows = document.data().find_path("rows").unwrap();
        let label = document.data().find_path("label").unwrap();
        assert!(
            document
                .data_mut()
                .set(rows, vec![1_i64.into(), 2_i64.into()].into())
        );
        assert!(
            document
                .data_mut()
                .set(label, UiValue::Str("Keep this".into()))
        );
        document
            .prepare(ViewportMetrics::new([320.0, 240.0]), 1.0, 0.0)
            .unwrap();
        let root = document.root();
        let button = document.tree().find_by_key(root, "previous").unwrap();
        document.set_focus(Some(button));
        (root, button, rows, label, document.data().snapshot())
    };
    // Queue the action after native input publication and before the reload in Extract.
    app.add_systems(
        CoreStage::PostUpdate,
        move |mut ui: nara_ecs::NonSendMut<Ui>| {
            let mut document = ui.document_mut(ui_id).unwrap();
            assert!(document.dispatch(press(KeyCode::Enter)).consumed);
            assert!(document.tree().has_input_output());
        },
    )
    .unwrap();

    app.set_asset_source(source(
        include_bytes!("../fixtures/control_reload_rejected.fretb"),
        FretHostBindings {
            externs: vec!["rows".into()],
            ..Default::default()
        },
    ))
    .unwrap();
    reload_asset_product_sync::<UiDocumentAsset>(app.world_mut().unwrap(), reference).unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();

    let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
    let error = ui
        .reload_error(ui_id)
        .expect("controller settlement must reject the reload");
    assert!(error.contains("@bounded maximum"), "{error}");
    drop(error);
    let mut document = ui.document_mut(ui_id).unwrap();
    assert_eq!(document.root(), root);
    assert_eq!(document.tree().find_by_key(root, "previous"), Some(button));
    assert_eq!(document.tree().find_by_key(root, "candidate"), None);
    assert_eq!(document.tree().focused(), Some(button));
    assert_eq!(document.data().find_path("rows"), Some(rows));
    assert_eq!(document.data().find_path("label"), Some(label));
    assert_eq!(document.data().snapshot(), snapshot);
    let actions = document
        .publish_actions()
        .unwrap()
        .into_actions()
        .collect::<Vec<_>>();
    assert!(
        matches!(actions.as_slice(), [UiAction::Trigger { source, action, .. }]
        if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse")),
        "{actions:?}"
    );
    assert!(document.drain_actions().is_empty());
}

#[test]
fn embedded_binary_mount_binds_externs_and_emits_declared_actions() {
    let mut document = UiDocument::from_fretb(CONTROL_RELOAD, "Hud").unwrap();
    let rows = document.data().find_path("rows").unwrap();
    let label = document.data().find_path("label").unwrap();
    assert!(document.data_mut().set(rows, vec![UiValue::I64(1)].into()));
    assert!(document.data_mut().set(label, UiValue::Str("Ready".into())));
    document
        .prepare(ViewportMetrics::new([320.0, 240.0]), 1.0, 0.0)
        .unwrap();
    let button = document
        .tree()
        .find_by_key(document.root(), "previous")
        .unwrap();
    document.set_focus(Some(button));
    assert!(document.dispatch(press(KeyCode::Enter)).consumed);
    assert!(matches!(
        document.drain_actions().as_slice(),
        [UiAction::Trigger { source, action, .. }]
            if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse")
    ));

    let mut restricted = UiDocument::from_fretb_with_bindings(
        CONTROL_RELOAD,
        "Hud",
        FretHostBindings {
            externs: vec!["label".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(restricted.data().find_path("label").is_some());
    assert!(restricted.data().find_path("rows").is_none());
    restricted
        .prepare(ViewportMetrics::new([320.0, 240.0]), 1.0, 0.0)
        .unwrap();
    let button = restricted
        .tree()
        .find_by_key(restricted.root(), "previous")
        .unwrap();
    restricted.set_focus(Some(button));
    restricted.dispatch(press(KeyCode::Enter));
    assert_eq!(
        restricted.publish_actions().unwrap().into_actions().count(),
        0
    );
}

fn load_with_audio_links(
    paths: &[&str],
) -> Result<nara_asset::Handle<nara_ui::UiDocumentAsset>, nara_asset::AssetLoadError> {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetSourcePath, NpakEntryKind,
        RuntimeAssetMode, RuntimeAssetSource,
        fret::{FretAssetLink, FretDocumentAsset},
        load_asset_product_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_input::InputPlugin;
    use nara_ui::{UiDocumentAsset, UiPlugin};

    let id = "0193a100-1111-7000-8000-000000000251".parse().unwrap();
    let audio = AssetProductRef::primary("0193a100-1111-7000-8000-000000000252".parse().unwrap());
    let links = paths
        .iter()
        .map(|&name| {
            (
                AssetSourcePath::new(name).unwrap(),
                FretAssetLink {
                    product: audio,
                    kind: NpakEntryKind::Audio,
                },
            )
        })
        .collect();
    let cooked = FretDocumentAsset::new(
        include_bytes!("../fixtures/simple.fretb").as_slice().into(),
        Default::default(),
        Default::default(),
        links,
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(id), cooked).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(id, NpakEntryKind::FretBundle)],
    ))
    .unwrap();

    load_asset_product_sync::<UiDocumentAsset>(
        app.world_mut().unwrap(),
        AssetProductRef::primary(id),
    )
}

#[cfg(not(feature = "audio"))]
#[test]
fn runtime_load_skips_unavailable_audio_products() {
    load_with_audio_links(&["audio/click.ogg"]).unwrap();
}

#[test]
fn runtime_load_rejects_colliding_audio_links_before_decoding_them() {
    use nara_asset::AssetLoadError;

    let error = load_with_audio_links(&["audio/click.ogg", "assets/audio/click.wav"]).unwrap_err();
    let AssetLoadError::Decode { source, .. } = error else {
        panic!("expected a typed bundle decode error: {error}");
    };
    assert!(matches!(
        source.downcast_ref::<UiAssetError>(),
        Some(UiAssetError::AudioCueCollision { name, .. }) if name == "audio/click"
    ));
}

#[test]
fn explicit_binary_host_bindings_require_declared_keys() {
    for name in ["hud.pusle", "hud.missing"] {
        let error = UiDocument::from_fretb_with_bindings(
            CONTROL_RELOAD,
            "Hud",
            FretHostBindings {
                actions: vec![name.into()],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(&error, UiAssetError::UnknownAction(key) if key == name));
        assert!(error.to_string().contains("host key"));
    }
    for name in ["lable", "missing.data"] {
        let error = UiDocument::from_fretb_with_bindings(
            CONTROL_RELOAD,
            "Hud",
            FretHostBindings {
                externs: vec![name.into()],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(&error, UiAssetError::UnknownExtern(key) if key == name));
        assert!(error.to_string().contains("host key"));
    }
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn container_feedback_keeps_source_and_binary_hit_regions_and_hover_in_sync()
-> Result<(), Box<dyn std::error::Error>> {
    use fret_core::{EventKind, PseudoState};
    let source = parse_blueprint(
        r#"@fret(1)
extern readonly wide: Bool?
export component Hud() {
    row(key: "host", w: wide == true ? 160px : 80px, h: 40px) @container(axis: .inline) {
        if container.w > 100px { frame(key: "spacer", w: 40px, h: 20px) }
        frame(key: "target", w: 20px, h: 20px)
    }
}"#,
    )?;
    let compiled = source.clone().compile(fret_base::CONTROL_TAGS)?;
    let binary = UiDocument::from_fretb_with_bindings(
        compiled.fretb_bytes().unwrap(),
        "Hud",
        FretHostBindings {
            externs: vec!["wide".into()],
            ..Default::default()
        },
    )?;
    for mut document in [UiDocument::new(source, "Hud")?, binary] {
        let viewport = ViewportMetrics::new([200.0, 40.0]);
        let width_flag = document.data().find_path("wide").unwrap();
        assert!(document.data_mut().set(width_flag, UiValue::Bool(false)));
        document.prepare(viewport, 1.0, 0.0)?;
        let root = document.root();
        let target = document.tree().find_by_key(root, "target").unwrap();
        let point = [10.0, 10.0];
        document.set_input_handler(|tree, data, root, event| {
            let target = tree.find_by_key(root, "target").unwrap();
            let enter = data.action_interner_mut().intern("enter");
            let leave = data.action_interner_mut().intern("leave");
            tree.set_event_actions(
                target,
                &[
                    (EventKind::PointerEnter, enter),
                    (EventKind::PointerLeave, leave),
                ],
            );
            tree.dispatch(root, event, Default::default())
        });
        document.dispatch(InputEvent::PointerMove {
            id: PointerId::Mouse,
            point,
            delta: [0.0; 2],
        });
        for (wide, action) in [(false, "enter"), (true, "leave"), (false, "enter")] {
            let _ = document.data_mut().set(width_flag, UiValue::Bool(wide));
            document.prepare(viewport, 1.0, 0.0)?;
            let tree = document.tree();
            assert_eq!(tree.find_by_key(root, "spacer").is_some(), wide);
            assert_eq!(tree.hit_test(root, point) == Some(target), !wide);
            assert_eq!(tree.hit_test(root, [50.0, 10.0]) == Some(target), wide);
            assert_eq!(
                tree.pseudo_state(target).contains(PseudoState::HOVERED),
                !wide
            );
            assert!(
                matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, action: id, .. }]
                if *source == target && document.data().action_interner().resolve(*id) == Some(action))
            );
        }
    }
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn unclaimed_secondary_click_keeps_mouse_hover() -> Result<(), BlueprintError> {
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let panel = document.tree().children(document.root())[0];
    let button = document.tree().children(panel)[2];
    let point = center(&document, button);
    let id = PointerId::Mouse;
    document.dispatch(InputEvent::PointerMove {
        id,
        point,
        delta: [8.0, 0.0],
    });
    assert!(
        document
            .tree()
            .pseudo_state(button)
            .contains(fret_core::PseudoState::HOVERED)
    );
    assert!(
        !document
            .dispatch(InputEvent::PointerDown {
                id,
                point,
                button: PointerButton::Secondary,
            })
            .consumed
    );
    assert!(
        document
            .tree()
            .pseudo_state(button)
            .contains(fret_core::PseudoState::HOVERED)
    );
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn patch_retains_caret_and_preedit_and_rolls_back_an_invalid_blueprint()
-> Result<(), BlueprintError> {
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.register_font(Blob::new(Arc::new(CALLSIGN_FONT)));
    let path = document.data_mut().path("callsign");
    assert!(document.data_mut().set(path, UiValue::Str("Beacon".into())));
    document.prepare(metrics(), 1.0, 0.0)?;

    let input = document.dispatch(press(KeyCode::Tab)).target.unwrap();
    assert_eq!(document.tree().key(input), Some("callsign"));
    assert!(
        document
            .dispatch(press(KeyCode::Arrow(NavDirection::Left)))
            .consumed
    );
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(5, 5))
    );
    assert!(
        document
            .dispatch(InputEvent::ImePreedit {
                text: "中继".into(),
                selection_utf16: Some(Utf16Range::new(1, 1)),
            })
            .consumed
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let ime = document.ime_query().unwrap();
    assert_eq!(ime.marked_range_utf16(), Some(Utf16Range::new(5, 7)));
    assert!(ime.cursor_area().width > 0.0);
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );
    let initial = document.draw_list().cache_key();

    let changed = SOURCE.replace("Relay", "Flight controls");
    document.patch(blueprint(&changed)?)?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let current = document.draw_list().cache_key();
    assert_ne!(current, initial);
    assert_eq!(document.tree().focused(), Some(input));
    assert_eq!(document.ime_query(), Some(ime.clone()));
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );

    assert!(
        document
            .patch(parse_blueprint(
                "@fret(1)\nexport component Wrong() { frame }"
            )?)
            .is_err()
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.draw_list().cache_key(), current);
    assert_eq!(document.ime_query(), Some(ime));
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );

    assert!(
        document
            .dispatch(InputEvent::TextCommit("航路".into()))
            .consumed
    );
    assert!(matches!(
        document.drain_actions().as_slice(),
        [UiAction::SetPath {
            source,
            path: edited_path,
            mode: EditMode::Absolute(UiValue::Str(value)),
            phase: EditPhase::Commit,
            source_kind: ChangeSource::Keyboard,
            ..
        }] if *source == input && *edited_path == path && value.as_ref() == "Beaco航路n"
    ));
    assert_eq!(
        document.data().get(path),
        Some(&UiValue::Str("Beacon".into()))
    );
    Ok(())
}

#[cfg(all(
    feature = "a11y",
    any(feature = "fret-source", feature = "fret-authoring")
))]
#[test]
fn window_accessibility_round_trip_and_inactive_fast_path() -> Result<(), BlueprintError> {
    use nara_app::App;
    use nara_ecs::{Messages, World};
    use nara_ui::{Ui, UiAccessibilityUpdates, UiActionEvent, UiPlugin, a11y::accesskit::Role};
    use nara_window::{
        WindowAccessibilityAction as Action, WindowAccessibilityEvent, WindowAccessibilityHost,
        WindowAccessibilityState, WindowId, WindowPlugin, register_accessibility_host,
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };
    const WINDOW: WindowId = WindowId::PRIMARY;
    #[derive(Default)]
    struct Adapter {
        active: Cell<bool>,
        focused: Cell<bool>,
        requests: RefCell<Vec<WindowAccessibilityEvent>>,
        nodes: RefCell<Vec<(Role, u64)>>,
    }
    struct Host(Rc<Adapter>);
    impl WindowAccessibilityHost for Host {
        fn focused(&self, window: WindowId, focused: bool) {
            assert_eq!(window, WINDOW);
            self.0.focused.set(focused);
        }
        fn poll(&self, state: &mut WindowAccessibilityState) {
            state.set_active(WINDOW, self.0.active.get());
            for event in self.0.requests.borrow_mut().drain(..) {
                assert!(state.push(event));
            }
        }
        fn flush(&self, world: &World) {
            for (window, update) in &world.resource::<UiAccessibilityUpdates>().updates {
                assert_eq!(*window, WINDOW);
                for (node_id, node) in &update.nodes {
                    self.0.nodes.borrow_mut().push((node.role(), node_id.0));
                }
            }
        }
    }
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_input::InputPlugin,
        WindowPlugin::default(),
        UiPlugin,
    ))
    .unwrap();
    let mut doc = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    let path = doc.data_mut().path("callsign");
    assert!(doc.data_mut().set(path, UiValue::Str("Beacon".into())));
    doc.prepare(metrics(), 1., 0.)?;
    let input = doc.tree().find_by_key(doc.root(), "callsign").unwrap();
    let adapter = Rc::new(Adapter::default());
    let world = app.world_mut().unwrap();
    register_accessibility_host(world, Host(adapter.clone()));
    let ui = world.non_send_mut::<Ui>().mount_overlay(doc);
    nara_window::push_window_event(
        world,
        nara_window::WindowEvent::Focused {
            window_id: WINDOW,
            focused: true,
        },
    );
    let tick = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
    };
    tick(&mut app);
    assert!(adapter.focused.get());
    assert_eq!(
        app.world()
            .resource::<UiAccessibilityUpdates>()
            .projected_documents,
        0
    );
    assert!(adapter.nodes.borrow().is_empty());
    adapter.active.set(true);
    tick(&mut app);
    assert_eq!(
        app.world()
            .resource::<UiAccessibilityUpdates>()
            .projected_documents,
        1
    );
    let lookup = |role| {
        adapter
            .nodes
            .borrow()
            .iter()
            .find(|(r, _)| *r == role)
            .unwrap()
            .1
    };
    let button = lookup(Role::Button);
    let field = lookup(Role::TextInput);
    let request = |node_id, action| {
        adapter
            .requests
            .borrow_mut()
            .push(WindowAccessibilityEvent {
                window: WINDOW,
                node_id,
                action,
            })
    };
    request(button, Action::Click);
    request(field, Action::Focus);
    request(field, Action::SetValue("Nova".into()));
    tick(&mut app);
    let events: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<UiActionEvent>>()
        .drain()
        .collect();
    assert!(
        events.iter().any(|e| e.ui == ui
            && e.name.as_deref() == Some("hud.pulse")
            && matches!(e.action, UiAction::Trigger { .. })),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| {
            event.ui == ui
                && event.name.as_deref() == Some("callsign")
                && matches!(
                    &event.action, UiAction::SetPath {
                        mode: EditMode::Absolute(UiValue::Str(value)), ..
                    } if value.as_ref() == "Nova"
                )
        }),
        "{events:?}"
    );
    {
        let document = app.world().non_send::<Ui>().document(ui).unwrap();
        assert_eq!(document.tree().focused(), Some(input));
        assert_eq!(document.tree().text_edit(input).unwrap().draft(), "Nova");
    }
    adapter.active.set(false);
    adapter.nodes.borrow_mut().clear();
    tick(&mut app);
    assert_eq!(
        app.world()
            .resource::<UiAccessibilityUpdates>()
            .projected_documents,
        0
    );
    assert!(adapter.nodes.borrow().is_empty());
    adapter.active.set(true);
    request(button, Action::Click);
    tick(&mut app);
    assert_ne!(lookup(Role::Button), button);
    assert!(app.world().resource::<Messages<UiActionEvent>>().is_empty());
    Ok(())
}

#[cfg(all(
    feature = "a11y",
    any(feature = "fret-source", feature = "fret-authoring")
))]
#[test]
fn accessibility_routes_only_live_grafts_in_the_target_window() -> Result<(), BlueprintError> {
    use nara_app::App;
    use nara_ecs::Messages;
    use nara_render_core::RenderTarget;
    use nara_ui::{
        Ui, UiAccessibilityUpdates, UiActionEvent, UiPlugin, UiSurfaceMode,
        a11y::accesskit::{Role, TreeId},
    };
    use nara_window::{
        WindowAccessibilityAction, WindowAccessibilityEvent, WindowAccessibilityState, WindowId,
    };
    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, nara_input::InputPlugin, UiPlugin))
        .unwrap();
    let first = WindowId::PRIMARY;
    let second = WindowId::new(2);
    let make = || -> Result<UiDocument, BlueprintError> {
        let mut doc = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
        doc.prepare(metrics(), 1.5, 0.)?;
        Ok(doc)
    };
    let world = app.world_mut().unwrap();
    let upper = {
        let mut ui = world.non_send_mut::<Ui>();
        ui.mount_overlay(make()?);
        ui.mount(
            make()?,
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::Window(second),
            },
        );
        ui.mount_overlay(make()?)
    };
    for window in [first, second] {
        world
            .resource_mut::<WindowAccessibilityState>()
            .set_active(window, true);
    }
    let tick = |app: &mut App| {
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
    };
    tick(&mut app);
    let out = app.world().resource::<UiAccessibilityUpdates>();
    assert_eq!(out.projected_documents, 3);
    let root = out
        .updates
        .iter()
        .find(|(window, u)| *window == first && u.tree_id == TreeId::ROOT && u.tree.is_some())
        .unwrap();
    assert_eq!(root.1.nodes[0].1.children().len(), 2);
    let buttons: Vec<_> = out
        .updates
        .iter()
        .filter(|(w, _)| *w == first)
        .flat_map(|(_, update)| {
            update
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == Role::Button)
                .map(|(id, _)| id.0)
        })
        .collect();
    assert_eq!(buttons.len(), 2);
    let click = |app: &mut App, window| {
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<WindowAccessibilityState>()
                .push(WindowAccessibilityEvent {
                    window,
                    node_id: buttons[1],
                    action: WindowAccessibilityAction::Click
                })
        );
    };
    click(&mut app, second);
    click(&mut app, first);
    tick(&mut app);
    let world = app.world_mut().unwrap();
    assert_eq!(
        world
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .map(|e| e.ui)
            .collect::<Vec<_>>(),
        [upper]
    );
    // An already published background button must respect both forms of modal trapping.
    use nara_ui::{FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId};
    #[cfg(feature = "wgpu")]
    let seat = {
        let seat = nara_input::InputSeatId::new(2);
        world.insert_resource(nara_ui::UiInputSeats::new([seat]));
        seat
    };
    #[cfg(not(feature = "wgpu"))]
    let seat = nara_input::InputSeatId::PRIMARY;
    let blocker = world.non_send_mut::<Ui>().mount_overlay(make()?);
    let mut menus = nara_ecs::bevy_ecs::system::SystemState::<MenuFocusCoordinator>::new(world);
    menus
        .get_mut(world)
        .unwrap()
        .open(MenuFocusScope {
            id: MenuScopeId(10),
            window: first,
            surface: blocker,
            seat,
            modal: true,
            priority: 200,
            context: nara_input::ActionContext::navigation(),
            initial_focus: FocusKey {
                scope: "dialog".into(),
                item: "callsign".into(),
            },
            return_focus: None,
        })
        .unwrap();
    click(&mut app, first);
    tick(&mut app);
    assert!(app.world().resource::<Messages<UiActionEvent>>().is_empty());
    let world = app.world_mut().unwrap();
    assert!(menus.get_mut(world).unwrap().close(MenuScopeId(10)));
    world.non_send_mut::<Ui>().unmount(blocker).unwrap();
    let mut modal = UiDocument::new(
        blueprint(
            r#"@fret(1)
export component Hud() {
    dialog(default_open: true, w: 100px, h: 100px) {
        row(w: 100px, h: 100px) @wire(headless::Dialog::Content) as part content {
            button(key: "confirm", w: 100px, h: 100px, label: "Confirm")
        }
    }
}"#,
        )?,
        "Hud",
    )?;
    modal.prepare(metrics(), 1.5, 0.)?;
    let modal = world.non_send_mut::<Ui>().mount_overlay(modal);
    click(&mut app, first);
    tick(&mut app);
    assert!(app.world().resource::<Messages<UiActionEvent>>().is_empty());
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_overlay_z_order(modal, -1);
    click(&mut app, first);
    tick(&mut app);
    let world = app.world_mut().unwrap();
    assert_eq!(
        world
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .map(|e| e.ui)
            .collect::<Vec<_>>(),
        [upper]
    );
    world.non_send_mut::<Ui>().unmount(modal).unwrap();
    world.non_send_mut::<Ui>().unmount(upper).unwrap();
    click(&mut app, first);
    tick(&mut app);
    assert!(app.world().resource::<Messages<UiActionEvent>>().is_empty());
    let out = app.world().resource::<UiAccessibilityUpdates>();
    assert_eq!(out.projected_documents, 2);
    assert!(out.updates.iter().any(|(w, update)| {
        *w == first
            && update.tree_id == TreeId::ROOT
            && update
                .nodes
                .iter()
                .any(|(_, node)| node.role() == Role::Window && node.children().len() == 1)
    }));
    Ok(())
}

#[cfg(all(
    feature = "a11y",
    any(feature = "fret-source", feature = "fret-authoring")
))]
#[test]
fn accesskit_projects_and_activates_a_base_button() -> Result<(), BlueprintError> {
    use fret_a11y::{
        Accessibility, GraftTarget,
        accesskit::{Action, ActionRequest, Role, TreeId},
    };

    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let button = document
        .tree()
        .find_by_key(document.root(), "pulse")
        .unwrap();
    let mut accessibility = Accessibility::default();
    accessibility.set_active(true);
    let updates =
        document.accessibility_updates(&mut accessibility, GraftTarget::new(TreeId::ROOT, 1.0));
    let target = accessibility.published_id(button).unwrap();
    assert!(
        updates
            .iter()
            .flat_map(|update| &update.nodes)
            .any(|(id, node)| *id == target && node.role() == Role::Button)
    );
    assert!(document.accessibility_action(
        &accessibility,
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        }
    ));
    assert!(
        matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, action, .. }]
        if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse"))
    );
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn patch_leaves_live_nodes_in_place_when_control_settlement_fails() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    button(key: "previous", label: "Previous")
}"#;
    let candidate = parse_blueprint(
        r#"@fret(1)

extern readonly rows: List<Int>

export component Hud() {
    row {
        split_pane &divider {
            frame @wire(headless::SplitPane::First) as part first
            frame @wire(headless::SplitPane::Handle) as part handle
            frame @wire(headless::SplitPane::Second) as part second
        }
        frame(key: "candidate")
        if (&divider.value == 0.5) {
            for group in [0] key group {
                for row in rows key row @bounded(max: 1) { text(f"{row}") }
            }
        }
    }
}"#,
    )?;

    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let rows = document.data_mut().path("rows");
    assert!(
        document
            .data_mut()
            .set(rows, vec![1_i64.into(), 2_i64.into()].into())
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let previous = document
        .tree()
        .find_by_key(document.root(), "previous")
        .unwrap();
    document.set_focus(Some(previous));
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("@bounded maximum"), "{error}");
    assert_eq!(
        document.tree().find_by_key(document.root(), "previous"),
        Some(previous)
    );
    assert_eq!(document.tree().focused(), Some(previous));
    assert!(
        document
            .tree()
            .find_by_key(document.root(), "candidate")
            .is_none()
    );
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn queued_actions_survive_control_output_settlement_failure() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

extern readonly show: Bool?
extern readonly rows: List<Int>

action pulse() = "hud.pulse"

export component Hud() {
    row {
        button(key: "pulse", w: 80px, h: 30px) {
            on click => emit pulse()
        }
        if (show == true) {
            split_pane &divider {
                frame @wire(headless::SplitPane::First) as part first
                frame @wire(headless::SplitPane::Handle) as part handle
                frame @wire(headless::SplitPane::Second) as part second
            }
            if (&divider.value == 0.5) {
                for group in [0] key group {
                    for row in rows key row @bounded(max: 1) { text(f"{row}") }
                }
            }
        }
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let rows = document.data_mut().path("rows");
    assert!(
        document
            .data_mut()
            .set(rows, vec![1_i64.into(), 2_i64.into()].into())
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let button = document.tree().find_by_key(root, "pulse").unwrap();
    document.set_focus(Some(button));
    document.dispatch(press(KeyCode::Enter));
    let show = document.data_mut().path("show");
    assert!(document.data_mut().set(show, UiValue::Bool(true)));
    let error = document.publish_actions().unwrap_err();
    assert!(error.to_string().contains("@bounded maximum"), "{error}");
    assert!(document.data_mut().set(show, UiValue::Bool(false)));
    assert!(
        matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, .. }] if *source == button)
    );
    assert!(document.drain_actions().is_empty());
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn prepare_advances_running_motion_and_keeps_the_finished_list() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

keyframes pulse {
    from { opacity: 0.25 }
    to { opacity: 1 }
}

skin PulseSkin {
    @animation(track: "pulse", frames: pulse, duration: 1s, curve: .linear)
}

export component Hud() {
    frame(skin: PulseSkin, w: 64px, h: 24px, bg: #334455)
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();
    assert!(document.tree().has_active_animations());
    document.prepare(metrics(), 1.0, 0.5)?;
    assert_ne!(document.draw_list().cache_key(), initial);
    document.prepare(metrics(), 1.0, 0.5)?;
    assert!(!document.tree().has_active_animations());
    let finished = document.draw_list().cache_key();
    document.prepare(metrics(), 1.0, 0.5)?;
    assert_eq!(document.draw_list().cache_key(), finished);
    Ok(())
}

#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
#[test]
fn ime_anchor_at_double_dpi_tracks_commit_relayout_and_clipping() -> Result<(), BlueprintError> {
    let source = SOURCE
        .replace(
            "extern callsign",
            "extern readonly clip: Bool?
extern callsign",
        )
        .replace(
            "h: 120px",
            "h: clip == true ? 12px : 120px, overflow: .clip",
        );
    let mut document = UiDocument::new(blueprint(&source)?, "Hud")?;
    let clip = document.data_mut().path("clip");
    document.register_font(Blob::new(Arc::new(CALLSIGN_FONT)));
    document.prepare(metrics(), 2., 0.)?;
    let owner = document.dispatch(press(KeyCode::Tab)).target.unwrap();
    document.prepare(metrics(), 2., 0.)?;
    let origin = document.ime_query().unwrap().ime_anchor_rect();
    assert!(
        document
            .dispatch(InputEvent::ImePreedit {
                text: "中继".into(),
                selection_utf16: Some(Utf16Range::new(1, 1)),
            })
            .consumed
    );
    document.prepare(metrics(), 2., 0.)?;
    let marked = document.ime_query().unwrap();
    assert_eq!(marked.node(), owner);
    assert_eq!(marked.marked_range_utf16(), Some(Utf16Range::new(0, 2)));
    assert!(!marked.clipped());
    let preedit = marked.ime_anchor_rect();
    assert!(
        document
            .dispatch(InputEvent::TextCommit("航路".into()))
            .consumed
    );
    document.prepare(metrics(), 2., 0.)?;
    let committed = document.ime_query().unwrap();
    assert_eq!(committed.node(), owner);
    assert_eq!(committed.marked_range_utf16(), None);
    assert!(!committed.clipped());
    let anchor = committed.ime_anchor_rect();
    assert_eq!(origin, fret_render::Rect::new(0., 33.5, 1., 19.));
    assert_eq!(preedit, fret_render::Rect::new(16., 33.5, 1., 19.));
    assert_eq!(anchor, fret_render::Rect::new(32., 33.5, 1., 19.));
    assert!(origin.x < preedit.x && preedit.x < anchor.x);
    assert_eq!((anchor.y, anchor.height), (preedit.y, preedit.height));
    let mut safe_area = metrics().safe_area();
    safe_area.left = 17.;
    safe_area.top = 13.;
    let moved = metrics().with_safe_area(safe_area);
    document.prepare(moved, 2., 0.)?;
    let shifted = document.ime_query().unwrap();
    assert_eq!(shifted.node(), owner);
    let rect = shifted.ime_anchor_rect();
    assert_eq!((rect.x, rect.y), (anchor.x + 17., anchor.y + 13.));
    assert!(document.data_mut().set(clip, UiValue::Bool(true)));
    document.prepare(moved, 2., 0.)?;
    let clipped = document.ime_query().unwrap();
    assert_eq!(clipped.node(), owner);
    assert!(clipped.clipped());
    assert_eq!(
        (
            clipped.ime_anchor_rect().width,
            clipped.ime_anchor_rect().height
        ),
        (0., 0.)
    );
    assert!(document.data_mut().set(clip, UiValue::Bool(false)));
    document.prepare(moved, 2., 0.)?;
    assert_eq!(document.ime_query(), Some(shifted));
    Ok(())
}
