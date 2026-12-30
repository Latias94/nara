use std::{
    thread,
    time::{Duration, Instant},
};

use fret_core::{KeyStroke, PointerButton, PointerId, layout::ViewportMetrics};
use nara_core::{EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::EditorDocument;
use nara_editor_core::viewport::{TileBrushMode, selected_tilemap};
use nara_scene::spatial::Transform;

use super::*;
use crate::{
    blueprints::{editor_text_cache, load_editor_module, with_workbench_stack},
    workspace::{copy_vault_project, fixture, stage_post_play_review},
};

#[path = "../../tests/support/workbench.rs"]
mod workbench;
use crate as nara_editor;
use workbench::*;
mod authoring;
mod phase_eight;
mod phase_five;
mod phase_four;
mod phase_nine;

mod phase_six;
mod phase_ten;
mod phase_three;
mod phase_two;

#[test]
fn ai_overlay_command_preserves_visibility_across_project_switches() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let other = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let app = &mut ui.app;
        assert!(!app.viewport.show_ai_overlay());
        assert!(app.execute_command(CMD_TOGGLE_AI_OVERLAY, &mut Vec::new()));
        assert!(app.viewport.show_ai_overlay());
        let sample = nara_editor_viewport_wgpu::ai_overlay::AiOverlaySnapshot {
            tick: 12,
            ..Default::default()
        };
        app.viewport.set_ai_overlay(&sample);
        assert!(!app.replace_project(&project.path().join("missing")));
        assert_eq!(app.viewport.preview_scene().ai_overlay(), &sample);
        assert!(app.replace_project(other.path()));
        assert_eq!(
            app.viewport.preview_scene().ai_overlay(),
            &Default::default()
        );
        assert!(app.viewport.show_ai_overlay());
        assert!(app.execute_command(CMD_TOGGLE_AI_OVERLAY, &mut Vec::new()));
        assert!(!app.viewport.show_ai_overlay());
    })
    .unwrap();
}

#[test]
fn untrusted_tool_inspection_updates_the_console_without_starting_a_worker() {
    use nara_editor_core::ToolHealth;
    use nara_project::workflow::project_tools::TOOL_DESCRIPTOR_CACHE_PATH;
    use std::fs;

    with_workbench_stack(|| {
        let project = copy_vault_project();
        let root = project.path();
        let cache = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let valid = r#"{"protocol_major":1,"project_identity":"Relay Vault",
            "manifest":{"target":"desktop","purpose":"runtime","host":"desktop",
            "source":"vault","schema_providers":[],"products":[],
            "tools":[{"owner":"vault","tool_id":"zones"}]}}"#;
        fs::write(&cache, valid).unwrap();
        let mut ui = Workbench::new(root);
        let ws = ui.workspace();
        assert_eq!(
            ws.tool_status.active_health,
            Some(ToolHealth::UntrustedCacheOnly)
        );
        assert_eq!(ws.tool_status.cached_tools.total, 1);
        assert!(
            ws.console
                .entries()
                .iter()
                .any(|line| line.message.contains("Cached project tools: 1"))
        );
        fs::write(&cache, "{").unwrap();
        ui.command(CMD_INSPECT_TOOLS);
        let ws = ui.workspace();
        ws.drain_background_jobs_for_test();
        assert_eq!(ws.tool_status.active_health, Some(ToolHealth::Degraded));
        assert_eq!(ws.tool_status.cached_tools.total, 0);
        fs::remove_file(&cache).unwrap();
        ui.command(CMD_INSPECT_TOOLS);
        let ws = ui.workspace();
        ws.drain_background_jobs_for_test();
        assert_eq!(ws.tool_status.active_health, Some(ToolHealth::Unavailable));
        assert_eq!(ws.status, JobStatus::Idle);
        assert_eq!(ws.trust, ProjectTrust::Untrusted);
        assert!(
            !nara_core::ProjectWorkspaceLayout::new(root)
                .tools_lock()
                .exists()
        );
    })
    .unwrap();
}

impl Workbench {
    fn file_path(&mut self, path: &str) {
        self.click("file-path");
        let stroke = KeyStroke::logical(
            KeyCode::Character("a".into()),
            self.scene.tree.shortcut_platform().primary_modifiers(),
        );
        self.dispatch(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        self.dispatch(InputEvent::KeyUp { stroke });
        self.dispatch(InputEvent::TextCommit(path.into()));
        self.frame();
        assert_eq!(get_str(&self.overlay.store, "nara.file.path"), Some(path));
        self.click("file-confirm");
    }
}

#[test]
fn header_routes_menus_and_palette_to_overlay() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (mut app, mut panes) = EditorApp::build(
            load_editor_module().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Arc::default(),
            Some(project.path()),
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        app.sync_chrome(HEADER, &mut panes.header.store);
        click_pane(
            &mut app,
            &mut panes.header,
            &mut text,
            HEADER,
            "menu-trigger",
            PointerButton::Primary,
        );
        assert!(app.open_menu.is_some());
        app.sync_overlay(&mut panes.overlay.store);
        let input = SurfaceFrameInput::new(
            panes.overlay.root,
            ViewportMetrics::new([800., 600.]),
            1.,
            0.,
        );
        panes
            .overlay
            .step_with_app(OVERLAY, input, &mut text, &mut app)
            .unwrap();
        let panel = find_key(&panes.overlay, "menu-panel").unwrap();
        assert!(panes.overlay.tree.bounds(panel).unwrap().height > 38.);
        click_pane(
            &mut app,
            &mut panes.header,
            &mut text,
            HEADER,
            "palette-open",
            PointerButton::Primary,
        );
        assert!(app.palette_open && app.open_menu.is_none());
        app.sync_overlay(&mut panes.overlay.store);
        panes
            .overlay
            .step_with_app(OVERLAY, input, &mut text, &mut app)
            .unwrap();
        assert!(find_key(&panes.overlay, "studio_command_palette_panel").is_ok());
    })
    .unwrap();
}

#[test]
fn save_shortcut_and_project_switch_handle_clean_and_dirty_untitled_tabs() {
    with_workbench_stack(|| {
        let (source, ws) = fixture();
        let (other, destination) = fixture();
        let directory = destination.project.directory().to_owned();
        drop((ws, destination));
        let editor_state = nara_core::ProjectWorkspaceLayout::new(source.path()).editor_state();
        std::fs::create_dir_all(editor_state.parent().unwrap()).unwrap();
        std::fs::write(editor_state, "()").unwrap();
        let mut editor = Workbench::new(source.path());
        let untitled = editor.workspace().active_tab().id;
        assert!(!editor.workspace().has_dirty_documents());
        assert!(editor.workspace().prepare_close(0).unwrap().is_clean());
        let scene = VfsPath::new("sector-2.scene.ron").unwrap();
        assert!(editor.workspace().open_asset(&scene));
        let named = editor.workspace().active_tab().id;
        let path = editor
            .workspace()
            .session()
            .document()
            .path()
            .unwrap()
            .to_owned();
        let first = editor.workspace().create(Vec2::ZERO, None, None).unwrap();
        editor.save_shortcut();
        assert!(
            EditorDocument::open(&path)
                .unwrap()
                .scene()
                .entities
                .iter()
                .any(|row| row.id == first)
        );
        assert!(editor.workspace().prepare_close(0).unwrap().is_clean());

        assert!(editor.workspace().switch_tab(untitled));
        let draft = editor.workspace().create(Vec2::ZERO, None, None).unwrap();
        assert!(editor.workspace().switch_tab(named));
        let second = editor.workspace().create(Vec2::ONE, None, None).unwrap();
        editor.save_shortcut();
        assert!(
            EditorDocument::open(path)
                .unwrap()
                .scene()
                .entities
                .iter()
                .any(|row| row.id == second)
        );
        assert!(editor.workspace().has_dirty_untitled());
        assert_eq!(editor.workspace().save(0).dirty_untitled, 1);
        assert!(
            get_str(&editor.status.store, "nara.status.text")
                .unwrap()
                .contains("Save Scene As")
        );

        editor.command(CMD_OPEN_PROJECT);
        editor.file_path(other.path().to_str().unwrap());
        assert!(editor.app.pending_close.is_some());
        assert!(find_key(&editor.overlay, "save-close").is_err());
        editor.click("close-cancel");
        assert!(editor.workspace().has_dirty_untitled());

        assert!(editor.workspace().switch_tab(untitled));
        editor.command(CMD_SAVE_AS);
        editor.file_path("sector-2.scene.ron");
        assert!(editor.app.file_dialog.is_some());
        assert!(editor.workspace().has_dirty_untitled());
        editor.file_path("draft.scene.ron");
        let ws = editor.workspace();
        let saved = ws.documents.session(untitled).unwrap();
        assert!(saved.can_undo() && !saved.is_dirty());
        let disk = EditorDocument::open(saved.document().path().unwrap()).unwrap();
        assert_eq!(disk.scene().id, untitled);
        assert_eq!(disk.scene().entities[0].id, draft);
        assert!(
            ws.project
                .asset_reference(&VfsPath::new("draft.scene.ron").unwrap())
                .is_some()
        );

        assert!(editor.app.open_project_dir(other.path()));
        assert!(editor.app.pending_close.is_none());
        assert_eq!(editor.workspace().project.directory(), directory);
        assert!(editor.app.open_project_dir(source.path()));
        let untitled = editor.workspace().active_tab().id;
        assert!(editor.app.open_project_dir(other.path()));
        assert!(editor.app.pending_close.is_none());
        assert!(editor.app.open_project_dir(source.path()));
        assert_ne!(editor.workspace().active_tab().id, untitled);

        let discarded = editor.workspace().active_tab().id;
        editor.workspace().create(Vec2::ZERO, None, None).unwrap();
        assert!(editor.workspace().open_asset(&scene));
        editor.command(CMD_DISCARD_UNTITLED);
        editor.click("file-confirm");
        assert!(editor.workspace().documents.session(discarded).is_err());
        assert!(editor.workspace().prepare_close(0).unwrap().is_clean());
        assert!(editor.app.open_project_dir(other.path()));
        assert_eq!(editor.workspace().project.directory(), directory);
    })
    .unwrap();
}

#[test]
fn project_switch_reviews_live_changes_then_saves_captured_authoring_edits() {
    with_workbench_stack(|| {
        let (source, ws) = fixture();
        let (destination, target) = fixture();
        let target_directory = target.project.directory().to_owned();
        drop((ws, target));
        let mut editor = Workbench::new(source.path());
        let ws = editor.workspace();
        let entity = ws.create(Vec2::ZERO, None, None).unwrap();
        assert!(ws.save(0).failures.is_empty());
        let path = ws.session().document().path().unwrap().to_owned();
        stage_post_play_review(ws, entity);
        assert!(ws.prepare_close(0).unwrap().is_clean());
        assert!(!editor.app.inspector_panel.has_drafts());

        assert!(editor.app.open_project_dir(destination.path()));
        editor.frame();
        assert!(find_key(&editor.overlay, "save-close").is_err());
        editor.click("close-cancel");
        assert_eq!(editor.workspace().live_deltas.len(), 1);
        assert!(editor.app.open_project_dir(destination.path()));
        editor.frame();
        editor.click("close-keep-live");
        assert!(editor.app.pending_close.is_some());
        assert!(editor.workspace().session().is_dirty());
        assert!(editor.workspace().live_deltas.is_empty());
        assert_eq!(
            get_str(&editor.overlay.store, "nara.close.save_label"),
            Some("Save & Switch")
        );
        editor.click("save-close");
        assert!(editor.app.pending_close.is_none());
        assert_eq!(editor.workspace().project.directory(), target_directory);
        assert!(
            (rotation(EditorDocument::open(path).unwrap().scene(), entity) - 1.25).abs() < 1e-6
        );
    })
    .unwrap();
}

#[test]
fn game_camera_toolbar_toggle_and_command_palette_round_trip() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.viewport.view_mode_3d(),
            nara_editor_core::viewport::Preview3dViewMode::Studio
        );
        assert_eq!(
            get_str(&editor.scene.store, "nara.scene.view_mode"),
            Some("Studio")
        );

        // Command palette exposes "View: Toggle 3D Game Camera Preview".
        let rows = palette_items(
            &mut editor.app.palette_index,
            "Toggle 3D Game Camera",
            editor.app.workspace.as_ref(),
            MenuInspector::new(&editor.app.inspector_panel, &editor.app.panels),
            editor.app.viewport.can_cycle_shading_3d(),
            editor.app.viewport.mode == crate::viewport::ViewportMode::ThreeD,
        );
        let list = rows.as_list().unwrap();
        assert_eq!(list.len(), 1);
        let row = list[0].as_object().unwrap();
        assert_eq!(row["id"].as_u64(), Some(CMD_GAME_CAMERA));
        assert_eq!(
            row["label"].as_str(),
            Some("View: Toggle 3D Game Camera Preview")
        );
        assert_eq!(row["disabled"].as_bool(), Some(false));

        // Toolbar toggle enters Game Camera mode and updates HUD bindings.
        editor.click("game-camera-toggle");
        assert_eq!(
            editor.app.viewport.view_mode_3d(),
            nara_editor_core::viewport::Preview3dViewMode::GameCamera
        );
        assert_eq!(
            get_str(&editor.scene.store, "nara.scene.view_mode"),
            Some("Game Cam")
        );
        assert!(!editor.app.viewport.preview_3d_parity().studio_fill_active);

        // Executing the command palette action toggles cleanly back to Studio mode.
        editor.command(CMD_GAME_CAMERA);
        assert_eq!(
            editor.app.viewport.view_mode_3d(),
            nara_editor_core::viewport::Preview3dViewMode::Studio
        );
        assert_eq!(
            get_str(&editor.scene.store, "nara.scene.view_mode"),
            Some("Studio")
        );
    })
    .unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum SubmissionMode {
    Synchronized,
    Continuous,
}

fn exercise_reference_viewports(submission: SubmissionMode) {
    use crate::viewport::ViewportMode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    with_workbench_stack(move || {
        let (config, instance) = create_shared_gpu().unwrap();
        let mut gpu = SharedGpuContext::from_shared(&config).unwrap().unwrap();
        let (relay, ws) = fixture();
        drop(ws);
        let vault = copy_vault_project();
        for (project, mode) in [(&relay, ViewportMode::TwoD), (&vault, ViewportMode::ThreeD)] {
            let mut text = editor_text_cache(false);
            let (mut app, mut panes) = EditorApp::build(
                load_editor_module().unwrap(),
                &mut text,
                instance.clone(),
                config.errors.clone(),
                Some(project.path()),
                ProjectTrust::Untrusted,
                None,
            )
            .unwrap();
            let scene = &mut panes.scene;
            let input =
                SurfaceFrameInput::new(scene.root, ViewportMetrics::new([1440., 900.]), 1., 0.);
            let device = gpu.device.clone();
            let drain = || {
                device.poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(30)),
                }).unwrap();
            };
            let pending = Arc::new(AtomicUsize::new(0));
            let mut render = |app: &mut EditorApp| {
                let deadline = Instant::now() + Duration::from_secs(30);
                // Sample pressure at allocation time. A later submit can retire
                // older callbacks before the new frame is published.
                let depth = if submission == SubmissionMode::Continuous {
                    device.poll(wgpu::PollType::Poll).unwrap();
                    pending.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    0
                };
                app.viewport.request_frames(1);
                let before = app.viewport.stats().rendered_frames;
                while before == app.viewport.stats().rendered_frames {
                    assert!(Instant::now() < deadline, "{:?}", app.viewport.last_error);
                    app.prepare_frame(SCENE, scene, &mut gpu, input, &mut text);
                    scene.step_with_app(SCENE, input, &mut text, app).unwrap();
                }
                app.viewport.presented();
                if submission == SubmissionMode::Synchronized {
                    drain();
                    return 0;
                }
                let completed = Arc::clone(&pending);
                gpu.queue.on_submitted_work_done(move || {
                    completed.fetch_sub(1, Ordering::Relaxed);
                });
                depth
            };
            render(&mut app);
            if mode == ViewportMode::ThreeD {
                let ws = app.workspace.as_mut().unwrap();
                let target = ws
                    .session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|row| row.name == "Maintenance station")
                    .unwrap();
                let position = target
                    .typed::<nara_scene::spatial::Transform>()
                    .unwrap()
                    .unwrap()
                    .translation;
                let point = app.viewport.camera_3d.world_to_panel(position).unwrap().0;
                assert_eq!(app.viewport.pick_3d(point), Some(target.id));
                assert!(ws.select([target.id]));
            } else {
                let ws = app.workspace.as_mut().unwrap();
                let courier = ws
                    .session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|e| e.name == "Courier")
                    .unwrap()
                    .id;
                assert!(ws.select([courier]));
            }
            while mode == ViewportMode::TwoD
                && app.viewport.stats().extraction.extracted_sprites <= 16
            {
                render(&mut app);
            }
            for _ in 0..12 {
                render(&mut app);
            }
            assert_eq!(app.viewport.mode, mode);
            let baseline = app.viewport.stats();
            let mut burst = |app: &mut EditorApp| {
                let mut peak = 0;
                for _ in 0..30 {
                    peak = peak.max(render(app));
                }
                (peak, app.viewport.stats())
            };
            let (first, halfway) = burst(&mut app);
            let (second, after) = burst(&mut app);
            match submission {
                SubmissionMode::Synchronized => {
                    assert_eq!(after.created_buffer_calls, baseline.created_buffer_calls);
                    assert_eq!(after.created_texture_calls, baseline.created_texture_calls);
                }
                SubmissionMode::Continuous => {
                    let buffers = after.created_buffer_calls - halfway.created_buffer_calls;
                    let textures = after.created_texture_calls - halfway.created_texture_calls;
                    eprintln!(
                        "{mode:?} in-flight peaks {first}/{second}, new buffers {} (+{buffers} in second half), new textures {} (+{textures} in second half)",
                        after.created_buffer_calls - baseline.created_buffer_calls,
                        after.created_texture_calls - baseline.created_texture_calls,
                    );
                    drain();
                    assert_eq!(pending.load(Ordering::Relaxed), 0);
                    // A second-half expansion is allowed when concurrent in-flight depth reaches a
                    // new high-water mark (the pre-render sample can read the same `second == first`
                    // if an earlier submission retired inside `prepare_frame` during the first half).
                    // Replay 60 continuous frames after one drain and assert strict 0-alloc convergence.
                    if buffers != 0 || textures != 0 {
                        assert!(
                            second >= first && second >= 2,
                            "{mode:?} allocation without concurrent depth ({first}/{second}), {buffers} buffers and {textures} textures"
                        );
                        let (early, midpoint) = burst(&mut app);
                        let (late, replay) = burst(&mut app);
                        let peak = early.max(late);
                        eprintln!(
                            "{mode:?} replay in-flight peaks {early}/{late}, new buffers {}, new textures {}",
                            replay.created_buffer_calls - after.created_buffer_calls,
                            replay.created_texture_calls - after.created_texture_calls,
                        );
                        assert!(peak >= first, "replay did not reach first-half pressure");
                        for (before, end) in [(after, midpoint), (midpoint, replay)] {
                            assert_eq!(end.created_buffer_calls, before.created_buffer_calls,
                                "{mode:?} buffer pool did not converge");
                            assert_eq!(end.created_texture_calls, before.created_texture_calls,
                                "{mode:?} texture pool did not converge");
                        }
                        drain();
                    }
                }
            }
            assert_eq!(after.image_imports, 1);
            assert_eq!(
                after.retained_presentations,
                baseline.retained_presentations + 60
            );
            if mode == ViewportMode::TwoD {
                assert!(after.extraction.extracted_sprites > 16);
            }
            assert!(app.viewport.last_error.is_none());
            if submission == SubmissionMode::Synchronized
                && let Some(root) = std::env::var_os("NARA_EDITOR_CAPTURE_DIR")
            {
                let dir = PathBuf::from(root).join(mode.label().to_ascii_lowercase());
                app.viewport
                    .save_viewport_png(&dir.join("viewport.png"))
                    .unwrap();
                app.capture_workbench_composite_png(
                    &mut panes,
                    &mut gpu,
                    &mut text,
                    ASSETS,
                    &dir.join("workbench_composite.png"),
                )
                .unwrap();
                phase_four::capture_compact(&mut app, &mut panes, &mut gpu, &mut text, &dir);
                if mode == ViewportMode::TwoD {
                    let ws = app.workspace.as_mut().unwrap();
                    let cell = ws.session().preview_scene().entities.iter()
                        .find(|r| r.name == "Power cell B").unwrap().id;
                    ws.select([cell]);
                    ws.selected_asset = Some(VfsPath::new("cell-breathe.anim.ron").unwrap());
                    let dock = &mut panes.animation.store;
                    app.inspector_panel.sync_timeline(dock,ws,0.,true);
                    crate::panels::set_str(dock,"nara.anim.time_input","800");
                    app.inspector_panel.timeline_command("scrub",dock,ws);
                    app.inspector_panel.sync_timeline(dock,ws,0.,true);
                    app.viewport.sync_animation(ws,&app.inspector_panel);
                    app.capture_workbench_composite_png(
                        &mut panes, &mut gpu, &mut text, ANIMATION, &dir.join("relay_timeline.png"),
                    ).unwrap();
                    let ws = app.workspace.as_mut().unwrap();
                    ws.selected_asset = None;
                    app.viewport.sync_animation(ws,&app.inspector_panel);
                    let id = ws.session().preview_scene().entities.iter()
                        .find(|r| r.name == "Power cell A").unwrap().id;
                    ws.select([id]);
                    assert!(ws.apply(nara_editor_core::Collider2dShape::Box.switch(vec![id])));
                    let store = &mut panes.inspector.store;
                    app.inspector_panel.sync(store, ws, false, true);
                    let name = store.path("nara.inspector.entity_name");
                    app.inspector_panel.edit_draft(store, name, Some("Pending"));
                    app.capture_workbench_composite_png(
                        &mut panes, &mut gpu, &mut text, ASSETS, &dir.join("shape_override.png"),
                    ).unwrap();
                    assert!(app.open_project_dir(vault.path()));
                    assert!(app.pending_close.is_some());
                    app.capture_workbench_composite_png(
                        &mut panes, &mut gpu, &mut text, ASSETS, &dir.join("close_review.png"),
                    ).unwrap();
                    app.pending_close = None;
                    app.inspector_panel.cancel_drafts(&mut panes.inspector.store, true);
                    assert!(app.workspace.as_mut().unwrap().undo());
                }
                if mode == ViewportMode::ThreeD {
                    let ws = app.workspace.as_mut().unwrap();
                    let entities = ws.session().selection().entities().to_vec();
                    assert!(ws.apply(nara_editor_core::EditorCommand::SetField {
                        entities,
                        component: nara_reflect::ComponentTypeId::new("nara.Collider3dSource"),
                        path: nara_reflect::ComponentFieldPath::from_fields(["shape"]),
                        value: nara_reflect::ComponentValue::String("mesh_bounds".into()),
                    }));
                    let store = &mut panes.inspector.store;
                    app.inspector_panel.sync(store, ws, false, true);
                    let name = store.path("nara.inspector.entity_name");
                    app.inspector_panel
                        .edit_draft(store, name, Some("Station B"));
                    app.inspector_panel.sync(store, ws, false, true);
                    app.capture_workbench_composite_png(
                        &mut panes,
                        &mut gpu,
                        &mut text,
                        ASSETS,
                        &dir.join("pending_geometry.png"),
                    )
                    .unwrap();
                    app.inspector_panel
                        .cancel_drafts(&mut panes.inspector.store, true);
                    assert!(app.workspace.as_mut().unwrap().undo());
                    // Include the light controls alongside the collider inspector.
                    let ws = app.workspace.as_mut().unwrap();
                    let light = ws
                        .session()
                        .preview_scene()
                        .entities
                        .iter()
                        .find(|e| e.name == "Gate floodlight")
                        .unwrap()
                        .id;
                    assert!(ws.select([light]));
                }
                app.capture_workbench_composite_png(
                    &mut panes,
                    &mut gpu,
                    &mut text,
                    CONSOLE,
                    &dir.join("workbench_console.png"),
                )
                .unwrap();
                if mode == ViewportMode::ThreeD {
                    click_pane(
                        &mut app,
                        &mut panes.inspector,
                        &mut text,
                        INSPECTOR,
                        "inspector-swatch",
                        PointerButton::Primary,
                    );
                    app.capture_workbench_composite_png(
                        &mut panes,
                        &mut gpu,
                        &mut text,
                        ASSETS,
                        &dir.join("color_picker.png"),
                    )
                    .unwrap();
                    assert!(find_key(&panes.inspector, "picker-hue").is_ok());
                }
                app.workspace.as_mut().unwrap().select([]);
                capture::from_host(
                    &mut app,
                    &mut gpu,
                    &mut text,
                    &dir.join("overview/workbench_composite.png"),
                )
                .unwrap();
                if mode == ViewportMode::TwoD {
                    capture_tile_brush(&mut app, &mut panes, &mut gpu, &mut text, &dir);
                }
            }
        }
    })
    .unwrap();
}

fn capture_tile_brush(
    app: &mut EditorApp,
    panes: &mut EditorSurfaces,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    dir: &Path,
) {
    app.prepare_tile_capture("sector-2.scene.ron").unwrap();
    let ws = app.workspace.as_mut().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let tileset = selected_tilemap(ws.session()).unwrap().1.tileset;
    while ws.preview_assets().tileset(tileset).is_none() {
        ws.poll_background(false);
        assert!(Instant::now() < deadline, "{:?}", ws.console.entries());
        thread::yield_now();
    }
    app.viewport.sync_workspace(ws);
    for (erase, name) in [(false, "tile_brush.png"), (true, "tile_erase.png")] {
        app.viewport.brush.mode = if erase {
            TileBrushMode::Erase
        } else {
            TileBrushMode::Paint
        };
        app.viewport.mark_dirty();
        app.capture_workbench_composite_png(panes, gpu, text, ASSETS, &dir.join(name))
            .unwrap();
    }
    let ws = app.workspace.as_mut().unwrap();
    let document = ws.active_tab().id;
    app.viewport.brush.mode = TileBrushMode::Paint;
    let mut stroke = nara_editor_core::viewport::TileStroke::begin(
        &mut ws.documents,
        document,
        app.viewport.brush,
        Some(2),
    )
    .unwrap()
    .unwrap();
    for cell in [(6, 3), (14, 3)] {
        stroke.sample(&mut ws.documents, Some(cell)).unwrap();
    }
    assert!(stroke.finish(&mut ws.documents, true).unwrap());
    assert!(ws.session().is_dirty());
    app.capture_workbench_composite_png(panes, gpu, text, ASSETS, &dir.join("tile_stroke.png"))
        .unwrap();
    let ws = app.workspace.as_mut().unwrap();
    assert!(ws.undo());
    assert!(!ws.session().is_dirty());
}

impl Workbench {
    fn locked_inspector(&mut self) -> (SurfaceId, HostedSurface) {
        let mut commands = Vec::new();
        assert!(self.app.open_locked_inspector(&mut commands));
        let HostCommand::Show(id) = commands[0] else {
            panic!("expected a locked panel")
        };
        let mut surface = self.app.build_dynamic_surface(id, &mut self.text).unwrap();
        self.app
            .panels
            .surface_mut(id)
            .unwrap()
            .inspector
            .as_mut()
            .unwrap()
            .sync(
                &mut surface.store,
                self.app.workspace.as_ref().unwrap(),
                false,
                true,
            );
        (id, surface)
    }
}

mod gpu {
    use super::*;
    #[test]
    #[ignore = "requires a native WGPU adapter for offscreen rendering"]
    fn offscreen_reference_viewports_publish_and_reuse_gpu_textures() {
        exercise_reference_viewports(SubmissionMode::Synchronized);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter for offscreen rendering"]
    fn offscreen_reference_viewports_continuous_submit_pool_converges() {
        exercise_reference_viewports(SubmissionMode::Continuous);
    }
}

#[test]
fn inspector_handlers_accept_the_declared_triggers() {
    with_workbench_stack(|| {
        let mut ui = Workbench::build(None);
        let mut commands = Vec::new();
        let mut route = |name| {
            ui.app
                .inspector_trigger(INSPECTOR, &mut ui.inspector, name, None, &mut commands)
        };
        for source in [
            include_str!("../../ui/editor.fret"),
            include_str!("../../ui/bindings.fret"),
            include_str!("../../ui/asset_controls.fret"),
        ] {
            for line in source.lines().filter(|line| line.starts_with("action ")) {
                let Some(name) = line.split('"').nth(1) else {
                    continue;
                };
                // Asset drops use the drag event path, not UiAction::Trigger.
                if name != "nara.inspector.asset_drop"
                    && (name.starts_with("nara.inspector.")
                        || matches!(
                            name,
                            "nara.import.edit"
                                | "nara.flipbook.edit"
                                | "nara.assets.manage"
                                | "nara.timeline.command"
                        ))
                {
                    assert!(route(name).is_some(), "unhandled trigger {name}");
                }
            }
        }
        assert_eq!(route("nara.unrelated"), None);
    })
    .unwrap();
}
