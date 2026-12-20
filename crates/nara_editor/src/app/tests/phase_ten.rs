use std::{
    collections::BTreeSet,
    fs,
    sync::{Mutex, mpsc},
};

use nara_editor_core::EditorSession;
use nara_scene::authoring::{SceneDocument, SceneEntity, SpriteSource};

use super::*;
use crate::workspace::DocumentTab;

fn entity(index: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(uuid::Uuid::from_u128(index + 1)).unwrap()
}

fn scale_project() -> (tempfile::TempDir, Workspace) {
    scale_fixture(500, 200)
}

fn scale_fixture(entity_count: u128, asset_count: usize) -> (tempfile::TempDir, Workspace) {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname = 'Scale'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let png = encode_rgba8_png(8, 8, &[127; 8 * 8 * 4]).unwrap();
    let animation = br#"(duration_ns: 1000000000,
        tracks: [(component: "nara.Transform2d", path: "rotation", keyframes: [
            (time_ns: 0, value: F32(0.0)),
            (time_ns: 1000000000, value: F32(1.0)),
        ])])"#;
    let flipbook = br#"(clips: [(name: "idle", mode: loop, frames: [
        (min: (0.0, 0.0), size: (1.0, 1.0), duration_nanos: 110000000),
    ])])"#;
    for folder in ["east", "west"] {
        let assets = project.path().join("assets").join(folder);
        fs::create_dir_all(&assets).unwrap();
        for index in 0..20 {
            for (suffix, data) in [
                ("png", png.as_slice()),
                ("anim.ron", animation.as_slice()),
                ("mat2d.ron", b"(tint: (1., 0., 0., 1.))".as_slice()),
                ("mat3d.ron", b"(roughness: 0.6)".as_slice()),
                ("flipbook.ron", flipbook.as_slice()),
            ] {
                fs::write(assets.join(format!("item-{index:02}.{suffix}")), data).unwrap();
            }
        }
    }
    for index in 200..asset_count {
        fs::write(
            project.path().join(format!("assets/item-{index}.png")),
            &png,
        )
        .unwrap();
    }
    let mut ws = Workspace::open(project.path(), ProjectTrust::Untrusted, None).unwrap();
    assert_eq!(ws.assets.entries().len(), asset_count);
    // Keep the unsaved scene outside the asset index, as in the New Scene workflow.
    let mut scene = SceneDocument::new("574fbb23-dd66-4b82-be33-000000001234".parse().unwrap());
    for index in 0..entity_count {
        let mut row = SceneEntity::new(entity(index), format!("Sprite {index:03}"));
        let root = index / 50 * 50;
        if index != root {
            row.parent = Some(entity(root));
        }
        row.set(&Transform2d::from_translation(Vec2::new(
            (index % 50) as f32,
            (index / 50) as f32,
        )))
        .unwrap();
        row.set(&SpriteSource::default()).unwrap();
        scene.entities.push(row);
    }
    let session = EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        ws.session().registry().clone(),
    );
    let id = ws.documents.open_scene(session).unwrap();
    ws.tabs.push(DocumentTab {
        id,
        title: "Scale".into(),
        opened_asset: None,
    });
    assert!(ws.switch_tab(id));
    (project, ws)
}

fn rows<'a>(store: &'a DataStore, key: &str) -> &'a [UiValue] {
    store
        .get(store.find_path(key).unwrap())
        .unwrap()
        .as_list()
        .unwrap()
}

#[test]
fn async_thumbnail_worker_does_not_block_sync_and_cancels_stale_generations() {
    let (_project, ws) = scale_project();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    let mut panel = AssetsPanel::default();
    // Hold the worker after its first publication. Sync must return independently,
    // and a reset must reject even a result that is already waiting in the channel.
    let (started, first) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(Some(resume));
    panel.set_thumbnail_wake(Arc::new(move || {
        if let Some(resume) = resume.lock().unwrap().take() {
            let _ = started.send(thread::current().name().map(str::to_owned));
            let _ = resume.recv_timeout(Duration::from_secs(30));
        }
    }));
    panel.sync(&mut store, &ws, false);
    let name = first.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(name.as_deref(), Some("nara-editor-thumbs"));
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    let (generation, pending, cached) = panel.thumbnail_stats();
    assert_eq!((pending, cached), (128, 0));
    panel.sync(&mut store, &ws, true);
    assert_eq!(panel.thumbnail_stats(), (generation, pending, 0));
    panel.reset_project();
    assert!(panel.thumbnail_stats().0 > generation);
    release.send(()).unwrap();
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    assert_eq!(panel.thumbnail_stats().2, 0);
    assert!(
        rows(&store, "nara.assets.tiles")
            .iter()
            .all(|row| row.as_object().unwrap()["dimensions"].as_str() == Some(""))
    );

    panel.sync(&mut store, &ws, false);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    let (mut generation, pending, cached) = panel.thumbnail_stats();
    assert_eq!((pending, cached), (0, 128));
    // Visit both folders to exercise all 200 sources and force real LRU eviction.
    for folder in ["east", "west"] {
        let key = rows(&store, "nara.assets.folders")
            .iter()
            .filter_map(UiValue::as_object)
            .find(|row| row["label"].as_str() == Some(folder))
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        panel.set_folder_by_key(key);
        panel.sync(&mut store, &ws, false);
        panel.flush_thumbnails(&mut store, &ws).unwrap();
        let (next, pending, cached) = panel.thumbnail_stats();
        assert!(next > generation);
        generation = next;
        assert_eq!((pending, cached), (0, 128));
        let tiles = rows(&store, "nara.assets.tiles");
        assert_eq!(tiles.len(), 100);
        for row in tiles.iter().map(|tile| tile.as_object().unwrap()) {
            let path = row["path"].as_str().unwrap();
            let image = panel.thumbnail(path).unwrap();
            assert_eq!(row["dimensions"].as_str(), Some(image.caption.as_str()));
        }
    }
    panel.set_folder_by_index(0);
    panel.sync(&mut store, &ws, false);
    assert!(panel.thumbnail_stats().1 > 0);
    let worker_generation = panel.thumbnail_generation();
    drop(panel);
    assert!(worker_generation.upgrade().is_none());
}

#[test]
fn scale_500_entities_200_assets_steady_sync_is_fast_and_clean() {
    let (_project, mut ws) = scale_project();
    assert!(ws.select([entity(499)]));
    let mut hierarchy = HierarchyPanel::default();
    let mut assets = AssetsPanel::default();
    let mut inspector = InspectorPanel::default();
    let mut store = DataStore::new();
    HierarchyPanel::seed(&mut store);
    AssetsPanel::seed(&mut store);
    InspectorPanel::seed(&mut store);
    let (wake, ready) = mpsc::sync_channel(1);
    assets.set_thumbnail_wake(Arc::new(move || {
        let _ = wake.try_send(());
    }));
    assets.sync(&mut store, &ws, false);
    ready.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(assets.poll_thumbnails(&mut store, &ws));
    let (_, pending, cached) = assets.thumbnail_stats();
    assert!(cached > 0 && pending > 0);
    assert_eq!(pending + cached, 128);
    inspector.sync(&mut store, &ws, false, false);
    assert_eq!(
        get_str(&store, "nara.inspector.entity_name"),
        Some("Sprite 499")
    );
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    let mut seen = BTreeSet::new();
    loop {
        hierarchy.sync(&mut store, &ws, false);
        assert_eq!(
            rows(&store, "nara.hierarchy.rows").len(),
            hierarchy.visible_order().len()
        );
        for &id in hierarchy.visible_order() {
            assert!(seen.insert(id));
        }
        if !hierarchy.turn_page(true) {
            break;
        }
    }
    assert_eq!(seen, (0..500).map(entity).collect());
    set_str(&mut store, "nara.hierarchy.query", "sPRiTe 499");
    hierarchy.sync(&mut store, &ws, false);
    assert_eq!(hierarchy.visible_order(), &[entity(499)]);
    set_str(&mut store, "nara.assets.query", "ITEM-17");
    assets.sync(&mut store, &ws, false);
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 10);
    set_str(&mut store, "nara.hierarchy.query", "");
    set_str(&mut store, "nara.assets.query", "");
    hierarchy.sync(&mut store, &ws, false);
    assets.sync(&mut store, &ws, false);
    assets.flush_thumbnails(&mut store, &ws).unwrap();
    let counts = (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds);
    let stats = assets.thumbnail_stats();
    let started = Instant::now();
    for _ in 0..20 {
        hierarchy.sync(&mut store, &ws, false);
        assets.sync(&mut store, &ws, false);
        assert!(!assets.poll_thumbnails(&mut store, &ws));
        inspector.sync(&mut store, &ws, false, false);
    }
    let elapsed = started.elapsed();
    assert_eq!(
        (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds),
        counts
    );
    assert_eq!(assets.thumbnail_stats(), stats);
    assert_eq!(hierarchy.visible_order().len(), 200);
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    assert!(
        elapsed < Duration::from_secs(10),
        "20 idle syncs took {elapsed:?}"
    );
}

#[test]
fn sixty_orbit_frames_only_wake_live_surfaces() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.app
            .assets_panel
            .flush_thumbnails(&mut ui.assets.store, ui.app.workspace.as_ref().unwrap())
            .unwrap();
        assert!(!ui.app.poll_platform(&mut ui.scene));
        ui.app.sync_chrome(HEADER, &mut ui.header.store);
        assert_eq!(ui.app.scene_siblings(false), ui.app.all_siblings());
        let counts = |app: &EditorApp| {
            (
                app.hierarchy_panel.rebuilds,
                app.inspector_panel.rebuilds,
                app.assets_panel.rebuilds,
                app.menu_rebuilds,
            )
        };
        let initial = counts(&ui.app);
        assert!(initial.3 >= 2);
        let origin = ui.app.viewport.camera_3d.position();
        let bounds = ui.scene.tree.bounds(ui.app.viewport_node).unwrap();
        let mut point = [
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ];
        ui.scene.tree.set_input_modifiers(Modifiers {
            alt: true,
            ..Default::default()
        });
        ui.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        assert!(ui.app.viewport.dragging());
        // Capture disables the shading command once, before steady orbit starts.
        ui.frame();
        let before = counts(&ui.app);
        assert_eq!(before.3, initial.3 + 1);
        for _ in 0..60 {
            point[0] += 1.;
            ui.dispatch(InputEvent::PointerMove {
                id: PointerId::Mouse,
                point,
                delta: [1., 0.],
            });
            assert!(!ui.app.poll_platform(&mut ui.scene));
            ui.frame();
            // The headless workbench injects a completed render at the host scheduling boundary.
            assert_eq!(ui.app.scene_siblings(true), [STATUS_BAR]);
            assert_eq!(counts(&ui.app), before);
        }
        assert_ne!(ui.app.viewport.camera_3d.position(), origin);
        ui.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        ui.app.sync_chrome(HEADER, &mut ui.header.store);
        assert_eq!(counts(&ui.app), before);
        ui.app.console_panel.profiler_active = true;
        ui.app.panels.mark(INSPECTOR);
        ui.app.panels.mark(CONSOLE);
        assert_eq!(
            ui.app.scene_siblings(true),
            [STATUS_BAR, INSPECTOR, CONSOLE]
        );
        assert_eq!(ui.app.scene_siblings(true), [STATUS_BAR, CONSOLE]);
        ui.app.console_panel.profiler_active = false;
        assert_eq!(ui.app.scene_siblings(true), [STATUS_BAR]);
    })
    .unwrap();
}

#[test]
fn scale_10000_entities_1000_assets_interactive_responsiveness() {
    let (_project, mut ws) = scale_fixture(10_000, 1_000);
    let mut viewport = EditorViewport::new().unwrap();
    viewport.sync_workspace(&ws);
    assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
    let installs = viewport.full_rebuilds();
    assert!(installs > 0);
    let mut hierarchy = HierarchyPanel::default();
    let mut assets = AssetsPanel::default();
    let mut inspector = InspectorPanel::default();
    let mut store = DataStore::new();
    HierarchyPanel::seed(&mut store);
    AssetsPanel::seed(&mut store);
    InspectorPanel::seed(&mut store);
    hierarchy.sync(&mut store, &ws, false);
    inspector.sync(&mut store, &ws, false, false);
    assert_eq!(rows(&store, "nara.hierarchy.rows").len(), 200);
    let mut seen = BTreeSet::new();
    loop {
        assets.sync(&mut store, &ws, false);
        let tiles = rows(&store, "nara.assets.tiles");
        assert_eq!(tiles.len(), 200);
        assert_eq!(rows(&store, "nara.assets.sorted").len(), tiles.len());
        for tile in tiles {
            let fields = tile.as_object().unwrap();
            let key = fields["id"].as_u64().unwrap();
            assert!(seen.insert(key));
            assert_eq!(
                Some(assets.path_for_key(key).unwrap().as_str()),
                fields["path"].as_str()
            );
        }
        if !assets.turn_page(true) {
            break;
        }
    }
    assert_eq!(seen.len(), 1_000);
    assert!(assets.turn_page(false));
    assets.sync(&mut store, &ws, false);
    set_str(&mut store, "nara.hierarchy.query", "Sprite 9876");
    set_str(&mut store, "nara.assets.query", "ITEM-999");
    hierarchy.sync(&mut store, &ws, false);
    assets.sync(&mut store, &ws, false);
    assert_eq!(hierarchy.visible_order(), &[entity(9876)]);
    let tiles = rows(&store, "nara.assets.tiles");
    assert_eq!(tiles.len(), 1);
    assert_eq!(
        tiles[0].as_object().unwrap()["name"].as_str(),
        Some("item-999.png")
    );
    set_str(&mut store, "nara.hierarchy.query", "");
    set_str(&mut store, "nara.assets.query", "");
    hierarchy.sync(&mut store, &ws, false);
    assets.sync(&mut store, &ws, false);
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    assert_eq!(
        crate::panels::get_bool(&store, "nara.assets.back"),
        Some(false)
    );
    let tree_builds = hierarchy.rebuilds;
    let selected = hierarchy.visible_order()[..100].to_vec();
    assert!(ws.select(selected.iter().copied()));
    hierarchy.sync(&mut store, &ws, true);
    inspector.sync(&mut store, &ws, false, false);
    assert_eq!(
        get_str(&store, "nara.inspector.subtitle"),
        Some("100 entities selected")
    );
    let flag = |store: &DataStore, index: usize, key: &str| {
        rows(store, "nara.hierarchy.rows")[index]
            .as_object()
            .unwrap()[key]
            .as_bool()
            .unwrap()
    };
    assert!((0..100).all(|i| flag(&store, i, "selected")));
    for enabled in [true, false] {
        let state = ws.documents.selection_mut(ws.active_tab().id).unwrap();
        state.toggle_visibility(selected[0]);
        state.toggle_lock(selected[1]);
        viewport.sync_workspace(&ws);
        assert!(viewport.last_error.is_none(), "{:?}", viewport.last_error);
        assert_eq!(viewport.full_rebuilds(), installs);
        hierarchy.sync(&mut store, &ws, true);
        inspector.sync(&mut store, &ws, false, false);
        assert_eq!(hierarchy.rebuilds, tree_builds);
        assert_eq!(flag(&store, 0, "hidden"), enabled);
        assert_eq!(flag(&store, 1, "locked"), enabled);
        assert!(!flag(&store, 0, "selected") && !flag(&store, 1, "selected"));
    }
    assets.flush_thumbnails(&mut store, &ws).unwrap();
    let counts = (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds);
    for _ in 0..20 {
        viewport.sync_workspace(&ws);
        hierarchy.sync(&mut store, &ws, false);
        assets.sync(&mut store, &ws, false);
        inspector.sync(&mut store, &ws, false, false);
        assert!(!assets.poll_thumbnails(&mut store, &ws));
    }
    assert_eq!(
        (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds),
        counts
    );
    assert_eq!(viewport.full_rebuilds(), installs);
}

mod review {
    use super::*;
    use nara_editor_core::{
        AnimationTimelineCommand as Anim, AnimationTimelineSession as Timeline, EditorCommand,
        FlipbookCommand as Flip, FlipbookEditorSession as Book,
        animation_timeline::PropertyPlaybackMode,
    };

    #[test]
    fn review_gate_animation_concurrent_save() {
        let (tmp, _ws) = fixture();
        let path = tmp.path().join("assets/cell-breathe.anim.ron");
        let mut a = Timeline::open(&path).unwrap();
        let mut b = Timeline::open(&path).unwrap();
        a.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Loop))
            .unwrap();
        b.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Once))
            .unwrap();
        assert!(a.is_dirty() && b.is_dirty());
        a.save().unwrap();
        assert_eq!(
            Timeline::open(&path).unwrap().mode(),
            PropertyPlaybackMode::Loop
        );
        let result = b.save();
        let final_mode = Timeline::open(&path).unwrap().mode();
        use nara_editor_core::AnimationTimelineError::ExternalModification;
        assert!(matches!(result, Err(ExternalModification(_))));
        assert!(b.is_dirty());
        assert_eq!(final_mode, PropertyPlaybackMode::Loop);

        // A same-length edit in place also invalidates the baseline.
        b.revert().unwrap();
        assert_eq!(b.mode(), final_mode);
        b.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::PingPong))
            .unwrap();
        let external = fs::read_to_string(&path).unwrap().replace("Loop", "Once");
        fs::write(&path, &external).unwrap();
        assert!(matches!(b.save(), Err(ExternalModification(_))));
        assert!(b.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
    }

    #[test]
    fn review_gate_flipbook_concurrent_save() {
        let (tmp, _ws) = fixture();
        let path = tmp.path().join("assets/courier.flipbook.ron");
        let mut a = Book::open(&path).unwrap();
        let mut b = Book::open(&path).unwrap();
        let change = |duration_ms| Flip::SetFrameDurationMs {
            clip: "idle".into(),
            frame: 0,
            duration_ms,
        };
        let read = || {
            Book::open(&path)
                .unwrap()
                .animation_set()
                .get("idle")
                .unwrap()
                .frames()[0]
                .duration()
                .as_millis()
        };

        a.apply(change(220)).unwrap();
        b.apply(change(330)).unwrap();
        assert!(a.is_dirty() && b.is_dirty());
        a.save().unwrap();
        assert_eq!(read(), 220);
        let result = b.save();
        let final_ms = read();
        assert!(
            matches!(
                result,
                Err(nara_editor_core::FlipbookEditorError::ExternalModification(
                    _
                ))
            ) && b.is_dirty()
                && final_ms == 220
        );
        b.try_revert().unwrap();
        assert!(!b.is_dirty());
        b.apply(change(340)).unwrap();
        b.save().unwrap();
        assert_eq!(read(), 340);
        // Replacement with byte-identical content must also conflict.
        let old = path.with_extension("previous");
        fs::rename(&path, &old).unwrap();
        fs::copy(old, &path).unwrap();
        b.apply(change(350)).unwrap();
        assert!(matches!(
            b.save(),
            Err(nara_editor_core::FlipbookEditorError::ExternalModification(
                _
            ))
        ));
        assert!(b.is_dirty());
        assert_eq!(read(), 340);
    }

    #[test]
    fn review_gate_seek_does_not_consume_undo() {
        let (tmp, _ws) = fixture();
        let mut a = Timeline::open(tmp.path().join("assets/cell-breathe.anim.ron")).unwrap();
        let first = a.mode();
        a.apply(Anim::SetPlaybackMode(PropertyPlaybackMode::Loop))
            .unwrap();
        a.apply(Anim::SetPlayheadMs(300)).unwrap();
        a.undo().unwrap();
        assert_eq!(a.mode(), first);
        assert_eq!(a.playhead_ms(), 300);
        a.redo().unwrap();
        assert_eq!(a.playhead_ms(), 300);
    }

    fn setup_edits(ui: &mut Workbench) -> EntityUuid {
        let id = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        ui.workspace().select([]);
        ui.workspace().selected_asset = Some(VfsPath::new("courier.flipbook.ron").unwrap());
        ui.inspector_frame();
        ui.tap("flipbook-mode");
        assert!(ui.app.inspector_panel.animation_pending());
        assert!(ui.document().entities.iter().any(|row| row.id == id));
        id
    }

    #[test]
    fn timeline_to_viewport_press_refreshes_undo_and_save_consumers_once() {
        use crate::inspector::UndoTarget;
        with_workbench_stack(|| {
            let (tmp, _) = fixture();
            let mut ui = Workbench::new(tmp.path());
            let entity = setup_edits(&mut ui);
            ui.workspace().select([entity]);
            let (locked, _) = ui.locked_inspector();
            ui.app.inspector_panel.timeline_focused = true;
            let target = |ui: &Workbench| {
                ui.app
                    .inspector_panel
                    .undo_target(ui.app.workspace.as_ref().unwrap())
            };
            assert_eq!(target(&ui), UndoTarget::Flipbook);
            let input = ui.frame_input();
            for first in [true, false] {
                let event = InputEvent::PointerDown {
                    id: PointerId::Mouse,
                    point: [2., 2.],
                    button: PointerButton::Primary,
                };
                let (_, commands) = dispatch_with_commands(
                    &mut ui.app,
                    &mut ui.scene,
                    &mut ui.text,
                    SCENE,
                    input,
                    event,
                );
                assert_eq!(target(&ui), UndoTarget::Scene);
                for pane in [HEADER, OVERLAY, INSPECTOR, locked] {
                    assert_eq!(
                        commands
                            .iter()
                            .any(|c| matches!(c, HostCommand::Redraw(id) if *id == pane)),
                        first,
                        "{pane:?}"
                    );
                }
                ui.dispatch(InputEvent::PointerUp {
                    id: PointerId::Mouse,
                    point: [2., 2.],
                    button: PointerButton::Primary,
                });
            }
        })
        .unwrap();
    }

    #[test]
    fn review_gate_inspector_primary_z() {
        with_workbench_stack(|| {
            let (tmp, initial) = fixture();
            drop(initial);
            let mut ui = Workbench::new(tmp.path());
            let id = setup_edits(&mut ui);
            ui.press(
                KeyCode::Character("z".into()),
                ui.inspector.tree.shortcut_platform().primary_modifiers(),
            );
            let retained = ui.document().entities.iter().any(|row| row.id == id);
            let pending = ui.app.inspector_panel.animation_pending();
            assert!(retained && !pending);
            let primary = ui.inspector.tree.shortcut_platform().primary_modifiers();
            ui.press(KeyCode::Character("z".into()), primary);
            assert!(ui.document().entities.iter().any(|row| row.id == id));
            ui.press(KeyCode::Character("y".into()), primary);
            assert!(ui.app.inspector_panel.animation_pending());
            ui.command(CMD_UNDO);
            ui.press(
                KeyCode::Character("z".into()),
                Modifiers {
                    shift: true,
                    ..primary
                },
            );
            assert!(ui.app.inspector_panel.animation_pending());
        })
        .unwrap();
    }

    #[test]
    fn save_all_in_a_locked_inspector_includes_primary_clip() {
        with_workbench_stack(|| {
            let (tmp, _) = fixture();
            let mut ui = Workbench::new(tmp.path());
            let entity = setup_edits(&mut ui);
            ui.workspace().select([entity]);
            let (id, mut locked) = ui.locked_inspector();
            let input =
                SurfaceFrameInput::new(locked.root, ViewportMetrics::new([440., 960.]), 1., 0.);
            locked
                .step_with_app(id, input, &mut ui.text, &mut ui.app)
                .unwrap();
            let primary = locked.tree.shortcut_platform().primary_modifiers();
            let stroke = KeyStroke::logical(
                KeyCode::Character("s".into()),
                Modifiers {
                    shift: true,
                    ..primary
                },
            );
            dispatch_pane(
                &mut ui.app,
                &mut locked,
                &mut ui.text,
                id,
                input,
                InputEvent::KeyDown {
                    stroke,
                    repeat: false,
                },
            );
            assert!(!ui.app.inspector_panel.animation_pending());
            assert!(!ui.workspace().session().is_dirty());
        })
        .unwrap();
    }

    #[test]
    fn review_gate_save_all_includes_clip() {
        with_workbench_stack(|| {
            let (tmp, initial) = fixture();
            drop(initial);
            let path = tmp.path().join("assets/courier.flipbook.ron");
            let bytes = fs::read(&path).unwrap();
            let mut ui = Workbench::new(tmp.path());
            let id = setup_edits(&mut ui);
            let scene_path = ui
                .workspace()
                .session()
                .document()
                .path()
                .unwrap()
                .to_owned();
            let primary = ui.inspector.tree.shortcut_platform().primary_modifiers();
            ui.press(
                KeyCode::Character("s".into()),
                Modifiers {
                    shift: true,
                    ..primary
                },
            );
            let changed = fs::read(&path).unwrap() != bytes;
            let pending = ui.app.inspector_panel.animation_pending();
            let dirty = ui.workspace().session().is_dirty();
            assert!(!dirty && !pending && changed);
            assert!(
                EditorDocument::open(scene_path)
                    .unwrap()
                    .scene()
                    .entities
                    .iter()
                    .any(|row| row.id == id)
            );
        })
        .unwrap();
    }

    #[test]
    fn animation_inspector_history_and_save_all_follow_selection() {
        with_workbench_stack(|| {
            let (tmp, initial) = fixture();
            drop(initial);
            let path = tmp.path().join("assets/cell-breathe.anim.ron");
            let initial = Timeline::open(&path).unwrap().mode();
            let mut ui = Workbench::new(tmp.path());
            ui.workspace().create(Vec2::ZERO, None, None).unwrap();
            ui.workspace().select([]);
            ui.workspace().selected_asset = Some(VfsPath::new("cell-breathe.anim.ron").unwrap());
            ui.inspector_frame();
            ui.tap("anim-mode");
            ui.command(CMD_UNDO);
            assert!(!ui.app.inspector_panel.animation_pending());
            assert!(!ui.app.execute_command(CMD_UNDO, &mut Vec::new()));
            assert!(ui.workspace().session().is_dirty());
            ui.command(CMD_REDO);
            ui.command(CMD_SAVE_ALL);
            assert!(!ui.app.inspector_panel.animation_pending());
            assert!(!ui.workspace().session().is_dirty());
            assert_ne!(Timeline::open(path).unwrap().mode(), initial);
        })
        .unwrap();
    }

    #[test]
    fn save_active_clip_leaves_scene_dirty() {
        with_workbench_stack(|| {
            let (tmp, initial) = fixture();
            drop(initial);
            let mut ui = Workbench::new(tmp.path());
            setup_edits(&mut ui);
            ui.save_shortcut();
            assert!(!ui.app.inspector_panel.animation_pending());
            assert!(ui.workspace().session().is_dirty());
        })
        .unwrap();
    }

    fn stage(ws: &mut Workspace) {
        let instance = ws
            .session()
            .document()
            .scene()
            .entities
            .iter()
            .find(|e| e.prefab.is_some())
            .unwrap()
            .id;
        ws.select([instance]);
        assert!(ws.open_prefab_stage_for_selection());
        assert_eq!(ws.prefab_stage_breadcrumbs().len(), 2);
    }

    #[test]
    fn review_gate_stage_after_direct_switch() {
        let (_tmp, mut ws) = fixture();
        let root = ws.active_tab().id;
        stage(&mut ws);
        assert!(ws.switch_tab(root));
        let crumbs = ws.prefab_stage_breadcrumbs();
        assert!(crumbs.is_empty() || crumbs.last().unwrap().document == root);
    }

    #[test]
    fn review_gate_dirty_prefab_autosave() {
        let (tmp, mut ws) = fixture();
        stage(&mut ws);
        let entity = ws.session().document().scene().entities[0].id;
        assert!(ws.apply(EditorCommand::Rename {
            entity,
            name: "Review variant".into()
        }));
        let s = ws.session();
        assert!(s.is_dirty() && s.can_autosave());
        assert!(s.write_autosave().unwrap());
        let expected = s.document().scene().clone();
        drop(ws);
        let mut reopened = Workspace::open(tmp.path(), ProjectTrust::Untrusted, None).unwrap();
        stage(&mut reopened);
        assert!(reopened.session().has_autosave_recovery());
        reopened.recover_autosave();
        assert_eq!(reopened.session().document().scene(), &expected);
        assert!(reopened.session().is_dirty());
    }

    #[test]
    fn review_gate_shift_across_pages() {
        let (_tmp, ws) = scale_project();
        let mut tree = HierarchyPanel::default();
        let mut store = DataStore::new();
        HierarchyPanel::seed(&mut store);
        tree.sync(&mut store, &ws, false);
        let anchor = tree.visible_order()[198];
        assert!(tree.turn_page(true));
        tree.sync(&mut store, &ws, false);
        let end = tree.visible_order()[1];
        let range = tree.range_selection(Some(anchor), end);
        assert_eq!(range.len(), 4);
        assert!(range.contains(&anchor) && range.contains(&end));
        let mut selection = nara_editor_core::SelectionState::default();
        selection.replace([anchor]);
        selection.toggle_lock(range[1]);
        tree.select_range(&mut selection, end);
        assert_eq!(selection.entities(), &[anchor, range[2], end]);
        assert_eq!(selection.anchor(), Some(anchor));
    }

    #[test]
    fn review_gate_rename_preserves_page() {
        let (_tmp, mut ws) = scale_project();
        let mut tree = HierarchyPanel::default();
        let mut store = DataStore::new();
        HierarchyPanel::seed(&mut store);
        tree.sync(&mut store, &ws, false);
        assert!(tree.turn_page(true));
        tree.sync(&mut store, &ws, false);
        let entity = tree.visible_order()[20];
        ws.select([entity]);
        assert!(ws.apply(EditorCommand::Rename {
            entity,
            name: "Sprite changed".into()
        }));
        tree.sync(&mut store, &ws, false);
        let visible = tree.visible_order().contains(&entity);
        assert!(visible);
    }
}

#[test]
fn viewport_commands_leave_no_queued_pane_wakes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.app
            .assets_panel
            .flush_thumbnails(&mut ui.assets.store, ui.app.workspace.as_ref().unwrap())
            .unwrap();
        ui.app.scene_siblings(false);
        for key in [CMD_TOGGLE_GRID, TOOL_ROTATE, CMD_RESET, CMD_SNAP] {
            let mut commands = Vec::new();
            assert!(!ui.app.route_command(key, &mut commands));
            assert!(matches!(&commands[..], [HostCommand::Redraw(SCENE)]));
            assert!(ui.app.scene_siblings(false).is_empty());
            assert_eq!(ui.app.scene_siblings(true), [STATUS_BAR]);
        }
    })
    .unwrap();
}

#[test]
fn inspector_distinguishes_live_capture_from_authored_and_undo() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        let entity = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        ui.workspace().select([entity]);
        let state = |ui: &mut Workbench| {
            ui.inspector_frame();
            let field = rows(&ui.inspector.store, "nara.inspector.rows")
                .iter()
                .filter_map(UiValue::as_object)
                .find(|row| row["id"].as_str() == Some("nara.Transform2d::rotation"))
                .unwrap();
            field["field_state"].as_str().unwrap().to_owned()
        };
        assert_eq!(state(&mut ui), "Authored");
        stage_post_play_review(ui.workspace(), entity);
        assert_eq!(state(&mut ui), "Live");
        assert!(find_key(&ui.inspector, "field-state").is_ok());
        assert!(ui.workspace().keep_live_all());
        assert_eq!(state(&mut ui), "Kept");
        assert!(ui.workspace().undo());
        assert_eq!(state(&mut ui), "Authored");
        ui.scrub(
            ui.control("nara.Transform2d::rotation", "number"),
            20.,
            None,
        );
        assert_eq!(state(&mut ui), "Modified");
        stage_post_play_review(ui.workspace(), entity);
        ui.scrub(
            ui.control("nara.Transform2d::rotation", "number"),
            10.,
            None,
        );
        assert!(!ui.workspace().keep_live_all());
        assert_eq!(state(&mut ui), "Rejected");
    })
    .unwrap();
}
