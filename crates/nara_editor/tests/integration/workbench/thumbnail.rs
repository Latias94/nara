use super::*;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent};
use nara_editor_core::AssetThumbnailCache;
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

use fret_data::DataStore;
use nara_editor::panels::assets::AssetsPanel;

use nara_editor_core::AssetThumbnail;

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
