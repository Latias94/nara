//! Real disk edits through the project watcher. The facade integration suite uses the
//! same projects with the scene coordinator, renderer, Rapier and navigation installed.
#[path = "../fixtures/live_maps.rs"]
mod maps;

use crate::aseprite as binary;
use maps::*;
use nara_app::App;
use nara_asset::{
    ASEPRITE_IMPORTER, Asset, AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin,
    AssetProductRef, AssetReloaded, AssetStates, Assets, Handle, LoadState, NpakEntryKind,
    RuntimeAssetSource,
    image::{ImageAsset, ImageAssetLoader},
    load_asset_product_sync,
    tilemap::{TileSetAsset, TileSetLoader},
    watch::ProjectImportWatchPlugin,
};
use nara_ecs::{On, ResMut, Resource};
use nara_scene::{
    SceneAsset, SceneAssetLoader,
    components::TilemapSource,
    cooked::{CookedRegistry, CookedScene},
};
use nara_sprite_anim::{SpriteAnimationAssetError, SpriteAnimationSet};
use std::{fs, path::Path, time::Duration};

// The cook profile enables the NSAN codec without the ECS playback plugin.
struct AnimationLoader;
impl AssetLoader for AnimationLoader {
    type Asset = SpriteAnimationSet;
    type Error = SpriteAnimationAssetError;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::SpriteAnimation)
    }
    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        SpriteAnimationSet::from_cooked(bytes)
    }
}

#[derive(Default, Resource)]
struct Reloads(Vec<AssetReloaded>);

fn watch(root: &Path) -> App {
    let registry = nara_cook::preview::project_preview_importers(&Default::default()).unwrap();
    let source =
        RuntimeAssetSource::from_project_dir_with_importers(root, "assets", registry, "test")
            .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    app.register_asset_loader(AnimationLoader).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.register_asset_loader(TileSetLoader).unwrap();
    app.register_asset_loader(SceneAssetLoader::default())
        .unwrap();
    app.init_resource::<Reloads>().unwrap();
    app.world_mut()
        .unwrap()
        .add_observer(|event: On<AssetReloaded>, mut seen: ResMut<Reloads>| {
            seen.0.push(*event.event())
        });
    app
}

fn primary(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}

fn load<T: Asset>(app: &mut App, key: AssetProductRef) -> Handle<T> {
    load_asset_product_sync(app.world_mut().unwrap(), key).unwrap()
}

fn get<T: Asset>(app: &App, h: Handle<T>) -> &T {
    app.world().resource::<Assets<T>>().get(h).unwrap()
}

fn reloaded<T: Asset>(app: &mut App, h: Handle<T>, version: u64) {
    super::update_until(
        app,
        Some(Duration::ZERO),
        Duration::from_secs(8),
        "missing AssetReloaded",
        |app| {
            app.world()
                .resource::<Reloads>()
                .0
                .iter()
                .any(|event| event.handle == h.id() && event.version.raw() == version)
        },
    );
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(h.id())
            .unwrap()
            .usable_version()
            .unwrap()
            .raw(),
        version
    );
}

fn rejected<T: Asset>(app: &mut App, h: Handle<T>) {
    let revision = app.world().resource::<Assets<T>>().slot_revision(h);
    super::update_until(
        app,
        Some(Duration::ZERO),
        Duration::from_secs(8),
        "missing reload failure",
        |app| {
            assert_eq!(
                app.world().resource::<Assets<T>>().slot_revision(h),
                revision
            );
            let state = app.world().resource::<AssetStates>().state(h.id()).unwrap();
            assert!(state.usable_version().is_some());
            matches!(state.load_state(), LoadState::Failed { .. })
        },
    );
}

#[test]
fn aseprite_json_and_png_publish_independently_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    let sheet = |ms| {
        serde_json::json!({"frames":[{"filename":"walk","frame":{"x":0,"y":0,"w":2,"h":2},"duration":ms}],
        "meta":{"image":"tiles.png","size":{"w":4,"h":2},"frameTags":[{"name":"walk","from":0,"to":0}]}}).to_string()
    };
    let name = "hero.aseprite.json";
    asset(root, name, SOURCE, ASEPRITE_IMPORTER, sheet(40));
    asset(root, "tiles.png", IMAGE, nara_asset::IMAGE_IMPORTER, png(7));
    let mut app = watch(root);
    let anim = load::<SpriteAnimationSet>(&mut app, primary(SOURCE));
    let image = load::<ImageAsset>(&mut app, primary(IMAGE));
    let duration = |app: &App| {
        get(app, anim).get("walk").unwrap().frames()[0]
            .duration()
            .as_millis()
    };
    assert_eq!(duration(&app), 40);
    write(root, name, sheet(80));
    reloaded(&mut app, anim, 2);
    assert_eq!(duration(&app), 80);
    write(root, "tiles.png", png(42));
    reloaded(&mut app, image, 2);
    reloaded(&mut app, anim, 3);
    assert_eq!(get(&app, image).pixels()[0], 42);
    write(root, name, "{");
    rejected(&mut app, anim);
    assert_eq!(duration(&app), 80);
    write(root, name, sheet(95));
    reloaded(&mut app, anim, 4);
    assert_eq!(duration(&app), 95);
}

#[test]
fn both_binary_aseprite_suffixes_replace_sheet_and_animation_atomically() {
    for name in ["hero.ase", "hero.aseprite"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("assets")).unwrap();
        let single = binary::file(
            32,
            vec![vec![
                binary::layer("base", 0, 0, 0),
                binary::cel(0, 0, 255, 0, &[1, 2, 3, 255]),
            ]],
        );
        asset(root, name, SOURCE, ASEPRITE_IMPORTER, &single);
        let mut app = watch(root);
        let anim = load::<SpriteAnimationSet>(&mut app, primary(SOURCE));
        let sheet = load::<ImageAsset>(
            &mut app,
            AssetProductRef::named(SOURCE.parse().unwrap(), "sheet").unwrap(),
        );
        let before = get(&app, sheet).content_hash();
        write(root, name, "partial");
        rejected(&mut app, anim);
        assert_eq!(get(&app, sheet).content_hash(), before);
        write(root, name, binary::animation());
        reloaded(&mut app, anim, 2);
        reloaded(&mut app, sheet, 2);
        assert_ne!(get(&app, sheet).content_hash(), before);
        assert_eq!(get(&app, anim).get("run").unwrap().frames().len(), 2);
    }
}

fn cells(app: &App, h: Handle<SceneAsset>) -> Vec<u16> {
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let cooked = CookedScene::parse(get(app, h).bytes()).unwrap();
    let prepared = cooked.prepare(&registry).unwrap();
    prepared
        .rows()
        .find_map(|row| {
            row.get::<TilemapSource>()
                .map(|source| source.cells.0.clone())
        })
        .unwrap()
}

#[test]
fn tiled_tsx_and_ldtk_external_level_invalidate_the_whole_bundle() {
    for ldtk in [false, true] {
        let dir = map_project(ldtk);
        let root = dir.path();
        let mut app = watch(root);
        let tiles = load::<TileSetAsset>(&mut app, primary(SOURCE));
        let layout = load::<SceneAsset>(&mut app, scene());
        let image = load::<ImageAsset>(&mut app, primary(IMAGE));
        let slot = app
            .world()
            .resource::<Assets<TileSetAsset>>()
            .slot_revision(tiles);
        assert!(get(&app, tiles).tiles[0].solid);
        assert_eq!(cells(&app, layout), [1, 0]);
        let companion = if ldtk { "level.ldtkl" } else { "ground.tsx" };
        write(root, companion, if ldtk { level(true) } else { tsx(false) });
        reloaded(&mut app, tiles, 2);
        reloaded(&mut app, layout, 2);
        assert_ne!(
            app.world()
                .resource::<Assets<TileSetAsset>>()
                .slot_revision(tiles),
            slot
        );
        let expected = if ldtk { [0, 1] } else { [1, 0] };
        assert_eq!(cells(&app, layout), expected);
        assert_eq!(get(&app, tiles).tiles[0].solid, ldtk);
        write(root, companion, "broken");
        rejected(&mut app, tiles);
        assert_eq!(cells(&app, layout), expected);
        assert_eq!(get(&app, tiles).tiles[0].solid, ldtk);
        write(root, companion, if ldtk { level(false) } else { tsx(true) });
        reloaded(&mut app, tiles, 3);
        reloaded(&mut app, layout, 3);
        assert!(get(&app, tiles).tiles[0].solid);
        assert_eq!(cells(&app, layout), [1, 0]);
        write(root, "tiles.png", png(71));
        reloaded(&mut app, image, 2);
        reloaded(&mut app, tiles, 4);
        reloaded(&mut app, layout, 4);
        assert_eq!(get(&app, image).pixels()[0], 71);
        if ldtk {
            let project = fs::read_to_string(root.join("assets/world.ldtk")).unwrap();
            write(root, "world.ldtk", project.replace("Solid", "One_Way"));
            reloaded(&mut app, tiles, 5);
            let tile = get(&app, tiles).tiles[0];
            assert!(tile.one_way && !tile.solid);
        } else {
            write(root, "stage.tmx", tmx(true));
            reloaded(&mut app, layout, 5);
            assert_eq!(cells(&app, layout), [0, 1]);
        }
    }
}

#[test]
fn tmj_updates_layout_and_one_way_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    let map = |one_way: bool| {
        serde_json::json!({"orientation":"orthogonal","width":2,"height":1,"tilewidth":2,"tileheight":2,
        "tilesets":[{"firstgid":1,"name":"ground","tilewidth":2,"tileheight":2,"columns":2,"tilecount":2,"image":"tiles.png",
        "tiles":[{"id":0,"properties":[{"name":"one_way","type":"bool","value":one_way}]}]}],
        "layers":[{"id":1,"name":"floor","type":"tilelayer","data":if one_way {[0,1]} else {[1,0]}}]})
    };
    asset(
        root,
        "map.tmj",
        SOURCE,
        nara_asset::TILED_IMPORTER,
        map(false).to_string(),
    );
    asset(root, "tiles.png", IMAGE, nara_asset::IMAGE_IMPORTER, png(7));
    let mut app = watch(root);
    let tiles = load::<TileSetAsset>(&mut app, primary(SOURCE));
    let layout = load::<SceneAsset>(&mut app, scene());
    let mut invalid = map(true);
    invalid["tilesets"][0]["tiles"][0]["properties"][0] =
        serde_json::json!({"name":"one_way","type":"int","value":1});
    write(root, "map.tmj", invalid.to_string());
    rejected(&mut app, tiles);
    assert_eq!(cells(&app, layout), [1, 0]);
    write(root, "map.tmj", map(true).to_string());
    reloaded(&mut app, tiles, 2);
    reloaded(&mut app, layout, 2);
    assert!(get(&app, tiles).tiles[0].one_way);
    assert_eq!(cells(&app, layout), [0, 1]);
}
