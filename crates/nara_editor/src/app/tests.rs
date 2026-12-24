use std::{
    io::Cursor,
    thread,
    time::{Duration, Instant},
};

use fret_core::{KeyStroke, PointerButton, PointerId, layout::ViewportMetrics};
use nara_core::{EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::EditorDocument;
use nara_editor_ipc::spatial_ai::ProposalStateWire;
use nara_editor_viewport::viewport::{TileBrushMode, selected_tilemap};
use nara_project::workflow::mcp::{McpOptions, serve_io};
use nara_scene::spatial::Transform;

use super::*;
use crate::{
    blueprints::{compile_editor_blueprint, editor_text_cache, with_workbench_stack},
    workspace::{copy_vault_project, fixture, stage_post_play_review},
};

mod authoring;
mod phase_eight;
mod phase_five;
mod phase_four;
mod phase_nine;
mod phase_seven;
mod phase_six;
mod phase_ten;
mod phase_three;
mod phase_two;

#[test]
fn untrusted_tool_inspection_updates_the_console_without_starting_a_worker() {
    use nara_editor_core::ToolHealth;
    use nara_project::workflow::project_tools::TOOL_DESCRIPTOR_CACHE_PATH;
    use std::fs;

    with_workbench_stack(|| {
        let project = copy_vault_project();
        let root = project.path();
        let cache = root.join(TOOL_DESCRIPTOR_CACHE_PATH);
        fs::create_dir(root.join(".nara")).unwrap();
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
        assert!(!root.join(".nara/tools.lock").exists());
    })
    .unwrap();
}

struct Workbench {
    app: EditorApp,
    console: HostedSurface,
    header: HostedSurface,
    assets: HostedSurface,
    scene: HostedSurface,
    overlay: HostedSurface,
    status: HostedSurface,
    inspector: HostedSurface,
    inspector_width: f32,
    hierarchy: HostedSurface,
    text: TextLayoutCache,
}

impl Workbench {
    fn new(project: &Path) -> Self {
        Self::build(Some(project))
    }

    fn build(project: Option<&Path>) -> Self {
        let mut text = editor_text_cache(false);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let (app, surfaces) = EditorApp::build(
            compile_editor_blueprint().unwrap(),
            &mut text,
            wgpu::Instance::new(descriptor),
            Arc::default(),
            project,
            ProjectTrust::Untrusted,
            None,
        )
        .unwrap();
        let mut workbench = Self {
            app,
            console: surfaces.console,
            header: surfaces.header,
            assets: surfaces.assets,
            scene: surfaces.scene,
            overlay: surfaces.overlay,
            status: surfaces.status_bar,
            inspector: surfaces.inspector,
            inspector_width: 440.,
            hierarchy: surfaces.hierarchy,
            text,
        };
        workbench.frame();
        workbench
    }

    fn workspace(&mut self) -> &mut Workspace {
        self.app.workspace.as_mut().unwrap()
    }

    fn frame(&mut self) {
        self.app.settle_popup_focus();
        self.app.sync_chrome(STATUS_BAR, &mut self.status.store);
        self.app.sync_scene_pane(&mut self.scene.store);
        self.app.sync_overlay(&mut self.overlay.store);
        let input = SurfaceFrameInput::new(
            self.overlay.root,
            ViewportMetrics::new([800., 600.]),
            1.,
            0.,
        );
        self.overlay
            .step_with_app(OVERLAY, input, &mut self.text, &mut self.app)
            .unwrap();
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
        if self.app.open_menu.is_some()
            || self.app.palette_open
            || self.app.pending_close.is_some()
            || self.app.file_dialog.is_some()
            || self.app.proposal_review.is_some()
            || self.app.pending_prefab_apply.is_some()
            || self
                .app
                .workspace
                .as_ref()
                .is_none_or(|ws| ws.post_play_review_open)
        {
            let input = SurfaceFrameInput::new(
                self.overlay.root,
                ViewportMetrics::new([800., 600.]),
                1.,
                0.,
            );
            return dispatch_pane(
                &mut self.app,
                &mut self.overlay,
                &mut self.text,
                OVERLAY,
                input,
                event,
            );
        }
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
        let surface = if find_key(&self.overlay, key).is_ok() {
            &self.overlay
        } else {
            &self.scene
        };
        let node = find_key(surface, key).unwrap();
        let bounds = surface.tree.bounds(node).unwrap();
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
        assert_eq!(get_str(&self.overlay.store, "nara.file.path"), Some(path));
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
    dispatch_with_commands(app, surface, text, id, input, event).0
}

fn dispatch_with_commands(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    input: SurfaceFrameInput,
    event: InputEvent,
) -> (InputResponse, Vec<HostCommand>) {
    surface
        .prepare_input_layout(id, &event, input, text, app)
        .unwrap();
    if app.intercept_input(id, surface, &event) {
        let mut response = InputResponse::default();
        response.consumed = true;
        return (response, Vec::new());
    }
    let mut response = surface.controls.dispatch_for_pointer(
        &mut surface.tree,
        &mut surface.store,
        surface.root,
        event.clone(),
        Default::default(),
        (None, None),
    );
    let commands = surface.settle_input_with_app(
        app,
        &mut ClipboardService::default(),
        (HostWindowId::PRIMARY, id),
        Some(&event),
        &mut response,
        text,
    );
    (response, commands)
}

fn click_pane(
    app: &mut EditorApp,
    surface: &mut HostedSurface,
    text: &mut TextLayoutCache,
    id: SurfaceId,
    key: &str,
    button: PointerButton,
) {
    let size = if id == HEADER {
        [1440., 38.]
    } else if id == CONSOLE {
        [1000., 220.]
    } else {
        [376., 868.]
    };
    let input = SurfaceFrameInput::new(surface.root, ViewportMetrics::new(size), 1., 0.);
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
fn project_manager_scrim_leaves_the_titlebar_clear() {
    with_workbench_stack(|| {
        let ui = Workbench::build(None);
        let bounds = ui
            .overlay
            .tree
            .bounds(find_key(&ui.overlay, "project-manager").unwrap())
            .unwrap();
        assert_eq!(bounds.y, 36.);
        assert_eq!(bounds.height, 564.);
    })
    .unwrap();
}

#[test]
fn header_routes_menus_and_palette_to_overlay() {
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
        assert!(
            bounds.x >= 0.
                && bounds.y >= 0.
                && bounds.x + bounds.width <= 376.1
                && bounds.y + bounds.height <= 868.1,
            "{bounds:?}"
        );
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
        assert!(!app.context_open);
        assert_eq!(app.workspace.as_ref().unwrap().session().stamp(), before);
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
                    r#"{{"name":"nara_edit","arguments":{{"op":"submit_proposal","proposal":{{"#,
                    r#""proposal_id":"proposal-{index:02}","document_id":"{tab}","base_scene_rev":"{scene_rev}","#,
                    r#""expected_entity_revs":{{"{target}":"{revision}"}},"ops":[{{"op":"set_transform","#,
                    r#""entity":"{target}","translation":[2.0,3.0,4.0],"rotation":[0.0,0.0,{z},{w}],"scale":[1.0,2.0,3.0]}}],"#,
                    r#""summary":"Rotate the test entity"}}}}}}"#,
                ),
                index = index,
                tab = tab,
                scene_rev = snapshot.base_scene_rev,
                target = target,
                revision = revision,
                z = nara_core::Quat::from_rotation_z(1.25).z,
                w = nara_core::Quat::from_rotation_z(1.25).w,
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
        assert_eq!(
            replies.matches(r#"\"state\":\"pending\""#).count(),
            64,
            "{errors:?}"
        );
        assert!(replies.contains("proposal queue is full"), "{errors:?}");
        assert_eq!(ws.session().stamp(), before);
        assert_eq!(rotation(ws.session().preview_scene(), entity), 0.0);
        assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));

        editor.command(CMD_REVIEW_PROPOSALS);
        assert!(get_str(&editor.overlay.store, "nara.proposal.details").unwrap().contains("Position [2, 3, 4]"));
        assert_eq!(get_str(&editor.overlay.store, "nara.proposal.id"), Some("proposal-00"));
        editor.click("proposal-accept");
        let ws = editor.workspace();
        assert_eq!(ws.active_tab().id, tab);
        assert!((rotation(ws.session().preview_scene(), entity) - 1.25).abs() < 1e-6);
        assert_eq!(ws.documents.proposal_status("proposal-00").unwrap().state, ProposalStateWire::Accepted);
        assert_eq!(ws.documents.queued_proposal_count(), 63);
        assert!(ws.console.entries().back().unwrap().message.contains("Accepted AI proposal"));
        let accepted = ws.session().stamp();

        assert!(get_str(&editor.status.store, "nara.status.text").unwrap().contains("63 AI proposal"));
        assert_eq!(get_str(&editor.overlay.store, "nara.proposal.id"), Some("proposal-01"));
        editor.click("proposal-reject");
        let ws = editor.workspace();
        assert_eq!(ws.session().stamp(), accepted);
        assert_eq!(ws.documents.proposal_status("proposal-01").unwrap().state, ProposalStateWire::Rejected);
        assert_eq!(ws.documents.queued_proposal_count(), 62);
        assert_eq!(rotation(ws.session().preview_scene(), other), 0.0);
        assert!(ws.console.entries().back().unwrap().message.contains("Rejected AI proposal"));
        assert!(ws.undo());
        assert_eq!(rotation(ws.session().preview_scene(), entity), 0.0);
        let replies = submit(ws, 64..66);
        assert_eq!(
            replies.matches(r#"\"state\":\"pending\""#).count(),
            2,
            "{replies}"
        );
        assert_eq!(ws.documents.queued_proposal_count(), 64);
    }).unwrap();
}

fn rotation(scene: &nara_scene::authoring::SceneDocument, entity: EntityUuid) -> f32 {
    scene
        .entities
        .iter()
        .find(|row| row.id == entity)
        .unwrap()
        .typed::<Transform>()
        .unwrap()
        .unwrap()
        .z_angle()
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

#[test]
fn spatial_toolbar_and_status_follow_the_active_document() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.pane_title(SCENE),
            Some("vault-lighting.scene.ron")
        );
        let path = get_str(&editor.status.store, "nara.scene.path").unwrap();
        assert!(path.ends_with("vault-lighting.scene.ron") && !path.contains('\\'));
        let tools = editor
            .scene
            .store
            .get(editor.scene.store.find_path("nara.scene.tools").unwrap())
            .unwrap();
        assert!(
            !tools
                .as_list()
                .unwrap()
                .iter()
                .any(|item| item.as_object().unwrap()["id"].as_u64() == Some(TOOL_BRUSH))
        );
        for (key, binding, expected) in [
            ("space-toggle", "nara.scene.space", "Local"),
            ("projection-toggle", "nara.scene.projection", "Ortho"),
        ] {
            editor.click(key);
            assert_eq!(get_str(&editor.scene.store, binding), Some(expected));
        }
        editor.click("snap-toggle");
        assert!(editor.app.viewport.snap_enabled);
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
            nara_editor_viewport::viewport::Preview3dViewMode::Studio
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
            nara_editor_viewport::viewport::Preview3dViewMode::GameCamera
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
            nara_editor_viewport::viewport::Preview3dViewMode::Studio
        );
        assert_eq!(
            get_str(&editor.scene.store, "nara.scene.view_mode"),
            Some("Studio")
        );
    })
    .unwrap();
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
    exercise_reference_viewports(SubmissionMode::Synchronized);
}

#[test]
#[ignore = "requires a native WGPU adapter for offscreen rendering"]
fn offscreen_reference_viewports_continuous_submit_pool_converges() {
    exercise_reference_viewports(SubmissionMode::Continuous);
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

impl Workbench {
    fn inspect(&mut self, name: &str) -> EntityUuid {
        let ws = self.workspace();
        let id = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == name)
            .unwrap()
            .id;
        ws.select([id]);
        self.inspector_frame();
        id
    }

    fn inspector_input(&self) -> SurfaceFrameInput {
        SurfaceFrameInput::new(
            self.inspector.root,
            ViewportMetrics::new([self.inspector_width, 960.]),
            1.,
            0.,
        )
    }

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

    fn inspector_frame(&mut self) {
        let input = self.inspector_input();
        self.app.inspector_panel.sync(
            &mut self.inspector.store,
            self.app.workspace.as_ref().unwrap(),
            false,
            true,
        );
        self.inspector
            .step_with_app(INSPECTOR, input, &mut self.text, &mut self.app)
            .unwrap();
    }

    fn send(&mut self, event: InputEvent) {
        let input = self.inspector_input();
        dispatch_pane(
            &mut self.app,
            &mut self.inspector,
            &mut self.text,
            INSPECTOR,
            input,
            event,
        );
    }

    fn press(&mut self, key: KeyCode, modifiers: Modifiers) {
        let stroke = KeyStroke::logical(key, modifiers);
        self.send(InputEvent::KeyDown {
            stroke: stroke.clone(),
            repeat: false,
        });
        self.send(InputEvent::KeyUp { stroke });
        self.inspector_frame();
    }

    fn point(&self, node: NodeId) -> [f32; 2] {
        let b = self.inspector.tree.visual_bounds(node).unwrap();
        assert!(b.width > 0. && b.height > 0., "{b:?}");
        [b.x + b.width * 0.5, b.y + b.height * 0.5]
    }

    fn tap(&mut self, key: &str) {
        let point = self.point(find_key(&self.inspector, key).unwrap());
        self.tap_at(point);
    }

    fn tap_at(&mut self, point: [f32; 2]) {
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        self.send(InputEvent::PointerDown { id, point, button });
        self.send(InputEvent::PointerUp { id, point, button });
        self.inspector_frame();
    }

    fn replace_text(&mut self, key: &str, text: &str) {
        self.tap(key);
        self.press(
            KeyCode::Character("a".into()),
            self.inspector.tree.shortcut_platform().primary_modifiers(),
        );
        self.send(InputEvent::TextCommit(text.into()));
        self.inspector_frame();
    }

    fn control(&self, field: &str, column: &str) -> NodeId {
        let ui = &self.inspector;
        let mut stack = vec![ui.root];
        while let Some(node) = stack.pop() {
            stack.extend_from_slice(ui.tree.children(node));
            if let Some(control) = ui
                .controls
                .control(node)
                .and_then(|id| ui.controls.state(id))
                && let Some(path) = control.port().read_path()
                && let Some((list, row, port)) = ui.store.row_field_binding(path)
                && port == column
                && ui.store.get(list).unwrap().as_list().unwrap()[row]
                    .as_object()
                    .unwrap()["id"]
                    .as_str()
                    == Some(field)
            {
                assert_eq!(ui.store.resolve_path(path), None);
                return node;
            }
        }
        panic!("missing mounted {field}.{column}");
    }

    fn scrub(&mut self, node: NodeId, dx: f32, sibling: Option<NodeId>) {
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        let mut point = self.point(node);
        self.send(InputEvent::PointerDown { id, point, button });
        point[0] += dx;
        self.send(InputEvent::PointerMove {
            id,
            point,
            delta: [dx, 0.],
        });
        let state = |ui: &HostedSurface, n| {
            ui.controls
                .state(ui.controls.control(n).unwrap())
                .unwrap()
                .edit_key()
        };
        let key = state(&self.inspector, node).expect("scrub started");
        if let Some(other) = sibling {
            let mut next = self.point(other);
            // Maintain a horizontal delta while sweeping vertically across stacked axes.
            next[0] += dx;
            next[1] += 2.;
            self.send(InputEvent::PointerMove {
                id,
                point: next,
                delta: [next[0] - point[0], next[1] - point[1]],
            });
            point = next;
            assert_eq!(
                state(&self.inspector, other).expect("swept axis").tx,
                key.tx
            );
        }
        self.send(InputEvent::PointerUp { id, point, button });
        for n in [Some(node), sibling].into_iter().flatten() {
            let ui = &self.inspector;
            let control = ui.controls.state(ui.controls.control(n).unwrap()).unwrap();
            assert_eq!(control.edit_key(), None);
            assert!(control.issue().is_none(), "{:?}", control.issue());
        }
        self.inspector_frame();
    }

    fn document(&self) -> &nara_scene::authoring::SceneDocument {
        self.app
            .workspace
            .as_ref()
            .unwrap()
            .session()
            .document()
            .scene()
    }

    fn round_trip(&mut self, before: &nara_scene::authoring::SceneDocument) {
        let after = self.document().clone();
        assert!(
            before.entities != after.entities,
            "no scene edit: {:?}",
            get_str(&self.inspector.store, "nara.inspector.notice")
        );
        assert!(self.workspace().undo());
        assert_eq!(self.document().entities, before.entities);
        assert!(self.workspace().redo());
        assert_eq!(self.document().entities, after.entities);
        self.inspector_frame();
    }
}

#[test]
fn mounted_rotation_and_mixed_vec3_scrubs_acknowledge_and_undo() {
    with_workbench_stack(|| {
        let (copy, ws) = fixture();
        drop(ws);
        let mut ui = Workbench::new(copy.path());
        let a = ui
            .workspace()
            .create(Vec2::new(1., 2.), None, None)
            .unwrap();
        let b = ui
            .workspace()
            .create(Vec2::new(3., 4.), None, None)
            .unwrap();
        ui.inspector_frame();
        let before = ui.document().clone();
        ui.scrub(ui.control("nara.Transform::rotation", "z"), 20., None);
        assert!(rotation(ui.document(), b) > rotation(&before, b));
        ui.round_trip(&before);
        ui.workspace().select([a, b]);
        ui.inspector_frame();
        let before = ui.document().clone();
        let x = ui.control("nara.Transform::translation", "x");
        ui.scrub(x, 20., None);
        let pane = &ui.inspector;
        assert_eq!(
            pane.controls
                .state(pane.controls.control(x).unwrap())
                .unwrap()
                .accepted_value(),
            &UiValue::Null
        );
        for (id, expected) in [(a, 1.2), (b, 3.2)] {
            let row = ui
                .document()
                .entities
                .iter()
                .find(|row| row.id == id)
                .unwrap();
            let position = row.typed::<Transform>().unwrap().unwrap().translation;
            assert!((position.x - expected).abs() < 1e-5, "{position:?}");
        }
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_vec3_cross_axis_scrub_is_one_transaction() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        // Studio stacks axes on narrow inspectors. A vertical sweep joins the second axis.
        ui.inspector_width = 216.;
        let id = ui.inspect("Maintenance station");
        let field = "nara.Transform::translation";
        assert!(ui.point(ui.control(field, "x"))[1] < ui.point(ui.control(field, "y"))[1]);
        let before = ui.document().clone();
        ui.scrub(ui.control(field, "x"), 10., Some(ui.control(field, "y")));
        let translation = |doc: &nara_scene::authoring::SceneDocument| {
            doc.entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .typed::<nara_scene::spatial::Transform>()
                .unwrap()
                .unwrap()
                .translation
        };
        let delta = translation(ui.document()) - translation(&before);
        assert!(delta.x > 0. && delta.y > 0. && delta.z == 0., "{delta:?}");
        ui.round_trip(&before);

        // Crossing a horizontal neighbor must not start another edit.
        ui.inspector_width = 440.;
        ui.inspector_frame();
        let before = ui.document().clone();
        let x = ui.control(field, "x");
        let y = ui.control(field, "y");
        let dx = ui.point(y)[0] - ui.point(x)[0];
        assert!(dx > 0.);
        ui.scrub(x, dx, None);
        let delta = translation(ui.document()) - translation(&before);
        assert!(delta.x > 0. && delta.y == 0. && delta.z == 0., "{delta:?}");
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_select_commits_choice_and_undoes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Maintenance station");
        let before = ui.document().clone();
        ui.choose_shape("sphere");
        let collider = &ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == entity)
            .unwrap()
            .components[&nara_reflect::ComponentTypeId::new("nara.Collider3dSource")];
        assert_eq!(
            collider.value().unwrap().get("shape").unwrap().as_str(),
            Some("sphere")
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_hue_strip_changes_the_scene_and_undoes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Skylight");
        ui.tap("inspector-swatch");
        ui.replace_text("picker-hex", "#FF0000");
        ui.press(KeyCode::Enter, Modifiers::default());
        let before = ui.document().clone();
        ui.tap("picker-hue");
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_color_channels_and_hex_commit_and_undo() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let light = ui.inspect("Skylight");
        ui.tap("inspector-swatch");
        for port in ["red", "green", "blue", "alpha"] {
            let before = ui.document().clone();
            ui.scrub(ui.control("nara.DirectionalLight::color", port), -10., None);
            ui.round_trip(&before);
        }
        let before = ui.document().clone();
        ui.replace_text("picker-hex", "#FF000080");
        assert_eq!(ui.app.inspector_panel.draft_count(), 1);
        ui.press(KeyCode::Enter, Modifiers::default());
        assert_eq!(ui.app.inspector_panel.draft_count(), 0);
        let component = &ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == light)
            .unwrap()
            .components[&nara_reflect::ComponentTypeId::new("nara.DirectionalLight")];
        let color = component.value().unwrap().get("color").unwrap();
        for (channel, expected) in [("r", 1.), ("g", 0.), ("b", 0.), ("a", 128. / 255.)] {
            assert!((color.get(channel).unwrap().as_f64().unwrap() - expected).abs() < 1e-6);
        }
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_escape_dismisses_popovers_without_discarding_name() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        for (entity, trigger) in [
            ("Skylight", "inspector-swatch"),
            ("Maintenance station", "inspector-enum"),
        ] {
            ui.inspect(entity);
            ui.replace_text("inspector-entity-name", "Pending");
            let pending = ui.app.inspector_panel.draft_count();
            assert!(pending > 0);
            ui.tap(trigger);
            let content = if trigger == "inspector-swatch" {
                "picker-hex"
            } else {
                "enum-option"
            };
            assert!(ui.visible(content));
            ui.press(KeyCode::Escape, Modifiers::default());
            assert!(!ui.visible(content));
            assert_eq!(ui.app.inspector_panel.draft_count(), pending);
            assert_eq!(
                get_str(&ui.inspector.store, "nara.inspector.entity_name"),
                Some("Pending")
            );
        }
    })
    .unwrap();
}

fn nodes(ui: &HostedSurface, key: &str) -> Vec<NodeId> {
    let mut stack = vec![ui.root];
    let mut matches = Vec::new();
    while let Some(node) = stack.pop() {
        stack.extend_from_slice(ui.tree.children(node));
        if ui.tree.key(node) == Some(key) {
            matches.push(node);
        }
    }
    matches
}

impl Workbench {
    fn visible(&self, key: &str) -> bool {
        nodes(&self.inspector, key).iter().any(|&n| {
            self.inspector.tree.layers().paint_order().next().is_some()
                && self
                    .inspector
                    .tree
                    .visual_bounds(n)
                    .is_some_and(|b| b.width > 0. && b.height > 0.)
        })
    }
}

#[test]
fn mounted_add_component_dismisses_and_clears_filter() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Skylight");
        ui.tap("add-component");
        assert!(ui.visible("component-search"));
        ui.tap_at([6., 6.]);
        assert!(!ui.visible("component-search"));
        ui.tap("add-component");
        ui.press(KeyCode::Escape, Modifiers::default());
        assert!(!ui.visible("component-search"));
        ui.tap("add-component");
        ui.replace_text("component-search", "Sensor3d");
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("Sensor3d")
        );
        ui.inspect("Maintenance station");
        assert!(!ui.visible("component-search"));
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("")
        );
        ui.tap("add-component");
        ui.replace_text("component-search", "Sensor3d");
        let before = ui.document().clone();
        ui.tap("component-option");
        assert!(!ui.visible("component-search"));
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.search"),
            Some("")
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn mounted_toolbar_arrows_move_focus_between_shortcuts() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let tools = nodes(&ui.scene, "viewport-tool");
        let shortcut = |key: &str| {
            tools
                .iter()
                .copied()
                .find(|&n| {
                    ui.scene.tree.authored_semantics(n).is_some_and(|sem| {
                        sem.properties
                            .as_ref()
                            .and_then(|p| p.keyshortcuts.as_deref())
                            == Some(key)
                    })
                })
                .unwrap()
        };
        let (select, move_tool) = (shortcut("Q"), shortcut("W"));
        ui.scene.tree.set_focus(Some(select));
        ui.dispatch(InputEvent::KeyDown {
            stroke: KeyStroke::logical(
                KeyCode::Arrow(fret_core::NavDirection::Right),
                Modifiers::default(),
            ),
            repeat: false,
        });
        assert_eq!(ui.scene.tree.focused(), Some(move_tool));
    })
    .unwrap();
}

#[test]
fn mounted_target_switch_retires_color_and_select_layers() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        for (entity, trigger, next) in [
            ("Skylight", "inspector-swatch", "Ambient fill"),
            ("Maintenance station", "inspector-enum", "Amber power cell"),
        ] {
            ui.inspect(entity);
            ui.tap(trigger);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 1);
            ui.inspect(next);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 0);
            ui.tap(trigger);
            assert_eq!(ui.inspector.tree.layers().paint_order().count(), 1);
        }
    })
    .unwrap();
}

#[test]
fn mounted_stale_scrub_reports_conflict_and_preserves_scene() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let entity = ui.inspect("Skylight");
        let node = ui.control("nara.DirectionalLight::intensity", "number");
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        let mut point = ui.point(node);
        ui.send(InputEvent::PointerDown { id, point, button });
        point[0] += 20.;
        ui.send(InputEvent::PointerMove {
            id,
            point,
            delta: [20., 0.],
        });
        assert!(
            ui.workspace()
                .apply(nara_editor_core::EditorCommand::Rename {
                    entity,
                    name: "Changed".into()
                })
        );
        let stamp = ui.workspace().session().stamp();
        ui.send(InputEvent::PointerUp { id, point, button });
        assert_eq!(ui.workspace().session().stamp(), stamp);
        let pane = &ui.inspector;
        let state = pane
            .controls
            .state(pane.controls.control(node).unwrap())
            .unwrap();
        assert!(
            matches!(state.issue(), Some(fret_base::WriteIssue::Conflict { .. })),
            "{:?}",
            state.issue()
        );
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
    let mut stroke = nara_editor_viewport::viewport::TileStroke::begin(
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

#[test]
fn tile_brush_strip_routes_index_and_mode_without_a_map() {
    with_workbench_stack(|| {
        let (root, _ws) = fixture();
        let mut ui = Workbench::new(root.path());
        ui.command(TOOL_BRUSH);
        assert!(ui.app.viewport.brushing());
        assert_eq!(
            ui.app
                .viewport
                .brush_hint(ui.app.workspace.as_ref().unwrap().session()),
            "Select a Tilemap entity to paint"
        );
        ui.click("tile-next");
        assert_eq!(ui.app.viewport.brush.active_tile, 1);
        ui.click("tile-prev");
        assert_eq!(ui.app.viewport.brush.active_tile, 0);
        ui.click("tile-erase");
        assert_eq!(ui.app.viewport.brush.mode, TileBrushMode::Erase);
        ui.click("tile-paint");
        assert_eq!(ui.app.viewport.brush.mode, TileBrushMode::Paint);
        ui.command(CMD_TOGGLE_MODE);
        assert_eq!(ui.app.viewport.tool, ToolMode::Select);
        assert!(!ui.app.execute_command(TOOL_BRUSH, &mut Vec::new()));
        assert!(!ui.workspace().session().is_dirty());
    })
    .unwrap();
}
