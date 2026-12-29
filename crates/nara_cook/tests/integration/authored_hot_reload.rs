use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_animation::{
    AnimationPlugin, PropertyAnimationClip, PropertyAnimationLoader,
    graph::{
        AnimParam, AnimationGraph, AnimationGraphAssetLoader, AnimationGraphPlayer, RootMotion3d,
    },
    timeline::TimelineLoader,
};
use nara_app::App;
use nara_asset::{
    ANIMATION_GRAPH_IMPORTER, Asset, AssetAppExt, AssetEventKind, AssetEvents, AssetLoader,
    AssetPlugin, AssetProductRef, AssetReloaded, AssetServer, AssetSourcePath, AssetStates,
    AssetVersion, Assets, Handle, IMAGE_IMPORTER, LoadState, PREFAB_IMPORTER,
    PROPERTY_ANIMATION_IMPORTER, RuntimeAssetMode, RuntimeAssetSource, SCENE_IMPORTER,
    SuffixClassification, classify_authoring_suffix, load_asset_sync,
    watch::ProjectImportWatchPlugin,
};
use nara_audio::AudioMixLoader;
use nara_content::{loc::LocalizationCatalogLoader, table::DataTableAssetLoader};
use nara_cook::preview::project_preview_importers;
use nara_core::{AssetId, Vec3};
use nara_ecs::{On, Res, ResMut, Resource};
use nara_scene::{
    PrefabAsset, PrefabAssetLoader, SceneAsset, SceneAssetLoader, spatial::Transform,
};

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const DEPENDENCY: &str = "0193a100-1111-7000-8000-000000000002";
const BRANCH: &str = "0193a100-1111-7000-8000-000000000003";
const ENTITY: &str = "0193a100-1111-7000-8000-000000000101";
const DORMANT: &str = "0193a100-1111-7000-8000-000000000004";
const CHILD: &str = "0193a100-1111-7000-8000-000000000102";
const CLIP: &str = include_str!("../fixtures/cell-breathe.anim.ron");

struct Project(tempfile::TempDir);

#[derive(Default, Resource)]
struct Reloads(Vec<AssetReloaded>);

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("assets")).unwrap();
        Self(root)
    }

    fn asset(&self, name: &str, id: &str, importer: &str, text: &str) -> PathBuf {
        let path = self.0.path().join("assets").join(name);
        fs::write(&path, text).unwrap();
        fs::write(
            path.with_file_name(format!("{name}.meta")),
            sidecar(id, importer),
        )
        .unwrap();
        path
    }

    fn app(&self) -> App {
        let registry = project_preview_importers(&Default::default()).unwrap();
        let source = RuntimeAssetSource::from_project_dir_with_importers(
            self.0.path(),
            "assets",
            registry,
            "test",
        )
        .unwrap();
        Self::app_with_source(source)
    }

    fn raw_app(&self) -> App {
        Self::app_with_source(
            RuntimeAssetSource::from_project_dir(self.0.path(), "assets").unwrap(),
        )
    }

    fn app_with_source(source: RuntimeAssetSource) -> App {
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.set_asset_source(source).unwrap();
        app.add_plugin(ProjectImportWatchPlugin).unwrap();
        app.register_asset_loader(PropertyAnimationLoader).unwrap();
        app.init_resource::<Reloads>().unwrap();
        app.world_mut().unwrap().add_observer(
            |reload: On<AssetReloaded>, states: Res<AssetStates>, mut reloads: ResMut<Reloads>| {
                let event = *reload.event();
                assert_eq!(
                    states.state(event.handle).unwrap().usable_version(),
                    Some(event.version)
                );
                reloads.0.push(event);
            },
        );
        app
    }
}

fn sidecar(id: &str, importer: &str) -> String {
    format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#)
}

fn atomic_save(path: &Path, bytes: impl AsRef<[u8]>) {
    let mut temp = tempfile::Builder::new()
        .prefix("edit-")
        .tempfile_in(path.parent().unwrap())
        .unwrap();
    temp.write_all(bytes.as_ref()).unwrap();
    temp.persist(path).unwrap();
}

fn load<T: Asset>(app: &mut App, id: &str) -> Handle<T> {
    load_asset_sync(app.world_mut().unwrap(), id.parse().unwrap()).unwrap()
}

fn resident<T: Asset>(app: &App, handle: Handle<T>) -> &T {
    app.world()
        .resource::<Assets<T>>()
        .get(handle)
        .expect("published asset disappeared")
}

fn version<T: Asset>(app: &App, handle: Handle<T>) -> u64 {
    app.world()
        .resource::<AssetStates>()
        .state(handle.id())
        .unwrap()
        .usable_version()
        .unwrap()
        .raw()
}

fn until(app: &mut App, predicate: impl Fn(&App) -> bool) {
    super::update_until(
        app,
        Some(Duration::ZERO),
        Duration::from_secs(8),
        "reload did not settle",
        predicate,
    );
}

fn failed<T: Asset>(app: &App, handle: Handle<T>) -> bool {
    let state = app
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .unwrap();
    if let LoadState::Failed { message } = state.load_state() {
        assert!(!message.is_empty());
        assert!(app.world().resource::<AssetEvents>().iter().any(|event| {
            event.id() == handle.id()
                && event.kind() == AssetEventKind::ReloadFailed
                && event.version() == state.usable_version().unwrap()
        }));
        true
    } else {
        false
    }
}

fn assert_published<T: Asset>(app: &App, handle: Handle<T>, revision: u64) {
    assert_eq!(version(app, handle), revision);
    assert!(app.world().resource::<AssetEvents>().iter().any(|event| {
        event.id() == handle.id()
            && event.kind() == AssetEventKind::Modified
            && event.version() == AssetVersion::from_raw(revision)
    }));
    let reloads = app.world().resource::<Reloads>();
    let event = reloads
        .0
        .iter()
        .find(|event| event.handle == handle.id() && event.version.raw() == revision)
        .unwrap();
    assert_eq!(
        event.reference,
        app.world()
            .resource::<nara_asset::AssetServer>()
            .product(handle.id())
            .unwrap()
    );
}

fn reload<L: AssetLoader, V: std::fmt::Debug + PartialEq>(
    project: Project,
    name: &str,
    magic: &[u8; 4],
    loader: L,
    document: impl Fn(usize) -> String,
    values: [V; 3],
    value: impl Fn(&L::Asset) -> V,
) {
    let source_path = AssetSourcePath::new(name).unwrap();
    let Some(SuffixClassification::Importer {
        importer,
        primary_kind,
        ..
    }) = classify_authoring_suffix(&source_path)
    else {
        panic!("No authoring importer for {name}");
    };
    let path = project.asset(name, ENTRY, importer, &document(0));
    let kind = loader.cooked_kind();
    assert_eq!(kind, primary_kind);
    let mut app = project.app();
    app.register_asset_loader(loader).unwrap();
    let handle = load::<L::Asset>(&mut app, ENTRY);
    let root = AssetProductRef::primary(ENTRY.parse().unwrap());
    let payload = app
        .world()
        .resource::<RuntimeAssetSource>()
        .backend()
        .read_product(root, kind)
        .unwrap();
    assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
    assert!(payload.bytes.starts_with(magic));
    assert_eq!(version(&app, handle), 1);
    assert_eq!(value(resident(&app, handle)), values[0]);

    atomic_save(&path, document(1));
    until(&mut app, |app| version(app, handle) > 1);
    assert_published(&app, handle, 2);
    assert_eq!(value(resident(&app, handle)), values[1]);

    fs::write(&path, "(").unwrap();
    until(&mut app, |app| {
        assert_eq!(value(resident(app, handle)), values[1]);
        assert_eq!(version(app, handle), 2);
        failed(app, handle)
    });

    fs::write(&path, document(2)).unwrap();
    until(&mut app, |app| version(app, handle) > 2);
    assert_published(&app, handle, 3);
    assert_eq!(value(resident(&app, handle)), values[2]);
}

fn document(kind: &str, name: &str) -> String {
    format!(r#"{kind}(version: 1, id: "{ENTRY}", entities: [(id: "{ENTITY}", name: "{name}")])"#)
}

const LABELS: [&str; 3] = ["alpha", "bravo", "charlie"];

fn name_in_bytes(bytes: &[u8]) -> &'static str {
    LABELS
        .into_iter()
        .find(|label| {
            bytes
                .windows(label.len())
                .any(|window| window == label.as_bytes())
        })
        .unwrap()
}

#[test]
fn scene_reloads_nscn_and_recovers_from_invalid_ron() {
    reload(
        Project::new(),
        "main.scene.ron",
        b"NSCN",
        SceneAssetLoader::default(),
        |index| document("Scene", LABELS[index]),
        LABELS,
        |asset| name_in_bytes(asset.bytes()),
    );
}

#[test]
fn scene_keeps_the_prior_revision_on_invalid_schema_and_missing_products() {
    let project = Project::new();
    let path = project.asset(
        "main.scene.ron",
        ENTRY,
        SCENE_IMPORTER,
        &document("Scene", "alpha"),
    );
    let mut app = project.app();
    app.register_asset_loader(SceneAssetLoader::default())
        .unwrap();
    let handle = load::<SceneAsset>(&mut app, ENTRY);

    fs::write(
        &path,
        format!(
            r#"Scene(version: 1, id: "{ENTRY}", entities: [(id: "{ENTITY}",
        components: {{"nara.Transform": (translation: "invalid")}})])"#
        ),
    )
    .unwrap();
    until(&mut app, |app| failed(app, handle));
    assert_eq!(version(&app, handle), 1);
    assert_eq!(name_in_bytes(resident(&app, handle).bytes()), "alpha");

    let scene = format!(
        r#"Scene(version: 1, id: "{ENTRY}",
        assets: {{"image": (id: "{DEPENDENCY}", hint: "actor.png")}},
        entities: [(id: "{ENTITY}", name: "bravo", components: {{
            "nara.SpriteSource": (size: (16.0, 16.0), image: "@image")
        }})])"#
    );
    atomic_save(&path, scene);
    until(&mut app, |app| {
        let states = app.world().resource::<AssetStates>();
        matches!(states.state(handle.id()).unwrap().load_state(), LoadState::Failed { message } if message.contains(DEPENDENCY))
            && failed(app, handle)
    });
    assert_eq!(version(&app, handle), 1);
    assert_eq!(name_in_bytes(resident(&app, handle).bytes()), "alpha");

    let image = project.0.path().join("assets/actor.png");
    atomic_save(&image, include_bytes!("../fixtures/courier.png"));
    atomic_save(
        &image.with_extension("png.meta"),
        sidecar(DEPENDENCY, IMAGE_IMPORTER),
    );
    until(&mut app, |app| version(app, handle) > 1);
    assert_published(&app, handle, 2);
    assert_eq!(name_in_bytes(resident(&app, handle).bytes()), "bravo");
}

#[test]
fn prefab_reloads_nprf_and_recovers_from_invalid_ron() {
    reload(
        Project::new(),
        "main.prefab.ron",
        b"NPRF",
        PrefabAssetLoader::default(),
        |index| document("Prefab", LABELS[index]),
        LABELS,
        |asset| name_in_bytes(asset.bytes()),
    );
}

fn graph(name: &str, clip: &str) -> String {
    format!(
        r#"AnimationGraph(parameters: [(name: "{name}", default: Bool(false))], root: Clip((clip: Asset("{clip}"))))"#
    )
}

#[test]
fn graph_reloads_nagr_and_recovers_from_invalid_ron() {
    let project = Project::new();
    project.asset(
        "walk.anim.ron",
        DEPENDENCY,
        PROPERTY_ANIMATION_IMPORTER,
        CLIP,
    );
    reload(
        project,
        "actor.animgraph.ron",
        b"NAGR",
        AnimationGraphAssetLoader,
        |index| graph(LABELS[index], DEPENDENCY),
        LABELS.map(str::to_owned),
        |asset| {
            assert_eq!(
                asset.clip_dependencies(),
                &[AssetProductRef::primary(DEPENDENCY.parse().unwrap())]
            );
            asset.parameters()[0].name.clone()
        },
    );
}

#[test]
fn timeline_reloads_ntml_and_recovers_from_invalid_ron() {
    reload(
        Project::new(),
        "intro.timeline.ron",
        b"NTML",
        TimelineLoader,
        |index| format!("(version: 1, duration: {}.0, tracks: [])", index + 1),
        [1.0, 2.0, 3.0],
        |asset| asset.duration(),
    );
}

#[test]
fn audio_mix_reloads_namx_and_recovers_from_invalid_ron() {
    let volume = [0.25, 0.5, 0.75];
    reload(
        Project::new(),
        "main.audiomix.ron",
        b"NAMX",
        AudioMixLoader,
        |index| {
            format!(
                r#"(version: 1, snapshots: {{"quiet": (buses: {{"master": (volume: Some({}))}})}})"#,
                volume[index]
            )
        },
        volume,
        |asset| {
            asset.snapshot("quiet").unwrap().buses["master"]
                .volume
                .unwrap()
        },
    );
}

#[test]
fn localization_reloads_nloc_and_recovers_from_invalid_ron() {
    let locales = ["en", "de", "fr"];
    reload(
        Project::new(),
        "main.loc.ron",
        b"NLOC",
        LocalizationCatalogLoader,
        |index| {
            format!(
                r#"(version: 1, locale: "{}", entries: {{"hello": Text("hello")}})"#,
                locales[index]
            )
        },
        locales.map(str::to_owned),
        |asset| asset.locale().as_str().to_owned(),
    );
}

#[test]
fn table_reloads_ntbl_and_recovers_from_invalid_ron() {
    reload(
        Project::new(),
        "main.table.ron",
        b"NTBL",
        DataTableAssetLoader,
        |index| {
            format!(
                r#"(version: 1, table_id: "items", primary_key: "id", columns: [(name: "id", kind: String)], rows: [{{"id": "{}"}}])"#,
                LABELS[index]
            )
        },
        LABELS.map(str::to_owned),
        |asset| {
            LABELS
                .into_iter()
                .find(|name| {
                    asset
                        .get(&nara_content::table::TableKey::String((*name).to_owned()))
                        .is_some()
                })
                .unwrap()
                .to_owned()
        },
    );
}

#[test]
fn missing_and_invalid_graph_clips_preserve_the_graph_until_the_link_recovers() {
    let project = Project::new();
    let clip = project.asset(
        "walk.anim.ron",
        DEPENDENCY,
        PROPERTY_ANIMATION_IMPORTER,
        CLIP,
    );
    let graph_path = project.asset(
        "actor.animgraph.ron",
        ENTRY,
        ANIMATION_GRAPH_IMPORTER,
        &graph("alpha", DEPENDENCY),
    );
    let mut app = project.app();
    app.register_asset_loader(AnimationGraphAssetLoader)
        .unwrap();
    let handle = load::<AnimationGraph>(&mut app, ENTRY);
    let clip_handle = load::<PropertyAnimationClip>(&mut app, DEPENDENCY);

    fs::write(&graph_path, graph("missing", BRANCH)).unwrap();
    until(&mut app, |app| failed(app, handle));
    assert_eq!(resident(&app, handle).parameters()[0].name, "alpha");
    assert_eq!(version(&app, handle), 1);

    atomic_save(&graph_path, graph("bravo", DEPENDENCY));
    until(&mut app, |app| version(app, handle) > 1);
    assert_published(&app, handle, 2);
    fs::write(&clip, "(").unwrap();
    until(&mut app, |app| failed(app, handle));
    assert_eq!(version(&app, handle), 2);
    assert_eq!(resident(&app, handle).parameters()[0].name, "bravo");

    atomic_save(&clip, CLIP.replace("1.22", "1.5"));
    until(&mut app, |app| {
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state()
            == &LoadState::Loaded
            && version(app, clip_handle) > 1
    });
    assert_published(&app, clip_handle, 2);
    assert_eq!(version(&app, handle), 2);
}

#[test]
fn raw_graph_keeps_the_prior_clip_and_recovers_a_first_failed_clip_on_one_save() {
    let project = Project::new();
    project.asset(
        "walk.anim.ron",
        DEPENDENCY,
        PROPERTY_ANIMATION_IMPORTER,
        CLIP,
    );
    let invalid_clip = project.asset("run.anim.ron", BRANCH, PROPERTY_ANIMATION_IMPORTER, "(");
    let graph_path = project.asset(
        "actor.animgraph.ron",
        ENTRY,
        ANIMATION_GRAPH_IMPORTER,
        &graph("alpha", DEPENDENCY),
    );
    let mut app = project.raw_app();
    app.add_plugin(AnimationPlugin).unwrap();
    let original = load::<PropertyAnimationClip>(&mut app, DEPENDENCY);
    let handle = load::<AnimationGraph>(&mut app, ENTRY);
    let player = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(Duration::from_millis(100)).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(player)
            .unwrap()
            .error()
            .is_none()
    );

    let branch = BRANCH.parse::<AssetId>().unwrap();
    assert!(load_asset_sync::<PropertyAnimationClip>(app.world_mut().unwrap(), branch).is_err());
    let failed_clip = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(AssetProductRef::primary(branch))
        .unwrap();
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .state(failed_clip.id())
            .unwrap()
            .load_state(),
        LoadState::Failed { .. }
    ));
    assert!(
        app.world()
            .resource::<Assets<PropertyAnimationClip>>()
            .get(failed_clip)
            .is_none()
    );

    atomic_save(&graph_path, graph("bravo", BRANCH));
    until(&mut app, |app| failed(app, handle));
    assert_eq!(version(&app, handle), 1);
    assert_eq!(
        resident(&app, handle).clip_dependencies(),
        &[AssetProductRef::primary(DEPENDENCY.parse().unwrap())]
    );
    app.step_fixed(Duration::from_millis(100)).unwrap();
    assert_eq!(version(&app, original), 1);
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(player)
            .unwrap()
            .error()
            .is_some()
    );

    atomic_save(&invalid_clip, CLIP.replace("1.22", "1.5"));
    until(&mut app, |app| {
        version(app, handle) == 2
            && app
                .world()
                .resource::<AssetStates>()
                .state(failed_clip.id())
                .unwrap()
                .load_state()
                == &LoadState::Loaded
    });
    assert_eq!(version(&app, failed_clip), 1);
    assert_eq!(
        resident(&app, handle).clip_dependencies(),
        &[AssetProductRef::primary(branch)]
    );
    app.step_fixed(Duration::from_millis(100)).unwrap();
    assert!(
        app.world()
            .get::<AnimationGraphPlayer>(player)
            .unwrap()
            .error()
            .is_none()
    );
    assert_published(&app, handle, 2);
}

fn motion_clip(distance: f32) -> String {
    format!(
        r#"(duration_ns: 1000000000, mode: Loop, tracks: [
      (component: "nara.Transform", path: "translation", keyframes: [
        (time_ns: 0, value: Vec3((0.0, 0.0, 0.0))),
        (time_ns: 1000000000, value: Vec3(({distance:?}, 0.0, 0.0))),
      ]),
    ])"#
    )
}

fn transition_graph() -> String {
    format!(
        r#"AnimationGraph(parameters: [(name: "go", default: Bool(false))],
      root: StateMachine((initial: 0, states: [
        (name: "first", node: Clip((clip: Asset("{DEPENDENCY}")))),
        (name: "second", node: Clip((clip: Asset("{BRANCH}")))),
        (name: "dormant", node: Clip((clip: Asset("{DORMANT}")))),
      ], transitions: [(from: State(0), to: 1, conditions: [Bool(parameter: "go", value: true)], crossfade_ns: 500000000)])))"#
    )
}

#[test]
fn editing_a_dormant_clip_preserves_a_live_crossfade_clock_and_root_motion() {
    let setup = || {
        let project = Project::new();
        project.asset(
            "first.anim.ron",
            DEPENDENCY,
            PROPERTY_ANIMATION_IMPORTER,
            &motion_clip(1.0),
        );
        project.asset(
            "second.anim.ron",
            BRANCH,
            PROPERTY_ANIMATION_IMPORTER,
            &motion_clip(3.0),
        );
        let dormant_path = project.asset(
            "dormant.anim.ron",
            DORMANT,
            PROPERTY_ANIMATION_IMPORTER,
            &motion_clip(2.0),
        );
        project.asset(
            "actor.animgraph.ron",
            ENTRY,
            ANIMATION_GRAPH_IMPORTER,
            &transition_graph(),
        );
        let mut app = project.app();
        app.add_plugin(AnimationPlugin).unwrap();
        load::<PropertyAnimationClip>(&mut app, DEPENDENCY);
        load::<PropertyAnimationClip>(&mut app, BRANCH);
        let clip = load::<PropertyAnimationClip>(&mut app, DORMANT);
        let graph = load::<AnimationGraph>(&mut app, ENTRY);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::IDENTITY,
                AnimationGraphPlayer::new(graph),
                RootMotion3d::default(),
            ))
            .id();
        app.step_fixed(Duration::from_millis(100)).unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .set_parameter("go", AnimParam::Bool(true))
            .unwrap();
        app.step_fixed(Duration::from_millis(150)).unwrap();
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        assert_eq!(player.current_state(), Some("second"));
        assert_eq!(player.state_elapsed(), Some(Duration::from_millis(150)));
        assert!(player.error().is_none());
        (project, app, graph, clip, entity, dormant_path)
    };
    let (_project, mut app, graph, clip, entity, dormant_path) = setup();
    let (_control, mut control, _, _, control_entity, _) = setup();
    let slot = app
        .world()
        .resource::<Assets<AnimationGraph>>()
        .slot_revision(graph);
    atomic_save(&dormant_path, motion_clip(9.0));
    until(&mut app, |app| version(app, clip) == 2);
    assert_eq!(version(&app, graph), 1);
    assert_eq!(
        app.world()
            .resource::<Assets<AnimationGraph>>()
            .slot_revision(graph),
        slot
    );
    for _ in 0..4 {
        app.step_fixed(Duration::from_millis(100)).unwrap();
        control.step_fixed(Duration::from_millis(100)).unwrap();
        let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
        let expected = control
            .world()
            .get::<AnimationGraphPlayer>(control_entity)
            .unwrap();
        assert!(player.error().is_none());
        assert_eq!(player.current_state(), expected.current_state());
        assert_eq!(player.state_elapsed(), expected.state_elapsed());
        let delta = app.world().get::<RootMotion3d>(entity).unwrap().delta();
        let expected_delta = control
            .world()
            .get::<RootMotion3d>(control_entity)
            .unwrap()
            .delta();
        assert!(
            delta
                .translation
                .abs_diff_eq(expected_delta.translation, 1e-5)
        );
        assert!(delta.translation.x > 0.0 && delta.translation.x <= 0.3 + 1e-5);
        assert!(delta.rotation.abs_diff_eq(expected_delta.rotation, 1e-5));
        assert!(
            app.world()
                .get::<Transform>(entity)
                .unwrap()
                .translation
                .abs_diff_eq(Vec3::ZERO, 1e-5)
        );
    }
    assert_eq!(
        app.world()
            .get::<AnimationGraphPlayer>(entity)
            .unwrap()
            .state_elapsed(),
        Some(Duration::from_millis(550))
    );
}

#[test]
fn prefab_and_sidecar_changes_cascade_to_nested_prefab_and_scene() {
    let project = Project::new();
    let leaf = |name| {
        format!(
            r#"Prefab(version: 1, id: "{DEPENDENCY}", entities: [
        (id: "{ENTITY}", name: "root"), (id: "{CHILD}", parent: Some("{ENTITY}"), name: "{name}")])"#
        )
    };
    let path = project.asset(
        "leaf.prefab.ron",
        DEPENDENCY,
        PREFAB_IMPORTER,
        &leaf("alpha"),
    );
    project.asset(
        "branch.prefab.ron",
        BRANCH,
        PREFAB_IMPORTER,
        &format!(
            r#"Prefab(version: 1, id: "{BRANCH}",
        assets: {{"leaf": (id: "{DEPENDENCY}", hint: "leaf.prefab.ron")}}, entities: [
            (id: "{ENTITY}", name: "branch"),
            (id: "{CHILD}", parent: Some("{ENTITY}"), name: "Leaf mount", prefab: "@leaf")])"#
        ),
    );
    project.asset("main.scene.ron", ENTRY, SCENE_IMPORTER, &format!(r#"Scene(version: 1, id: "{ENTRY}",
        assets: {{"branch": (id: "{BRANCH}", hint: "branch.prefab.ron")}}, entities: [(id: "{ENTITY}", name: "Branch mount", prefab: "@branch")])"#));
    let mut app = project.app();
    app.register_asset_loader(SceneAssetLoader::default())
        .unwrap();
    app.register_asset_loader(PrefabAssetLoader::default())
        .unwrap();
    let scene = load::<SceneAsset>(&mut app, ENTRY);
    let branch = load::<PrefabAsset>(&mut app, BRANCH);
    let leaf_handle = load::<PrefabAsset>(&mut app, DEPENDENCY);
    assert_eq!(name_in_bytes(resident(&app, scene).bytes()), "alpha");

    atomic_save(&path, leaf("bravo"));
    until(&mut app, |app| {
        version(app, scene) == 2 && version(app, branch) == 2 && version(app, leaf_handle) == 2
    });
    assert_published(&app, scene, 2);
    assert_published(&app, branch, 2);
    assert_eq!(name_in_bytes(resident(&app, scene).bytes()), "bravo");
    assert_eq!(name_in_bytes(resident(&app, branch).bytes()), "bravo");

    let meta = path.with_file_name("leaf.prefab.ron.meta");
    let edited_meta = format!(
        "// Revised import metadata\n{}",
        sidecar(DEPENDENCY, PREFAB_IMPORTER)
    );
    atomic_save(&meta, &edited_meta);
    until(&mut app, |app| {
        version(app, scene) == 3 && version(app, branch) == 3
    });
    assert_published(&app, scene, 3);
    assert_published(&app, branch, 3);
    atomic_save(&meta, sidecar(DEPENDENCY, "nara.raw"));
    until(&mut app, |app| failed(app, scene) && failed(app, branch));
    assert_eq!(version(&app, scene), 3);
    assert_eq!(version(&app, branch), 3);
    assert_eq!(name_in_bytes(resident(&app, scene).bytes()), "bravo");
    assert_eq!(name_in_bytes(resident(&app, branch).bytes()), "bravo");

    atomic_save(&meta, edited_meta);
    until(&mut app, |app| {
        version(app, scene) == 4 && version(app, branch) == 4
    });
    assert_published(&app, scene, 4);
    assert_published(&app, branch, 4);
    let source_id: AssetId = app
        .world()
        .resource::<RuntimeAssetSource>()
        .backend()
        .resolve_path(&nara_asset::AssetPath::new("leaf.prefab.ron").unwrap())
        .unwrap();
    assert_eq!(source_id, DEPENDENCY.parse().unwrap());
}

#[test]
fn compute_wgsl_reloads_ncsp_and_recovers_from_invalid_source() {
    reload(
        Project::new(),
        "step.compute.wgsl",
        b"NCSP",
        nara_render_frame::shader::ComputeShaderLoader,
        |index| format!("@compute @workgroup_size({}) fn step() {{}}", index + 1),
        [1, 2, 3],
        |asset| asset.primary_entry().workgroup_size[0],
    );
}

#[test]
fn compute_project_reload_retains_last_good_on_module_and_entry_errors() {
    use nara_render_frame::{
        RenderPlugin,
        shader::{ComputeShaderAsset, ShaderAssetFailure},
    };

    let project = Project::new();
    let source = r"import package::tuning::value;
        @group(0) @binding(0) var<storage,read_write> data: array<u32>;
        @compute @workgroup_size(8) fn step() { data[0] = value(); }";
    let module = "fn value() -> u32 { return 10u; }";
    let entry = project.asset(
        "step.compute.wesl",
        ENTRY,
        nara_asset::COMPUTE_SHADER_IMPORTER,
        source,
    );
    let library = project.asset(
        "tuning.wesl",
        DEPENDENCY,
        nara_asset::SHADER_LIB_IMPORTER,
        module,
    );
    let mut app = project.app();
    app.add_plugin(RenderPlugin::default()).unwrap();
    let handle = load::<ComputeShaderAsset>(&mut app, ENTRY);
    for (file, text, invalid) in [
        (&library, module.replace("10u", "20u"), false),
        (&library, "fn broken(".to_owned(), true),
        (&library, module.to_owned(), false),
        (&entry, "@fragment fn other() {}".to_owned(), true),
        (&entry, source.replace("size(8)", "size(4)"), false),
    ] {
        let good = resident(&app, handle).content_hash();
        let revision = version(&app, handle);
        atomic_save(file, text);
        if invalid {
            until(&mut app, |app| failed(app, handle));
            let error = ShaderAssetFailure::for_handle(app.world(), handle).unwrap();
            assert_eq!(error.usable_version, Some(AssetVersion::from_raw(revision)));
            assert_eq!(resident(&app, handle).content_hash(), good);
        } else {
            until(&mut app, |app| version(app, handle) > revision);
            assert_published(&app, handle, revision + 1);
            assert_ne!(resident(&app, handle).content_hash(), good);
        }
    }
    assert_eq!(
        resident(&app, handle).primary_entry().workgroup_size,
        [4, 1, 1]
    );
}
