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
