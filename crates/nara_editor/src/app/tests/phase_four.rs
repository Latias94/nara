use super::*;
use fret_core::input::PointerPhase;
use nara_scene::components::SpriteSource;

pub(super) fn capture_compact(
    app: &mut EditorApp,
    panes: &mut EditorSurfaces,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    dir: &Path,
) {
    let size = [1280, 800];
    if app.viewport.mode == crate::viewport::ViewportMode::TwoD {
        app.inspector_panel
            .toggle_picker(&mut panes.inspector.store, "nara.SpriteSource::image");
    }
    let list = capture::compose(app, panes, gpu, text, ASSETS, size).unwrap();
    app.write_composite(&list, gpu, text, &dir.join("compact.png"), size)
        .unwrap();
    let scene = &panes.scene;
    let width = scene.tree.bounds(scene.root).unwrap().width;
    for key in ["snap-toggle", "snap-grid", "snap-angle"] {
        let b = scene.tree.bounds(find_key(scene, key).unwrap()).unwrap();
        assert!(
            b.width >= 22. && b.x + b.width <= width,
            "{key}: {b:?} in {width}"
        );
    }
    if app.viewport.mode == crate::viewport::ViewportMode::TwoD {
        let ui = &panes.inspector;
        let next = ui
            .tree
            .bounds(labeled(ui, "nara.SpriteSource::material"))
            .unwrap();
        let options = nodes(ui, "asset-option");
        assert!(!options.is_empty());
        for node in options {
            let b = ui.tree.bounds(node).unwrap();
            assert!(b.y + b.height <= next.y, "{b:?} overlaps {next:?}");
        }
        app.inspector_panel.close_picker();
        let list = capture::compose(app, panes, gpu, text, ASSETS, size).unwrap();
        app.write_composite(&list, gpu, text, &dir.join("compact-2d.png"), size)
            .unwrap();
        // Show the popup straddling the Hierarchy / Scene splitter.
        let wide = [1600, 900];
        open_file_menu(app, &mut panes.header, text, wide[0] as f32);
        let list = capture::compose(app, panes, gpu, text, ASSETS, wide).unwrap();
        app.write_composite(&list, gpu, text, &dir.join("file-menu-overlay.png"), wide)
            .unwrap();
    } else {
        // Exercise both sides of the cursor on the temporary project copy.
        let ws = app.workspace.as_mut().unwrap();
        let entity = ws.session().selection().active().unwrap();
        for name in ["Station A", "Station B"] {
            assert!(ws.apply(nara_editor_core::EditorCommand::Rename {
                entity,
                name: name.into()
            }));
        }
        assert!(ws.undo());
        app.open_menu = Some(HISTORY_MENU);
        let list = capture::compose(app, panes, gpu, text, ASSETS, size).unwrap();
        app.write_composite(&list, gpu, text, &dir.join("history.png"), size)
            .unwrap();
        assert!(app.workspace.as_mut().unwrap().undo());
    }
    app.open_menu = None;
    app.inspector_panel.close_picker();
}

fn center(ui: &HostedSurface, node: NodeId) -> [f32; 2] {
    let b = ui.tree.visual_bounds(node).unwrap();
    assert!(b.width > 0. && b.height > 0., "{b:?}");
    [b.x + b.width / 2., b.y + b.height / 2.]
}

fn labeled(ui: &HostedSurface, label: &str) -> NodeId {
    let mut stack = vec![ui.root];
    while let Some(node) = stack.pop() {
        if ui
            .tree
            .authored_semantics(node)
            .and_then(|s| s.label.as_deref())
            == Some(label)
        {
            return node;
        }
        stack.extend_from_slice(ui.tree.children(node));
    }
    panic!("Missing {label}")
}

fn press(point: [f32; 2]) -> InputEvent {
    InputEvent::PointerDown {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    }
}
fn release(point: [f32; 2]) -> InputEvent {
    InputEvent::PointerUp {
        id: PointerId::Mouse,
        point,
        button: PointerButton::Primary,
    }
}
fn motion(from: [f32; 2], point: [f32; 2]) -> InputEvent {
    InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [point[0] - from[0], point[1] - from[1]],
    }
}

impl Workbench {
    fn hierarchy_drag(&mut self, from: &str, to: Option<&str>) {
        self.app.hierarchy_panel.sync(
            &mut self.hierarchy.store,
            self.app.workspace.as_ref().unwrap(),
            true,
        );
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
        self.app.assets_panel.sync_mode(
            &mut ui.store,
            self.app.workspace.as_ref().unwrap(),
            true,
            self.app.viewport.mode,
        );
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

    fn jump_history(&mut self, steps: i64) {
        self.app.sync_chrome(HEADER, &mut self.header.store);
        click_pane(
            &mut self.app,
            &mut self.header,
            &mut self.text,
            HEADER,
            "history-toggle",
            PointerButton::Primary,
        );
        self.frame();
        let panel = find_key(&self.overlay, "history-panel").unwrap();
        assert!(self.overlay.tree.bounds(panel).unwrap().height > 38.);
        let store = &self.overlay.store;
        let rows = store
            .get(store.find_path("nara.scene.history").unwrap())
            .unwrap()
            .as_list()
            .unwrap();
        let index = rows
            .iter()
            .position(|r| r.as_object().unwrap()["steps"].as_i64() == Some(steps))
            .unwrap();
        let mut entries = nodes(&self.overlay, "history-entry");
        entries.sort_by_key(|&node| center(&self.overlay, node)[1] as i32);
        let point = center(&self.overlay, entries[index]);
        self.dispatch(press(point));
        self.dispatch(release(point));
        self.frame();
        assert!(self.app.open_menu.is_none());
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
fn particle_mesh_uses_the_imported_product_and_undoes_in_one_step() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        let id = ui.inspect("Maintenance station");
        assert!(ui.app.inspector_panel.add_component(
            "nara.ParticleEmitter3dSource",
            ui.app.workspace.as_mut().unwrap()
        ));
        ui.inspector_frame();
        let before = ui.document().clone();
        let path = VfsPath::new("relay-robot.glb").unwrap();
        assert!(ui.app.inspector_panel.assign_asset(
            "nara.ParticleEmitter3dSource::mesh",
            Some(&path),
            ui.app.workspace.as_mut().unwrap()
        ));
        let mesh = ui
            .document()
            .entities
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .typed::<nara_scene::components::ParticleEmitter3dSource>()
            .unwrap()
            .unwrap()
            .mesh
            .unwrap();
        assert!(!mesh.is_primary());
        assert_eq!(
            mesh.source_id(),
            ui.workspace().project.asset_reference(&path).unwrap().id
        );
        ui.round_trip(&before);
    })
    .unwrap();
}

#[test]
fn snap_chips_persist_across_frames_and_modes() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        assert_eq!(ui.app.viewport.snap_grid_step(), 1.);
        assert_eq!(ui.app.viewport.gizmo_snap(false).grid, None);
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
            let snap = ui.app.viewport.gizmo_snap(false);
            assert_eq!(snap.grid.unwrap().step(), value);
            assert_eq!(
                snap.angle.unwrap().step_radians(),
                f64::from(ui.app.viewport.snap_angle_deg).to_radians()
            );
            ui.command(CMD_TOGGLE_MODE);
        }
        assert_eq!(ui.app.viewport.snap_grid_step(), 2.);
        ui.click("snap-toggle");
        assert_eq!(ui.app.viewport.gizmo_snap(true).grid.unwrap().step(), 2.);
    })
    .unwrap();
}

#[test]
fn history_jumps_between_document_states() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        let before = ui.document().clone();
        let title = ui.app.pane_title(SCENE).unwrap().to_owned();
        ui.command(CMD_CREATE_ENTITY);
        assert_eq!(ui.app.pane_title(SCENE), Some(title.as_str()));
        assert_eq!(
            ui.app.dock_chrome_theme().unwrap().dirty_indicator,
            docking::chrome_theme().dirty_indicator
        );
        ui.command(CMD_CREATE_ENTITY);
        let second = ui.document().clone();
        ui.command(CMD_CREATE_ENTITY);
        assert_eq!(ui.workspace().session().history_window(2).1, 2);
        ui.jump_history(-3);
        assert_eq!(
            ui.app.dock_chrome_theme().unwrap().dirty_indicator,
            Some(fret_render::Color::TRANSPARENT)
        );
        assert_eq!(ui.document().entities, before.entities);
        assert!(!ui.workspace().session().is_dirty());
        assert!(ui.workspace().session().selection().entities().is_empty());
        ui.jump_history(2);
        assert_eq!(ui.document().entities, second.entities);
        assert!(ui.workspace().session().is_dirty());
        assert_eq!(ui.workspace().session().history_window(24).1, 2);
    })
    .unwrap();
}

fn open_file_menu(
    app: &mut EditorApp,
    header: &mut HostedSurface,
    text: &mut TextLayoutCache,
    width: f32,
) -> f32 {
    app.sync_chrome(HEADER, &mut header.store);
    let input = SurfaceFrameInput::new(
        header.root,
        ViewportMetrics::new([width, docking::HEADER_HEIGHT]),
        1.,
        0.,
    );
    header.step_with_app(HEADER, input, text, app).unwrap();
    let trigger = labeled(header, "File");
    let point = center(header, trigger);
    let x = header.tree.bounds(trigger).unwrap().x;
    for event in [press(point), release(point)] {
        dispatch_pane(app, header, text, HEADER, input, event);
    }
    assert_eq!(app.open_menu, Some(1));
    x
}

#[test]
fn file_menu_uses_window_overlay_and_releases_pointer_after_dismiss_or_selection() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        assert_eq!(docking::chrome_slots().overlay(), Some(OVERLAY));
        let outside = [12., 420.];
        for select in [false, true] {
            assert!(ui.overlay.tree.hit_test(ui.overlay.root, outside).is_none());
            let x = open_file_menu(&mut ui.app, &mut ui.header, &mut ui.text, 800.);
            ui.frame();
            assert!(find_key(&ui.scene, "menu-panel").is_err());
            let panel = find_key(&ui.overlay, "menu-panel").unwrap();
            let bounds = ui.overlay.tree.visual_bounds(panel).unwrap();
            assert!(
                (bounds.y - docking::HEADER_HEIGHT).abs() < 1. && (bounds.x - x).abs() < 1.,
                "{bounds:?} trigger {x}"
            );
            let point = if select {
                center(&ui.overlay, labeled(&ui.overlay, "Save Editor Layout"))
            } else {
                outside
            };
            assert!(ui.overlay.tree.hit_test(ui.overlay.root, point).is_some());
            ui.dispatch(press(point));
            ui.dispatch(release(point));
            ui.frame();
            assert!(ui.app.open_menu.is_none());
            assert_eq!(ui.app.save_layout_on_snapshot, select);
            assert!(find_key(&ui.overlay, "menu-panel").is_err());
            assert!(ui.overlay.tree.hit_test(ui.overlay.root, point).is_none());
        }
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
fn game_camera_blocks_viewport_drag_drop_without_mutating_scene_or_history() {
    use nara_editor_viewport::{
        viewport::Preview3dViewMode,
        viewport3d::{ViewportCamera3D, ViewportProjection3D},
    };

    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut editor = Workbench::new(project.path());
        assert_eq!(
            editor.app.viewport.mode,
            crate::viewport::ViewportMode::ThreeD
        );

        let drop_on_viewport = |editor: &mut Workbench, path: &str| -> bool {
            let end = center(&editor.scene, editor.app.viewport_node);
            let ui = &mut editor.assets;
            set_str(&mut ui.store, "nara.assets.query", path);
            editor.app.assets_panel.sync_mode(
                &mut ui.store,
                editor.app.workspace.as_ref().unwrap(),
                true,
                editor.app.viewport.mode,
            );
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
                    editor
                        .app
                        .viewport
                        .update_drop_preview_for_test(&target.tree, editor.app.viewport_node);
                    saw_preview = editor.app.viewport.has_drop_preview();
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
        let vp_bounds = editor
            .scene
            .tree
            .bounds(editor.app.viewport_node)
            .expect("viewport bounds");
        editor.app.viewport.camera_3d = ViewportCamera3D::new(
            nara_editor_viewport::viewport::PanelSize::new(vp_bounds.width, vp_bounds.height)
                .unwrap(),
            nara_core::Vec3::new(6.0, 5.0, 8.0),
            nara_core::Vec3::ZERO,
            ViewportProjection3D::default(),
        )
        .unwrap();
        editor.app.viewport.present_for_test(
            editor.app.workspace.as_ref().unwrap(),
            &editor.scene.tree,
            editor.app.viewport_node,
        );

        // Toggle into 3D GameCamera mode and present a GameCamera snapshot.
        editor.click("game-camera-toggle");
        assert_eq!(
            editor.app.viewport.view_mode_3d(),
            Preview3dViewMode::GameCamera
        );
        editor.app.viewport.present_for_test(
            editor.app.workspace.as_ref().unwrap(),
            &editor.scene.tree,
            editor.app.viewport_node,
        );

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
        assert!(!editor.app.viewport.has_drop_preview());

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
            editor.app.viewport.view_mode_3d(),
            Preview3dViewMode::Studio
        );
        editor.app.viewport.present_for_test(
            editor.app.workspace.as_ref().unwrap(),
            &editor.scene.tree,
            editor.app.viewport_node,
        );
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
fn header_switches_menus_and_consumes_escape_focus_loss_and_viewport_presses() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        open_file_menu(&mut ui.app, &mut ui.header, &mut ui.text, 1440.);
        let input = SurfaceFrameInput::new(
            ui.header.root,
            ViewportMetrics::new([1440., docking::HEADER_HEIGHT]),
            1.,
            0.,
        );
        for (index, label) in GROUPS.iter().enumerate().skip(1) {
            ui.app.sync_chrome(HEADER, &mut ui.header.store);
            ui.header
                .step_with_app(HEADER, input, &mut ui.text, &mut ui.app)
                .unwrap();
            let point = center(&ui.header, labeled(&ui.header, label));
            for event in [press(point), release(point)] {
                dispatch_pane(
                    &mut ui.app,
                    &mut ui.header,
                    &mut ui.text,
                    HEADER,
                    input,
                    event,
                );
            }
            assert_eq!(ui.app.open_menu, Some(1 + index as u64), "{label}");
            ui.frame();
            let panel = find_key(&ui.overlay, "menu-panel").unwrap();
            let b = ui.overlay.tree.bounds(panel).unwrap();
            assert!(b.x >= 0. && b.x + b.width <= 800.1 && b.height > 0.);
        }
        assert!(
            ui.dispatch(InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Escape, Modifiers::default()),
                repeat: false,
            })
            .consumed
        );
        assert!(ui.app.open_menu.is_none());
        ui.app.open_menu = Some(HISTORY_MENU);
        ui.dispatch(InputEvent::WindowFocus(false));
        ui.frame();
        assert!(ui.app.open_menu.is_none());
        ui.app.open_menu = Some(HISTORY_MENU);
        ui.dispatch(InputEvent::WindowFocus(false));
        ui.dispatch(InputEvent::WindowFocus(true));
        assert!(ui.app.open_menu.is_none());
        let selection = ui.workspace().session().selection().entities().to_vec();
        let point = center(&ui.scene, ui.app.viewport_node);
        ui.scene.tree.set_input_modifiers(Modifiers {
            alt: true,
            ..Default::default()
        });
        let input = ui.frame_input();
        for context in [false, true] {
            ui.app.open_menu = (!context).then_some(1);
            ui.app.context_open = context;
            let response = dispatch_pane(
                &mut ui.app,
                &mut ui.scene,
                &mut ui.text,
                SCENE,
                input,
                press(point),
            );
            assert!(response.consumed);
            assert!(!ui.app.viewport.dragging());
            assert!(ui.app.open_menu.is_none() && !ui.app.context_open);
            assert_eq!(ui.workspace().session().selection().entities(), selection);
            ui.dispatch(release(point));
        }
        ui.app.open_menu = Some(2);
        ui.command(CMD_RESET);
        assert!(ui.app.open_menu.is_none());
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
        ui.command(CMD_TOGGLE_MODE);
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
        ui.scrub(ui.control("nara.Transform3d::scale", "x"), 10., None);
        let scale = |doc: &nara_scene::authoring::SceneDocument| {
            doc.entities
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .typed::<nara_scene::spatial::Transform3d>()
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
fn dock_focus_transfer_preserves_the_pressed_menu_until_release() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        open_file_menu(&mut ui.app, &mut ui.header, &mut ui.text, 800.);
        ui.frame();
        let point = center(&ui.overlay, labeled(&ui.overlay, "Save Editor Layout"));
        let header = SurfaceFrameInput::new(
            ui.header.root,
            ViewportMetrics::new([800., docking::HEADER_HEIGHT]),
            1.,
            0.,
        );
        let overlay =
            SurfaceFrameInput::new(ui.overlay.root, ViewportMetrics::new([800., 600.]), 1., 0.);
        // Fret change_dock_focus blurs the old surface and syncs the new surface
        // before routing the native press. The compositor can draw before release.
        dispatch_pane(
            &mut ui.app,
            &mut ui.header,
            &mut ui.text,
            HEADER,
            header,
            InputEvent::WindowFocus(false),
        );
        let mut snapshots = 0;
        for event in [InputEvent::WindowFocus(true), press(point), release(point)] {
            let released = matches!(event, InputEvent::PointerUp { .. });
            let (_, commands) = dispatch_with_commands(
                &mut ui.app,
                &mut ui.overlay,
                &mut ui.text,
                OVERLAY,
                overlay,
                event,
            );
            snapshots += commands
                .iter()
                .filter(|c| matches!(c, HostCommand::SnapshotWorkspace))
                .count();
            ui.frame();
            assert_eq!(snapshots, usize::from(released));
            assert_eq!(find_key(&ui.overlay, "menu-panel").is_ok(), !released);
        }
        click_pane(
            &mut ui.app,
            &mut ui.hierarchy,
            &mut ui.text,
            HIERARCHY,
            "entity-row",
            PointerButton::Secondary,
        );
        assert!(ui.app.context_open);
        let panel = find_key(&ui.hierarchy, "context_panel").unwrap();
        assert!(ui.hierarchy.tree.layers().contains(panel));
        let hierarchy = SurfaceFrameInput::new(
            ui.hierarchy.root,
            ViewportMetrics::new([376., 868.]),
            1.,
            0.,
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.hierarchy,
            &mut ui.text,
            HIERARCHY,
            hierarchy,
            InputEvent::WindowFocus(false),
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay,
            InputEvent::WindowFocus(true),
        );
        ui.frame();
        ui.hierarchy
            .step_with_app(HIERARCHY, hierarchy, &mut ui.text, &mut ui.app)
            .unwrap();
        assert!(ui.app.context_open);
        assert!(ui.hierarchy.tree.layers().contains(panel));
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay,
            InputEvent::WindowFocus(false),
        );
        ui.frame();
        ui.app.sync_context_menu(&mut ui.hierarchy.store);
        ui.hierarchy
            .step_with_app(HIERARCHY, hierarchy, &mut ui.text, &mut ui.app)
            .unwrap();
        assert!(!ui.app.context_open);
        assert!(!ui.hierarchy.tree.layers().contains(panel));
    })
    .unwrap();
}

#[test]
fn locked_scale_link_wakes_only_its_own_inspector() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        ui.inspect("Maintenance station");
        let (id, mut locked) = ui.locked_inspector();
        let input = SurfaceFrameInput::new(locked.root, ViewportMetrics::new([440., 960.]), 1., 0.);
        locked
            .step_with_app(id, input, &mut ui.text, &mut ui.app)
            .unwrap();
        ui.app.panels.take_dirty(id);
        ui.app.panels.take_dirty(INSPECTOR);
        let point = center(&locked, labeled(&locked, "Link Scale axes"));
        let mut wakes = Vec::new();
        for event in [press(point), release(point)] {
            let (_, commands) =
                dispatch_with_commands(&mut ui.app, &mut locked, &mut ui.text, id, input, event);
            for command in commands {
                if let HostCommand::Redraw(pane) = command {
                    wakes.push(pane);
                }
            }
        }
        assert!(
            wakes.contains(&id) && !wakes.contains(&INSPECTOR),
            "{wakes:?}"
        );
        assert!(ui.app.panels.take_dirty(id));
        assert!(!ui.app.panels.take_dirty(INSPECTOR));
        ui.app
            .panels
            .surface_mut(id)
            .unwrap()
            .inspector
            .as_mut()
            .unwrap()
            .sync(
                &mut locked.store,
                ui.app.workspace.as_ref().unwrap(),
                false,
                true,
            );
        let linked = |surface: &HostedSurface| {
            let rows = surface
                .store
                .get(surface.store.find_path("nara.inspector.rows").unwrap())
                .unwrap();
            rows.as_list()
                .unwrap()
                .iter()
                .filter_map(UiValue::as_object)
                .any(|row| row["linked"].as_bool() == Some(true))
        };
        assert!(linked(&locked));
        assert!(!linked(&ui.inspector));
    })
    .unwrap();
}
