#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use nara_app::{App, SimClock};
use nara_asset::{
    AssetAppExt, AssetId, AssetMeta, AssetPlugin, AssetReloaded, AssetServer, AssetStates, Assets,
    CookedSpine2d, Handle, LoadState, NpakEntryKind, RuntimeAssetSource, TextureRef,
    cooked::NpakArchive,
    image::{ImageAsset, ImagePlugin, encode_rgba8_png},
    load_asset_sync,
    watch::ProjectImportWatchPlugin,
};
use nara_cook::{
    delivery::{cook_project, verify_bake_archive},
    preview::project_preview_importers,
    process::ProjectTrust,
};
use nara_ecs::{On, ResMut, Resource};
use nara_render_data::{AlphaEncoding2d, DynamicMesh2d};
use nara_spine2d::{LoadLimits, Spine2dPlugin, SpineAsset, SpinePlayer};
use std::{
    fs,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

const JSON: &str = r#"{
    "skeleton":{"spine":"4.3.00"},
    "bones":[{"name":"root"},{"name":"tip","parent":"root","x":3}],
    "slots":[{"name":"face","bone":"tip","attachment":"ink"}],
    "skins":[{"name":"default","attachments":{"face":{"ink":{"width":4,"height":4}}}}],
    "animations":{"slide":{"bones":{"root":{"translate":[{}, {"time":1,"x":8}]}}}}
}"#;
const ATLAS: &str = "sheets/ink.png\nsize: 4,4\npma: false\nink\nbounds: 0,0,4,4\n";

fn source(json: &str, binary: bool) -> Vec<u8> {
    if binary {
        SpineAsset::cook_json_to_skel(json, LoadLimits::default(), Default::default()).unwrap()
    } else {
        json.as_bytes().to_vec()
    }
}

fn png(value: u8) -> Vec<u8> {
    encode_rgba8_png(4, 4, &[value; 64]).unwrap()
}

fn atomic_save(path: &Path, bytes: impl AsRef<[u8]>) {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    file.write_all(bytes.as_ref()).unwrap();
    file.persist(path).unwrap();
}

fn until(app: &mut App, stage: &str, ready: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if ready(app) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{stage}: {:?}",
            app.world().resource::<AssetStates>()
        );
        std::thread::park_timeout(Duration::from_millis(5));
    }
}

fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='Hero'\nversion='0.1.0'\n[delivery]\n",
    )
    .unwrap();
    fs::create_dir_all(root.path().join("assets/rig/sheets")).unwrap();
    fs::write(root.path().join("assets/rig/sheets/ink.png"), png(255)).unwrap();
    fs::write(root.path().join("assets/rig/hero.atlas"), ATLAS).unwrap();
    root
}

fn id(path: &Path) -> AssetId {
    AssetMeta::from_ron(fs::read_to_string(path).unwrap())
        .unwrap()
        .id()
}

fn cook(root: &Path, entry: &str) -> CookedSpine2d {
    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    verify_bake_archive(root, &root.join("assets")).unwrap();
    let pack = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let key = id(&root.join(format!("assets/{entry}.meta")));
    let bytes = pack.read_kind(key, NpakEntryKind::Spine2d).unwrap();
    assert!(bytes.starts_with(b"NSPN\x01\x00"));
    let cooked = CookedSpine2d::decode_cooked(&bytes).unwrap();
    for page in &cooked.pages {
        for image in page.images() {
            pack.read_kind(image, NpakEntryKind::Image).unwrap();
        }
    }
    cooked
}

#[derive(Default, Resource)]
struct Reloads(Vec<AssetReloaded>);

fn exercise(binary: bool) {
    let root = project();
    let rig = root.path().join("assets/rig");
    let name = if binary {
        "hero.skel"
    } else {
        "hero.spine.json"
    };
    let path = rig.join(name);
    let original = source(JSON, binary);
    fs::write(&path, &original).unwrap();
    if !binary {
        fs::write(rig.join("sheets/ink_normal.png"), png(128)).unwrap();
    }
    let cooked = cook(root.path(), &format!("rig/{name}"));
    assert_eq!(cooked.atlas_text, ATLAS);
    assert_eq!(cooked.skel_bytes, source(JSON, true));
    let page = &cooked.pages[0];
    assert_eq!(page.texture, id(&rig.join("sheets/ink.png.meta")));
    assert_eq!(
        page.normal_map,
        (!binary).then(|| id(&rig.join("sheets/ink_normal.png.meta")))
    );
    let mount = RuntimeAssetSource::from_project_dir_with_importers(
        root.path(),
        "assets",
        project_preview_importers(&Default::default()).unwrap(),
        "test",
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(mount).unwrap();
    app.add_plugin(ImagePlugin).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    app.add_plugin(Spine2dPlugin).unwrap();
    app.init_resource::<Reloads>().unwrap();
    let world = app.world_mut().unwrap();
    world.add_observer(|event: On<AssetReloaded>, mut reloads: ResMut<Reloads>| {
        reloads.0.push(*event.event())
    });
    let handle: Handle<SpineAsset> =
        load_asset_sync(world, id(&rig.join(format!("{name}.meta")))).unwrap();
    let asset = world
        .resource::<Assets<SpineAsset>>()
        .get(handle)
        .unwrap()
        .clone();
    let mut player = SpinePlayer::new(asset, SimClock::Virtual).with_source_handle(handle);
    player.set_animation(0, "slide", true);
    let entity = world.spawn(player).id();
    let revision = |app: &App| {
        app.world()
            .resource::<Assets<SpineAsset>>()
            .slot_revision(handle)
    };
    let start = revision(&app);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let draw = &app.world().get::<DynamicMesh2d>(entity).unwrap().draws[0];
    let TextureRef::Image(slot) = &draw.texture else {
        panic!("expected image")
    };
    let image = slot.handle_ref().unwrap();
    let normal = draw
        .normal_texture
        .as_ref()
        .map(|slot| slot.handle_ref().unwrap());
    assert_eq!(normal.is_some(), !binary);
    until(&mut app, "page publication", |app| {
        let images = app.world().resource::<Assets<ImageAsset>>();
        images.contains(image) && normal.is_none_or(|handle| images.contains(handle))
    });
    let assert_pose = |app: &App, x: f32| {
        let player = app.world().get::<SpinePlayer>(entity).unwrap();
        let state = player.state();
        let entry = state.track(0).unwrap().entry(state).unwrap();
        assert!(entry.looped());
        assert_eq!(entry.animation().name(), "slide");
        assert!((entry.track_time() - 0.1).abs() < 1e-5);
        assert!((player.skeleton().bones()[1].world_x() - x - 0.8).abs() < 1e-5);
    };
    assert_pose(&app, 3.);
    let edit = |x| source(&JSON.replace("\"x\":3", &format!("\"x\":{x}")), binary);
    atomic_save(&path, edit(5));
    until(&mut app, "source edit", |app| revision(app) != start);
    assert_pose(&app, 5.);
    assert!(
        app.world()
            .resource::<Reloads>()
            .0
            .iter()
            .any(|event| event.handle == handle.id() && event.version.raw() == 2)
    );
    let before = revision(&app);
    atomic_save(&rig.join("hero.atlas"), ATLAS.replace("false", "true"));
    until(&mut app, "atlas edit", |app| revision(app) != before);
    assert_eq!(
        app.world().get::<DynamicMesh2d>(entity).unwrap().draws[0].alpha_encoding,
        AlphaEncoding2d::Premultiplied
    );
    assert_pose(&app, 5.);
    let before = revision(&app);
    atomic_save(&path, b"{");
    until(&mut app, "invalid export", |app| {
        matches!(
            app.world()
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .load_state(),
            LoadState::Failed { .. }
        )
    });
    assert_eq!(revision(&app), before);
    assert_pose(&app, 5.);
    atomic_save(&path, edit(7));
    until(&mut app, "recovery", |app| revision(app) != before);
    assert_pose(&app, 7.);
    for (name, slot) in std::iter::once(("ink", image)).chain(normal.map(|id| ("ink_normal", id))) {
        let before = revision(&app);
        let old = app
            .world()
            .resource::<Assets<ImageAsset>>()
            .slot_revision(slot);
        atomic_save(&rig.join(format!("sheets/{name}.png")), png(64));
        until(&mut app, "image edit", |app| {
            revision(app) != before
                && app
                    .world()
                    .resource::<Assets<ImageAsset>>()
                    .slot_revision(slot)
                    != old
        });
        let draw = &app.world().get::<DynamicMesh2d>(entity).unwrap().draws[0];
        assert_eq!(draw.texture, TextureRef::handle(image));
        assert_eq!(
            draw.normal_texture
                .as_ref()
                .and_then(|slot| slot.handle_ref()),
            normal
        );
        assert_pose(&app, 7.);
    }
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle(nara_asset::AssetProductRef::primary(page.texture)),
        Some(image)
    );
}

#[test]
fn json_and_companions_reload_in_place() {
    exercise(false);
}
#[test]
fn binary_passthrough_and_reload_without_normal() {
    exercise(true);
}

#[test]
fn explicit_atlas_and_normal_are_scoped_and_required() {
    let root = project();
    let assets = root.path().join("assets");
    fs::write(assets.join("alt.spine.json"), JSON).unwrap();
    fs::write(assets.join("alt.spine.json.meta"),r#"(id:"0193a100-1111-7000-8000-000000000010", importer:"nara.spine2d", settings:(atlas:Some("rig/hero.atlas"), normal_maps:{"sheets/ink.png":"other.png"}))"#).unwrap();
    fs::write(
        assets.join("rig/hero.atlas"),
        ATLAS.replace("size: 4,4\n", ""),
    )
    .unwrap();
    fs::write(assets.join("rig/other.png"), png(128)).unwrap();
    let cooked = cook(root.path(), "alt.spine.json");
    let page = &cooked.pages[0];
    assert_eq!((page.width, page.height), (4, 4));
    assert_eq!(
        page.normal_map,
        Some(id(&assets.join("rig/other.png.meta")))
    );
    fs::remove_file(assets.join("rig/other.png")).unwrap();
    assert!(cook_project(root.path(), ProjectTrust::Untrusted, || false, |_| {}).is_err());
}
