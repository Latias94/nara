use super::*;
use nara_asset::image::{ImageImportFilter, ImageImportSettings};
use nara_editor_core::AssetImportDraft;
use std::fs;

fn png(width: u32, height: u32) -> Vec<u8> {
    let pixels = vec![127; (width * height * 4) as usize];
    encode_rgba8_png(width, height, &pixels).unwrap()
}

impl Workbench {
    fn asset_button(&mut self, key: &str) {
        let ui = &mut self.assets;
        let ws = self.app.workspace.as_ref().unwrap();
        self.app.assets_panel.sync(&mut ui.store, ws, true);
        self.app
            .assets_panel
            .flush_thumbnails(&mut ui.store, ws)
            .unwrap();
        let input = SurfaceFrameInput::new(ui.root, ViewportMetrics::new([1100., 420.]), 1., 0.);
        ui.step_with_app(ASSETS, input, &mut self.text, &mut self.app)
            .unwrap();
        let button = find_key(ui, key).unwrap();
        let bounds = ui.tree.visual_bounds(button).unwrap();
        let point = [bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.];
        let id = PointerId::Mouse;
        let button = PointerButton::Primary;
        for event in [
            InputEvent::PointerDown { id, point, button },
            InputEvent::PointerUp { id, point, button },
        ] {
            dispatch_pane(&mut self.app, ui, &mut self.text, ASSETS, input, event);
        }
    }
}

#[test]
fn mounted_import_rename_and_reference_checked_delete() {
    with_workbench_stack(|| {
        let (project, initial) = fixture();
        drop(initial);
        let root = project.path();
        let assets = root.join("assets");
        fs::write(assets.join("phase-five.png"), png(128, 64)).unwrap();
        let mut ui = Workbench::new(root);
        ui.workspace().select([]);
        ui.workspace().selected_asset = Some(VfsPath::new("phase-five.png").unwrap());
        ui.inspector_frame();
        ui.tap("import-filter");
        assert!(ui.app.inspector_panel.import_pending());
        ui.tap("import-revert");
        assert!(!ui.app.inspector_panel.import_pending());
        ui.tap("import-filter");
        ui.tap("import-mips");
        ui.tap("import-apply");
        let draft = AssetImportDraft::load(root, "phase-five.png").unwrap();
        let settings = ImageImportSettings::from_meta(draft.meta()).unwrap();
        assert_eq!(settings.filter, ImageImportFilter::Linear);
        assert!(settings.mipmaps);
        let original_id = draft.meta().id();
        ui.asset_button("asset-duplicate");
        assert_eq!(
            ui.workspace().selected_asset.as_ref().map(VfsPath::as_str),
            Some("phase-five-copy.png")
        );
        let copy_id = AssetImportDraft::load(root, "phase-five-copy.png")
            .unwrap()
            .meta()
            .id();
        assert_ne!(copy_id, original_id);
        ui.asset_button("asset-delete");
        ui.asset_button("asset-confirm");
        assert!(!assets.join("phase-five-copy.png").exists());
        assert!(!assets.join("phase-five-copy.png.meta").exists());
        ui.workspace().selected_asset = Some(VfsPath::new("phase-five.png").unwrap());
        ui.asset_button("asset-rename");
        set_str(&mut ui.assets.store, "nara.assets.filename", "renamed.png");
        ui.asset_button("asset-confirm");
        let id = original_id;
        assert_eq!(
            ui.workspace().project.asset_hint(id).unwrap().as_str(),
            "renamed.png"
        );
        let blocker = assets.join("blocked.scene.ron");
        fs::write(&blocker, id.to_string()).unwrap();
        ui.asset_button("asset-delete");
        ui.asset_button("asset-confirm");
        assert!(
            ui.workspace()
                .console
                .entries()
                .iter()
                .any(|entry| entry.message.contains("blocked.scene.ron"))
        );
        assert!(assets.join("renamed.png").exists());
        fs::remove_file(blocker).unwrap();
        ui.asset_button("asset-delete");
        ui.asset_button("asset-confirm");
        assert!(!assets.join("renamed.png").exists());
        assert!(!assets.join("renamed.png.meta").exists());
        assert!(ui.workspace().project.asset_hint(id).is_none());
    })
    .unwrap();
}

#[test]
fn duplicate_selects_an_independent_asset_and_honors_the_destination_lease() {
    use nara_editor_core::editor_ipc::{
        EditorControlClient, EditorControlEnvelope, EditorControlRequest, EditorControlResponse,
    };
    let (project, mut ws) = fixture();
    let root = project.path();
    let assets = root.join("assets");
    let original = "勇者与远方的灯塔.png";
    let copy = "勇者与远方的灯塔-copy.png";
    let blocked = "勇者与远方的灯塔-copy-2.png";
    let bytes = png(8, 8);
    fs::write(assets.join(original), &bytes).unwrap();
    ws.project.refresh_assets().unwrap();
    let path = VfsPath::new(original).unwrap();
    ws.asset_files_changed(Some(path.clone()));
    let original_id = ws.project.asset_reference(&path).unwrap().id;
    let mut panel = AssetsPanel::default();
    let mut store = fret_data::DataStore::new();
    AssetsPanel::seed(&mut store);
    set_str(&mut store, "nara.assets.query", original);
    panel.sync(&mut store, &ws, true);
    assert_eq!(
        get_str(&store, "nara.assets.delivery_summary"),
        Some("1 asset")
    );
    let rows = store
        .get(store.find_path("nara.assets.tiles").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(
        rows[0].as_object().unwrap()["label"].as_str(),
        Some(original)
    );
    panel.manage(&mut store, &mut ws, "duplicate");
    assert_eq!(ws.selected_asset.as_ref().unwrap().as_str(), copy);
    let copied_id = AssetImportDraft::load(root, copy).unwrap().meta().id();
    assert_ne!(copied_id, original_id);
    assert_eq!(copied_id.as_uuid().get_version_num(), 7);
    assert_eq!(fs::read(assets.join(copy)).unwrap(), bytes);
    let runtime = tempfile::tempdir().unwrap();
    ws.bind_control_at(runtime.path());
    thread::scope(|scope| {
        let client = scope.spawn(|| {
            EditorControlClient::connect(runtime.path(), root)
                .unwrap()
                .request(EditorControlEnvelope {
                    request_id: 1,
                    request: EditorControlRequest::AcquireAuthoringLease {
                        client_id: "cli".into(),
                        paths: vec![format!("assets/{blocked}.meta")],
                        ttl_ms: 60000,
                    },
                })
                .unwrap()
                .response
        });
        let start = Instant::now();
        while !client.is_finished() {
            assert!(start.elapsed() < Duration::from_secs(10));
            ws.poll_background(false);
            thread::yield_now();
        }
        assert!(matches!(
            client.join().unwrap(),
            EditorControlResponse::AuthoringLeaseGranted { .. }
        ));
    });
    ws.selected_asset = Some(path.clone());
    panel.manage(&mut store, &mut ws, "duplicate");
    assert_eq!(ws.selected_asset.as_ref(), Some(&path));
    assert!(!assets.join(blocked).exists());
    assert!(!assets.join(format!("{blocked}.meta")).exists());
    assert!(
        ws.console
            .entries()
            .iter()
            .any(|entry| entry.message.contains("external write lease")
                && entry.message.contains(blocked))
    );
    ws.selected_asset = Some(VfsPath::new(copy).unwrap());
    panel.manage(&mut store, &mut ws, "delete");
    panel.manage(&mut store, &mut ws, "confirm");
    assert!(!assets.join(copy).exists());
    assert!(!assets.join(format!("{copy}.meta")).exists());
    assert_eq!(fs::read(assets.join(original)).unwrap(), bytes);
    assert_eq!(ws.project.asset_reference(&path).unwrap().id, original_id);
}

#[test]
fn duplicate_open_document_keeps_both_proposal_sessions() {
    let (_project, mut ws) = fixture();
    let mut panel = AssetsPanel::default();
    let mut store = fret_data::DataStore::new();
    AssetsPanel::seed(&mut store);
    for (prefab, suffix) in [(false, "scene.ron"), (true, "prefab.ron")] {
        ws.create_asset_document("levels", "intro", prefab).unwrap();
        let original = VfsPath::new(format!("levels/intro.{suffix}")).unwrap();
        assert!(ws.open_asset(&original));
        let id = ws.active_tab().id;
        let asset = ws.active_tab().opened_asset.unwrap();
        assert_eq!(asset.as_uuid().get_version_num(), 7);
        panel.manage(&mut store, &mut ws, "duplicate");
        let copy = VfsPath::new(format!("levels/intro-copy.{suffix}")).unwrap();
        assert_eq!(ws.selected_asset.as_ref(), Some(&copy));
        assert!(ws.open_asset(&copy));
        let other = ws.active_tab().id;
        assert_ne!(id, other);
        assert_ne!(asset, ws.active_tab().opened_asset.unwrap());
        assert!(ws.documents.session(id).is_ok());
        assert!(ws.documents.session(other).is_ok());
    }
}

#[test]
fn assets_pane_folder_toggle_scrollable_subbar_compact_cards_and_flipbook_clip_button() {
    with_workbench_stack(|| {
        let (project, _) = fixture();
        let (other_project, _) = fixture();
        let mut ui = Workbench::new(project.path());

        // 1. Flat project defaults folder tree closed; toggling opens it and survives 1 -> 2 -> 1.
        let compact_assets = SurfaceFrameInput::new(
            ui.assets.root,
            ViewportMetrics::new([960., 156.]),
            1.,
            0.,
        );
        let sync_and_step = |ui: &mut Workbench, input: SurfaceFrameInput| {
            let ws = ui.app.workspace.as_ref().unwrap();
            ui.app
                .assets_panel
                .sync_mode(&mut ui.assets.store, ws, true, ui.app.viewport.mode);
            ui.assets
                .step_with_app(ASSETS, input, &mut ui.text, &mut ui.app)
                .unwrap();
        };
        sync_and_step(&mut ui, compact_assets);
        assert!(find_key(&ui.assets, "assets-folders").is_err());

        // Compact 1280x720 AssetCard fits completely above the fold inside assets-scroll viewport.
        let scroll = find_key(&ui.assets, "assets-scroll").unwrap();
        let scroll_bounds = ui.assets.tree.bounds(scroll).unwrap();
        let tiles = nodes(&ui.assets, "tile");
        assert!(!tiles.is_empty());
        let first_card = tiles
            .iter()
            .map(|&node| ui.assets.tree.bounds(node).unwrap())
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .unwrap();
        assert_eq!(first_card.height, 82.);
        assert!(
            first_card.y >= scroll_bounds.y - 0.5
                && first_card.y + first_card.height <= scroll_bounds.y + scroll_bounds.height + 0.5,
            "first AssetCard row clipped vertically at 1280x720: card={first_card:?} scroll={scroll_bounds:?}"
        );

        // Toggle folders open via mounted button.
        let toggle = find_key(&ui.assets, "assets-toggle-folders").unwrap();
        let point = center(&ui.assets, toggle);
        for event in [press(point), release(point)] {
            dispatch_pane(
                &mut ui.app,
                &mut ui.assets,
                &mut ui.text,
                ASSETS,
                compact_assets,
                event,
            );
        }
        sync_and_step(&mut ui, compact_assets);
        assert!(find_key(&ui.assets, "assets-folders").is_ok());

        // Add subfolder -> stays open (no XOR flip).
        let sub = project.path().join("assets/props");
        fs::create_dir_all(&sub).unwrap();
        ui.workspace().asset_files_changed(None);
        sync_and_step(&mut ui, compact_assets);
        assert!(find_key(&ui.assets, "assets-folders").is_ok());

        // Delete subfolder back to 1 folder -> keeps user's explicit open choice.
        fs::remove_dir(&sub).unwrap();
        ui.workspace().asset_files_changed(None);
        sync_and_step(&mut ui, compact_assets);
        assert!(find_key(&ui.assets, "assets-folders").is_ok());

        // Switch project -> resets folder override back to auto (closed on flat project).
        assert!(ui.app.replace_project(other_project.path()));
        sync_and_step(&mut ui, compact_assets);
        assert!(find_key(&ui.assets, "assets-folders").is_err());

        // 2. Narrow Assets split keeps Rename/Trash reachable inside horizontal scroll_view.
        ui.workspace().selected_asset = Some(VfsPath::new("sector-2.scene.ron").unwrap());
        let narrow = SurfaceFrameInput::new(
            ui.assets.root,
            ViewportMetrics::new([420., 180.]),
            1.,
            0.,
        );
        sync_and_step(&mut ui, narrow);
        let subbar = find_key(&ui.assets, "assets-subbar").unwrap();
        let subbar_bounds = ui.assets.tree.bounds(subbar).unwrap();
        let rename = find_key(&ui.assets, "asset-rename").unwrap();
        let delete = find_key(&ui.assets, "asset-delete").unwrap();
        assert!(ui.assets.tree.bounds(rename).unwrap().width > 30.);
        assert!(ui.assets.tree.bounds(delete).unwrap().width > 30.);
        let content_right = {
            let b = ui.assets.tree.bounds(delete).unwrap();
            b.x + b.width
        };
        assert!(
            content_right > subbar_bounds.x + subbar_bounds.width,
            "narrow subbar should overflow horizontally into scroll_view instead of squashing buttons"
        );

        // 3. FlipbookDopeSheet exposes clickable flipbook-clip button.
        ui.workspace().select([]);
        ui.workspace().selected_asset = Some(VfsPath::new("courier.flipbook.ron").unwrap());
        ui.inspector_frame();
        let clip_btn = find_key(&ui.inspector, "flipbook-clip").unwrap();
        let clip_bounds = ui.inspector.tree.bounds(clip_btn).unwrap();
        assert!(clip_bounds.width > 20. && clip_bounds.height > 14.);
    })
    .unwrap();
}
