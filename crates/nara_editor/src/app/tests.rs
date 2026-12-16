use std::{
    io::Cursor,
    thread,
    time::{Duration, Instant},
};

use fret_core::{KeyStroke, PointerButton, PointerId, layout::ViewportMetrics};
use nara_core::{EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::{EditorDocument, spatial_ai::ProposalStateWire};
use nara_project::workflow::mcp::{McpOptions, serve_io};
use nara_scene::spatial::Transform2d;

use super::*;
use crate::{
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    workspace::{fixture, stage_post_play_review},
};

struct Workbench {
    app: EditorApp,
    scene: HostedSurface,
    text: TextLayoutCache,
}

impl Workbench {
    fn new(project: &Path) -> Self {
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (app, surfaces) = EditorApp::build(
            compile_editor_blueprint().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Arc::default(),
            Some(project),
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        let mut workbench = Self {
            app,
            scene: surfaces.scene,
            text,
        };
        workbench.frame();
        workbench
    }

    fn workspace(&mut self) -> &mut Workspace {
        self.app.workspace.as_mut().unwrap()
    }

    fn frame(&mut self) {
        self.app.sync_scene_pane(&mut self.scene.store);
        let input = self.frame_input();
        self.scene
            .step_with_app(SCENE, input, &mut self.text, &mut self.app)
            .unwrap();
    }

    fn frame_input(&self) -> SurfaceFrameInput {
        SurfaceFrameInput::new(
            self.scene.root,
            ViewportMetrics::new([800.0, 600.0]),
            1.0,
            0.0,
        )
    }

    fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        let input = self.frame_input();
        dispatch_pane(
            &mut self.app,
            &mut self.scene,
            &mut self.text,
            SCENE,
            input,
            event,
        )
    }

    fn click(&mut self, key: &str) {
        let node = find_key(&self.scene, key).unwrap();
        let bounds = self.scene.tree.bounds(node).unwrap();
        let point = [
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ];
        self.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        self.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button: PointerButton::Primary,
        });
        self.frame();
    }

    fn command(&mut self, id: u64) {
        assert!(self.app.execute_command(id, &mut Vec::new()));
        self.frame();
    }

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
        assert_eq!(get_str(&self.scene.store, "nara.file.path"), Some(path));
        self.click("file-confirm");
    }

    fn save_shortcut(&mut self) {
        let stroke = KeyStroke::logical(
            KeyCode::Character("s".into()),
            self.scene.tree.shortcut_platform().primary_modifiers(),
        );
        let response = self.dispatch(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        assert!(response.consumed, "Save shortcut was not routed");
        self.dispatch(InputEvent::KeyUp { stroke });
        self.frame();
    }
}

fn dispatch_pane(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    input: SurfaceFrameInput,
    event: InputEvent,
) -> InputResponse {
    surface
        .prepare_input_layout(id, &event, input, text, app)
        .unwrap();
    let mut response = surface.controls.dispatch_for_pointer(
        &mut surface.tree,
        &mut surface.store,
        surface.root,
        event.clone(),
        Default::default(),
        (None, None),
    );
    surface.settle_input_with_app(
        app,
        &mut ClipboardService::default(),
        (HostWindowId::PRIMARY, id),
        Some(&event),
        &mut response,
        text,
    );
    response
}

fn click_pane(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    key: &str,
    button: PointerButton,
) {
    let input = SurfaceFrameInput::new(surface.root, ViewportMetrics::new([376., 868.]), 1., 0.);
    surface.step_with_app(id, input, text, app).unwrap();
    let node = find_key(surface, key).unwrap();
    let b = surface.tree.bounds(node).unwrap();
    let point = [b.x + b.width * 0.5, b.y + b.height * 0.5];
    for event in [
        InputEvent::PointerDown {
            id: PointerId::Mouse,
            point,
            button,
        },
        InputEvent::PointerUp {
            id: PointerId::Mouse,
            point,
            button,
        },
    ] {
        dispatch_pane(app, surface, text, id, input, event);
    }
    surface.step_with_app(id, input, text, app).unwrap();
}

#[test]
fn mounted_outliner_and_inspector_route_pointer_actions() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (mut app, mut panes) = EditorApp::build(
            compile_editor_blueprint().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Arc::default(),
            Some(project.path()),
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        click_pane(
            &mut app,
            &mut panes.hierarchy,
            &mut text,
            HIERARCHY,
            "entity-row",
            PointerButton::Primary,
        );
        assert_eq!(
            app.workspace
                .as_ref()
                .unwrap()
                .session()
                .selection()
                .entities()
                .len(),
            1
        );
        click_pane(
            &mut app,
            &mut panes.hierarchy,
            &mut text,
            HIERARCHY,
            "entity-row",
            PointerButton::Secondary,
        );
        let menu = find_key(&panes.hierarchy, "context_panel").unwrap();
        let bounds = panes.hierarchy.tree.bounds(menu).unwrap();
        assert!(bounds.width > 100. && bounds.height > 40., "{bounds:?}");
        let ws = app.workspace.as_mut().unwrap();
        let light = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == "Skylight")
            .unwrap()
            .id;
        ws.select([light]);
        app.inspector_panel
            .sync(&mut panes.inspector.store, ws, false, true);
        let before = ws.session().stamp();
        click_pane(
            &mut app,
            &mut panes.inspector,
            &mut text,
            INSPECTOR,
            "inspector-check",
            PointerButton::Primary,
        );
        let ws = app.workspace.as_mut().unwrap();
        assert_ne!(ws.session().stamp(), before);
        assert!(ws.undo());
        app.inspector_panel
            .sync(&mut panes.inspector.store, ws, false, true);
        click_pane(
            &mut app,
            &mut panes.inspector,
            &mut text,
            INSPECTOR,
            "inspector-swatch",
            PointerButton::Primary,
        );
        let hex = find_key(&panes.inspector, "picker-hex").unwrap();
        assert!(panes.inspector.tree.bounds(hex).unwrap().width > 50.);
        let ws = app.workspace.as_mut().unwrap();
        let station = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == "Maintenance station")
            .unwrap()
            .id;
        ws.select([station]);
        app.inspector_panel
            .sync(&mut panes.inspector.store, ws, false, true);
        click_pane(
            &mut app,
            &mut panes.inspector,
            &mut text,
            INSPECTOR,
            "inspector-enum",
            PointerButton::Primary,
        );
        let option = find_key(&panes.inspector, "enum-option").unwrap();
        assert!(panes.inspector.tree.bounds(option).unwrap().width > 60.);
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
        std::fs::write(source.path().join(".nara.ron"), "()").unwrap();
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
        assert!(
            get_str(&editor.scene.store, "nara.status.text")
                .unwrap()
                .contains("Save Untitled As")
        );

        editor.command(CMD_OPEN_PROJECT);
        editor.file_path(other.path().to_str().unwrap());
        assert!(editor.app.pending_close.is_some());
        assert!(find_key(&editor.scene, "save-close").is_err());
        editor.click("close-cancel");
        assert!(editor.workspace().has_dirty_untitled());

        editor.command(CMD_SAVE_UNTITLED);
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
        assert!(ws.save());
        let path = ws.session().document().path().unwrap().to_owned();
        stage_post_play_review(ws, entity);
        assert!(ws.prepare_close(0).unwrap().is_clean());
        assert!(!editor.app.inspector_panel.has_drafts());

        assert!(editor.app.open_project_dir(destination.path()));
        editor.frame();
        assert!(find_key(&editor.scene, "save-close").is_err());
        editor.click("close-cancel");
        assert_eq!(editor.workspace().live_deltas.len(), 1);
        assert!(editor.app.open_project_dir(destination.path()));
        editor.frame();
        editor.click("close-keep-live");
        assert!(editor.app.pending_close.is_some());
        assert!(editor.workspace().session().is_dirty());
        assert!(editor.workspace().live_deltas.is_empty());
        assert_eq!(
            get_str(&editor.scene.store, "nara.close.save_label"),
            Some("Save & Switch")
        );
        editor.click("save-close");
        assert!(editor.app.pending_close.is_none());
        assert_eq!(editor.workspace().project.directory(), target_directory);
        assert_eq!(
            rotation(EditorDocument::open(path).unwrap().scene(), entity),
            1.25
        );
    })
    .unwrap();
}

#[test]
fn ipc_proposals_require_local_review_and_release_queue_slots() {
    with_workbench_stack(|| {
        let (copy, ws) = fixture();
        drop(ws);
        let mut editor = Workbench::new(copy.path());
        let runtime = tempfile::tempdir().unwrap();
        let ws = editor.workspace();
        ws.bind_control_at(runtime.path());
        let tab = ws.active_tab().id;
        let entity = ws.create(Vec2::ZERO, None, None).unwrap();
        let other = ws.create(Vec2::ONE, None, None).unwrap();
        let snapshot = ws.documents.authoring_snapshot(tab).unwrap();
        let request = |index| {
            let target = if index == 0 { entity } else { other };
            let revision = snapshot.entity_rev(target).unwrap();
            format!(
                concat!(
                    r#"{{"name":"nara_editor_submit_proposal","arguments":{{"proposal":{{"#,
                    r#""proposal_id":"proposal-{index:02}","document_id":"{tab}","base_scene_rev":"{scene_rev}","#,
                    r#""expected_entity_revs":{{"{target}":"{revision}"}},"ops":[{{"op":"set_field","#,
                    r#""entity":"{target}","component":"nara.Transform2d","field_path":"rotation","value_ron":"1.25"}}],"#,
                    r#""summary":"Rotate the test entity"}}}}}}"#,
                ),
                index = index,
                tab = tab,
                scene_rev = snapshot.base_scene_rev,
                target = target,
                revision = revision,
            )
        };
        let submit = |ws: &mut Workspace, indices: std::ops::Range<usize>| {
            let requests = indices.map(request).collect::<Vec<_>>();
            requests
                .chunks(8)
                .map(|batch| ipc_calls(ws, runtime.path(), batch))
                .collect::<String>()
        };
        let before = ws.session().stamp();
        let replies = submit(ws, 0..65);
        let errors: Vec<_> = replies.lines().filter(|line| line.contains(r#""isError":true"#)).collect();
        assert_eq!(replies.matches(r#""state":"pending""#).count(), 64, "{errors:?}");
        assert!(replies.contains("proposal queue is full"), "{errors:?}");
        assert_eq!(ws.session().stamp(), before);
        assert_eq!(rotation(ws.session().preview_scene(), entity), 0.0);
        assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));

        editor.command(CMD_REVIEW_PROPOSALS);
        assert!(get_str(&editor.scene.store, "nara.proposal.details").unwrap().contains("1.25"));
        assert_eq!(get_str(&editor.scene.store, "nara.proposal.id"), Some("proposal-00"));
        editor.click("proposal-accept");
        let ws = editor.workspace();
        assert_eq!(ws.active_tab().id, tab);
        assert_eq!(rotation(ws.session().preview_scene(), entity), 1.25);
        assert_eq!(ws.documents.proposal_status("proposal-00").unwrap().state, ProposalStateWire::Accepted);
        assert_eq!(ws.documents.queued_proposals().len(), 63);
        assert!(ws.console.entries().back().unwrap().message.contains("Accepted AI proposal"));
        let accepted = ws.session().stamp();

        assert!(get_str(&editor.scene.store, "nara.status.text").unwrap().contains("63 AI proposal"));
        assert_eq!(get_str(&editor.scene.store, "nara.proposal.id"), Some("proposal-01"));
        editor.click("proposal-reject");
        let ws = editor.workspace();
        assert_eq!(ws.session().stamp(), accepted);
        assert_eq!(ws.documents.proposal_status("proposal-01").unwrap().state, ProposalStateWire::Rejected);
        assert_eq!(ws.documents.queued_proposals().len(), 62);
        assert_eq!(rotation(ws.session().preview_scene(), other), 0.0);
        assert!(ws.console.entries().back().unwrap().message.contains("Rejected AI proposal"));
        assert!(ws.undo());
        assert_eq!(rotation(ws.session().preview_scene(), entity), 0.0);
        let replies = submit(ws, 64..66);
        assert_eq!(replies.matches(r#""state":"pending""#).count(), 2, "{replies}");
        assert_eq!(ws.documents.queued_proposals().len(), 64);
    }).unwrap();
}

fn rotation(scene: &nara_scene::authoring::SceneDocument, entity: EntityUuid) -> f32 {
    scene
        .entities
        .iter()
        .find(|row| row.id == entity)
        .unwrap()
        .typed::<Transform2d>()
        .unwrap()
        .unwrap()
        .rotation
}

fn ipc_calls(workspace: &mut Workspace, runtime_dir: &Path, calls: &[String]) -> String {
    let mut request = String::from(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"clientInfo\":{\"name\":\"editor-test\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    ));
    for (index, call) in calls.iter().enumerate() {
        use std::fmt::Write as _;
        writeln!(
            request,
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{call}}}"#,
            index + 2
        )
        .unwrap();
    }
    let directory = workspace.project.directory().to_owned();
    let runtime = runtime_dir.to_owned();
    let client = thread::spawn(move || {
        let mut output = Vec::new();
        serve_io(
            &directory,
            &McpOptions {
                trusted: true,
                editor_ipc: true,
            },
            Some(&runtime),
            Cursor::new(request),
            &mut output,
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.is_finished() {
        workspace.poll_background(false);
        assert!(Instant::now() < deadline, "IPC client did not complete");
        thread::yield_now();
    }
    let reply = client.join().unwrap();
    assert_eq!(reply.lines().count(), calls.len() + 1);
    reply
}

fn copy_vault_project() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d");
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(root.join("nara.toml"), project.path().join("nara.toml")).unwrap();
    let assets = project.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    for file in std::fs::read_dir(root.join("assets")).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), assets.join(file.file_name())).unwrap();
        }
    }
    project
}

#[test]
fn delivery_scene_without_local_settings_opens_in_spatial_mode() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.viewport.mode,
            crate::viewport::ViewportMode::ThreeD
        );
        assert_eq!(
            editor.workspace().active_tab().title,
            "vault-lighting.scene.ron"
        );
        assert!(
            !editor
                .workspace()
                .session()
                .preview_scene()
                .entities
                .is_empty()
        );
        assert!(editor.app.viewport.last_error.is_none());
    })
    .unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter for offscreen rendering"]
fn offscreen_reference_viewports_publish_and_reuse_gpu_textures() {
    use crate::viewport::ViewportMode;
    with_workbench_stack(|| {
        let (config, instance) = create_shared_gpu().unwrap();
        let mut gpu = SharedGpuContext::from_shared(&config).unwrap().unwrap();
        let (relay, ws) = fixture();
        drop(ws);
        let vault = copy_vault_project();
        for (project, mode) in [(relay, ViewportMode::TwoD), (vault, ViewportMode::ThreeD)] {
            let mut text = editor_text_cache(false);
            let (mut app, mut panes) = EditorApp::build(
                compile_editor_blueprint().unwrap(),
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
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut render = |app: &mut EditorApp| {
                app.viewport.request_frames(1);
                let before = app.viewport.stats().rendered_frames;
                while before == app.viewport.stats().rendered_frames {
                    assert!(Instant::now() < deadline, "{:?}", app.viewport.last_error);
                    app.prepare_frame(SCENE, scene, &mut gpu, input, &mut text);
                    scene.step_with_app(SCENE, input, &mut text, app).unwrap();
                }
                app.viewport.presented();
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
                    .typed::<nara_scene::spatial::Transform3d>()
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
            for _ in 0..60 {
                render(&mut app);
            }
            let after = app.viewport.stats();
            assert_eq!(after.created_buffer_calls, baseline.created_buffer_calls);
            assert_eq!(after.created_texture_calls, baseline.created_texture_calls);
            assert_eq!(after.image_imports, 1);
            assert_eq!(
                after.retained_presentations,
                baseline.retained_presentations + 60
            );
            if mode == ViewportMode::TwoD {
                assert!(after.extraction.extracted_sprites > 16);
            }
            assert!(app.viewport.last_error.is_none());
            if let Some(root) = std::env::var_os("NARA_EDITOR_CAPTURE_DIR") {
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
                if mode == ViewportMode::ThreeD {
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
            }
        }
    })
    .unwrap();
}
