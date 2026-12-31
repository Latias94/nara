use std::{
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::{App, CoreStage};
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetEventKind, AssetEvents,
    AssetLoadContext, AssetLoadSet, AssetLoader, AssetPlugin, AssetProductRef, AssetRef,
    AssetServer, AssetSourcePath, AssetStates, Assets, ImportedProductId, RuntimeAssetMode,
    RuntimeAssetSource,
    cooked::{
        NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak, encode_npak_with_paths,
    },
    load_asset_sync, reload_asset_product_sync,
    source::{MemoryAssetSource, asset_id_path, asset_product_path},
};
use nara_core::AssetId;
use nara_ecs::{
    ChildOf, Component, IntoScheduleConfigs, Messages, ResMut, Resource, World,
    bevy_ecs::lifecycle::HookContext, bevy_ecs::world::DeferredWorld,
};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, Schema};
use nara_scene::{
    LiveEntityAddress, Name, PrefabAsset, RegisterSceneComponent, SceneAsset, SceneDependencyKinds,
    SceneError, SceneEvent, SceneInstanceId, SceneLoadProgress, SceneLoadState, SceneManager,
    SceneMember, ScenePlugin, ScenePreloadId, SceneRegistry, SceneSpawnOptions, SceneUpdateSet,
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    components::{Mesh3d, SceneAssetLinks},
    cook::{cook_flattened_scene, cook_scene},
    cooked::{CookedSceneError, UnknownComponentPolicy},
    load_scene_path, register_scene_dependency_kinds, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};

const FIRST: &str = "0193f100-2222-7000-8000-000000000011";
const SECOND: &str = "0193f100-2222-7000-8000-000000000012";
const IMAGE: &str = "0193f100-2222-7000-8000-000000000013";
const MISSING: &str = "0193f100-2222-7000-8000-000000000014";
const PREFAB: &str = "0193f100-2222-7000-8000-000000000015";

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "fixture.Sector", version = 1)]
struct Sector {
    number: u32,
}

struct ImageBytes;

impl AssetLoader for ImageBytes {
    type Asset = Vec<u8>;
    type Error = Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Image)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Infallible> {
        Ok(bytes.to_vec())
    }
}

fn app(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<Sector>().unwrap();
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(ImageBytes).unwrap();
    app
}

fn schemas() -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components([Sector::type_schema().unwrap()]).unwrap()
}

#[test]
fn registering_scene_messages_twice_ages_them_once_per_frame() {
    let first = FIRST.parse().unwrap();
    let mut app = app(pack(false));
    app.add_message::<SceneEvent>().unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), first).unwrap();
    let mut cursor = app.world().resource::<Messages<SceneEvent>>().get_cursor();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Ready {
            instance,
            scene_id: first
        }]
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<Messages<SceneEvent>>().is_empty());
}

#[test]
fn headless_scene_uses_registered_dependency_validation() {
    let reference = IMAGE.parse().unwrap();
    let mut document = document(2, None);
    document.entities[0]
        .set(&SpriteSource {
            material: Some(reference),
            ..Default::default()
        })
        .unwrap();
    document.entities[0]
        .set(&Mesh3d::product(AssetProductRef::primary(reference)))
        .unwrap();
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let bytes = cook_flattened_scene(&document, &schemas()).unwrap().bytes;
    let mut memory = MemoryAssetSource::new();
    memory.insert(&asset_id_path(reference), b"asset").unwrap();
    memory.insert(&asset_id_path(first), bytes.clone()).unwrap();
    memory.insert(&asset_id_path(second), bytes).unwrap();
    let mut app = app(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        memory,
        [
            (reference, NpakEntryKind::Image),
            (first, NpakEntryKind::Scene),
            (second, NpakEntryKind::Scene),
        ],
    ));
    let main = switch_scene_sync(app.world_mut().unwrap(), first).unwrap();

    nara_scene::register_scene_dependency_validator::<Sector>(&mut app, |_, _, sector| {
        if sector.number == 2 {
            Err("sector is closed".into())
        } else {
            Ok(())
        }
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    assert!(matches!(
        switch_scene_sync(world, second),
        Err(SceneError::DependencyValidationFailed { scene_id, message })
            if scene_id == second && message == "sector is closed"
    ));
    assert_eq!(world.resource::<SceneManager>().main_instance(), Some(main));
}

#[test]
fn scene_and_3d_spatial_apps_leave_tilemaps_unresolved() {
    use nara_core::Vec2;
    use nara_reflect::PackedU16;
    use nara_scene::{TilemapAsset, components::TilemapSource, spatial::SpatialPlugin};

    for spatial_3d in [false, true] {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        if spatial_3d {
            app.add_plugin(SpatialPlugin).unwrap();
        }
        let entity = app
            .world_mut()
            .unwrap()
            .spawn(TilemapSource {
                projection: Default::default(),
                tileset: AssetProductRef::primary(IMAGE.parse().unwrap()),
                tile_size: Vec2::ONE,
                width: 1,
                height: 1,
                origin_x: 0,
                origin_y: 0,
                layer: 0,
                cells: PackedU16(vec![0]),
            })
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().get::<TilemapAsset>(entity).is_none());
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(app.world().get::<TilemapAsset>(entity).is_none());
    }
}

#[test]
fn preview_spawns_known_columns_and_preserves_hierarchy_when_skipping_game_components() {
    let source = pack(true);
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.set_asset_source(source).unwrap();
    let scene_id = FIRST.parse().unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SceneAsset>(world, scene_id).unwrap();
    let asset = world
        .resource::<Assets<SceneAsset>>()
        .get(handle)
        .unwrap()
        .clone();
    assert!(matches!(
        switch_scene_asset_sync(world, scene_id, &asset),
        Err(SceneError::Cooked(CookedSceneError::MissingSchema { .. }))
    ));

    let outcome = switch_scene_asset_sync_with_options(
        world,
        scene_id,
        &asset,
        SceneSpawnOptions {
            unknown_components: UnknownComponentPolicy::Skip,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.skipped_components.len(), 1);
    assert_eq!(outcome.skipped_components[0].row_count, 1);
    assert!(outcome.skipped_dependencies.is_empty());
    let entities = world
        .resource::<SceneManager>()
        .entities(outcome.instance)
        .unwrap();
    let [parent, child] = entities
        .values()
        .copied()
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert!(world.get::<SpriteSource>(parent).is_some());
    assert!(world.get::<Sector>(parent).is_none());
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), parent);
}

fn document(number: u32, image: Option<AssetId>) -> SceneDocument {
    let mut scene = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
    let root = "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap();
    let mut sector = SceneEntity::new(root, "Sector");
    sector.set(&Sector { number }).unwrap();
    sector
        .set(&SpriteSource {
            image: image.map(AssetProductRef::primary),
            ..Default::default()
        })
        .unwrap();
    let mut child = SceneEntity::new(
        "4f99b200-2a5e-4872-8d3d-000000000002".parse().unwrap(),
        "Child",
    );
    child.parent = Some(root);
    scene.entities.extend([sector, child]);
    scene
}

#[test]
fn scene_paths_activate_from_an_archive_index() {
    let path = AssetSourcePath::new("levels/first.scene.ron").unwrap();
    let scene_id = FIRST.parse().unwrap();
    let scene = cook_scene(&document(1, None), &schemas(), |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let entry = NpakInput::new(
        scene_id,
        NpakEntryKind::Scene,
        &scene.bytes,
        NpakCompression::None,
    );
    let bytes = encode_npak_with_paths(&[entry], &[(&path, scene_id)]).unwrap();
    let mut app = app(RuntimeAssetSource::from_npak_bytes(bytes).unwrap());
    let world = app.world_mut().unwrap();
    let main = switch_scene_path_sync(world, path.as_str()).unwrap();
    assert!(matches!(
        switch_scene_path_sync(world, "missing.scene.ron"),
        Err(SceneError::UnknownPath(_))
    ));
    assert!(matches!(
        switch_scene_path_sync(world, "../invalid.scene.ron"),
        Err(SceneError::InvalidPath(_))
    ));
    assert_eq!(world.resource::<SceneManager>().main_instance(), Some(main));
    let additive = load_scene_path(world, path.as_str()).unwrap();
    assert_eq!(settle(&mut app, additive), SceneLoadState::Ready);
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(main)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn scene_paths_switch_between_authored_scenes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir_all(root.join("content/levels")).unwrap();
    for (path, asset, number) in [
        ("levels/first.scene.ron", FIRST, 1),
        ("second.scene.ron", SECOND, 2),
    ] {
        let path = root.join("content").join(path);
        std::fs::write(
            &path,
            document(number, None)
                .to_ron_with(schemas().components())
                .unwrap(),
        )
        .unwrap();
        std::fs::write(
            path.with_extension("ron.meta"),
            format!(r#"AssetMeta(id: "{asset}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
    }
    let mut app = app(RuntimeAssetSource::from_project_dir(root, "content").unwrap());
    let world = app.world_mut().unwrap();
    let first = switch_scene_path_sync(world, "levels/first.scene.ron").unwrap();
    let second = switch_scene_path(world, "second.scene.ron").unwrap();
    assert_eq!(settle(&mut app, second), SceneLoadState::Ready);
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(second));
    assert!(manager.state(first).is_none());
    let root = *manager.entities(second).unwrap().values().next().unwrap();
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 2 }));
}

fn pack(include_image: bool) -> RuntimeAssetSource {
    let first = cook_scene(&document(1, None), &schemas(), |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap()
    .bytes;
    let second = cook_scene(
        &document(2, Some(IMAGE.parse().unwrap())),
        &schemas(),
        |_| Err::<SceneDocument, _>("unexpected prefab"),
    )
    .unwrap()
    .bytes;
    let mut entries = vec![
        NpakInput::new(
            FIRST.parse().unwrap(),
            NpakEntryKind::Scene,
            &first,
            NpakCompression::None,
        ),
        NpakInput::new(
            SECOND.parse().unwrap(),
            NpakEntryKind::Scene,
            &second,
            NpakCompression::None,
        ),
    ];
    if include_image {
        entries.push(NpakInput::new(
            IMAGE.parse().unwrap(),
            NpakEntryKind::Image,
            b"pixel",
            NpakCompression::None,
        ));
    }
    let archive = NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap();
    RuntimeAssetSource::from_npak_archive(Arc::new(archive))
}

fn settle(app: &mut App, instance: SceneInstanceId) -> SceneLoadState {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let state = app
            .world()
            .resource::<SceneManager>()
            .state(instance)
            .unwrap();
        if matches!(state, SceneLoadState::Ready | SceneLoadState::Failed(_)) {
            return state.clone();
        }
        assert!(Instant::now() < deadline, "scene did not settle");
        std::thread::yield_now();
    }
}

fn settle_preload(app: &mut App, preload: ScenePreloadId) -> SceneLoadProgress {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let progress = app
            .world()
            .resource::<SceneManager>()
            .preload_progress(preload)
            .unwrap();
        if matches!(
            progress,
            SceneLoadProgress::Ready | SceneLoadProgress::Stale | SceneLoadProgress::Failed(_)
        ) {
            return progress.clone();
        }
        assert!(Instant::now() < deadline, "scene preload did not settle");
        std::thread::yield_now();
    }
}

#[test]
fn ready_preloads_activate_as_independent_additive_instances() {
    let mut app = app(pack(true));
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let world = app.world_mut().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    load_asset_sync::<SceneAsset>(world, second).unwrap();
    let mut members = world.query::<&SceneMember>();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let mut manager = world.resource_mut::<SceneManager>();
    let left = manager.preload_scene(second);
    let right = manager.preload_scene(second);
    assert_eq!(
        manager.preload_progress(left),
        Some(&SceneLoadProgress::LoadingScene)
    );
    assert!(matches!(
        manager.add_preloaded_scene(left),
        Err(SceneError::PreloadNotReady { preload }) if preload == left
    ));

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<SceneManager>()
            .preload_progress(left),
        Some(&SceneLoadProgress::LoadingDependencies {
            loaded: 0,
            total: 1
        })
    );
    assert_eq!(settle_preload(&mut app, left), SceneLoadProgress::Ready);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let manager = world.resource::<SceneManager>();
    assert_eq!(
        manager.preload_progress(right),
        Some(&SceneLoadProgress::Ready)
    );
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(world.resource::<Assets<Vec<u8>>>().len(), 1);
    assert_eq!(
        members.iter(world).copied().collect::<Vec<_>>(),
        [SceneMember(main); 2]
    );
    assert!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .next()
            .is_none()
    );

    let mut manager = world.resource_mut::<SceneManager>();
    let left_instance = manager.add_preloaded_scene(left).unwrap();
    let right_instance = manager.add_preloaded_scene(right).unwrap();
    assert!(manager.preload_progress(left).is_none());
    assert!(manager.entities(left_instance).is_none());
    assert_eq!(settle(&mut app, left_instance), SceneLoadState::Ready);

    let world = app.world_mut().unwrap();
    let manager = world.resource::<SceneManager>();
    let root = |instance| *manager.entities(instance).unwrap().values().next().unwrap();
    let (main_root, left_root, right_root) =
        (root(main), root(left_instance), root(right_instance));
    assert_ne!(left_root, right_root);
    assert_eq!(world.get::<Sector>(left_root), Some(&Sector { number: 2 }));
    assert_eq!(world.get::<Sector>(right_root), Some(&Sector { number: 2 }));
    world.entity_mut(main_root).insert(ChildOf(left_root));
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(left_instance);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert!(manager.state(left_instance).is_none());
    assert!(world.get_entity(left_root).is_err());
    assert_eq!(
        world.get::<SceneMember>(right_root),
        Some(&SceneMember(right_instance))
    );
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(world.get::<Sector>(main_root), Some(&Sector { number: 1 }));
    assert!(world.get::<ChildOf>(main_root).is_none());
}

#[test]
fn cancelling_preloads_and_activations_leaves_the_main_scene_intact() {
    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let main = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
    let mut members = world.query::<&SceneMember>();
    let second = SECOND.parse().unwrap();
    let cancelled = world.resource_mut::<SceneManager>().preload_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    assert!(manager.cancel_preload(cancelled));
    assert!(manager.preload_progress(cancelled).is_none());
    assert!(matches!(
        manager.switch_to_preloaded_scene(cancelled),
        Err(SceneError::UnknownPreload { preload }) if preload == cancelled
    ));
    let missing = manager.preload_scene(MISSING.parse().unwrap());
    let next = manager.preload_scene(second);
    let SceneLoadProgress::Failed(message) = settle_preload(&mut app, missing) else {
        panic!("expected a preload error for the missing asset");
    };
    assert!(!message.is_empty());
    assert_eq!(settle_preload(&mut app, next), SceneLoadProgress::Ready);

    let world = app.world_mut().unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    assert!(matches!(
        manager.add_preloaded_scene(missing),
        Err(SceneError::PreloadFailed { message: error, .. }) if error == message
    ));
    let candidate = manager.switch_to_preloaded_scene(next).unwrap();
    manager.despawn_scene(candidate);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert!(manager.state(candidate).is_none());
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(
        members.iter(world).copied().collect::<Vec<_>>(),
        [SceneMember(main); 2]
    );
}

#[test]
fn remount_stales_preloads_and_a_fresh_preload_can_switch_from_authored_source() {
    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    let ready = manager.preload_scene(first);
    let queued = manager.preload_scene(first);
    let loading = manager.preload_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    assert_eq!(
        manager.preload_progress(ready),
        Some(&SceneLoadProgress::Ready)
    );
    assert_eq!(
        manager.preload_progress(loading),
        Some(&SceneLoadProgress::LoadingScene)
    );
    let queued_instance = manager.switch_to_preloaded_scene(queued).unwrap();

    let mut files = MemoryAssetSource::new();
    let authored = document(3, None)
        .to_ron_with(schemas().components())
        .unwrap();
    files
        .insert(&asset_id_path(second), authored.as_bytes())
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        files,
        [(second, NpakEntryKind::Scene)],
    ))
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    for preload in [ready, loading] {
        assert_eq!(
            manager.preload_progress(preload),
            Some(&SceneLoadProgress::Stale)
        );
        assert!(matches!(
            manager.switch_to_preloaded_scene(preload),
            Err(SceneError::PreloadStale { .. })
        ));
    }
    let stale_error = SceneError::PreloadStale { scene_id: first }.to_string();
    assert_eq!(
        manager.state(queued_instance),
        Some(&SceneLoadState::Failed(stale_error))
    );
    assert_eq!(manager.main_instance(), Some(main));
    let fresh = manager.preload_scene(second);
    assert_eq!(settle_preload(&mut app, fresh), SceneLoadProgress::Ready);
    let next = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .switch_to_preloaded_scene(fresh)
        .unwrap();
    assert_eq!(settle(&mut app, next), SceneLoadState::Ready);
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(next));
    assert!(manager.state(main).is_none());
    let root = *manager.entities(next).unwrap().values().next().unwrap();
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 3 }));
}

#[test]
fn scene_revision_changes_and_dependency_evictions_stale_ready_preloads() {
    let second = SECOND.parse().unwrap();
    let scene_ref = AssetProductRef::primary(second);
    let image_ref = AssetProductRef::primary(IMAGE.parse().unwrap());
    for replace_scene in [false, true] {
        let mut app = app(pack(true));
        let preload = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .preload_scene(second);
        assert_eq!(settle_preload(&mut app, preload), SceneLoadProgress::Ready);

        let world = app.world_mut().unwrap();
        let server = world.resource::<AssetServer>();
        if replace_scene {
            let handle = server.get_product_handle(scene_ref).unwrap();
            let mut assets = world.resource_mut::<Assets<SceneAsset>>();
            let scene = assets.get(handle).unwrap().clone();
            assets.insert(handle, scene);
        } else {
            let handle = server.get_product_handle(image_ref).unwrap();
            assert!(
                world
                    .resource_mut::<Assets<Vec<u8>>>()
                    .remove(handle)
                    .is_some()
            );
        }
        assert_eq!(settle_preload(&mut app, preload), SceneLoadProgress::Stale);
    }
}

#[test]
fn expanded_dependency_changes_stale_an_unfinished_preload() {
    let scene = SECOND.parse().unwrap();
    let scene_ref = AssetProductRef::primary(scene);
    let image = IMAGE.parse().unwrap();
    let image_ref = AssetProductRef::primary(image);
    let old_leaf =
        AssetProductRef::primary("0193f100-2222-7000-8000-000000000016".parse().unwrap());
    let new_leaf =
        AssetProductRef::primary("0193f100-2222-7000-8000-000000000017".parse().unwrap());
    let set_leaf = |world: &mut World, leaf| {
        world.resource_mut::<AssetServer>().set_dependencies(
            image_ref,
            [AssetDependencyEdge::new(
                leaf,
                Some(NpakEntryKind::Image),
                AssetDependencyKind::Hard,
            )],
        );
    };
    let cooked = cook_flattened_scene(&document(2, Some(image)), &schemas()).unwrap();
    for replace_slot in [false, true] {
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_product_path(scene_ref), cooked.bytes.as_slice())
            .unwrap();
        for reference in [image_ref, old_leaf, new_leaf] {
            files
                .insert(&asset_product_path(reference), b"pixel")
                .unwrap();
        }
        let mut app = app(RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            files,
            [
                (scene_ref, NpakEntryKind::Scene),
                (image_ref, NpakEntryKind::Image),
                (old_leaf, NpakEntryKind::Image),
                (new_leaf, NpakEntryKind::Image),
            ],
        ));
        let world = app.world_mut().unwrap();
        load_asset_sync::<SceneAsset>(world, scene).unwrap();
        let handle = load_asset_sync::<Vec<u8>>(world, image).unwrap();
        set_leaf(world, old_leaf);
        let stale = world.resource_mut::<SceneManager>().preload_scene(scene);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<SceneManager>()
                .preload_progress(stale),
            Some(&SceneLoadProgress::LoadingDependencies {
                loaded: 1,
                total: 2
            })
        );

        let world = app.world_mut().unwrap();
        if replace_slot {
            world
                .resource_mut::<Assets<Vec<u8>>>()
                .insert(handle, b"edited".to_vec());
        } else {
            set_leaf(world, new_leaf);
        }
        assert_eq!(settle_preload(&mut app, stale), SceneLoadProgress::Stale);

        let world = app.world_mut().unwrap();
        // A direct slot edit invalidates the image publication. Join any queued
        // reload before installing the new graph, since ImageBytes publishes no edges.
        assert_eq!(load_asset_sync::<Vec<u8>>(world, image).unwrap(), handle);
        set_leaf(world, new_leaf);
        let fresh = world.resource_mut::<SceneManager>().preload_scene(scene);
        assert_eq!(settle_preload(&mut app, fresh), SceneLoadProgress::Ready);
        let instance = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .add_preloaded_scene(fresh)
            .unwrap();
        assert_eq!(settle(&mut app, instance), SceneLoadState::Ready);
        let lease = app
            .world()
            .resource::<SceneManager>()
            .asset_lease(instance)
            .unwrap();
        assert_eq!(lease.products(), [scene_ref, image_ref, new_leaf]);
    }
}

#[test]
fn switch_commits_after_preload_and_keeps_original_roots_and_independent_scenes() {
    let mut app = app(pack(true));
    let original = switch_scene_sync(app.world_mut().unwrap(), FIRST.parse().unwrap()).unwrap();
    let (independent, next) = {
        let mut manager = app.world_mut().unwrap().resource_mut::<SceneManager>();
        (
            manager.load_scene(FIRST.parse().unwrap()),
            manager.switch_scene(SECOND.parse().unwrap()),
        )
    };
    let before = app
        .world()
        .resource::<SceneManager>()
        .entities(original)
        .unwrap()
        .clone();
    let mut cursor = app
        .world()
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_dependency_preload = false;
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        match manager.state(next).unwrap() {
            SceneLoadState::LoadingScene | SceneLoadState::LoadingDependencies { .. } => {
                saw_dependency_preload |= matches!(
                    manager.state(next),
                    Some(SceneLoadState::LoadingDependencies { total: 1, .. })
                );
                assert_eq!(manager.main_instance(), Some(original));
                assert!(
                    before
                        .values()
                        .all(|&entity| world.get_entity(entity).is_ok())
                );
            }
            SceneLoadState::Ready => break,
            state => panic!("unexpected state {state:?}"),
        }
        assert!(Instant::now() < deadline, "scene did not settle");
        std::thread::yield_now();
    }
    assert!(saw_dependency_preload);
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(next));
    assert_eq!(manager.state(independent), Some(&SceneLoadState::Ready));
    assert!(
        before
            .values()
            .all(|&entity| world.get_entity(entity).is_err())
    );
    let entities = manager.entities(next).unwrap();
    let root = *entities.values().next().unwrap();
    let child = *entities.values().nth(1).unwrap();
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 2 }));
    assert!(world.get::<ChildOf>(root).is_none());
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), root);
    assert!(
        entities
            .values()
            .all(|&e| world.get::<SceneMember>(e) == Some(&SceneMember(next)))
    );
    let events = cursor
        .read(world.resource::<Messages<SceneEvent>>())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        events,
        [
            SceneEvent::Ready {
                instance: next,
                scene_id: SECOND.parse().unwrap()
            },
            SceneEvent::Unloaded {
                instance: original,
                scene_id: FIRST.parse().unwrap()
            },
        ]
    );

    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(next);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get_entity(root).is_err());
    assert_eq!(app.world().resource::<Assets<Vec<u8>>>().len(), 1);
}

#[test]
fn missing_scene_or_dependency_keeps_the_main_instance() {
    let mut app = app(pack(false));
    let main = switch_scene_sync(app.world_mut().unwrap(), FIRST.parse().unwrap()).unwrap();
    let originals = app
        .world()
        .resource::<SceneManager>()
        .entities(main)
        .unwrap()
        .clone();
    for id in [MISSING, SECOND] {
        let pending = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .switch_scene(id.parse().unwrap());
        assert!(matches!(
            settle(&mut app, pending),
            SceneLoadState::Failed(_)
        ));
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            Some(main)
        );
        assert!(
            originals
                .values()
                .all(|&entity| app.world().get::<Name>(entity).is_some())
        );
    }
}

#[test]
fn switches_preload_exact_products_using_their_own_kinds() {
    #[derive(Component, Schema)]
    #[schema(crate = "nara_reflect", id = "fixture.ProductSelections", version = 1)]
    struct Selections {
        images: Vec<AssetRef>,
    }

    let source: AssetId = IMAGE.parse().unwrap();
    let primary = AssetProductRef::primary(source);
    let auxiliary =
        |id| AssetProductRef::new(source, ImportedProductId::parse_subproduct(id).unwrap());
    let first = auxiliary("011a8cc0-343a-4b95-8adb-3aa6d81977ed");
    let second = auxiliary("011a8cc0-343a-4b95-8adb-3aa6d81977ee");
    let mut document = document(2, None);
    document.entities[0]
        .set(&Selections {
            images: [first, second].map(AssetRef::Product).to_vec(),
        })
        .unwrap();
    let schemas = ComponentSchemaCatalog::from_components([
        Sector::type_schema().unwrap(),
        Selections::type_schema().unwrap(),
    ])
    .unwrap();
    let bytes = cook_flattened_scene(&document, &schemas).unwrap().bytes;
    let scene_id = SECOND.parse().unwrap();

    for asynchronous in [false, true] {
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_id_path(scene_id), bytes.as_slice())
            .unwrap();
        for (reference, bytes) in [(primary, b"base"), (first, b"left"), (second, b"next")] {
            files
                .insert(&asset_product_path(reference), bytes.as_slice())
                .unwrap();
        }
        let mut app = app(RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            files,
            [
                (AssetProductRef::primary(scene_id), NpakEntryKind::Scene),
                (primary, NpakEntryKind::Raw),
                (first, NpakEntryKind::Image),
                (second, NpakEntryKind::Image),
            ],
        ));
        app.register_scene_component::<Selections>().unwrap();
        let world = app.world_mut().unwrap();
        let instance = if asynchronous {
            let instance = world.resource_mut::<SceneManager>().switch_scene(scene_id);
            assert_eq!(settle(&mut app, instance), SceneLoadState::Ready);
            instance
        } else {
            switch_scene_sync(world, scene_id).unwrap()
        };
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert_eq!(manager.main_instance(), Some(instance));
        let root = manager.entities(instance).unwrap().values().next().unwrap();
        assert_eq!(
            world.get::<Selections>(*root).unwrap().images,
            [first, second].map(AssetRef::Product)
        );
        let server = world.resource::<AssetServer>();
        let images = world.resource::<Assets<Vec<u8>>>();
        assert!(server.get_product_handle::<Vec<u8>>(primary).is_none());
        for (reference, bytes) in [(first, b"left"), (second, b"next")] {
            let handle = server.get_product_handle(reference).unwrap();
            assert_eq!(images.get(handle).unwrap().as_slice(), bytes);
        }
    }
}

#[test]
fn synchronous_switch_rejection_preserves_an_in_flight_switch() {
    #[derive(Component, Schema)]
    #[schema(crate = "nara_reflect", id = "fixture.Unregistered", version = 1)]
    struct Unregistered;

    let mut invalid = document(3, None);
    invalid.entities[0].set(&Unregistered).unwrap();
    let schemas = ComponentSchemaCatalog::from_components([
        Sector::type_schema().unwrap(),
        Unregistered::type_schema().unwrap(),
    ])
    .unwrap();
    let invalid =
        SceneAsset::from_cooked(cook_flattened_scene(&invalid, &schemas).unwrap().bytes).unwrap();

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let main = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
    let second = SECOND.parse().unwrap();
    load_asset_sync::<SceneAsset>(world, second).unwrap();
    let next = world.resource_mut::<SceneManager>().switch_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    let manager = world.resource::<SceneManager>();
    let loading = SceneLoadState::LoadingDependencies {
        loaded: 0,
        total: 1,
    };
    assert_eq!(manager.state(next), Some(&loading));
    let root = *manager.entities(main).unwrap().values().next().unwrap();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    assert!(matches!(
        switch_scene_asset_sync(world, second, &invalid),
        Err(SceneError::Cooked(CookedSceneError::MissingSchema { .. }))
    ));
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(manager.state(next), Some(&loading));
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 1 }));
    assert!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .next()
            .is_none()
    );

    assert_eq!(settle(&mut app, next), SceneLoadState::Ready);
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(next)
    );
}

#[test]
fn wrong_sprite_asset_kind_keeps_the_main_instance() {
    struct MaterialStub;

    impl AssetLoader for MaterialStub {
        type Asset = ();
        type Error = Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Material2d)
        }

        fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<(), Infallible> {
            Ok(())
        }
    }

    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    for (mode, id, field, expected, actual) in [
        (
            RuntimeAssetMode::Cooked,
            "0193f100-2222-7000-8000-000000000016".parse().unwrap(),
            "image",
            NpakEntryKind::Image,
            NpakEntryKind::Material2d,
        ),
        (
            RuntimeAssetMode::Source,
            IMAGE.parse().unwrap(),
            "material",
            NpakEntryKind::Material2d,
            NpakEntryKind::Image,
        ),
    ] {
        let mut invalid = document(2, None);
        let entity = invalid.entities[0].id;
        invalid.entities[0]
            .set(&SpriteSource {
                image: (expected == NpakEntryKind::Image).then_some(AssetProductRef::primary(id)),
                material: (expected == NpakEntryKind::Material2d).then_some(id),
                ..Default::default()
            })
            .unwrap();

        let mut memory = MemoryAssetSource::new();
        let schemas = schemas();
        for (scene_id, document) in [(first, document(1, None)), (second, invalid)] {
            let bytes = match mode {
                RuntimeAssetMode::Cooked => {
                    cook_flattened_scene(&document, &schemas).unwrap().bytes
                }
                RuntimeAssetMode::Source => document
                    .to_ron_with(schemas.components())
                    .unwrap()
                    .into_bytes(),
            };
            memory.insert(&asset_id_path(scene_id), bytes).unwrap();
        }
        memory.insert(&asset_id_path(id), b"asset").unwrap();
        let mut app = app(RuntimeAssetSource::from_memory_with_kinds(
            mode,
            memory,
            [
                (first, NpakEntryKind::Scene),
                (second, NpakEntryKind::Scene),
                (id, actual),
            ],
        ));
        app.register_asset_loader(MaterialStub).unwrap();
        register_scene_dependency_kinds(&mut app, SpriteSource::visit_asset_links).unwrap();

        let world = app.world_mut().unwrap();
        let main = switch_scene_sync(world, first).unwrap();
        let root = world.resource::<SceneManager>().entities(main).unwrap()[&entity];
        let next = world.resource_mut::<SceneManager>().switch_scene(second);
        let message = SceneError::AssetKindMismatch {
            scene_id: second,
            entity,
            component: SpriteSource::COMPONENT_ID,
            field,
            reference: Box::new(AssetProductRef::primary(id)),
            expected,
            actual,
        }
        .to_string();
        assert_eq!(
            settle(&mut app, next),
            SceneLoadState::Failed(message.clone())
        );

        let world = app.world_mut().unwrap();
        assert_eq!(
            switch_scene_sync(world, second).unwrap_err().to_string(),
            message
        );
        assert_eq!(world.resource::<SceneManager>().main_instance(), Some(main));
        assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 1 }));
    }
}

fn sprite_document(kind: &str, image: Option<&str>) -> String {
    let image = image.map_or_else(String::new, |image| format!(r#"image: "{image}""#));
    format!(
        r#"{kind}(version: 1, id: "{FIRST}", entities: [
        (id: "4f99b200-2a5e-4872-8d3d-000000000001", name: "Sprite", components: {{
            "nara.SpriteSource": (size: (16.0, 16.0), {image})
        }})
    ])"#
    )
}

#[test]
fn reload_rejects_a_typed_link_to_the_candidate_itself_and_keeps_the_usable_version() {
    fn check<T: nara_asset::Asset + Clone>(
        kind: NpakEntryKind,
        document_kind: &str,
        bytes: fn(&T) -> &[u8],
    ) {
        let id = FIRST.parse().unwrap();
        let image = IMAGE.parse().unwrap();
        let reference = AssetProductRef::primary(id);
        let source = |sprite| {
            let mut files = MemoryAssetSource::new();
            files
                .insert(
                    &asset_id_path(id),
                    sprite_document(document_kind, sprite).into_bytes(),
                )
                .unwrap();
            files.insert(&asset_id_path(image), b"pixel").unwrap();
            RuntimeAssetSource::from_memory_with_kinds(
                RuntimeAssetMode::Source,
                files,
                [(id, kind), (image, NpakEntryKind::Image)],
            )
        };
        let mut app = app(source(None));
        register_scene_dependency_kinds(&mut app, SpriteSource::visit_asset_links).unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<T>(world, id).unwrap();
        let published = world.resource::<Assets<T>>().get(handle).unwrap().clone();
        let version = world
            .resource::<AssetStates>()
            .version(handle.id())
            .unwrap();

        app.set_asset_source(source(Some(FIRST))).unwrap();
        let world = app.world_mut().unwrap();
        let error = reload_asset_product_sync::<T>(world, reference).unwrap_err();
        assert!(error.to_string().contains("SpriteSource.image"));
        let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
        assert_eq!(state.usable_version(), Some(version));
        assert_eq!(
            bytes(world.resource::<Assets<T>>().get(handle).unwrap()),
            bytes(&published)
        );
        assert!(world.resource::<AssetEvents>().iter().any(|event| {
            event.id() == handle.id()
                && event.kind() == AssetEventKind::ReloadFailed
                && event.version() == version
        }));

        app.set_asset_source(source(Some(IMAGE))).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(
            reload_asset_product_sync::<T>(world, reference).unwrap(),
            handle
        );
        assert!(
            world
                .resource::<AssetStates>()
                .version(handle.id())
                .unwrap()
                > version
        );
        assert_ne!(
            bytes(world.resource::<Assets<T>>().get(handle).unwrap()),
            bytes(&published)
        );
        assert_eq!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(reference),
            [AssetDependencyEdge::new(
                AssetProductRef::primary(image),
                Some(NpakEntryKind::Image),
                AssetDependencyKind::Hard,
            )]
        );
    }

    check(NpakEntryKind::Scene, "Scene", SceneAsset::bytes);
    check(NpakEntryKind::Prefab, "Prefab", PrefabAsset::bytes);
}

#[cfg(any(unix, windows))]
#[test]
fn project_candidates_type_existing_links_before_publication() {
    use std::fs;

    use nara_asset::{
        IMAGE_IMPORTER, PREFAB_IMPORTER, PROPERTY_ANIMATION_IMPORTER, SCENE_IMPORTER,
        prepare_asset_product,
    };
    use nara_scene::{PrefabAssetLoader, SceneAssetLoader};

    fn check<L: AssetLoader>(name: &str, importer: &str, kind: &str, loader: L) {
        let directory = tempfile::tempdir().unwrap();
        let assets = directory.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let write = |name: &str, id, importer, text: &str| {
            fs::write(assets.join(name), text).unwrap();
            fs::write(
                assets.join(format!("{name}.meta")),
                format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        };
        write("correct.png", IMAGE, IMAGE_IMPORTER, "pixel");
        write(
            "wrong.anim.ron",
            MISSING,
            PROPERTY_ANIMATION_IMPORTER,
            "clip",
        );
        write(name, FIRST, importer, &sprite_document(kind, Some(IMAGE)));
        let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
        let reference = AssetProductRef::primary(FIRST.parse().unwrap());
        let prepare = || prepare_asset_product(&source, reference, &loader);
        assert_eq!(
            prepare().unwrap().dependency_edges(),
            [AssetDependencyEdge::new(
                AssetProductRef::primary(IMAGE.parse().unwrap()),
                Some(NpakEntryKind::Image),
                AssetDependencyKind::Hard,
            )]
        );

        fs::write(assets.join(name), sprite_document(kind, Some(MISSING))).unwrap();
        let wrong = AssetProductRef::primary(MISSING.parse().unwrap());
        assert_eq!(
            source.backend().product_kind(wrong).unwrap(),
            Some(NpakEntryKind::PropertyAnimation)
        );
        let result = prepare().and_then(|candidate| {
            for edge in candidate.dependency_edges() {
                source
                    .backend()
                    .probe_resident(edge.target, edge.expected_kind)?;
            }
            Ok(())
        });
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(MISSING) && error.contains("Image"),
            "{error}"
        );
    }

    let mut kinds = SceneDependencyKinds::default();
    kinds.register(SpriteSource::visit_asset_links);
    let loader = SceneAssetLoader::default().with_dependency_kinds(kinds);
    check("entry.scene.ron", SCENE_IMPORTER, "Scene", loader.clone());
    check(
        "entry.prefab.ron",
        PREFAB_IMPORTER,
        "Prefab",
        PrefabAssetLoader::new(loader),
    );
}

#[test]
fn registered_clip_kind_is_checked_before_promotion() {
    #[derive(Component, Schema)]
    #[schema(crate = "nara_reflect", id = "fixture.AuthoredClip", version = 1)]
    struct AuthoredClip {
        clip: AssetId,
    }

    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let clip = IMAGE.parse().unwrap();
    let mut target = document(2, None);
    let entity = target.entities[0].id;
    target.entities[0].set(&AuthoredClip { clip }).unwrap();
    let schemas = ComponentSchemaCatalog::from_components([
        Sector::type_schema().unwrap(),
        AuthoredClip::type_schema().unwrap(),
    ])
    .unwrap();
    let initial = cook_flattened_scene(&document(1, None), &schemas).unwrap();
    let target = cook_flattened_scene(&target, &schemas).unwrap();
    let make_source = |kind| {
        let mut memory = MemoryAssetSource::new();
        memory
            .insert(&asset_id_path(first), initial.bytes.as_slice())
            .unwrap();
        memory
            .insert(&asset_id_path(second), target.bytes.as_slice())
            .unwrap();
        memory.insert(&asset_id_path(clip), b"asset").unwrap();
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            memory,
            [
                (first, NpakEntryKind::Scene),
                (second, NpakEntryKind::Scene),
                (clip, kind),
            ],
        )
    };
    let live = make_source(NpakEntryKind::Image);
    let candidate = make_source(NpakEntryKind::Audio);
    let asset = SceneAsset::from_cooked(target.bytes).unwrap();
    let mut app = app(live.clone());
    app.register_scene_component::<AuthoredClip>().unwrap();
    register_scene_dependency_kinds(&mut app, |source: &AuthoredClip, visit| {
        visit(
            "clip",
            AssetProductRef::primary(source.clip),
            NpakEntryKind::Audio,
        );
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    let root = world.resource::<SceneManager>().entities(main).unwrap()[&entity];
    let registry = world.resource::<SceneRegistry>();
    let decoded_clip = registry
        .validate_asset(second, &asset, &candidate, |prepared| {
            let row = prepared.rows().next().unwrap();
            assert_eq!(row.id(), entity);
            Ok(row.get::<AuthoredClip>().unwrap().clip)
        })
        .unwrap();
    assert_eq!(decoded_clip, clip);
    assert_eq!(world.resource::<RuntimeAssetSource>(), &live);

    let mismatch = SceneError::AssetKindMismatch {
        scene_id: second,
        entity,
        component: AuthoredClip::COMPONENT_ID,
        field: "clip",
        reference: Box::new(AssetProductRef::primary(clip)),
        expected: NpakEntryKind::Audio,
        actual: NpakEntryKind::Image,
    }
    .to_string();
    assert_eq!(
        registry
            .validate_asset(second, &asset, &live, |_| -> Result<(), String> {
                panic!("called application validation for an invalid clip")
            })
            .unwrap_err()
            .to_string(),
        mismatch
    );
    assert_eq!(
        switch_scene_asset_sync(world, second, &asset)
            .unwrap_err()
            .to_string(),
        mismatch
    );
    let next = world
        .resource_mut::<SceneManager>()
        .switch_scene_validated(second, |_| panic!("validated an invalid clip"));
    assert_eq!(settle(&mut app, next), SceneLoadState::Failed(mismatch));
    let world = app.world();
    assert_eq!(world.resource::<SceneManager>().main_instance(), Some(main));
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 1 }));
}

#[test]
fn application_validation_can_reject_a_ready_candidate() {
    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    let root = *world
        .resource::<SceneManager>()
        .entities(main)
        .unwrap()
        .values()
        .next()
        .unwrap();
    let preload = world.resource_mut::<SceneManager>().preload_scene(second);
    assert_eq!(settle_preload(&mut app, preload), SceneLoadProgress::Ready);
    let world = app.world_mut().unwrap();
    let next = world
        .resource_mut::<SceneManager>()
        .switch_to_preloaded_scene_validated(preload, |prepared| {
            let mut rows = prepared.rows();
            let root = rows.next().unwrap();
            let child = rows.next().unwrap();
            assert_eq!(root.parent(), None);
            assert_eq!(root.get::<Sector>(), Some(&Sector { number: 2 }));
            assert_eq!(child.parent(), Some(root.id()));
            assert!(child.get::<Sector>().is_none());
            Err("missing arena role".into())
        })
        .unwrap();
    let message = SceneError::ValidationFailed {
        scene_id: second,
        message: "missing arena role".into(),
    }
    .to_string();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    assert_eq!(
        settle(&mut app, next),
        SceneLoadState::Failed(message.clone())
    );
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 1 }));
    assert_eq!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Failed {
            instance: next,
            scene_id: second,
            message
        }]
    );

    let accepted = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .switch_scene_validated(second, |_| Ok(()));
    assert_eq!(settle(&mut app, accepted), SceneLoadState::Ready);
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(accepted)
    );
}

#[test]
fn pending_scene_rejects_origin_conflicts_introduced_by_component_hooks() {
    use nara_scene::spatial::{OriginExempt, Transform};

    let scene_id = FIRST.parse().unwrap();
    let mut document = document(1, None);
    document.entities[1].set(&OriginExempt).unwrap();
    let child = document.entities[1].id;
    let bytes = cook_flattened_scene(&document, &schemas()).unwrap().bytes;
    let bytes = encode_npak(&[NpakInput::new(
        scene_id,
        NpakEntryKind::Scene,
        &bytes,
        NpakCompression::None,
    )])
    .unwrap();
    let mut app = app(RuntimeAssetSource::from_npak_bytes(bytes).unwrap());
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Sector>()
        .on_add(|mut world, context| {
            world
                .commands()
                .entity(context.entity)
                .insert(Transform::IDENTITY);
        });
    let instance = world.resource_mut::<SceneManager>().load_scene(scene_id);
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let error = CookedSceneError::OriginDomainConflict(child).to_string();
    assert_eq!(
        settle(&mut app, instance),
        SceneLoadState::Failed(error.clone())
    );
    let world = app.world();
    assert!(
        world
            .resource::<SceneManager>()
            .entities(instance)
            .is_none()
    );
    assert_eq!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Failed {
            instance,
            scene_id,
            message: error
        }]
    );
}

#[test]
fn a_hook_can_cancel_a_pending_switch_in_the_same_tick() {
    #[derive(Resource)]
    struct CancelSwitch(SceneInstanceId);

    fn cancel_switch(mut world: DeferredWorld<'_>, _: HookContext) {
        if let Some(cancelled) = world.get_resource::<CancelSwitch>().map(|cancel| cancel.0) {
            world
                .resource_mut::<SceneManager>()
                .despawn_scene(cancelled);
        }
    }

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Sector>()
        .on_add(cancel_switch);
    let first = FIRST.parse().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    let mut manager = world.resource_mut::<SceneManager>();
    let root = *manager.entities(main).unwrap().values().next().unwrap();
    let independent = manager.load_scene(first);
    let cancelled = manager.switch_scene(first);
    world.insert_resource(CancelSwitch(cancelled));
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.state(independent), Some(&SceneLoadState::Ready));
    assert_eq!(manager.main_instance(), Some(main));
    assert!(manager.entities(cancelled).is_none());
    assert_eq!(world.get::<Sector>(root), Some(&Sector { number: 1 }));
    assert_eq!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Ready {
            instance: independent,
            scene_id: first
        }]
    );

    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<SceneManager>()
            .state(cancelled)
            .is_none()
    );
}

#[test]
fn switches_requested_from_component_hooks_survive_promotion() {
    #[derive(Default, Resource)]
    struct NextSwitch(Option<SceneInstanceId>);

    fn request_next(mut world: DeferredWorld<'_>, _: HookContext) {
        if world
            .get_resource::<NextSwitch>()
            .is_some_and(|next| next.0.is_none())
        {
            let next = world
                .resource_mut::<SceneManager>()
                .switch_scene(FIRST.parse().unwrap());
            world.resource_mut::<NextSwitch>().0 = Some(next);
        }
    }

    for on_remove in [true, false] {
        let mut app = app(pack(true));
        let world = app.world_mut().unwrap();
        let hooks = world.register_component_hooks::<Sector>();
        if on_remove {
            hooks.on_remove(request_next);
        } else {
            hooks.on_add(request_next);
        }
        switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
        world.init_resource::<NextSwitch>();

        let second = world
            .resource_mut::<SceneManager>()
            .switch_scene(SECOND.parse().unwrap());
        assert_eq!(settle(&mut app, second), SceneLoadState::Ready);
        let world = app.world();
        assert_eq!(
            world.resource::<SceneManager>().main_instance(),
            Some(second)
        );
        let next = world.resource::<NextSwitch>().0.unwrap();

        assert_eq!(settle(&mut app, next), SceneLoadState::Ready);
        let manager = app.world().resource::<SceneManager>();
        assert_eq!(manager.main_instance(), Some(next));
        assert!(manager.state(second).is_none());
    }
}

#[test]
fn a_reentrant_sync_switch_keeps_the_newest_main_scene() {
    #[derive(Default, Resource)]
    struct Reenter {
        armed: bool,
        activated: Option<SceneInstanceId>,
    }

    fn switch_again(mut world: DeferredWorld<'_>, _: HookContext) {
        if world
            .get_resource_mut::<Reenter>()
            .is_some_and(|mut reenter| std::mem::take(&mut reenter.armed))
        {
            world.commands().queue(|world: &mut World| {
                let instance = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
                world.resource_mut::<Reenter>().activated = Some(instance);
            });
        }
    }

    for on_remove in [true, false] {
        let mut app = app(pack(true));
        let world = app.world_mut().unwrap();
        let hooks = world.register_component_hooks::<Sector>();
        if on_remove {
            hooks.on_remove(switch_again);
        } else {
            hooks.on_add(switch_again);
        }
        let original = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
        world.insert_resource(Reenter {
            armed: true,
            ..Default::default()
        });
        let second = SECOND.parse().unwrap();
        let result = switch_scene_sync(world, second);
        if on_remove {
            // Retirement hooks run after the second scene has committed.
            let committed = result.unwrap();
            assert_eq!(world.resource::<SceneManager>().state(committed), None);
        } else {
            assert!(
                matches!(result, Err(SceneError::ActivationCancelled { scene_id }) if scene_id == second)
            );
        }

        let newest = world.resource::<Reenter>().activated.unwrap();
        let manager = world.resource::<SceneManager>();
        assert_eq!(manager.main_instance(), Some(newest));
        assert_eq!(manager.state(original), None);
        let members = world
            .query::<&SceneMember>()
            .iter(world)
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(members, [SceneMember(newest); 2]);
    }
}

#[test]
fn an_on_add_hook_can_cancel_its_own_sync_activation_and_keep_the_main_scene() {
    #[derive(Resource)]
    struct CancelActivation;

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Sector>()
        .on_add(|mut world, context| {
            if !world.contains_resource::<CancelActivation>() {
                return;
            }
            let instance = world.get::<SceneMember>(context.entity).unwrap().0;
            world.commands().queue(move |world: &mut World| {
                world.resource_mut::<SceneManager>().despawn_scene(instance);
            });
        });
    let original = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
    let original_entities = world
        .resource::<SceneManager>()
        .entities(original)
        .unwrap()
        .clone();
    let revision = world.resource::<SceneManager>().revision();
    world.insert_resource(CancelActivation);
    let id = SECOND.parse().unwrap();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();

    assert!(matches!(
        switch_scene_sync(world, id),
        Err(SceneError::ActivationCancelled { scene_id }) if scene_id == id
    ));
    let [SceneEvent::Unloaded { instance, scene_id }] = events
        .read(world.resource::<Messages<SceneEvent>>())
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected only the unload event for the cancelled scene");
    };
    assert_eq!(*scene_id, id);
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(original));
    assert_eq!(manager.entities(original), Some(&original_entities));
    assert_eq!(manager.state(*instance), None);
    assert_eq!(manager.revision(), revision);
    assert_eq!(
        world
            .query::<&SceneMember>()
            .iter(world)
            .copied()
            .collect::<Vec<_>>(),
        [SceneMember(original); 2]
    );
}

#[test]
fn an_unload_hook_sees_the_new_main_scene_and_can_request_its_unload() {
    #[derive(Resource)]
    struct UnloadIncoming;

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Sector>()
        .on_remove(|mut world, context| {
            if world.contains_resource::<UnloadIncoming>() {
                let old = world.get::<SceneMember>(context.entity).unwrap().0;
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(instance) = manager.main_instance() {
                    assert_ne!(instance, old);
                    assert_eq!(manager.state(instance), Some(&SceneLoadState::Ready));
                    manager.despawn_scene(instance);
                }
            }
        });
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let original = switch_scene_sync(world, first).unwrap();
    world.insert_resource(UnloadIncoming);
    let mut cursor = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();

    let incoming = switch_scene_sync(world, second).unwrap();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), None);
    assert_eq!(manager.state(incoming), None);
    assert_eq!(manager.state(original), None);
    assert_eq!(world.query::<&SceneMember>().iter(world).count(), 0);
    assert_eq!(
        cursor
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [
            SceneEvent::Ready {
                instance: incoming,
                scene_id: second
            },
            SceneEvent::Unloaded {
                instance: original,
                scene_id: first
            },
            SceneEvent::Unloaded {
                instance: incoming,
                scene_id: second
            },
        ]
    );
}

#[test]
fn retirement_hook_can_despawn_an_incoming_member_after_commit() {
    #[derive(Default, Resource)]
    struct Removed(Option<LiveEntityAddress>);

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Sector>()
        .on_remove(|mut world, _| {
            world.commands().queue(|world: &mut World| {
                let manager = world.resource::<SceneManager>();
                let Some(instance) = manager.main_instance() else {
                    return;
                };
                let (&uuid, &child) = manager
                    .entities(instance)
                    .unwrap()
                    .last_key_value()
                    .unwrap();
                assert!(world.get::<ChildOf>(child).is_some());
                assert!(world.despawn(child));
                world.resource_mut::<Removed>().0 = Some(LiveEntityAddress {
                    instance,
                    entity: uuid,
                });
            });
        });
    world.init_resource::<Removed>();
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    let original = switch_scene_sync(world, first).unwrap();
    let mut cursor = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let incoming = switch_scene_sync(world, second).unwrap();
    let removed = world.resource::<Removed>().0.unwrap();
    assert_eq!(removed.instance, incoming);
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(incoming));
    assert_eq!(manager.resolve_live_entity(world, removed), None);
    assert_eq!(
        world
            .query::<&SceneMember>()
            .iter(world)
            .copied()
            .collect::<Vec<_>>(),
        [SceneMember(incoming)]
    );
    assert_eq!(
        cursor
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [
            SceneEvent::Ready {
                instance: incoming,
                scene_id: second
            },
            SceneEvent::Unloaded {
                instance: original,
                scene_id: first
            },
        ]
    );
    world.resource_mut::<SceneManager>().despawn_scene(incoming);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(
        world.resource::<SceneManager>().ready_instances().count(),
        0
    );
    assert_eq!(
        cursor
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Unloaded {
            instance: incoming,
            scene_id: second
        }]
    );
}

#[test]
fn dependency_removed_during_preload_keeps_the_main_instance() {
    for with_state in [false, true] {
        let mut app = app(pack(true));
        app.add_systems(
            CoreStage::TaskUpdate,
            (move |mut images: ResMut<Assets<Vec<u8>>>,
                   mut states: ResMut<AssetStates>,
                   mut events: ResMut<AssetEvents>| {
                let handle = images.iter().next().map(|(handle, _)| handle);
                if let Some(handle) = handle {
                    let removed = if with_state {
                        images
                            .remove_with_state(handle, &mut states, &mut events)
                            .unwrap()
                    } else {
                        images.remove(handle)
                    };
                    assert!(removed.is_some());
                }
            })
            .after(AssetLoadSet::Publish)
            .before(SceneUpdateSet),
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        let main = switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
        let second = SECOND.parse().unwrap();
        let next = world.resource_mut::<SceneManager>().switch_scene(second);
        let error = SceneError::DependencyNotResident {
            scene_id: second,
            reference: AssetProductRef::primary(IMAGE.parse().unwrap()),
        };
        assert_eq!(
            settle(&mut app, next),
            SceneLoadState::Failed(error.to_string())
        );
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert_eq!(manager.main_instance(), Some(main));
        assert!(
            manager
                .entities(main)
                .unwrap()
                .values()
                .all(|&entity| world.get_entity(entity).is_ok())
        );
    }
}

#[test]
fn switch_commits_the_same_scene_revision_whose_dependencies_it_requested() {
    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let first = FIRST.parse().unwrap();
    let second = SECOND.parse().unwrap();
    switch_scene_sync(world, first).unwrap();
    let handle = load_asset_sync::<SceneAsset>(world, second).unwrap();
    let pending = world.resource_mut::<SceneManager>().switch_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(matches!(
        app.world().resource::<SceneManager>().state(pending),
        Some(SceneLoadState::LoadingDependencies { total: 1, .. })
    ));

    let replacement = cook_scene(
        &document(3, Some(MISSING.parse().unwrap())),
        &schemas(),
        |_| Err::<SceneDocument, _>("unexpected prefab"),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<SceneAsset>>()
        .insert(handle, SceneAsset::from_cooked(replacement.bytes).unwrap());
    assert_eq!(settle(&mut app, pending), SceneLoadState::Ready);
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    let entity = *manager.entities(pending).unwrap().values().next().unwrap();
    assert_eq!(world.get::<Sector>(entity), Some(&Sector { number: 2 }));
    assert_eq!(
        world.get::<SpriteSource>(entity).unwrap().image,
        Some(AssetProductRef::primary(IMAGE.parse().unwrap()))
    );
}

#[test]
fn unloading_a_scene_keeps_independent_instances_parented_under_it() {
    use nara_ecs::Disabled;

    #[derive(Component)]
    struct CustomDisabled;

    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let first = FIRST.parse().unwrap();
    let main = switch_scene_sync(world, first).unwrap();
    let separate = world.resource_mut::<SceneManager>().load_scene(first);
    assert_eq!(settle(&mut app, separate), SceneLoadState::Ready);
    let world = app.world_mut().unwrap();
    let manager = world.resource::<SceneManager>();
    let mut own = manager.entities(main).unwrap().values().copied();
    let parent = own.next().unwrap();
    let hidden = own.next().unwrap();
    let other_root = *manager.entities(separate).unwrap().values().next().unwrap();
    let decoration = world.spawn(ChildOf(parent)).id();
    let disabled = world.spawn((SceneMember(main), Disabled)).id();
    world.register_disabling_component::<CustomDisabled>();
    world
        .entity_mut(hidden)
        .remove::<(ChildOf, SceneMember)>()
        .insert(CustomDisabled);
    let custom_dynamic = world.spawn((SceneMember(main), CustomDisabled)).id();
    world.entity_mut(other_root).insert(ChildOf(decoration));
    world.resource_mut::<SceneManager>().despawn_scene(main);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert!(world.get_entity(parent).is_err());
    assert!(world.get_entity(decoration).is_err());
    assert!(world.get_entity(disabled).is_err());
    assert!(world.get_entity(hidden).is_err());
    assert!(world.get_entity(custom_dynamic).is_err());
    assert_eq!(
        world.get::<SceneMember>(other_root),
        Some(&SceneMember(separate))
    );
    assert!(world.get::<ChildOf>(other_root).is_none());
}

#[test]
fn unloading_a_ready_scene_respects_transferred_membership() {
    let mut app = app(pack(true));
    let world = app.world_mut().unwrap();
    let scene = FIRST.parse().unwrap();
    let original = switch_scene_sync(world, scene).unwrap();
    let new_owner = world.resource_mut::<SceneManager>().load_scene(scene);
    assert_eq!(settle(&mut app, new_owner), SceneLoadState::Ready);

    let world = app.world_mut().unwrap();
    let own = world.resource::<SceneManager>().entities(original).unwrap();
    let [parent, transferred] = own
        .values()
        .copied()
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    world
        .entity_mut(transferred)
        .insert((SceneMember(new_owner), ChildOf(parent)));
    world.resource_mut::<SceneManager>().despawn_scene(original);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    assert!(world.get_entity(parent).is_err());
    assert_eq!(
        world.get::<SceneMember>(transferred),
        Some(&SceneMember(new_owner))
    );
    assert!(world.get::<ChildOf>(transferred).is_none());
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(new_owner);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get_entity(transferred).is_err());
}

fn source_scene_with_prefab() -> String {
    format!(
        r#"Scene(version: 1, id: "681a78dc-b6ab-4f3a-8eb6-4742d2ced237",
        assets: {{"prop": (id: "{PREFAB}", hint: "prop.prefab.ron")}},
        entities: [(id: "4f99b200-2a5e-4872-8d3d-000000000001", name: "Instance", prefab: "@prop")])"#
    )
}

#[test]
fn source_scene_bakes_prefabs_to_identical_runtime_bytes() {
    let source = source_scene_with_prefab();
    let prefab = r#"Prefab(version: 1, id: "681a78dc-b6ab-4f3a-8eb6-4742d2ced238",
        entities: [(id: "4f99b200-2a5e-4872-8d3d-000000000002", name: "Prefab root",
        components: {"fixture.Sector": (number: 3)})])"#;
    let expected = cook_scene(&SceneDocument::parse(&source).unwrap(), &schemas(), |_| {
        SceneDocument::parse_with(prefab, schemas().components())
    })
    .unwrap();
    let mut memory = MemoryAssetSource::new();
    memory
        .insert(&asset_id_path(FIRST.parse().unwrap()), source.as_bytes())
        .unwrap();
    memory
        .insert(&asset_id_path(PREFAB.parse().unwrap()), prefab.as_bytes())
        .unwrap();
    let mut app = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        memory,
    ));
    let first = FIRST.parse().unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), first).unwrap();
    let handle = load_asset_sync::<SceneAsset>(app.world_mut().unwrap(), first).unwrap();
    let world = app.world();
    let scene = world.resource::<Assets<SceneAsset>>().get(handle).unwrap();
    assert_eq!(scene.bytes(), expected.bytes);
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .dependencies(),
        &[AssetProductRef::primary(PREFAB.parse().unwrap())]
    );
    let manager = world.resource::<SceneManager>();
    let entity = *manager.entities(instance).unwrap().values().next().unwrap();
    assert_eq!(world.get::<Sector>(entity), Some(&Sector { number: 3 }));
}

#[test]
fn source_scene_keeps_missing_prefab_products_in_the_loader_error_chain() {
    use std::error::Error;

    use nara_asset::AssetLoadError;
    use nara_scene::SceneAssetError;

    let scene_id = FIRST.parse().unwrap();
    let prefab_id = PREFAB.parse().unwrap();
    let mut memory = MemoryAssetSource::new();
    memory
        .insert(
            &asset_id_path(scene_id),
            source_scene_with_prefab().into_bytes(),
        )
        .unwrap();
    let mut app = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        memory,
    ));
    let error = load_asset_sync::<SceneAsset>(app.world_mut().unwrap(), scene_id).unwrap_err();

    let loader_error = error
        .source()
        .unwrap()
        .downcast_ref::<SceneAssetError>()
        .unwrap();
    let read_error = loader_error.source().unwrap();
    assert!(matches!(
        read_error.downcast_ref::<AssetLoadError>(),
        Some(AssetLoadError::NotFound { reference })
            if *reference == AssetProductRef::primary(prefab_id)
    ));
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
mod hot_reload {
    use std::{fs, path::Path, thread};

    use nara_asset::{AssetReloaded, watch::ProjectImportWatchPlugin};
    use nara_scene::{
        SceneHotReloadEvent, SceneHotReloadPlugin, SceneTransition, SceneTransitionKind,
        SceneTransitionRequest, instantiate_scene_sync, spatial::Transform,
    };

    use super::*;

    fn write_scene(path: &Path, id: &str, sector: u32) {
        let document = format!(
            r#"Scene(version: 1, id: "{id}", entities: [(
            id: "0193f100-2222-7000-8000-000000000080", name: "Sector",
            components: {{ "fixture.Sector": (number: {sector}) }},
        )])"#
        );
        fs::write(path, document).unwrap();
    }

    fn write_initial_scene(path: &Path, id: &str, sector: u32) {
        write_scene(path, id, sector);
        fs::write(
            path.with_extension("ron.meta"),
            format!(r#"(id: "{id}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
    }

    fn main_sector(world: &World) -> (SceneInstanceId, nara_ecs::Entity, u32) {
        let manager = world.resource::<SceneManager>();
        let instance = manager.main_instance().unwrap();
        let entity = *manager.entities(instance).unwrap().values().next().unwrap();
        (
            instance,
            entity,
            world.get::<Sector>(entity).unwrap().number,
        )
    }

    fn drive_until(app: &mut App, complete: impl Fn(&World) -> bool) {
        let mut delay = Duration::from_millis(1);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            if complete(app.world()) {
                return;
            }
            assert!(Instant::now() < deadline, "the scene reload did not finish");
            thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
            delay = Duration::from_millis(2);
        }
    }

    #[test]
    fn sync_proves_each_original_scene_instance_in_a_mixed_reload() {
        use nara_asset::sync::*;
        use nara_scene::{HotReloadInstancePolicy::*, SceneHotReloadCoordinator};
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let path = assets.join("shared.scene.ron");
        write_initial_scene(&path, FIRST, 1);
        let mut app = app(RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap());
        app.add_plugins((ProjectImportWatchPlugin, SceneHotReloadPlugin::default()))
            .unwrap();
        let scene = FIRST.parse().unwrap();
        let world = app.world_mut().unwrap();
        let main = switch_scene_sync(world, scene).unwrap();
        let mut expected = vec![(main.raw(), None)];
        for (policy, reason) in [
            (DeferUntilNextLoad, Some(ReloadSyncReason::Deferred)),
            (PreserveSnapshot, Some(ReloadSyncReason::ConsumerRejected)),
            (RefreshProductsOnly, None),
        ] {
            let id = instantiate_scene_sync(world, scene, Default::default())
                .unwrap()
                .instance;
            world
                .resource_mut::<SceneHotReloadCoordinator>()
                .set_policy(id, policy);
            expected.push((id.raw(), reason));
        }
        let unsubscribed = instantiate_scene_sync(world, scene, Default::default())
            .unwrap()
            .instance;
        world
            .resource_mut::<SceneHotReloadCoordinator>()
            .set_policy(unsubscribed, RebuildInstance);
        expected.push((unsubscribed.raw(), Some(ReloadSyncReason::ConsumerRejected)));
        write_scene(&path, FIRST, 2);
        let request = begin_sync(
            world,
            ReloadSyncStage::Applied,
            vec!["shared.scene.ron".into()],
            Duration::from_secs(5),
            None,
        );
        world
            .resource_mut::<SceneHotReloadCoordinator>()
            .clear_policy(unsubscribed);
        let receipt = loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            if let ReloadSyncPoll::Complete(receipt) =
                poll_sync(app.world_mut().unwrap(), request, Default::default())
            {
                break receipt;
            }
            thread::yield_now();
        };
        assert_eq!(receipt.status, ReloadSyncStatus::Partial, "{receipt:?}");
        assert_eq!(receipt.products.len(), 1);
        assert_eq!(receipt.consumers.len(), expected.len());
        for (id, reason) in expected {
            let proof = receipt
                .consumers
                .iter()
                .find(|proof| proof.consumer_id == id)
                .unwrap();
            assert_eq!((proof.accepted, proof.reason), (reason.is_none(), reason));
            assert_eq!(
                proof.product_ref,
                Some(AssetProductRef::primary(scene).to_string())
            );
            assert_eq!(proof.input_generation, Some(receipt.input_generation));
            if id == unsubscribed.raw() {
                assert!(proof.detail.as_deref().unwrap().contains("unsubscribed"));
                assert!(
                    app.world()
                        .resource::<SceneManager>()
                        .state(unsubscribed)
                        .is_some()
                );
            }
        }
        assert_eq!(main_sector(app.world()).2, 2);
    }

    #[test]
    fn published_additive_reload_survives_cancelled_main_activation() {
        use nara_scene::{
            HotReloadInstanceDecision::{Apply, Rejected},
            HotReloadInstancePolicy::RebuildInstance,
            SceneHotReloadCoordinator,
        };

        #[derive(Default, Resource)]
        struct Reloads {
            activations: usize,
            published: Vec<AssetReloaded>,
        }

        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let path = assets.join("shared.scene.ron");
        write_initial_scene(&path, FIRST, 1);
        let mut app = app(RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap());
        app.add_plugins((ProjectImportWatchPlugin, SceneHotReloadPlugin::default()))
            .unwrap();
        let scene = FIRST.parse().unwrap();
        let world = app.world_mut().unwrap();
        world
            .register_component_hooks::<Sector>()
            .on_add(|mut world, context| {
                if world.get::<Sector>(context.entity).unwrap().number != 2 {
                    return;
                }
                let instance = world.get::<SceneMember>(context.entity).unwrap().0;
                let mut reloads = world.resource_mut::<Reloads>();
                reloads.activations += 1;
                if reloads.activations == 2 {
                    world.commands().queue(move |world: &mut World| {
                        world.resource_mut::<SceneManager>().despawn_scene(instance);
                    });
                }
            });
        let additive = instantiate_scene_sync(world, scene, Default::default())
            .unwrap()
            .instance;
        let main = switch_scene_sync(world, scene).unwrap();
        world
            .resource_mut::<SceneHotReloadCoordinator>()
            .set_policy(additive, RebuildInstance);
        world.init_resource::<Reloads>();
        world.add_observer(
            |event: nara_ecs::On<AssetReloaded>, mut reloads: ResMut<Reloads>| {
                reloads.published.push(*event);
            },
        );
        write_scene(&path, FIRST, 2);
        drive_until(&mut app, |world| {
            world.resource::<Reloads>().activations >= 2
        });
        let world = app.world();
        let reloads = world.resource::<Reloads>();
        assert_eq!(reloads.published.len(), 1);
        let event = reloads.published[0];
        assert_eq!(event.reference, AssetProductRef::primary(scene));
        let state = world.resource::<AssetStates>().state(event.handle).unwrap();
        assert_eq!(state.load_state(), &nara_asset::LoadState::Loaded);
        let plan = world
            .resource::<SceneHotReloadCoordinator>()
            .last_plan(scene)
            .unwrap();
        assert_eq!(plan.candidate_revision, event.version.raw());
        assert!(matches!(
            plan.decisions.as_slice(),
            [Apply { instance: a, .. }, Rejected { instance: b, .. }]
                if *a == additive && *b == main
        ));
        assert_eq!(main_sector(world).0, main);
        assert_eq!(main_sector(world).2, 1);
        let manager = world.resource::<SceneManager>();
        assert!(manager.state(additive).is_none());
        let (replacement, _) = manager
            .ready_instances()
            .find(|&(id, _)| id != main)
            .unwrap();
        let root = *manager
            .entities(replacement)
            .unwrap()
            .values()
            .next()
            .unwrap();
        assert_eq!(world.get::<Sector>(root).unwrap().number, 2);
    }

    #[test]
    fn the_watcher_rejects_invalid_main_scenes_then_applies_a_repair() {
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let main = assets.join("main.scene.ron");
        let addon = assets.join("addon.scene.ron");
        for (path, id) in [(&main, FIRST), (&addon, SECOND)] {
            write_initial_scene(path, id, 1);
        }
        fs::write(assets.join("source.png"), b"image fixture").unwrap();
        fs::write(
            assets.join("source.png.meta"),
            format!(r#"(id: "{IMAGE}", importer: "nara.image", settings: ())"#),
        )
        .unwrap();
        let mut app = app(RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap());
        app.add_plugins((
            ProjectImportWatchPlugin,
            SceneHotReloadPlugin::default().with_validator(|scene| {
                if scene
                    .rows()
                    .any(|row| row.get::<Sector>().is_some_and(|sector| sector.number == 0))
                {
                    return Err("sector number must be positive".into());
                }
                Ok(())
            }),
        ))
        .unwrap();
        let id = FIRST.parse().unwrap();
        switch_scene_sync(app.world_mut().unwrap(), id).unwrap();
        let addon_instance = instantiate_scene_sync(
            app.world_mut().unwrap(),
            SECOND.parse().unwrap(),
            Default::default(),
        )
        .unwrap()
        .instance;
        let before = main_sector(app.world());
        let root = AssetProductRef::primary(id);
        let handle = app
            .world()
            .resource::<AssetServer>()
            .get_product_handle::<SceneAsset>(root)
            .unwrap();
        let scenes = app.world().resource::<Assets<SceneAsset>>();
        let previous_asset = scenes.get(handle).unwrap().clone();
        let previous_slot = scenes.slot_revision(handle);
        let previous_version = app.world().resource::<AssetStates>().version(handle.id());
        let previous_edges = app
            .world()
            .resource::<AssetServer>()
            .dependency_graph()
            .dependencies_of(root)
            .to_vec();

        // The rejected revision changes both its native rows and its dependency graph.
        fs::write(
            &main,
            format!(
                r#"Scene(version: 1, id: "{FIRST}",
            assets: {{"image": (id: "{IMAGE}", hint: "source.png")}}, entities: [(
            id: "0193f100-2222-7000-8000-000000000080", name: "Sector",
            components: {{"fixture.Sector": (number: 0), "nara.SpriteSource": (image: "@image")}},
        )])"#
            ),
        )
        .unwrap();
        drive_until(&mut app, |world| {
            nara_ecs::bevy_ecs::message::MessageCursor::default()
                .read(world.resource::<Messages<SceneHotReloadEvent>>())
                .any(|event| {
                    matches!(event, SceneHotReloadEvent::Failed { instance, message, .. }
                if *instance == before.0 && message.contains("sector number must be positive"))
                })
        });
        assert_eq!(main_sector(app.world()), before);
        let world = app.world();
        let scenes = world.resource::<Assets<SceneAsset>>();
        assert_eq!(scenes.get(handle).unwrap().bytes(), previous_asset.bytes());
        assert_eq!(scenes.slot_revision(handle), previous_slot);
        assert_eq!(
            world.resource::<AssetStates>().version(handle.id()),
            previous_version
        );
        assert_eq!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(root),
            previous_edges
        );
        assert!(world.resource::<Assets<Vec<u8>>>().is_empty());

        fs::write(&main, "incomplete scene").unwrap();
        drive_until(&mut app, |world| {
            nara_ecs::bevy_ecs::message::MessageCursor::default().read(world.resource::<Messages<SceneHotReloadEvent>>()).any(|event| {
            matches!(event, SceneHotReloadEvent::Failed { instance, .. } if *instance == before.0)
        })
        });
        assert_eq!(main_sector(app.world()), before);

        write_scene(&main, FIRST, 2);
        // A broken edit to an independent scene does not block the repair.
        fs::write(&addon, "incomplete additive scene").unwrap();
        drive_until(&mut app, |world| main_sector(world).2 == 2);
        let world = app.world();
        let (instance, _, number) = main_sector(world);
        assert_eq!(number, 2);
        assert_ne!(instance, before.0);
        assert!(world.get_entity(before.1).is_err());
        assert!(
            world
                .resource::<SceneManager>()
                .entities(addon_instance)
                .is_some()
        );
    }

    #[test]
    fn product_only_refresh_keeps_the_live_graph_and_updates_the_pinned_image() {
        use nara_scene::{HotReloadInstancePolicy, SceneHotReloadCoordinator};

        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let main = assets.join("main.scene.ron");
        let image = assets.join("source.png");
        write_initial_scene(&main, FIRST, 1);
        fs::write(
            &main,
            format!(
                r#"Scene(version: 1, id: "{FIRST}",
                assets: {{"image": (id: "{IMAGE}", hint: "source.png")}}, entities: [(
                id: "0193f100-2222-7000-8000-000000000080", name: "Sector",
                components: {{"fixture.Sector": (number: 1), "nara.SpriteSource": (image: "@image")}},
            )])"#
            ),
        )
        .unwrap();
        fs::write(&image, b"first").unwrap();
        fs::write(
            assets.join("source.png.meta"),
            format!(r#"(id: "{IMAGE}", importer: "nara.image", settings: ())"#),
        )
        .unwrap();
        let mut app = app(RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap());
        app.add_plugins((ProjectImportWatchPlugin, SceneHotReloadPlugin::default()))
            .unwrap();
        let scene = FIRST.parse().unwrap();
        let world = app.world_mut().unwrap();
        let instance = switch_scene_sync(world, scene).unwrap();
        let before = main_sector(world);
        world
            .resource_mut::<SceneHotReloadCoordinator>()
            .set_policy(instance, HotReloadInstancePolicy::RefreshProductsOnly);
        let reference = AssetProductRef::primary(IMAGE.parse().unwrap());
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<Vec<u8>>(reference)
            .unwrap();
        assert_eq!(
            world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
            b"first"
        );

        // The candidate drops the image link. The running instance still needs that product.
        write_scene(&main, FIRST, 2);
        drive_until(&mut app, |world| {
            world
                .resource::<SceneHotReloadCoordinator>()
                .last_plan(scene)
                .is_some()
        });
        assert_eq!(main_sector(app.world()), before);
        fs::write(&image, b"updated").unwrap();
        drive_until(&mut app, |world| {
            world
                .resource::<Assets<Vec<u8>>>()
                .get(handle)
                .is_some_and(|value| value == b"updated")
        });
        let world = app.world();
        assert_eq!(main_sector(world), before);
        assert!(
            world
                .resource::<SceneManager>()
                .asset_lease(instance)
                .unwrap()
                .products()
                .contains(&reference)
        );
    }

    #[test]
    fn outgoing_edits_follow_the_explicit_transition_outcome() {
        for commit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let assets = dir.path().join("assets");
            fs::create_dir(&assets).unwrap();
            let first = assets.join("first.scene.ron");
            let witness = assets.join("witness.scene.ron");
            write_initial_scene(&first, FIRST, 1);
            write_initial_scene(&assets.join("second.scene.ron"), SECOND, 2);
            write_initial_scene(&witness, MISSING, 3);
            let mut app = app(RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap());
            app.add_plugins((ProjectImportWatchPlugin, SceneHotReloadPlugin::default()))
                .unwrap();

            let world = app.world_mut().unwrap();
            let parent = world.spawn_empty().id();
            let offset = Transform::from_xy(32.0, 48.0);
            let mut request =
                SceneTransitionRequest::new(FIRST.parse().unwrap(), SceneTransitionKind::Immediate);
            request.options = request.options.with_parent(parent).with_transform(offset);
            world
                .resource_mut::<SceneTransition>()
                .begin_transition(request)
                .unwrap();
            drive_until(&mut app, |world| {
                world.resource::<SceneManager>().main_instance().is_some()
            });
            let before = main_sector(app.world());

            let world = app.world_mut().unwrap();
            let first_handle =
                load_asset_sync::<SceneAsset>(world, FIRST.parse().unwrap()).unwrap();
            let first_slot = world
                .resource::<Assets<SceneAsset>>()
                .slot_revision(first_handle);
            let witness_handle =
                load_asset_sync::<SceneAsset>(world, MISSING.parse().unwrap()).unwrap();
            let kind = SceneTransitionKind::Fade {
                out_duration: Duration::ZERO,
                hold_min_duration: Duration::from_secs(2),
                in_duration: Duration::ZERO,
            };
            world
                .resource_mut::<SceneTransition>()
                .begin_transition(SceneTransitionRequest::new(SECOND.parse().unwrap(), kind))
                .unwrap();

            for number in [4, 5] {
                let before_witness = app
                    .world()
                    .resource::<Assets<SceneAsset>>()
                    .slot_revision(witness_handle);
                write_scene(&first, FIRST, number);
                write_scene(&witness, MISSING, number);
                drive_until(&mut app, |world| {
                    world
                        .resource::<Assets<SceneAsset>>()
                        .slot_revision(witness_handle)
                        != before_witness
                });
                assert_eq!(main_sector(app.world()), before);
                assert_eq!(
                    app.world()
                        .resource::<Assets<SceneAsset>>()
                        .slot_revision(first_handle),
                    first_slot
                );
            }

            if commit {
                app.update_with_delta(Duration::from_secs(2)).unwrap();
                drive_until(&mut app, |world| main_sector(world).2 == 2);
                let before_witness = app
                    .world()
                    .resource::<Assets<SceneAsset>>()
                    .slot_revision(witness_handle);
                write_scene(&witness, MISSING, 6);
                drive_until(&mut app, |world| {
                    world
                        .resource::<Assets<SceneAsset>>()
                        .slot_revision(witness_handle)
                        != before_witness
                });
                assert_eq!(
                    app.world()
                        .resource::<Assets<SceneAsset>>()
                        .slot_revision(first_handle),
                    first_slot
                );
            } else {
                assert!(
                    app.world_mut()
                        .unwrap()
                        .resource_mut::<SceneTransition>()
                        .cancel_transition()
                );
                drive_until(&mut app, |world| main_sector(world).2 == 5);
                let world = app.world();
                let (_, root, _) = main_sector(world);
                assert_eq!(world.get::<ChildOf>(root).unwrap().parent(), parent);
                assert_eq!(world.get::<Transform>(root), Some(&offset));
                assert_ne!(
                    world
                        .resource::<Assets<SceneAsset>>()
                        .slot_revision(first_handle),
                    first_slot
                );
            }
        }
    }

    #[test]
    fn an_queued_reload_waits_for_the_async_switch_outcome() {
        for outcome in ["success", "failure", "cancelled"] {
            let mut app = app(pack(true));
            app.add_plugin(SceneHotReloadPlugin::default()).unwrap();
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world_mut().unwrap();
            let first = FIRST.parse().unwrap();
            let second = SECOND.parse().unwrap();
            load_asset_sync::<SceneAsset>(world, second).unwrap();
            switch_scene_sync(world, first).unwrap();
            let before = main_sector(world);
            let incoming =
                world
                    .resource_mut::<SceneManager>()
                    .switch_scene_validated(second, move |_| {
                        if outcome == "failure" {
                            Err("rejected incoming scene".into())
                        } else {
                            Ok(())
                        }
                    });

            let event = publish_scene(world, 9);
            world.trigger(event);
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(matches!(
                app.world().resource::<SceneManager>().state(incoming),
                Some(SceneLoadState::LoadingDependencies { .. })
            ));
            assert_eq!(main_sector(app.world()), before);

            if outcome == "cancelled" {
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneManager>()
                    .despawn_scene(incoming);
                drive_until(&mut app, |world| main_sector(world).2 == 9);
                assert!(
                    app.world()
                        .resource::<SceneManager>()
                        .state(incoming)
                        .is_none()
                );
            } else {
                let state = settle(&mut app, incoming);
                if outcome == "failure" {
                    assert!(
                        matches!(state, SceneLoadState::Failed(message) if message.contains("rejected incoming scene"))
                    );
                    assert_eq!(main_sector(app.world()).2, 9);
                } else {
                    assert_eq!(state, SceneLoadState::Ready);
                    assert_eq!(main_sector(app.world()).0, incoming);
                }
            }
        }
    }

    fn publish_scene(world: &mut World, number: u32) -> AssetReloaded {
        let candidate = cook_scene(&document(number, None), &schemas(), |_| {
            Err::<SceneDocument, _>("unexpected prefab")
        })
        .unwrap();
        let reference = AssetProductRef::primary(FIRST.parse().unwrap());
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<SceneAsset>(reference)
            .unwrap();
        nara_asset::PreparedAsset::from_value(SceneAsset::from_cooked(candidate.bytes).unwrap())
            .publish(world, handle)
            .unwrap();
        AssetReloaded {
            reference,
            handle: handle.id(),
            version: world
                .resource::<AssetStates>()
                .version(handle.id())
                .unwrap(),
        }
    }

    #[test]
    fn an_old_version_or_an_unrelated_asset_cannot_replace_the_main_scene() {
        let mut app = app(pack(true));
        app.add_plugin(SceneHotReloadPlugin::default()).unwrap();
        let world = app.world_mut().unwrap();
        for id in [FIRST, SECOND] {
            load_asset_sync::<SceneAsset>(world, id.parse().unwrap()).unwrap();
        }
        switch_scene_sync(world, FIRST.parse().unwrap()).unwrap();
        let before = main_sector(world);
        let current = publish_scene(world, 9);
        for (id, old) in [(FIRST, true), (SECOND, false)] {
            let reference = AssetProductRef::primary(id.parse().unwrap());
            let handle = world
                .resource::<AssetServer>()
                .get_product_handle::<SceneAsset>(reference)
                .unwrap()
                .id();
            let version = world.resource::<AssetStates>().version(handle).unwrap();
            world.trigger(AssetReloaded {
                reference,
                handle,
                version: if old {
                    nara_asset::AssetVersion::ZERO
                } else {
                    version
                },
            });
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(main_sector(app.world()), before);
        let world = app.world_mut().unwrap();
        world.trigger(current);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(main_sector(app.world()).2, 9);
    }
}

#[test]
fn path_scene_load_reports_path_lookup_unsupported_on_pathless_npak() {
    let mut app = app(pack(true));
    let path = nara_asset::AssetPath::new("scenes/main.scene.ron").unwrap();
    let err = switch_scene_path_sync(app.world_mut().unwrap(), path.as_str()).unwrap_err();
    assert!(matches!(err, SceneError::PathLookupUnsupported(ref p) if p == &path));
}
