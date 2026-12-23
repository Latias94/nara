#![cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{fs, path::Path, time::Duration};

use nara_asset::{
    ASEPRITE_IMPORTER, AssetId, AssetMeta, AssetProductRef, IMAGE_IMPORTER, NpakEntryKind,
    SPRITE_ANIMATION_IMPORTER, cooked::NpakArchive, fret::FretAtlasAsset, image::encode_rgba8_png,
};
use nara_cook::{
    delivery::{DeliveryReport, cook_project},
    process::ProjectTrust,
};

use nara_sprite_anim::SpriteAnimationSet;
use serde_json::{Value, json};

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("assets/maps")).unwrap();
    fs::write(
        dir.path().join("nara.toml"),
        "[project]\nname='Grid'\nversion='0.1.0'\n[delivery]\n",
    )
    .unwrap();
    dir
}

fn write_json(root: &Path, path: &str, value: &Value) {
    fs::write(
        root.join("assets").join(path),
        serde_json::to_vec(value).unwrap(),
    )
    .unwrap();
}

fn png(root: &Path, path: &str, shade: u8) {
    let bytes = encode_rgba8_png(4, 2, &[shade; 32]).unwrap();
    fs::write(root.join("assets").join(path), bytes).unwrap();
}

fn meta(root: &Path, path: &str, importer: &str) -> AssetId {
    let text = fs::read_to_string(root.join("assets").join(format!("{path}.meta"))).unwrap();
    let meta = AssetMeta::from_ron(text).unwrap();
    assert_eq!(meta.importer(), importer);
    meta.id()
}

fn sheet(duration: u32) -> Value {
    json!({"frames":[
        {"filename":"walk0","frame":{"x":0,"y":0,"w":2,"h":2},"duration":duration},
        {"filename":"walk1","frame":{"x":2,"y":0,"w":2,"h":2},"duration":80}],
        "meta":{"image":"./hero.png","size":{"w":4,"h":2},"frameTags":[{"name":"walk","from":0,"to":1}]}})
}

fn cook(root: &Path) -> DeliveryReport {
    cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap()
}

fn check_animation(pack: &NpakArchive, id: AssetId, image: AssetId, millis: u64) {
    let bytes = pack.read_kind(id, NpakEntryKind::SpriteAnimation).unwrap();
    let set = SpriteAnimationSet::from_cooked(&bytes).unwrap();
    let frames = set.get("walk").unwrap().frames();
    assert_eq!(frames[0].duration(), Duration::from_millis(millis));
    assert_eq!(frames[1].duration(), Duration::from_millis(80));
    let key = AssetProductRef::named(id, "atlas").unwrap();
    let bytes = pack
        .read_product_kind(key, NpakEntryKind::FretAtlas)
        .unwrap();
    let atlas = FretAtlasAsset::from_cooked(&bytes).unwrap();
    assert_eq!(atlas.pages()[0].image, AssetProductRef::primary(image));
    assert_eq!(atlas.sprite("walk1").unwrap().uv, [0.5, 0.0, 1.0, 1.0]);
}

#[test]
fn discovers_sheet_and_cooks_flipbook_without_a_map_renderer() {
    let dir = project();
    let root = dir.path();
    png(root, "hero.png", 255);
    write_json(root, "hero.aseprite.json", &sheet(40));
    let set = nara_cook::import_2d::import_aseprite_json(&serde_json::to_vec(&sheet(60)).unwrap())
        .unwrap()
        .animation;
    fs::write(root.join("assets/walk.flipbook.ron"), set.to_ron().unwrap()).unwrap();
    assert!(!root.join("assets/walk.flipbook.ron.meta").exists());
    let archive = NpakArchive::open(cook(root).archive).unwrap();
    check_animation(
        &archive,
        meta(root, "hero.aseprite.json", ASEPRITE_IMPORTER),
        meta(root, "hero.png", IMAGE_IMPORTER),
        40,
    );
    let bytes = archive
        .read_kind(
            meta(root, "walk.flipbook.ron", SPRITE_ANIMATION_IMPORTER),
            NpakEntryKind::SpriteAnimation,
        )
        .unwrap();
    assert_eq!(SpriteAnimationSet::from_cooked(&bytes).unwrap(), set);
    let id = meta(root, "walk.flipbook.ron", SPRITE_ANIMATION_IMPORTER);
    drop(archive);
    let again = NpakArchive::open(cook(root).archive).unwrap();
    assert_eq!(
        meta(root, "walk.flipbook.ron", SPRITE_ANIMATION_IMPORTER),
        id
    );
    let bytes = again.read_kind(id, NpakEntryKind::SpriteAnimation).unwrap();
    assert_eq!(SpriteAnimationSet::from_cooked(&bytes).unwrap(), set);
}

#[test]
fn previous_sprite_importer_caches_are_rebuilt_once() {
    use nara_asset::{ImporterRegistry, cook::register_png_importer};
    use nara_cook::delivery::{cook_project_with_importers, default_importers};
    let dir = project();
    let root = dir.path();
    png(root, "hero.png", 255);
    write_json(root, "hero.aseprite.json", &sheet(40));
    let set = nara_cook::import_2d::import_aseprite_json(&serde_json::to_vec(&sheet(60)).unwrap())
        .unwrap()
        .animation;
    fs::write(root.join("assets/walk.flipbook.ron"), set.to_ron().unwrap()).unwrap();
    // Populate real cache entries with identical inputs and the old version strings.
    let mut old = ImporterRegistry::new();
    register_png_importer(&mut old).unwrap();
    let current = default_importers().unwrap();
    assert_eq!(
        current.get(SPRITE_ANIMATION_IMPORTER).unwrap().version(),
        "nara.sprite-animation.nsan.v3"
    );
    assert_eq!(
        current.get(ASEPRITE_IMPORTER).unwrap().version(),
        "nara.aseprite.nsan-nuia.v4"
    );
    let flipbook = current.clone();
    old.register_path_independent_adapter(
        SPRITE_ANIMATION_IMPORTER,
        "nara.sprite-animation.nsan.v2",
        move |bytes, ctx| {
            flipbook
                .get(SPRITE_ANIMATION_IMPORTER)
                .unwrap()
                .import(bytes, ctx)
        },
    )
    .unwrap();
    old.register_adapter(
        ASEPRITE_IMPORTER,
        "nara.aseprite.nsan-nuia.v3",
        move |bytes, ctx| current.get(ASEPRITE_IMPORTER).unwrap().import(bytes, ctx),
    )
    .unwrap();
    let previous = || {
        cook_project_with_importers(root, ProjectTrust::Untrusted, old.clone(), || false, |_| {})
            .unwrap()
    };
    assert_eq!(previous().cache_misses, 3);
    assert_eq!(previous().cache_hits, 3);
    let rebuilt = cook(root);
    assert_eq!((rebuilt.cache_hits, rebuilt.cache_misses), (1, 2));
    let warm = cook(root);
    assert_eq!((warm.cache_hits, warm.cache_misses), (3, 0));
}
