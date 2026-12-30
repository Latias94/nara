#[cfg(all(
    feature = "scene-cooked",
    feature = "physics-2d",
    feature = "runtime-2d"
))]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
#[cfg(all(
    feature = "scene-cooked",
    feature = "physics-2d",
    any(feature = "runtime-2d", feature = "scene-cook")
))]
use {
    nara::asset::source::{MemoryAssetSource, asset_id_path},
    std::time::{Duration, Instant},
};

#[cfg(all(
    feature = "scene-cooked",
    feature = "physics-2d",
    feature = "runtime-2d"
))]
use nara::asset::{
    AssetError, AssetLoadError, AssetStates, LoadState, NpakEntryKind, RuntimeAssetBackend,
    RuntimeAssetMode, image::SamplerDescriptor,
};
use nara::prelude::*;
#[cfg(all(feature = "runtime-2d", feature = "scene-cook", feature = "physics-2d"))]
use nara::{
    reflect::ComponentSchemaCatalog,
    render2d::tilemap::TileChunkCoord,
    scene::{
        authoring::{SceneDocument, SceneEntity},
        cook::cook_flattened_scene,
    },
};

#[cfg(all(
    feature = "scene-cook",
    feature = "physics-2d",
    feature = "presentation-2d",
    feature = "render-wgpu",
))]
mod gpu;

#[cfg(all(
    feature = "scene-cooked",
    feature = "physics-2d",
    not(feature = "runtime-2d")
))]
mod headless;

#[test]
fn fixed_batch_polls_services_once_before_the_first_tick() {
    #[derive(Default, Resource)]
    struct Trace(Vec<&'static str>);

    let mut app = App::new();
    app.init_resource::<Trace>()
        .unwrap()
        .add_systems(CoreStage::TaskUpdate, |mut trace: ResMut<Trace>| {
            trace.0.push("services")
        })
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, |mut trace: ResMut<Trace>| {
            trace.0.push("tick")
        })
        .unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    let count = std::num::NonZeroU32::new(3).unwrap();
    assert_eq!(
        app.step_fixed_batch(step, count)
            .unwrap()
            .status
            .fixed_steps,
        3
    );
    assert_eq!(
        app.world().resource::<Trace>().0,
        ["services", "tick", "tick", "tick"]
    );
}

#[cfg(all(feature = "runtime-2d", feature = "scene-cook", feature = "physics-2d"))]
#[test]
fn cooked_tiles_rebuild_only_dirty_render_chunks_and_generate_merged_colliders() {
    let scene_id = "0193f100-2222-7000-8000-000000000031".parse().unwrap();
    let tileset_id = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000033".parse().unwrap();
    let mut document = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
    let mut row = SceneEntity::new(
        "4f99b200-2a5e-4872-8d3d-000000000006".parse().unwrap(),
        "Tiles",
    );
    row.set(&TilemapSource {
        projection: Default::default(),
        tileset: nara::asset::AssetProductRef::primary(tileset_id),
        tile_size: Vec2::ONE,
        width: 33,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: -1,
        cells: vec![1; 33].into(),
    })
    .unwrap();
    document.entities.push(row);
    let scene = cook_flattened_scene(&document, &ComponentSchemaCatalog::default()).unwrap();
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: image_id,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition {
            solid: true,
            ..Default::default()
        }],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let mut source = MemoryAssetSource::new();
    let mut kinds = Vec::new();
    for (id, kind, bytes) in [
        (scene_id, NpakEntryKind::Scene, scene.bytes),
        (
            tileset_id,
            NpakEntryKind::TileSet,
            tileset.encode_cooked().unwrap(),
        ),
        (
            image_id,
            NpakEntryKind::Image,
            image.encode_cooked().unwrap(),
        ),
    ] {
        kinds.push((id, kind));
        source.insert(&asset_id_path(id), bytes).unwrap();
    }
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        source,
        kinds,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let scene = switch_scene_sync(world, scene_id).unwrap();
    let entity = *world
        .resource::<SceneManager>()
        .entities(scene)
        .unwrap()
        .values()
        .next()
        .unwrap();
    load_asset_sync::<ImageAsset>(world, image_id).unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world()
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities()
            .len(),
        2
    );
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.cell_count(), 33);
    let chunks = map.chunk_revisions().collect::<Vec<_>>();
    assert_eq!(chunks.len(), 2);

    let world = app.world();
    let colliders = world.get::<TilemapColliders2d>(entity).unwrap();
    assert_eq!(colliders.entities().len(), 2);
    assert!(colliders.entities().iter().all(|&entity| {
        world
            .get::<CompoundCollider2d>(entity)
            .unwrap()
            .boxes()
            .len()
            == 1
            && world
                .resource::<PhysicsWorld2d>()
                .body_error(entity)
                .is_none()
    }));

    app.world_mut()
        .unwrap()
        .get_mut::<TilemapSource>(entity)
        .unwrap()
        .cells
        .0[32] = 0;
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.cell_count(), 32);
    assert_eq!(map.chunk_revisions().collect::<Vec<_>>(), [chunks[0]]);
    assert_eq!(chunks[0].coord, TileChunkCoord::new(0, 0));
    assert_eq!(
        app.world()
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities()
            .len(),
        1
    );

    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(scene);
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(app.world().get_entity(entity).is_err());
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .compound_colliders()
            .count(),
        0
    );
}

#[cfg(all(
    feature = "scene-cooked",
    feature = "physics-2d",
    feature = "runtime-2d"
))]
#[test]
fn tilemap_recovers_an_evicted_image_and_tileset_on_the_same_mount() {
    use std::sync::{Mutex, mpsc};

    struct ReadBarrier {
        entered: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    struct RequestCounter {
        source: RuntimeAssetSource,
        tileset_id: AssetId,
        tileset_requests: Arc<AtomicUsize>,
        tileset_reads: Arc<AtomicUsize>,
        barrier: Arc<Mutex<Option<ReadBarrier>>>,
    }

    impl RuntimeAssetBackend for RequestCounter {
        fn mode(&self) -> RuntimeAssetMode {
            self.source.backend().mode()
        }

        fn read_asset(
            &self,
            id: AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            let barrier = if id == self.tileset_id {
                self.tileset_reads.fetch_add(1, Ordering::Relaxed);
                self.barrier.lock().unwrap().take()
            } else {
                None
            };
            if let Some(ReadBarrier { entered, resume }) = barrier {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(15)).unwrap();
            }
            self.source.backend().read_asset(id, expected)
        }

        fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
            if expected == NpakEntryKind::TileSet {
                self.tileset_requests.fetch_add(1, Ordering::Relaxed);
            }
            self.source.backend().validate_kind(id, expected)
        }
    }

    let tileset_id = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000033".parse().unwrap();
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: image_id,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default()],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(tileset_id), tileset.encode_cooked().unwrap())
        .unwrap();
    files
        .insert(&asset_id_path(image_id), image.encode_cooked().unwrap())
        .unwrap();
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, files);
    let tileset_requests = Arc::new(AtomicUsize::new(0));
    let tileset_reads = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Mutex::new(None));
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(RequestCounter {
        source,
        tileset_id,
        tileset_requests: tileset_requests.clone(),
        tileset_reads: tileset_reads.clone(),
        barrier: barrier.clone(),
    }))
    .unwrap();
    crate::spatial_schedules::assert_strict_schedule(&mut app, CoreStage::FixedUpdate);
    let world = app.world_mut().unwrap();
    let tileset = load_asset_sync::<TileSetAsset>(world, tileset_id).unwrap();
    let image = load_asset_sync::<ImageAsset>(world, image_id).unwrap();
    let entity = world
        .spawn(TilemapSource {
            projection: Default::default(),
            tileset: nara::asset::AssetProductRef::primary(tileset_id),
            tile_size: Vec2::ONE,
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: vec![1, 0].into(),
        })
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let first = TileCoord::new(0, 0);
    let second = TileCoord::new(1, 0);
    let has_cell = |app: &App, coord| {
        app.world()
            .get::<Tilemap>(entity)
            .is_some_and(|map| map.get_cell(coord).is_some())
    };
    assert!(has_cell(&app, first));

    let drive_until_cell = |app: &mut App, coord| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !has_cell(app, coord) {
            assert!(Instant::now() < deadline, "tilemap assets did not reload");
            app.update_with_delta(Duration::ZERO).unwrap();
            std::thread::yield_now();
        }
    };
    let world = app.world_mut().unwrap();
    world.get_mut::<Tilemap>(entity).unwrap().sort_key = 42;
    assert!(
        world
            .resource_mut::<Assets<ImageAsset>>()
            .remove(image)
            .is_some()
    );
    let states = world.resource::<AssetStates>();
    assert_eq!(
        states.state(image.id()).unwrap().load_state(),
        &LoadState::Loaded
    );
    world.get_mut::<TilemapSource>(entity).unwrap().cells.0 = vec![0, 1];
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(has_cell(&app, first));
    drive_until_cell(&mut app, second);
    assert!(
        app.world()
            .resource::<Assets<ImageAsset>>()
            .get(image)
            .is_some()
    );

    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource_mut::<Assets<TileSetAsset>>()
            .remove(tileset)
            .is_some()
    );
    let states = world.resource::<AssetStates>();
    assert_eq!(
        states.state(tileset.id()).unwrap().load_state(),
        &LoadState::Loaded
    );
    world.get_mut::<TilemapSource>(entity).unwrap().cells.0 = vec![1, 0];
    let mount = world.resource::<AssetServer>().runtime_source_generation();
    let before = tileset_requests.load(Ordering::Relaxed);
    let reads_before = tileset_reads.load(Ordering::Relaxed);
    let (entered, waiting) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *barrier.lock().unwrap() = Some(ReadBarrier { entered, resume });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        match waiting.recv_timeout(Duration::from_millis(5)) {
            Ok(()) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                assert!(Instant::now() < deadline, "tileset read did not begin");
            }
            Err(error) => panic!("tileset read barrier disconnected: {error}"),
        }
    }
    for _ in 0..3 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(tileset_requests.load(Ordering::Relaxed), before + 1);
        assert_eq!(tileset_reads.load(Ordering::Relaxed), reads_before + 1);
        assert!(has_cell(&app, second));
        assert!(!has_cell(&app, first));
    }
    release.send(()).unwrap();
    drive_until_cell(&mut app, first);
    assert!(
        app.world()
            .resource::<Assets<TileSetAsset>>()
            .get(tileset)
            .is_some()
    );
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .runtime_source_generation(),
        mount
    );
    assert_eq!(tileset_requests.load(Ordering::Relaxed), before + 1);
    assert_eq!(tileset_reads.load(Ordering::Relaxed), reads_before + 1);
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert!(map.get_cell(second).is_none());
    assert_eq!(map.sort_key, 42);
}

#[cfg(all(feature = "scene-cook", feature = "physics-2d"))]
#[test]
fn switching_scenes_retires_dynamic_bodies_and_keeps_new_roots_physical() {
    let first: AssetId = "0193f100-2222-7000-8000-000000000031".parse().unwrap();
    let second: AssetId = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let mut source = MemoryAssetSource::new();
    for (scene, x) in [(first, 0.0), (second, 4.0)] {
        let text = format!(
            r#"Scene(version: 1, id: "681a78dc-b6ab-4f3a-8eb6-4742d2ced237",
            entities: [(id: "4f99b200-2a5e-4872-8d3d-000000000001", name: "Falling orb",
                components: {{"nara.Transform": (translation: ({x:?}, 10.0, 0.0))}})])"#,
        );
        source
            .insert(&asset_id_path(scene), text.as_bytes())
            .unwrap();
    }
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        source,
    ))
    .unwrap();
    let initial = switch_scene_sync(app.world_mut().unwrap(), first).unwrap();
    let old_body = add_body(&mut app, initial);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_physics(&app, old_body);

    for id in [second, first, second, first] {
        let previous = app
            .world()
            .resource::<SceneManager>()
            .main_instance()
            .unwrap();
        let previous = *app
            .world()
            .resource::<SceneManager>()
            .entities(previous)
            .unwrap()
            .values()
            .next()
            .unwrap();
        let next = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .switch_scene(id);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            let state = app.world().resource::<SceneManager>().state(next).unwrap();
            if state == &SceneLoadState::Ready {
                break;
            }
            assert!(!matches!(state, SceneLoadState::Failed(_)), "{state:?}");
            assert!(Instant::now() < deadline, "scene did not load");
            std::thread::yield_now();
        }
        let body = add_body(&mut app, next);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(app.world().get_entity(previous).is_err());
        assert_physics(&app, body);
    }
    assert_eq!(app.world().resource::<Assets<SceneAsset>>().len(), 2);
}

#[cfg(all(feature = "scene-cook", feature = "physics-2d"))]
fn add_body(app: &mut App, instance: SceneInstanceId) -> Entity {
    let world = app.world_mut().unwrap();
    let body = *world
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(world.get::<SceneMember>(body), Some(&SceneMember(instance)));
    assert!(world.get::<ChildOf>(body).is_none());
    world
        .entity_mut(body)
        .insert((RigidBody2d::Dynamic, Collider2d::Circle { radius: 0.5 }));
    body
}

#[cfg(all(feature = "scene-cook", feature = "physics-2d"))]
fn assert_physics(app: &App, body: Entity) {
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(body), None);
    assert_eq!(
        physics
            .colliders()
            .map(|shape| shape.entity)
            .collect::<Vec<_>>(),
        [body]
    );
    assert!(world.get::<Transform>(body).unwrap().translation.y < 10.0);
}
