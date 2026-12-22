use std::fs;

use super::*;
use crate::panels::get_bool;
use nara_asset::image::ImageExtent;
use nara_editor_core::AssetThumbnail;
use nara_editor_viewport::viewport::{PanelSize, ViewportCamera2D, WorldPoint};

fn deck(ui: &Workbench) -> Vec<u16> {
    selected_tilemap(ui.app.workspace.as_ref().unwrap().session())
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
    ui.app
        .viewport
        .sync_workspace(ui.app.workspace.as_ref().unwrap());
    ui.command(TOOL_BRUSH);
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
        let bounds = ui.scene.tree.bounds(ui.app.viewport_node).unwrap();
        let size = PanelSize::new(bounds.width, bounds.height).unwrap();
        ui.app.viewport.camera_2d =
            ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
        let before = deck(&ui);
        ui.click("viewport");
        let after = deck(&ui);
        for i in [93, 94, 95, 114, 115, 116, 135, 136, 137] {
            assert_eq!(before[i], 1);
            assert_eq!(after[i], 2);
        }
        assert_eq!(after[113], 1);
        ui.command(CMD_UNDO);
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
            assert_eq!(ui.app.viewport.brush.mode, mode);
            let bounds = ui.scene.tree.bounds(ui.app.viewport_node).unwrap();
            let size = PanelSize::new(bounds.width, bounds.height).unwrap();
            ui.app.viewport.camera_2d =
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
            ui.command(CMD_UNDO);
            assert_eq!(deck(&ui), original);
            ui.command(CMD_REDO);
            assert_eq!(deck(&ui), painted);
            ui.command(CMD_UNDO);
        }
    })
    .unwrap();
}

fn check_card(image: &AssetThumbnail) {
    assert_eq!(image.extent, ImageExtent::new(64, 64));
    assert_eq!(image.rgba.len(), 64 * 64 * 4);
    assert!(
        image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
    );
}

#[test]
fn asset_cards_use_clip_data_and_invalidate_changed_materials_and_atlases() {
    let (root, initial) = fixture();
    drop(initial);
    let assets = root.path().join("assets");
    let material = assets.join("phase-nine.mat3d.ron");
    fs::write(&material, "(base_color: (r: 1., g: 0., b: 0., a: 1.))").unwrap();
    let mut ws = Workspace::open(root.path(), ProjectTrust::Untrusted, None).unwrap();
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    let mut panel = AssetsPanel::default();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    panel.sync(&mut store, &ws, true);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    for (path, caption) in [
        ("cell-breathe.anim.ron", "Anim · 2 tracks"),
        ("courier.flipbook.ron", "Flipbook · 3f"),
        ("gate.mat2d.ron", "Material"),
        ("phase-nine.mat3d.ron", "Material"),
    ] {
        let image = panel.thumbnail(path).unwrap();
        assert_eq!(image.caption, caption);
        check_card(image);
    }
    let red = Arc::clone(panel.thumbnail("phase-nine.mat3d.ron").unwrap());
    let clip = Arc::clone(panel.thumbnail("cell-breathe.anim.ron").unwrap());
    assert!(clip.rgba.as_chunks::<4>().0.contains(&[94, 200, 191, 255]));
    assert!(clip.rgba.as_chunks::<4>().0.contains(&[227, 179, 65, 255]));
    fs::write(
        &material,
        "(base_color: (r: 0., g: 0., b: 1., a: 1.), roughness: 0.8)",
    )
    .unwrap();
    let png = encode_rgba8_png(2, 1, &[15, 80, 10, 255, 5, 10, 220, 255]).unwrap();
    fs::write(assets.join("courier.png"), png).unwrap();
    panel.sync(&mut store, &ws, true);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    assert!(Arc::ptr_eq(
        &clip,
        panel.thumbnail("cell-breathe.anim.ron").unwrap()
    ));
    assert_ne!(
        red.rgba,
        panel.thumbnail("phase-nine.mat3d.ron").unwrap().rgba
    );
    let first = panel.thumbnail("courier.flipbook.ron").unwrap();
    assert!(
        first
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [15, 80, 10, 255])
    );
}

#[test]
fn model_card_uses_real_mesh_and_falls_back_on_invalid_input() {
    let root = copy_vault_project();
    let ws = Workspace::open(root.path(), ProjectTrust::Untrusted, None).unwrap();
    let mut panel = AssetsPanel::default();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    panel.sync(&mut store, &ws, true);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    let path = "relay-robot.glb";
    let model = panel.thumbnail(path).unwrap();
    check_card(model);
    assert!(model.caption.starts_with("3D · "));
    let fallback = AssetThumbnail::model(&[], 0);
    assert_ne!(model.rgba, fallback.rgba);
    fs::write(ws.project.asset_directory().join(path), b"bad model").unwrap();
    panel.sync(&mut store, &ws, true);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    assert_eq!(panel.thumbnail(path).unwrap().rgba, fallback.rgba);
}

fn sync_hierarchy(ui: &mut Workbench) {
    ui.app.hierarchy_panel.sync(
        &mut ui.hierarchy.store,
        ui.app.workspace.as_ref().unwrap(),
        false,
    );
}

fn click_hierarchy(ui: &mut Workbench, key: &str) {
    sync_hierarchy(ui);
    click_pane(
        &mut ui.app,
        &mut ui.hierarchy,
        &mut ui.text,
        HIERARCHY,
        key,
        PointerButton::Primary,
    );
    sync_hierarchy(ui);
}

#[test]
fn remote_tab_follows_the_play_document_and_selects_sampled_entities() {
    with_workbench_stack(|| {
        let (project, _ws) = fixture();
        let mut ui = Workbench::new(project.path());
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.tab"),
            Some("tree")
        );
        click_hierarchy(&mut ui, "hierarchy-tab-remote");
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_empty"),
            Some(true)
        );
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.remote_status"),
            Some("Start Play to inspect live runtime entities")
        );
        let entity = ui.workspace().create(Vec2::ZERO, None, None).unwrap();
        stage_post_play_review(ui.workspace(), entity);
        ui.workspace().select([]);
        set_str(
            &mut ui.hierarchy.store,
            "nara.hierarchy.query",
            "New Entity",
        );
        for status in [JobStatus::Running, JobStatus::Idle] {
            ui.workspace().status = status;
            sync_hierarchy(&mut ui);
            let store = &ui.hierarchy.store;
            let rows = store
                .get(store.find_path("nara.hierarchy.remote_rows").unwrap())
                .unwrap()
                .as_list()
                .unwrap();
            assert_eq!(rows.len(), 1);
            let row = rows[0].as_object().unwrap();
            assert_eq!(row["label"].as_str(), Some("New Entity"));
            assert_eq!(row["badge"].as_str(), Some("1 live"));
            assert_eq!(
                row["summary"].as_str(),
                Some("rotation = W 0.811 · X 0.000 · Y 0.000 · Z 0.585")
            );
        }
        click_hierarchy(&mut ui, "remote-row");
        assert_eq!(ui.workspace().session().selection().active(), Some(entity));
        ui.inspector_frame();
        assert_eq!(
            get_str(&ui.inspector.store, "nara.inspector.entity_name"),
            Some("New Entity")
        );
        click_hierarchy(&mut ui, "hierarchy-tab-tree");
        assert_eq!(ui.workspace().outliner_lens, OutlinerLensKind::Spatial);
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_active"),
            Some(false)
        );
        set_str(
            &mut ui.overlay.store,
            "nara.palette.query",
            "View: Remote Scene Tree",
        );
        ui.frame();
        let palette = ui
            .overlay
            .store
            .get(ui.overlay.store.find_path("nara.palette.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap();
        assert_eq!(palette.len(), 1);
        let id = palette[0].as_object().unwrap()["id"].as_u64().unwrap();
        assert_eq!(id, CMD_TAB_REMOTE);
        ui.command(id);
        assert_eq!(ui.workspace().outliner_lens, OutlinerLensKind::Remote);
        let owner = ui.workspace().active_tab().id;
        let other = VfsPath::new("sector-2.scene.ron").unwrap();
        assert!(ui.workspace().open_asset(&other));
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_str(&ui.hierarchy.store, "nara.hierarchy.remote_status"),
            Some("Open the Play scene to inspect its entities")
        );
        assert!(ui.workspace().switch_tab(owner));
        ui.workspace().dismiss_post_play();
        sync_hierarchy(&mut ui);
        assert_eq!(
            get_bool(&ui.hierarchy.store, "nara.hierarchy.remote_empty"),
            Some(true)
        );
    })
    .unwrap();
}
