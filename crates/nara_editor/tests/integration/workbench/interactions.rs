use super::*;
use fret_core::input::PointerPhase;
use nara_editor::{
    app::Command,
    docking::{ASSETS, HIERARCHY},
    panels::{get_bool, set_str},
};
use nara_editor_ipc::spatial_ai::ProposalStateWire;
use nara_project::workflow::mcp::{McpOptions, serve_io};
use nara_scene::components::SpriteSource;
use std::{
    io::Cursor,
    thread,
    time::{Duration, Instant},
};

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

        editor.command(Command::ReviewProposals.id());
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
                .any(|item| item.as_object().unwrap()["id"].as_u64() == Some(Command::Brush.id()))
        );
        for (key, binding, expected) in [
            ("space-toggle", "nara.scene.space", "Local"),
            ("projection-toggle", "nara.scene.projection", "Ortho"),
        ] {
            editor.click(key);
            assert_eq!(get_str(&editor.scene.store, binding), Some(expected));
        }
        editor.click("snap-toggle");
        assert!(editor.app.viewport().snap_enabled);
    })
    .unwrap();
}

#[test]
fn delivery_scene_without_local_settings_opens_in_spatial_mode() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.viewport().mode,
            nara_editor::viewport::ViewportMode::ThreeD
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
        assert!(editor.app.viewport().last_error.is_none());
    })
    .unwrap();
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
    let deadline = Instant::now() + Duration::from_secs(30);
    while !client.is_finished() {
        workspace.poll_background(false);
        assert!(Instant::now() < deadline, "IPC client did not complete");
        thread::sleep(Duration::from_millis(1));
    }
    let reply = client.join().unwrap();
    assert_eq!(reply.lines().count(), calls.len() + 1);
    reply
}

#[test]
fn workbench_prefab_stage_opens_edits_saves_and_returns_to_parent_scene() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let mut ui = Workbench::new(project.path());
        assert_eq!(get_bool(&ui.scene.store, "nara.stage.active"), Some(false));
        let scene_tab_id = ui.workspace().active_tab().id;
        let prefab_entity = ui
            .document()
            .entities
            .iter()
            .find(|row| row.prefab.is_some())
            .expect("fixture scene should contain a prefab instance")
            .id;
        ui.workspace().select([prefab_entity]);
        ui.frame();
        ui.command(Command::OpenPrefabStage.id());
        assert_ne!(ui.workspace().active_tab().id, scene_tab_id);
        assert_eq!(ui.workspace().prefab_stage_breadcrumbs().len(), 2);
        assert_eq!(get_bool(&ui.scene.store, "nara.stage.active"), Some(true));
        let label = get_str(&ui.scene.store, "nara.stage.label").unwrap();
        assert!(
            label.contains(" › "),
            "unexpected breadcrumb label: {label}"
        );
        let prefab_root = ui.document().entities[0].id;
        assert!(
            ui.workspace()
                .apply(nara_editor_core::EditorCommand::Rename {
                    entity: prefab_root,
                    name: "Stage Updated Prefab".into(),
                })
        );
        ui.save_shortcut();
        assert!(!ui.workspace().session().is_dirty());
        ui.command(Command::ExitPrefabStage.id());
        assert_eq!(ui.workspace().active_tab().id, scene_tab_id);
        assert_eq!(ui.workspace().prefab_stage_breadcrumbs().len(), 0);
        assert_eq!(get_bool(&ui.scene.store, "nara.stage.active"), Some(false));
    })
    .unwrap();
}

impl Workbench {
    fn hierarchy_drag(&mut self, from: &str, to: Option<&str>) {
        self.app.sync_hierarchy(&mut self.hierarchy.store);
        let ui = &mut self.hierarchy;
        let input = SurfaceFrameInput::new(ui.root, ViewportMetrics::new([376., 900.]), 1., 0.);
        ui.step_with_app(HIERARCHY, input, &mut self.text, &mut self.app)
            .unwrap();
        let row = |name: &str| {
            nodes(ui, "entity-row")
                .into_iter()
                .find(|&node| {
                    ui.tree.authored_semantics(node).unwrap().label.as_deref() == Some(name)
                })
                .unwrap()
        };
        let start = center(ui, row(from));
        let end = center(
            ui,
            to.map(row)
                .unwrap_or_else(|| find_key(ui, "root-drop").unwrap()),
        );
        let mid = [start[0] + 14., start[1]];
        for event in [
            press(start),
            motion(start, mid),
            motion(mid, end),
            release(end),
        ] {
            dispatch_pane(&mut self.app, ui, &mut self.text, HIERARCHY, input, event);
        }
    }

    fn drop_asset(&mut self, path: &str) {
        self.inspector_frame();
        let end = self.point(labeled(&self.inspector, "nara.SpriteSource::image"));
        let ui = &mut self.assets;
        set_str(&mut ui.store, "nara.assets.query", path);
        self.app.sync_assets(&mut ui.store);
        let input = SurfaceFrameInput::new(ui.root, ViewportMetrics::new([960., 340.]), 1., 0.);
        ui.step_with_app(ASSETS, input, &mut self.text, &mut self.app)
            .unwrap();
        let start = center(ui, labeled(ui, path));
        let mid = [start[0] + 16., start[1]];
        for event in [press(start), motion(start, mid)] {
            dispatch_pane(&mut self.app, ui, &mut self.text, ASSETS, input, event);
        }
        let key = ui.tree.drag_session().unwrap().pointer_sequence();
        let (handoff, session) = ui.tree.take_transfer_drag(key).unwrap();
        let target = &mut self.inspector;
        target
            .tree
            .resume_transfer_drag(target.root, handoff, session, end)
            .unwrap();
        for phase in [
            PointerPhase::Move([1., 0.]),
            PointerPhase::Up(PointerButton::Primary),
        ] {
            let mut response = target.tree.dispatch_transfer_drag(
                target.root,
                key,
                phase,
                end,
                Default::default(),
            );
            target.settle_input_with_app(
                &mut self.app,
                &mut ClipboardService::default(),
                (HostWindowId::PRIMARY, INSPECTOR),
                None,
                &mut response,
                &mut self.text,
            );
        }
        ui.tree.flush_drag_events();
    }
}
#[test]
fn hierarchy_reparents_expands_rejects_cycles_and_unparents() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let before = ui.document().clone();
        let mut roots = before
            .entities
            .iter()
            .filter(|row| row.parent.is_none() && row.prefab.is_none());
        let child = roots.next().unwrap();
        let parent = roots.next().unwrap();
        ui.workspace().hierarchy.toggle(parent.id);
        ui.hierarchy_drag(&child.name, Some(&parent.name));
        assert_eq!(
            ui.document()
                .entities
                .iter()
                .find(|r| r.id == child.id)
                .unwrap()
                .parent,
            Some(parent.id)
        );
        assert!(!ui.workspace().hierarchy.is_collapsed(parent.id));
        ui.round_trip(&before);
        let nested = ui.document().clone();
        ui.workspace().console.clear();
        ui.hierarchy_drag(&parent.name, Some(&child.name));
        assert_eq!(ui.document().entities, nested.entities);
        assert!(!ui.workspace().console.entries().is_empty());
        ui.hierarchy_drag(&child.name, None);
        assert_eq!(ui.document().entities, before.entities);
        ui.round_trip(&nested);
    })
    .unwrap();
}

#[test]
fn search_pick_clear_and_transfer_assets_to_a_mounted_slot() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Courier");
        let image = |ui: &Workbench| {
            ui.document()
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .typed::<SpriteSource>()
                .unwrap()
                .unwrap()
                .image
        };
        let before = ui.document().clone();
        let original = image(&ui).unwrap();
        let pick =
            |ui: &mut Workbench| ui.tap_at(ui.point(labeled(&ui.inspector, "Pick PNG Image")));
        pick(&mut ui);
        let options = |ui: &Workbench| {
            let store = &ui.inspector.store;
            store
                .get(
                    store
                        .find_path("nara.inspector.asset_picker_options")
                        .unwrap(),
                )
                .unwrap()
                .as_list()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert!(options(&ui).len() > 1);
        ui.tap_at(ui.point(labeled(&ui.inspector, "Pick Set")));
        assert_eq!(options(&ui), ["courier.flipbook.ron"]);
        assert!(find_key(&ui.inspector, "asset-clear").is_err());
        pick(&mut ui);
        assert!(options(&ui).iter().all(|p| p.ends_with(".png")));
        ui.replace_text("asset-query", "POWER");
        assert_eq!(options(&ui), ["power-cell.png"]);
        ui.tap("asset-option");
        assert!(find_key(&ui.inspector, "asset-query").is_err());
        assert_ne!(image(&ui).unwrap(), original);
        ui.round_trip(&before);
        let assigned = ui.document().clone();
        pick(&mut ui);
        ui.tap("asset-clear");
        assert_eq!(image(&ui), None);
        ui.round_trip(&assigned);
        let empty = ui.document().clone();
        ui.drop_asset("arrival.wav");
        assert!(
            ui.workspace()
                .console
                .entries()
                .iter()
                .any(|e| e.message.contains("Incompatible asset"))
        );
        assert_eq!(ui.document().entities, empty.entities);
        ui.drop_asset("courier.png");
        assert_eq!(image(&ui), Some(original));
        ui.round_trip(&empty);
    })
    .unwrap();
}

#[test]
fn snap_chips_persist_across_frames_and_modes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        assert_eq!(ui.app.viewport().snap_grid_step(), 1.);
        assert_eq!(ui.app.viewport().gizmo_snap(false).grid, None);
        ui.click("snap-toggle");
        for (grid, angle, value) in [("2", "30°", 2.), ("0.25", "45°", 0.25)] {
            ui.click("snap-grid");
            ui.click("snap-angle");
            ui.frame();
            assert_eq!(
                get_str(&ui.scene.store, "nara.scene.snap_grid_step"),
                Some(grid)
            );
            assert_eq!(
                get_str(&ui.scene.store, "nara.scene.snap_angle_deg"),
                Some(angle)
            );
            let snap = ui.app.viewport().gizmo_snap(false);
            assert_eq!(snap.grid.unwrap().step(), value);
            assert_eq!(
                snap.angle.unwrap().step_radians(),
                f64::from(ui.app.viewport().snap_angle_deg).to_radians()
            );
            ui.command(Command::ToggleMode.id());
        }
        assert_eq!(ui.app.viewport().snap_grid_step(), 2.);
        ui.click("snap-toggle");
        assert_eq!(ui.app.viewport().gizmo_snap(true).grid.unwrap().step(), 2.);
    })
    .unwrap();
}

#[test]
fn compact_hierarchy_fits_child_action_and_power_cell_suffixes() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        let pane = &mut ui.hierarchy;
        let width = 208.;
        let input = SurfaceFrameInput::new(pane.root, ViewportMetrics::new([width, 480.]), 1., 0.);
        pane.step_with_app(HIERARCHY, input, &mut ui.text, &mut ui.app)
            .unwrap();
        for label in ["+ Child", "Power cell A", "Power cell B", "Power cell C"] {
            let mut pending = vec![pane.root];
            let node = loop {
                let node = pending.pop().unwrap_or_else(|| panic!("Missing {label}"));
                if pane
                    .tree
                    .text_content(node)
                    .is_some_and(|text| text.as_str() == label)
                {
                    break node;
                }
                pending.extend_from_slice(pane.tree.children(node));
            };
            let bounds = pane.tree.visual_bounds(node).unwrap();
            let min_width = if label == "+ Child" { 34. } else { 68. };
            assert!(
                bounds.height <= 24.
                    && bounds.width >= min_width
                    && bounds.x + bounds.width <= width,
                "{label} {bounds:?}"
            );
        }
    })
    .unwrap();
}

#[test]
fn scene_setup_buttons_create_undoable_entities_and_retire_when_ready() {
    with_workbench_stack(|| {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("nara.toml"),
            "[project]\nname = 'Blank'\nversion = '0.1.0'\n",
        )
        .unwrap();
        std::fs::create_dir(project.path().join("assets")).unwrap();
        let mut ui = Workbench::new(project.path());
        ui.command(Command::ToggleMode.id());
        for count in 1..=3 {
            ui.click("scene-fix");
            assert_eq!(
                ui.workspace().session().preview_scene().entities.len(),
                count
            );
        }
        assert!(find_key(&ui.scene, "scene-readiness").is_err());
        assert!(ui.workspace().undo());
        ui.frame();
        assert!(find_key(&ui.scene, "scene-fix").is_ok());
        assert_eq!(ui.workspace().session().preview_scene().entities.len(), 2);
    })
    .unwrap();
}

#[test]
fn studio_scale_link_scrubs_all_axes_in_one_edit() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Maintenance station");
        let before = ui.document().clone();
        let toggle = labeled(&ui.inspector, "Link Scale axes");
        ui.tap_at(center(&ui.inspector, toggle));
        assert_eq!(ui.document(), &before);
        ui.scrub(ui.control("nara.Transform::scale", "x"), 10., None);
        let scale = |doc: &nara_scene::authoring::SceneDocument| {
            doc.entities
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .typed::<nara_scene::spatial::Transform>()
                .unwrap()
                .unwrap()
                .scale
        };
        let ratio = scale(ui.document()) / scale(&before);
        assert!(
            ratio.x > 1. && (ratio.max_element() - ratio.min_element()).abs() < 1e-5,
            "{ratio:?}"
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn game_camera_blocks_viewport_drag_drop_without_mutating_scene_or_history() {
    use nara_editor_viewport::{
        viewport::Preview3dViewMode,
        viewport3d::{ViewportCamera3D, ViewportProjection3D},
    };

    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.viewport().mode,
            nara_editor::viewport::ViewportMode::ThreeD
        );

        let node = find_key(&editor.scene, "viewport").unwrap();
        let layout = |editor: &Workbench| {
            nara_editor::viewport::read_layout(&editor.scene.tree, node, 1.)
                .expect("viewport bounds")
        };
        let present = |editor: &mut Workbench| {
            let layout = layout(editor);
            let (viewport, ws) = editor.app.viewport_context().unwrap();
            viewport.sync_workspace(ws);
            assert!(
                viewport.present_headless(ws.session(), layout).is_some(),
                "presented test snapshot"
            );
        };
        let drop_on_viewport = |editor: &mut Workbench, path: &str| -> bool {
            let end = center(&editor.scene, node);
            let ui = &mut editor.assets;
            set_str(&mut ui.store, "nara.assets.query", path);
            editor.app.sync_assets(&mut ui.store);
            let input = SurfaceFrameInput::new(ui.root, ViewportMetrics::new([960., 340.]), 1., 0.);
            ui.step_with_app(ASSETS, input, &mut editor.text, &mut editor.app)
                .unwrap();
            let tile_label = ui
                .store
                .find_path("nara.assets.tiles")
                .and_then(|p| ui.store.get(p))
                .and_then(UiValue::as_list)
                .and_then(|rows| rows.first())
                .and_then(UiValue::as_object)
                .and_then(|row| row.get("label"))
                .and_then(UiValue::as_str)
                .expect("filtered asset tile")
                .to_owned();
            let start = center(ui, labeled(ui, &tile_label));
            let mid = [start[0] + 16., start[1]];
            for event in [press(start), motion(start, mid)] {
                dispatch_pane(&mut editor.app, ui, &mut editor.text, ASSETS, input, event);
            }
            let key = ui.tree.drag_session().unwrap().pointer_sequence();
            let (handoff, session) = ui.tree.take_transfer_drag(key).unwrap();
            let target = &mut editor.scene;
            target
                .tree
                .resume_transfer_drag(target.root, handoff, session, end)
                .unwrap();
            let mut saw_preview = false;
            for phase in [
                PointerPhase::Move([1., 0.]),
                PointerPhase::Up(PointerButton::Primary),
            ] {
                let mut response = target.tree.dispatch_transfer_drag(
                    target.root,
                    key,
                    phase,
                    end,
                    Default::default(),
                );
                let raw_event = match phase {
                    PointerPhase::Move(_) => Some(motion(end, end)),
                    PointerPhase::Up(_) => Some(release(end)),
                    _ => None,
                };
                if matches!(phase, PointerPhase::Move(_)) {
                    if let Some(layout) = nara_editor::viewport::read_layout(&target.tree, node, 1.)
                    {
                        editor
                            .app
                            .viewport_context()
                            .unwrap()
                            .0
                            .update_drop_preview(&target.tree, node, layout);
                    }
                    saw_preview = editor.app.viewport().has_drop_preview();
                }
                target.settle_input_with_app(
                    &mut editor.app,
                    &mut ClipboardService::default(),
                    (HostWindowId::PRIMARY, SCENE),
                    raw_event.as_ref(),
                    &mut response,
                    &mut editor.text,
                );
            }
            ui.tree.flush_drag_events();
            saw_preview
        };

        // Aim the Studio camera squarely at the origin ground plane and present a Studio snapshot.
        let vp_bounds = editor.scene.tree.bounds(node).expect("viewport bounds");
        editor.app.viewport_context().unwrap().0.camera_3d = ViewportCamera3D::new(
            nara_editor_viewport::viewport::PanelSize::new(vp_bounds.width, vp_bounds.height)
                .unwrap(),
            nara_core::Vec3::new(6.0, 5.0, 8.0),
            nara_core::Vec3::ZERO,
            ViewportProjection3D::default(),
        )
        .unwrap();
        present(&mut editor);

        // Toggle into 3D GameCamera mode and present a GameCamera snapshot.
        editor.click("game-camera-toggle");
        assert_eq!(
            editor.app.viewport().view_mode_3d(),
            Preview3dViewMode::GameCamera
        );
        present(&mut editor);

        let doc = editor.workspace().active_tab().id;
        let before_scene = editor.workspace().session().document().scene().clone();
        let before_digest = blake3::hash(before_scene.to_ron().unwrap().as_bytes());
        let before_count = before_scene.entities.len();
        let before_undo = editor.workspace().documents.undo_status(doc);
        let before_redo = editor.workspace().documents.redo_status(doc);
        let before_selection = editor.workspace().session().selection().entities().to_vec();

        // Real UiAction::DragDrop onto the 3D viewport in GameCamera mode must be a non-mutating no-op.
        let preview_in_game_cam = drop_on_viewport(&mut editor, "relay-robot.glb");
        assert!(!preview_in_game_cam);
        assert!(!editor.app.viewport().has_drop_preview());

        let ws = editor.workspace();
        let after_scene = ws.session().document().scene();
        assert_eq!(after_scene, &before_scene);
        assert_eq!(
            blake3::hash(after_scene.to_ron().unwrap().as_bytes()),
            before_digest
        );
        assert_eq!(after_scene.entities.len(), before_count);
        assert_eq!(ws.documents.undo_status(doc), before_undo);
        assert_eq!(ws.documents.redo_status(doc), before_redo);
        assert_eq!(ws.session().selection().entities(), before_selection);
        assert!(
            ws.console
                .entries()
                .iter()
                .any(|line| line.message.contains("Studio 3D"))
        );

        // Switching back to Studio and presenting restores DragDrop asset placement.
        editor.click("game-camera-toggle");
        assert_eq!(
            editor.app.viewport().view_mode_3d(),
            Preview3dViewMode::Studio
        );
        present(&mut editor);
        let preview_in_studio = drop_on_viewport(&mut editor, "relay-robot.glb");
        let ws = editor.workspace();
        assert_eq!(
            ws.session().document().scene().entities.len(),
            before_count + 1,
            "preview_in_studio={preview_in_studio}, console={:?}",
            ws.console.entries()
        );
        assert_eq!(ws.documents.undo_status(doc).depth, before_undo.depth + 1);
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
            load_editor_module().unwrap(),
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
            app.workspace()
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
        let (inspector, ws) = app.inspector_context().unwrap();
        let light = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == "Skylight")
            .unwrap()
            .id;
        ws.select([light]);
        inspector.sync(&mut panes.inspector.store, ws, false, true);
        let before = ws.session().stamp();
        click_pane(
            &mut app,
            &mut panes.inspector,
            &mut text,
            INSPECTOR,
            "inspector-check",
            PointerButton::Primary,
        );
        assert!(!app.context_menu_open());
        assert_eq!(app.workspace().unwrap().session().stamp(), before);
        click_pane(
            &mut app,
            &mut panes.inspector,
            &mut text,
            INSPECTOR,
            "inspector-check",
            PointerButton::Primary,
        );
        let (inspector, ws) = app.inspector_context().unwrap();
        assert_ne!(ws.session().stamp(), before);
        assert!(ws.undo());
        inspector.sync(&mut panes.inspector.store, ws, false, true);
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
        let (inspector, ws) = app.inspector_context().unwrap();
        let station = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.name == "Maintenance station")
            .unwrap()
            .id;
        ws.select([station]);
        inspector.sync(&mut panes.inspector.store, ws, false, true);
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

fn motion(from: [f32; 2], point: [f32; 2]) -> InputEvent {
    InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [point[0] - from[0], point[1] - from[1]],
    }
}
