use super::*;

// 1920 × 1080 physical pixels at 150% display scaling.
const COMPACT_SIZE: [u32; 2] = [1280, 720];

#[test]
fn compact_1280x720_keeps_scroll_lists_open_across_a_splitter_drag() {
    use docking::DOCK_SURFACE;
    use dockspace::{Axis, LayoutDirection::Ltr, LogicalPoint, LogicalRect};

    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.command(CMD_CREATE_ENTITY);
        ui.frame();
        let status = get_str(&ui.status.store, "nara.status.text").unwrap();
        let mode = ui.app.viewport.mode.label();
        assert!(status.contains(&format!(" * · {mode} · ")));
        assert!(
            !get_str(&ui.status.store, "nara.status.metric")
                .unwrap()
                .contains(mode)
        );
        // Flat projects collapse the empty folder tree by default (UI subtraction).
        let ws = ui.app.workspace.as_ref().unwrap();
        ui.app
            .assets_panel
            .sync_mode(&mut ui.assets.store, ws, true, ui.app.viewport.mode);
        let probe =
            SurfaceFrameInput::new(ui.assets.root, ViewportMetrics::new([800., 220.]), 1., 0.);
        ui.assets
            .step_with_app(ASSETS, probe, &mut ui.text, &mut ui.app)
            .unwrap();
        assert!(
            find_key(&ui.assets, "assets-folders").is_err(),
            "flat project should collapse the redundant folder sidebar by default"
        );
        // Once a subfolder exists, the folder tree expands and survives compact splitter drags.
        std::fs::create_dir_all(project.path().join("assets/props")).unwrap();
        let ws = ui.app.workspace.as_mut().unwrap();
        ws.project.refresh_assets().unwrap();
        ws.asset_files_changed(None);
        let ws = ui.app.workspace.as_ref().unwrap();
        ui.app
            .hierarchy_panel
            .sync(&mut ui.hierarchy.store, ws, true);
        ui.app
            .assets_panel
            .sync_mode(&mut ui.assets.store, ws, true, ui.app.viewport.mode);
        ui.app.sync_inspector(&mut ui.inspector.store);
        let (mut dock, items) = capture::capture_dock(ASSETS).unwrap();
        let metrics = capture::capture_metrics().unwrap();
        let work = docking::chrome_slots().work_rect(COMPACT_SIZE.map(|n| n as f32));
        let bounds =
            LogicalRect::new(0., work.y.into(), work.width.into(), work.height.into()).unwrap();
        let initial = dock.solve(DOCK_SURFACE, bounds, Ltr, &metrics).unwrap();
        let split = initial
            .all_splitters()
            .find(|s| s.axis == Axis::Horizontal && s.draw_bounds.x() < bounds.width() / 2.)
            .unwrap();
        assert!(split.operable);
        let bar = split.draw_bounds;
        let y = bar.y() + bar.height() / 2.;
        let start = LogicalPoint::new(bar.x() + bar.width() / 2., y).unwrap();
        let target = bounds.width() * 0.55;
        for phase in 0..3 {
            if phase == 1 {
                dock.begin_splitter_resize(DOCK_SURFACE, split.id, start, bounds, Ltr, &metrics)
                    .unwrap();
                assert!(
                    dock.update_resize(LogicalPoint::new(target, y).unwrap(), &metrics)
                        .unwrap()
                );
            } else if phase == 2 {
                assert!(dock.commit_resize().unwrap());
                assert!(dock.active_resize_target().is_none());
            }
            let layout = dock.solve(DOCK_SURFACE, bounds, Ltr, &metrics).unwrap();
            let pane = |id| {
                layout
                    .all_panes()
                    .find(|p| p.item == items[&id])
                    .unwrap()
                    .layout_bounds
            };
            if phase != 0 {
                assert!(pane(HIERARCHY).width() > bounds.width() / 2.);
                assert!((pane(SCENE).x() - target).abs() < 5.);
            }
            for (id, surface, keys) in [
                (HIERARCHY, &mut ui.hierarchy, &["hierarchy-scroll"][..]),
                (INSPECTOR, &mut ui.inspector, &["inspector-scroll"][..]),
                (
                    ASSETS,
                    &mut ui.assets,
                    &["assets-scroll", "assets-folders"][..],
                ),
                (SCENE, &mut ui.scene, &[][..]),
            ] {
                let size = [pane(id).width() as f32, pane(id).height() as f32];
                let input =
                    SurfaceFrameInput::new(surface.root, ViewportMetrics::new(size), 1., 0.);
                surface
                    .step_with_app(id, input, &mut ui.text, &mut ui.app)
                    .unwrap();
                for key in keys {
                    let node = find_key(surface, key).unwrap();
                    let rect = surface.tree.scroll_viewport_rect(node).unwrap();
                    assert!(
                        rect.height > 0. && rect.width > 0.,
                        "{key} collapsed at phase {phase}: {rect:?}"
                    );
                }
            }
            let scene = ui.scene.tree.bounds(ui.app.viewport_node).unwrap();
            assert!(scene.width > 0. && scene.height > 0.);
        }
    })
    .unwrap();
}

pub(super) fn capture_compact(
    app: &mut EditorApp,
    panes: &mut EditorSurfaces,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    dir: &Path,
) {
    let size = COMPACT_SIZE;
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
        // Settle both transitions so the next capture cannot inherit an exiting layer.
        let settle_palette =
            |app: &mut EditorApp, overlay: &mut HostedSurface, text: &mut TextLayoutCache, open| {
                app.palette_open = open;
                app.sync_overlay(&mut overlay.store);
                for delta in [0., 0.2] {
                    let input = SurfaceFrameInput::new(
                        overlay.root,
                        ViewportMetrics::new(size.map(|n| n as f32)),
                        1.,
                        delta,
                    );
                    overlay.step_with_app(OVERLAY, input, text, app).unwrap();
                }
            };
        settle_palette(app, &mut panes.overlay, text, true);
        let panel = find_key(&panes.overlay, "studio_command_palette_panel").unwrap();
        assert!(panes.overlay.tree.layers().contains(panel));
        let list = capture::compose(app, panes, gpu, text, ASSETS, size).unwrap();
        app.write_composite(&list, gpu, text, &dir.join("palette.png"), size)
            .unwrap();
        settle_palette(app, &mut panes.overlay, text, false);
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

impl Workbench {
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

#[test]
fn command_palette_resets_query_executes_fast_enter_keeps_typos_and_redraws_only_overlay() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        // Seed a stale query before opening via Ctrl+K / CMD_PALETTE.
        set_str(&mut ui.overlay.store, "nara.palette.query", "stale query");
        ui.command(CMD_PALETTE);
        assert!(ui.app.palette_open);
        assert_eq!(get_str(&ui.overlay.store, "nara.palette.query"), Some(""));
        let full_groups = ui
            .overlay
            .store
            .get(ui.overlay.store.find_path("nara.palette.groups").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .len();
        assert!(
            full_groups >= 4,
            "expected grouped palette, got {full_groups}"
        );

        let overlay_input =
            SurfaceFrameInput::new(ui.overlay.root, ViewportMetrics::new([800., 600.]), 1., 0.);
        // Clear dirty flags across all panes before typing in the Command Palette.
        for pane in [SCENE, HIERARCHY, INSPECTOR, ASSETS, CONSOLE, ANIMATION] {
            ui.app.panels.take_dirty(pane);
        }
        // Focus the search input inside CommandPalette and type a typo.
        let search = find_key(&ui.overlay, "studio_command_palette_search").unwrap();
        ui.overlay.tree.set_focus(Some(search));
        let (_, typing_cmds) = dispatch_with_commands(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::TextCommit("zzzzzz_no_match".into()),
        );
        assert_eq!(
            get_str(&ui.overlay.store, "nara.palette.query"),
            Some("zzzzzz_no_match")
        );
        assert!(
            typing_cmds
                .iter()
                .all(|cmd| matches!(cmd, HostCommand::Redraw(id) if *id == OVERLAY)),
            "typing in palette must redraw only OVERLAY: {typing_cmds:?}"
        );
        for pane in [SCENE, HIERARCHY, INSPECTOR, ASSETS, CONSOLE, ANIMATION] {
            assert!(
                !ui.app.panels.take_dirty(pane),
                "typing in palette must not invalidate sibling pane {pane:?}"
            );
        }

        // Pressing Enter on 0 matches keeps the palette open and typo editable.
        let enter = KeyStroke::logical(KeyCode::Enter, Modifiers::default());
        ui.frame();
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyDown {
                stroke: enter.clone(),
                repeat: false,
            },
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyUp {
                stroke: enter.clone(),
            },
        );
        assert!(
            ui.app.palette_open,
            "Enter with 0 matches must not close the palette"
        );
        assert_eq!(
            get_str(&ui.overlay.store, "nara.palette.query"),
            Some("zzzzzz_no_match")
        );

        // Fast Enter: replace query with a valid command WITHOUT an intermediate frame sync,
        // then immediately hit Enter. The first enabled match must execute cleanly.
        let select_all = KeyStroke::logical(
            KeyCode::Character("a".into()),
            ui.overlay.tree.shortcut_platform().primary_modifiers(),
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyDown {
                stroke: select_all.clone(),
                repeat: false,
            },
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyUp { stroke: select_all },
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::TextCommit("View: Remote Scene Tree".into()),
        );
        assert_eq!(
            get_str(&ui.overlay.store, "nara.palette.query"),
            Some("View: Remote Scene Tree")
        );
        // No ui.frame() here on purpose — groups still reflect 0 matches from "zzzzzz_no_match".
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyDown {
                stroke: enter.clone(),
                repeat: false,
            },
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyUp { stroke: enter },
        );
        assert!(
            !ui.app.palette_open,
            "fast Enter on match should close palette"
        );
        assert_eq!(
            ui.workspace().outliner_lens,
            OutlinerLensKind::Remote,
            "fast Enter should execute the first enabled match before next frame sync"
        );
        assert_eq!(
            get_str(&ui.overlay.store, "nara.palette.query"),
            Some(""),
            "closing palette on submit must reset query"
        );

        // Re-opening via Escape close also clears any typed query and restores full groups.
        ui.command(CMD_PALETTE);
        assert!(ui.app.palette_open);
        set_str(&mut ui.overlay.store, "nara.palette.query", "temp");
        ui.frame();
        let esc = KeyStroke::logical(KeyCode::Escape, Modifiers::default());
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyDown {
                stroke: esc.clone(),
                repeat: false,
            },
        );
        dispatch_pane(
            &mut ui.app,
            &mut ui.overlay,
            &mut ui.text,
            OVERLAY,
            overlay_input,
            InputEvent::KeyUp { stroke: esc },
        );
        ui.frame();
        assert!(!ui.app.palette_open);
        assert_eq!(get_str(&ui.overlay.store, "nara.palette.query"), Some(""));
        assert_eq!(
            ui.overlay
                .store
                .get(ui.overlay.store.find_path("nara.palette.groups").unwrap())
                .unwrap()
                .as_list()
                .unwrap()
                .len(),
            full_groups
        );
    })
    .unwrap();
}

#[test]
fn header_fits_1280x720_on_macos_without_overflow_and_uses_compact_commands_label() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.app.sync_chrome(HEADER, &mut ui.header.store);
        set_bool(&mut ui.header.store, "nara.window.macos", true);
        set_bool(&mut ui.header.store, "nara.project.trusted", false);
        set_str(&mut ui.header.store, "nara.play.status_label", "Running");
        set_str(&mut ui.header.store, "nara.play.steps_label", "Step 42");
        set_i64(&mut ui.header.store, "nara.live.count", 2);

        let compact = SurfaceFrameInput::new(
            ui.header.root,
            ViewportMetrics::new([1280., docking::HEADER_HEIGHT]),
            1.,
            0.,
        );
        ui.header
            .step_with_app(HEADER, compact, &mut ui.text, &mut ui.app)
            .unwrap();
        let trust = ui
            .header
            .tree
            .bounds(find_key(&ui.header, "trust-btn").unwrap())
            .unwrap();
        let play = ui
            .header
            .tree
            .bounds(find_key(&ui.header, "play-btn").unwrap())
            .unwrap();
        let keep = ui
            .header
            .tree
            .bounds(find_key(&ui.header, "keep-live-btn").unwrap())
            .unwrap();
        let save = ui
            .header
            .tree
            .bounds(find_key(&ui.header, "save-btn").unwrap())
            .unwrap();
        let palette = ui
            .header
            .tree
            .bounds(find_key(&ui.header, "palette-open").unwrap())
            .unwrap();
        assert!(
            trust.width > 0. && trust.x + trust.width <= play.x + 1.,
            "left overflowed play: trust={trust:?} play={play:?}"
        );
        assert!(
            keep.x + keep.width <= save.x + 1.,
            "center overflowed right: keep={keep:?} save={save:?}"
        );
        assert!(
            palette.x + palette.width <= 1280.1,
            "palette overflowed 1280: {palette:?}"
        );

        // Verify compact label ("Commands") at 1280 vs full label ("Search commands") at 1440.
        let mut texts = Vec::new();
        let mut stack = vec![find_key(&ui.header, "palette-open").unwrap()];
        while let Some(node) = stack.pop() {
            if let Some(t) = ui.header.tree.text_content(node) {
                texts.push(t.as_str().to_owned());
            }
            stack.extend_from_slice(ui.header.tree.children(node));
        }
        assert!(
            texts.iter().any(|t| t == "Commands"),
            "expected 'Commands' at 1280, got {texts:?}"
        );

        let wide = SurfaceFrameInput::new(
            ui.header.root,
            ViewportMetrics::new([1440., docking::HEADER_HEIGHT]),
            1.,
            0.,
        );
        ui.header
            .step_with_app(HEADER, wide, &mut ui.text, &mut ui.app)
            .unwrap();
        texts.clear();
        let mut stack = vec![find_key(&ui.header, "palette-open").unwrap()];
        while let Some(node) = stack.pop() {
            if let Some(t) = ui.header.tree.text_content(node) {
                texts.push(t.as_str().to_owned());
            }
            stack.extend_from_slice(ui.header.tree.children(node));
        }
        assert!(
            texts.iter().any(|t| t == "Search commands"),
            "expected 'Search commands' at 1440, got {texts:?}"
        );
    })
    .unwrap();
}
