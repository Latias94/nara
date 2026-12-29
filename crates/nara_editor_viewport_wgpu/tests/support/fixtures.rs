use nara_asset::{AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
use nara_core::{AssetId, EntityUuid, Vec2};
use nara_scene::authoring::{SceneDocument, SceneEntity, SpriteSource};
use std::{fs, path::Path};

pub(super) const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x68, 0x70, 0x50, 0xf8,
    0x0f, 0x00, 0x04, 0x04, 0x01, 0xe0, 0xf2, 0xeb, 0x80, 0xf9, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

pub(super) fn entity_id(suffix: u16) -> EntityUuid {
    format!("80b87da8-b82a-4a5f-90d0-ab6ea377{suffix:04x}")
        .parse()
        .unwrap()
}

pub(super) fn asset_id(suffix: u16) -> AssetId {
    format!("0193a100-1111-7000-8000-00000000{suffix:04x}")
        .parse()
        .unwrap()
}

pub(super) fn document(entities: Vec<SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838373".parse().unwrap());
    document.entities = entities;
    document
}

pub(super) fn sprite_entity(id: EntityUuid, layer: i32, image: Option<AssetId>) -> SceneEntity {
    let mut entity = SceneEntity::new(id, "Sprite");
    entity
        .set(&SpriteSource {
            size: Vec2::splat(20.0),
            layer,
            image: image.map(nara_asset::AssetProductRef::primary),
            ..SpriteSource::default()
        })
        .unwrap();
    entity
}

pub(super) fn write_sidecar(root: &Path, path: &str, id: AssetId, importer: &str) {
    fs::write(
        root.join(format!("{path}.meta")),
        format!(r#"AssetMeta(id:"{id}",importer:"{importer}",settings:())"#),
    )
    .unwrap();
}

pub(super) fn write_image(root: &Path, path: &str, id: AssetId, bytes: &[u8]) {
    let image = root.join(path);
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(image, bytes).unwrap();
    write_sidecar(root, path, id, "nara.image");
}

pub(super) fn scan(root: &Path) -> ProjectAssetDatabase {
    ProjectAssetDatabase::scan(
        root,
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::ReadOnly,
    )
    .unwrap()
}
