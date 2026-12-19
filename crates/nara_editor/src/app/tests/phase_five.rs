use super::*;
use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageImportFilter, ImageImportSettings,
};
use nara_editor_core::{AssetImportDraft, AssetThumbnailCache};
use std::fs;

fn png(width: u32, height: u32) -> Vec<u8> {
    let pixels = vec![127; (width * height * 4) as usize];
    encode_rgba8_png(width, height, &pixels).unwrap()
}

#[test]
fn png_thumbnail_decode_reuses_the_cached_rgba_data() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let mut cache = AssetThumbnailCache::new(1, 64);
    let decode = |bytes: &[u8]| {
        ImageAsset::from_png(bytes, ImageColorSpace::Srgb).map_err(std::io::Error::other)
    };
    fs::write(assets.join("first.png"), png(128, 64)).unwrap();
    fs::write(assets.join("second.png"), png(16, 32)).unwrap();
    let first = cache.get_or_decode(root, "first.png", decode).unwrap();
    assert_eq!(first.extent, ImageExtent::new(64, 32));
    assert_eq!(first.rgba, vec![127; 64 * 32 * 4]);
    let hit = cache
        .get_or_decode(root, "first.png", |_| panic!())
        .unwrap();
    assert!(Arc::ptr_eq(&hit, &first));
    let second = cache.get_or_decode(root, "second.png", decode).unwrap();
    assert_eq!(second.extent, ImageExtent::new(16, 32));
    let again = cache.get_or_decode(root, "first.png", decode).unwrap();
    assert!(!Arc::ptr_eq(&again, &first));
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
        ui.asset_button("asset-rename");
        set_str(&mut ui.assets.store, "nara.assets.filename", "renamed.png");
        ui.asset_button("asset-confirm");
        let id = draft.meta().id();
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
