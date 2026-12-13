use std::time::Duration;

use nara::{
    ecs::bevy_ecs::message::{MessageCursor, Messages},
    input::ButtonInput,
    ui::core::{InputEvent, PointerButton, PointerId, layout::ViewportMetrics},
};

use super::*;

fn mounted() -> App {
    let mut app =
        crate::simulation::headless_app(&crate::test_support::cooked_room().unwrap()).unwrap();
    install(&mut app, RenderTarget::PrimaryWindow).unwrap();
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app
}

fn read_keys(
    app: &App,
    cursor: &mut MessageCursor<InputEdge>,
) -> Vec<(KeyCode, ButtonTransitionPhase)> {
    cursor
        .read(app.world().resource::<Messages<InputEdge>>())
        .filter_map(|edge| match edge.kind {
            InputEdgeKind::Key { key, phase } => Some((key, phase)),
            _ => None,
        })
        .collect()
}

fn click_terminal(app: &mut App) {
    let world = app.world_mut().unwrap();
    let terminal = world.resource::<VaultUi>().terminal;
    let mut ui = world.non_send_mut::<Ui>();
    let mut document = ui.document_mut(terminal).unwrap();
    document
        .prepare(ViewportMetrics::new([320.0, 160.0]), 1.0, 0.0)
        .unwrap();
    let node = authored_node(document.tree(), document.root(), TERMINAL_BUTTON)
        .expect("missing terminal button");
    let bounds = document.tree().visual_bounds(node).unwrap();
    assert!(bounds.width >= 100.0 && bounds.height >= 32.0);
    assert!(bounds.y + bounds.height <= 160.0);
    let point = [
        bounds.x + bounds.width * 0.5,
        bounds.y + bounds.height * 0.5,
    ];
    document.dispatch(InputEvent::PointerDown {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    });
    document.dispatch(InputEvent::PointerUp {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    });
}

#[test]
fn terminal_button_only_queues_key_f_while_charged_and_unpaused() {
    use ButtonTransitionPhase::{Pressed, Released};

    for (phase, paused) in [
        (Phase::FindCell, false),
        (Phase::ChargeGate, true),
        (Phase::Escape, false),
        (Phase::Won, false),
        (Phase::ChargeGate, false),
    ] {
        let mut app = mounted();
        let mut run = app.world_mut().unwrap().resource_mut::<Run>();
        run.phase = phase;
        run.paused = paused;
        app.update_with_delta(Duration::ZERO).unwrap();
        click_terminal(&mut app);
        app.update_with_delta(Duration::ZERO).unwrap();

        let mut keys = app.world().resource::<Messages<InputEdge>>().get_cursor();
        if phase != Phase::ChargeGate || paused {
            assert!(
                read_keys(&app, &mut keys).is_empty(),
                "{phase:?}, paused={paused}"
            );
            continue;
        }
        assert_eq!(read_keys(&app, &mut keys), [(KeyCode::KeyF, Pressed)]);

        let mut trigger = app
            .world()
            .resource::<Messages<UiActionEvent>>()
            .get_cursor()
            .read(app.world().resource::<Messages<UiActionEvent>>())
            .find(|event| event.name.as_deref() == Some(TERMINAL_ACTION))
            .unwrap()
            .clone();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            app.world()
                .resource::<ButtonInput<KeyCode>>()
                .pressed(KeyCode::KeyF)
        );
        assert!(read_keys(&app, &mut keys).is_empty());
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(read_keys(&app, &mut keys), [(KeyCode::KeyF, Released)]);
        assert_eq!(app.world().resource::<Run>().phase, Phase::Escape);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            !app.world()
                .resource::<ButtonInput<KeyCode>>()
                .pressed(KeyCode::KeyF)
        );

        for (phase, paused, wrong_mount) in [
            (Phase::ChargeGate, true, false),
            (Phase::Escape, false, false),
            (Phase::ChargeGate, false, true),
        ] {
            let world = app.world_mut().unwrap();
            let mut run = world.resource_mut::<Run>();
            run.phase = phase;
            run.paused = paused;
            if wrong_mount {
                trigger.ui = world.resource::<VaultUi>().hud.unwrap();
            }
            world.write_message(trigger.clone());
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(read_keys(&app, &mut keys).is_empty());
        }
    }
}

#[cfg(feature = "editor-play")]
#[test]
fn republished_bundle_patches_both_surfaces_and_preserves_focus() {
    use nara::{asset::watch::ProjectImportWatchPlugin, ui::core::NodeKind};
    use std::{fs, time::Instant};

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let file = assets.join("vault.fret");
    let original = include_str!("../../../assets/vault.fret");
    fs::write(&file, original).unwrap();
    fs::write(
        assets.join("vault.fret.meta"),
        include_bytes!("../../../assets/vault.fret.meta"),
    )
    .unwrap();
    let mut importers = nara::asset::ImporterRegistry::new();
    nara::ui::authoring::register_fret_importers(&mut importers).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        project.path(),
        "assets",
        importers,
        "development",
    )
    .unwrap();
    let mut app =
        crate::simulation::headless_app(&crate::test_support::cooked_room().unwrap()).unwrap();
    app.set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    install(&mut app, RenderTarget::PrimaryWindow).unwrap();
    app.world_mut().unwrap().resource_mut::<Run>().phase = Phase::ChargeGate;
    app.update_with_delta(Duration::ZERO).unwrap();
    let mounted = app.world().resource::<VaultUi>();
    let (hud, terminal) = (mounted.hud.unwrap(), mounted.terminal);
    let focus = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut document = ui.document_mut(terminal).unwrap();
        document
            .prepare(ViewportMetrics::new([320.0, 160.0]), 1.0, 0.0)
            .unwrap();
        let focus = authored_node(document.tree(), document.root(), TERMINAL_BUTTON).unwrap();
        document.set_focus(Some(focus));
        assert_eq!(document.tree().focused(), Some(focus));
        focus
    };
    let updated_source = original
        .replace(
            "text(\"RELAY VAULT\", skin: EyebrowSkin)",
            "text(\"RELAY VAULT\", key: \"hud-republished\", skin: EyebrowSkin)",
        )
        .replace(
            "text(\"RELAY GATE\", skin: TerminalTitleSkin)",
            "text(\"RELAY GATE\", key: \"terminal-republished\", skin: TerminalTitleSkin)",
        );
    assert_ne!(updated_source, original);
    fs::write(&file, updated_source).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let updated = {
            let ui = app.world().non_send::<Ui>();
            [(hud, "hud-republished"), (terminal, "terminal-republished")]
                .into_iter()
                .all(|(id, key)| {
                    let document = ui.document(id).unwrap();
                    authored_node(document.tree(), document.root(), key).is_some_and(|node| {
                        matches!(document.tree().kind(node), Some(NodeKind::Text(_)))
                    })
                })
        };
        if updated {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "both mounted surfaces must patch in place"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let ui = app.world().non_send::<Ui>();
    let document = ui.document(terminal).unwrap();
    assert_eq!(document.tree().focused(), Some(focus));
    assert_eq!(document.tree().key(focus), Some(TERMINAL_BUTTON));
    let mounted = app.world().resource::<VaultUi>();
    assert_eq!((mounted.hud, mounted.terminal), (Some(hud), terminal));
}
