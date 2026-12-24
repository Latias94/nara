use super::*;
use nara_editor::{app::Command, panels::get_bool};
use nara_editor_viewport::viewport::{
    PanelSize, TileBrushMode, ViewportCamera2D, WorldPoint, selected_tilemap,
};
use std::{
    fs, thread,
    time::{Duration, Instant},
};
#[test]
fn numpad_shortcuts_select_standard_views_and_toggle_projection() {
    with_workbench_stack(|| {
        let project = copy_vault_project();
        let mut ui = Workbench::new(project.path());
        assert_eq!(
            ui.app.viewport().mode,
            nara_editor::viewport::ViewportMode::ThreeD
        );
        for (key, direction) in [
            (KeyCode::Numpad1, nara_core::Vec3::Z),
            (KeyCode::Numpad3, nara_core::Vec3::X),
            (KeyCode::Numpad7, nara_core::Vec3::Y),
        ] {
            let response = ui.dispatch(InputEvent::KeyDown {
                stroke: KeyStroke::logical(key, Modifiers::default()),
                repeat: false,
            });
            assert!(response.consumed);
            let camera = ui.app.viewport().camera_3d;
            assert!(
                (camera.position() - camera.focus())
                    .normalize()
                    .abs_diff_eq(direction, 1.0e-5)
            );
        }
        let before = ui.app.viewport().camera_3d.projection();
        assert!(
            ui.dispatch(InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Numpad5, Modifiers::default()),
                repeat: false
            })
            .consumed
        );
        assert_ne!(ui.app.viewport().camera_3d.projection(), before);
    })
    .unwrap();
}

#[test]
fn phase3_reset_camera_returns_to_default_framing() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        ui.app.viewport_context().unwrap().0.camera_2d =
            nara_editor_viewport::viewport::ViewportCamera2D::new(
                ui.app.viewport().camera_2d.panel_size(),
                nara_editor_viewport::viewport::WorldPoint(Vec2::new(500.0, -300.0)),
                4.0,
            )
            .unwrap();
        ui.command(Command::ResetCamera.id());
        assert!(ui.app.viewport().camera_2d.zoom() < 4.0);
    })
    .unwrap();
}
fn deck(ui: &Workbench) -> Vec<u16> {
    selected_tilemap(ui.app.workspace().unwrap().session())
        .unwrap()
        .1
        .cells
        .0
}

fn deck_workbench(root: &std::path::Path) -> Workbench {
    let mut ui = Workbench::new(root);
    ui.app.prepare_tile_capture("sector-2.scene.ron").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let tileset = selected_tilemap(ui.workspace().session())
        .unwrap()
        .1
        .tileset;
    while ui.workspace().preview_assets().tileset(tileset).is_none() {
        ui.workspace().poll_background(false);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let (viewport, ws) = ui.app.viewport_context().unwrap();
    viewport.sync_workspace(ws);
    ui.command(Command::Brush.id());
    assert_eq!(
        get_bool(&ui.scene.store, "nara.viewport.brushing"),
        Some(true)
    );
    ui
}

#[test]
fn auto_toolbar_uses_loaded_diagonal_rules_for_the_preview() {
    with_workbench_stack(|| {
        let (root, _ws) = fixture();
        let path = root.path().join("assets/relay-deck.tileset.ron");
        let text = fs::read_to_string(&path).unwrap();
        let rules = r#"
            terrains: [(name: "Deck", default_tile: (0))],
            rules: [(terrain: (0), priority: 1, neighbors: (ne: SameTerrain),
                     candidates: [(tile: (1), weight: 1)])],
        "#;
        fs::write(
            path,
            format!("{}{rules})", text.trim_end().strip_suffix(')').unwrap()),
        )
        .unwrap();
        let mut ui = deck_workbench(root.path());
        ui.click("tile-prev");
        ui.click("tile-auto");
        let bounds = ui
            .scene
            .tree
            .bounds(find_key(&ui.scene, "viewport").unwrap())
            .unwrap();
        let size = PanelSize::new(bounds.width, bounds.height).unwrap();
        ui.app.viewport_context().unwrap().0.camera_2d =
            ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
        let before = deck(&ui);
        ui.click("viewport");
        let after = deck(&ui);
        for i in [93, 94, 95, 114, 115, 116, 135, 136, 137] {
            assert_eq!(before[i], 1);
            assert_eq!(after[i], 2);
        }
        assert_eq!(after[113], 1);
        ui.command(Command::Undo.id());
        assert_eq!(deck(&ui), before);
    })
    .unwrap();
}

#[test]
fn scene_toolbar_fill_and_auto_commit_one_edit_per_pointer_stroke() {
    with_workbench_stack(|| {
        let (root, _ws) = fixture();
        let mut ui = deck_workbench(root.path());
        let original = deck(&ui);
        let document = ui.workspace().active_tab().id;
        let depth = ui.workspace().documents.undo_status(document).depth;
        for (button, mode) in [
            ("tile-fill", TileBrushMode::FloodFill),
            ("tile-auto", TileBrushMode::Auto),
        ] {
            if mode == TileBrushMode::Auto {
                ui.click("tile-prev");
            }
            ui.click(button);
            assert_eq!(ui.app.viewport().tile_brush().mode, mode);
            let bounds = ui
                .scene
                .tree
                .bounds(find_key(&ui.scene, "viewport").unwrap())
                .unwrap();
            let size = PanelSize::new(bounds.width, bounds.height).unwrap();
            ui.app.viewport_context().unwrap().0.camera_2d =
                ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
            ui.click("viewport");
            let painted = deck(&ui);
            assert_eq!(painted[115], 2);
            if mode == TileBrushMode::FloodFill {
                assert!(painted.iter().all(|&tile| tile == 2));
            } else {
                for i in [94, 114, 116, 136] {
                    assert_eq!(painted[i], 2);
                }
                assert_eq!(painted[113], 1);
            }
            assert_eq!(
                ui.workspace().documents.undo_status(document).depth,
                depth + 1
            );
            ui.command(Command::Undo.id());
            assert_eq!(deck(&ui), original);
            ui.command(Command::Redo.id());
            assert_eq!(deck(&ui), painted);
            ui.command(Command::Undo.id());
        }
    })
    .unwrap();
}

use nara_editor_core::ToolMode;
#[test]
fn tile_brush_strip_routes_index_and_mode_without_a_map() {
    with_workbench_stack(|| {
        let (root, _ws) = fixture();
        let mut ui = Workbench::new(root.path());
        ui.command(Command::Brush.id());
        assert!(ui.app.viewport().brushing());
        assert_eq!(
            ui.app
                .viewport()
                .brush_hint(ui.app.workspace().unwrap().session()),
            "Select a Tilemap entity to paint"
        );
        ui.click("tile-next");
        assert_eq!(ui.app.viewport().tile_brush().active_tile, 1);
        ui.click("tile-prev");
        assert_eq!(ui.app.viewport().tile_brush().active_tile, 0);
        ui.click("tile-erase");
        assert_eq!(ui.app.viewport().tile_brush().mode, TileBrushMode::Erase);
        ui.click("tile-paint");
        assert_eq!(ui.app.viewport().tile_brush().mode, TileBrushMode::Paint);
        ui.command(Command::ToggleMode.id());
        assert_eq!(ui.app.viewport().tool, ToolMode::Select);
        assert!(!ui.app.execute_command(Command::Brush.id(), &mut Vec::new()));
        assert!(!ui.workspace().session().is_dirty());
    })
    .unwrap();
}

#[test]
fn phase3_presets_2d_and_3d_undo_cleanly_and_mark_dirty() {
    with_workbench_stack(|| {
        let (project_2d, _ws) = fixture();
        let mut ui = Workbench::new(project_2d.path());
        ui.app.sync_hierarchy(&mut ui.hierarchy.store);
        let presets_path = ui.hierarchy.store.path("nara.hierarchy.presets");
        assert_eq!(
            ui.hierarchy
                .store
                .get(presets_path)
                .and_then(|v| v.as_list())
                .map(<[fret_core::UiValue]>::len),
            Some(4)
        );
        let initial_len = ui.workspace().session().preview_scene().entities.len();
        assert!(!ui.workspace().has_dirty_documents());

        for cmd in [
            Command::Sprite.id(),
            Command::PointLight2d.id(),
            Command::FlatCamera.id(),
        ] {
            ui.command(cmd);
            assert_eq!(
                ui.workspace().session().preview_scene().entities.len(),
                initial_len + 1
            );
            assert!(ui.workspace().has_dirty_documents());
            assert!(ui.workspace().undo());
            assert_eq!(
                ui.workspace().session().preview_scene().entities.len(),
                initial_len
            );
        }

        // Frame selected on a non-sprite 2D preset (Camera 2D) centers cleanly.
        ui.command(Command::FlatCamera.id());
        ui.command(Command::Frame.id());
        ui.command(Command::ResetCamera.id());

        let project_3d = copy_vault_project();
        let mut ui3d = Workbench::new(project_3d.path());
        ui3d.app.sync_hierarchy(&mut ui3d.hierarchy.store);
        let presets_3d_path = ui3d.hierarchy.store.path("nara.hierarchy.presets");
        assert_eq!(
            ui3d.hierarchy
                .store
                .get(presets_3d_path)
                .and_then(|v| v.as_list())
                .map(<[fret_core::UiValue]>::len),
            Some(6)
        );
        assert_eq!(
            ui3d.app.viewport().mode,
            nara_editor::viewport::ViewportMode::ThreeD
        );
        let initial_3d = ui3d.workspace().session().preview_scene().entities.len();
        for cmd in [
            Command::Cube.id(),
            Command::Sphere.id(),
            Command::DirectionalLight.id(),
            Command::PointLight.id(),
            Command::PbrCamera.id(),
        ] {
            ui3d.command(cmd);
            assert_eq!(
                ui3d.workspace().session().preview_scene().entities.len(),
                initial_3d + 1
            );
            assert!(ui3d.workspace().has_dirty_documents());
            ui3d.frame();
            let status_text = get_str(&ui3d.status.store, "nara.status.text").unwrap_or_default();
            assert!(
                status_text.contains(" * · "),
                "dirty status text should contain ' * · ': {status_text:?}"
            );
            assert!(ui3d.workspace().undo());
            assert_eq!(
                ui3d.workspace().session().preview_scene().entities.len(),
                initial_3d
            );
        }
    })
    .unwrap();
}
