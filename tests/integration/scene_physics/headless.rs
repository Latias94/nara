use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nara::{
    asset::{
        AssetLoadError, AssetProductRef, AssetServer, AssetStates, LoadState, NpakEntryKind,
        RuntimeAssetBackend, RuntimeAssetMode, evict_runtime_asset,
        image::{ImageAsset, SamplerDescriptor},
        source::{MemoryAssetSource, asset_id_path},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset},
    },
    prelude::*,
    scene::{ResolveTilemapAssets, TilemapAsset},
};

const TILESET: &str = "0193f100-2222-7000-8000-000000000032";
const IMAGE: &str = "0193f100-2222-7000-8000-000000000033";

fn tileset() -> TileSetAsset {
    TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: IMAGE.parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition {
            solid: true,
            ..Default::default()
        }],
        terrains: Vec::new(),
        rules: Vec::new(),
    }
}

fn tilemap(cells: [u16; 2]) -> TilemapSource {
    TilemapSource {
        projection: Default::default(),
        tileset: nara::asset::AssetProductRef::primary(TILESET.parse().unwrap()),
        tile_size: Vec2::ONE,
        width: 2,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: cells.to_vec().into(),
    }
}

fn mount(
    entries: impl IntoIterator<Item = (AssetId, NpakEntryKind, Vec<u8>)>,
) -> RuntimeAssetSource {
    let mut files = MemoryAssetSource::new();
    let mut kinds = Vec::new();
    for (id, kind, bytes) in entries {
        files.insert(&asset_id_path(id), bytes).unwrap();
        kinds.push((id, kind));
    }
    RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, files, kinds)
}

fn tileset_source() -> RuntimeAssetSource {
    mount([
        (
            TILESET.parse().unwrap(),
            NpakEntryKind::TileSet,
            tileset().encode_cooked().unwrap(),
        ),
        (IMAGE.parse().unwrap(), NpakEntryKind::Image, Vec::new()),
    ])
}

fn headless(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    app.set_asset_source(source).unwrap();
    assert!(!app.world().contains_resource::<Assets<ImageAsset>>());
    app
}

fn drive_until(app: &mut App, ready: impl Fn(&World) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready(app.world()) {
        assert!(
            Instant::now() < deadline,
            "headless tilemap did not reach the expected state"
        );
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        std::thread::yield_now();
    }
}

#[test]
fn reserved_and_evicted_tilesets_build_headless_colliders() {
    let mut app = headless(tileset_source());
    let reference = AssetProductRef::primary(TILESET.parse().unwrap());
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<TileSetAsset>(reference)
        .unwrap();
    let entity = world.spawn(tilemap([1, 0])).id();
    drive_until(&mut app, |world| {
        world.get::<TilemapColliders2d>(entity).is_some()
    });
    let original = app
        .world()
        .get::<TilemapColliders2d>(entity)
        .unwrap()
        .entities()[0];

    let world = app.world_mut().unwrap();
    assert!(
        evict_runtime_asset::<TileSetAsset>(world, reference)
            .unwrap()
            .is_some()
    );
    world.get_mut::<TilemapSource>(entity).unwrap().cells.0 = vec![0, 1];
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world()
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities(),
        [original]
    );
    drive_until(&mut app, |world| world.get_entity(original).is_err());

    let world = app.world();
    assert!(
        world
            .resource::<Assets<TileSetAsset>>()
            .get(handle)
            .is_some()
    );
    let replacement = world.get::<TilemapColliders2d>(entity).unwrap().entities()[0];
    let collider = world.get::<CompoundCollider2d>(replacement).unwrap();
    assert_eq!(collider.boxes()[0].center, Vec2::new(1.5, 0.5));
}

struct ColdTileset {
    source: RuntimeAssetSource,
    resident: Arc<AtomicBool>,
    reads: Arc<AtomicUsize>,
}

impl RuntimeAssetBackend for ColdTileset {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self.resident.load(Ordering::Relaxed) {
            self.source.backend().read_asset(id, expected)
        } else {
            Err(AssetLoadError::NotResident {
                reference: AssetProductRef::primary(id),
            })
        }
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(u64::from(self.resident.load(Ordering::Acquire)))
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        if !self.resident.load(Ordering::Acquire) {
            return Err(AssetLoadError::NotResident { reference });
        }
        self.source.backend().probe_resident(reference, expected)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.source.backend().kind(id)
    }
}

#[test]
fn cold_tileset_resumes_after_prefetch_on_the_same_mount() {
    let resident = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut app = headless(RuntimeAssetSource::new(ColdTileset {
        source: tileset_source(),
        resident: Arc::clone(&resident),
        reads: Arc::clone(&reads),
    }));
    let id = TILESET.parse().unwrap();
    let entity = app.world_mut().unwrap().spawn(tilemap([1, 0])).id();
    drive_until(&mut app, |world| {
        let reference = AssetProductRef::primary(id);
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<TileSetAsset>(reference);
        handle
            .and_then(|handle| world.resource::<AssetStates>().state(handle.id()))
            .is_some_and(|state| state.load_state() == &LoadState::NotResident { reference })
    });
    for _ in 0..3 {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert!(app.world().get::<TilemapColliders2d>(entity).is_none());
    resident.store(true, Ordering::Release);
    drive_until(&mut app, |world| {
        world.get::<TilemapColliders2d>(entity).is_some()
    });
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn a_failed_tileset_load_recovers_when_the_source_is_remounted() {
    let id = TILESET.parse().unwrap();
    let mut app = headless(mount([(id, NpakEntryKind::TileSet, Vec::new())]));
    let entity = app.world_mut().unwrap().spawn(tilemap([1, 0])).id();
    drive_until(&mut app, |world| {
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<TileSetAsset>(AssetProductRef::primary(id));
        handle
            .and_then(|handle| world.resource::<AssetStates>().state(handle.id()))
            .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }))
    });
    assert!(app.world().get::<TilemapColliders2d>(entity).is_none());
    app.set_asset_source(tileset_source()).unwrap();
    drive_until(&mut app, |world| {
        world.get::<TilemapColliders2d>(entity).is_some()
    });
}

#[test]
fn fixed_step_never_uses_validation_from_before_a_source_edit() {
    for edit_tileset in [false, true] {
        let mut app = headless(tileset_source());
        let world = app.world_mut().unwrap();
        load_asset_sync::<TileSetAsset>(world, TILESET.parse().unwrap()).unwrap();
        let replacement = "0193f100-2222-7000-8000-000000000034".parse().unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<TileSetAsset>(AssetProductRef::primary(replacement))
            .unwrap();
        let mut inactive = tileset();
        inactive.tiles[0].solid = false;
        world
            .resource_mut::<Assets<TileSetAsset>>()
            .insert(handle, inactive);
        let entity = world.spawn(tilemap([1, 1])).id();

        app.add_systems(
            FixedUpdate,
            (move |time: Res<FixedTime>, mut sources: Query<&mut TilemapSource>| {
                if time.tick() == 2 {
                    let mut source = sources.get_mut(entity).unwrap();
                    if edit_tileset {
                        source.tileset = AssetProductRef::primary(replacement);
                        source.cells.0 = vec![0, 1];
                    } else {
                        source.cells.0 = vec![2, 1];
                    }
                }
            })
            .after(ResolveTilemapAssets)
            .before(Physics2dSet::Step),
        )
        .unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let original = app
            .world()
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities()[0];
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world()
                .get::<TilemapColliders2d>(entity)
                .unwrap()
                .entities(),
            [original]
        );
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let colliders = world.get::<TilemapColliders2d>(entity).unwrap().entities();
        if edit_tileset {
            assert!(colliders.is_empty());
            assert!(world.get_entity(original).is_err());
        } else {
            assert_eq!(colliders, [original]);
            let map = world.entity(entity);
            assert!(
                map.get::<TilemapAsset>()
                    .unwrap()
                    .ready(
                        &map.get_ref::<TilemapSource>().unwrap(),
                        world.resource::<Assets<TileSetAsset>>()
                    )
                    .is_none()
            );
        }
    }
}

#[cfg(feature = "scene-cook")]
#[test]
fn invalid_tilesets_are_rejected_before_scene_and_prefab_commit() {
    use nara::{
        reflect::ComponentSchemaCatalog,
        scene::{
            authoring::{SceneDocument, SceneEntity},
            cook::{cook_flattened_scene, cook_prefab},
        },
    };

    for wrong_kind in [false, true] {
        let first = "0193f100-2222-7000-8000-000000000031".parse().unwrap();
        let second = "0193f100-2222-7000-8000-000000000035".parse().unwrap();
        let prefab = "0193f100-2222-7000-8000-000000000036".parse().unwrap();
        let schemas = ComponentSchemaCatalog::default();
        let doc = |with_tilemap| {
            let mut doc =
                SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
            let mut row = SceneEntity::new(
                "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap(),
                "Map",
            );
            if with_tilemap {
                row.set(&tilemap([if wrong_kind { 1 } else { 2 }, 0]))
                    .unwrap();
            }
            doc.entities.push(row);
            doc
        };
        let prefab_bytes = cook_prefab(prefab, &doc(true), &schemas, |_| {
            Err("unexpected nested prefab")
        })
        .unwrap()
        .bytes;
        let mut app = headless(mount([
            (
                first,
                NpakEntryKind::Scene,
                cook_flattened_scene(&doc(false), &schemas).unwrap().bytes,
            ),
            (
                second,
                NpakEntryKind::Scene,
                cook_flattened_scene(&doc(true), &schemas).unwrap().bytes,
            ),
            (prefab, NpakEntryKind::Prefab, prefab_bytes),
            (
                TILESET.parse().unwrap(),
                if wrong_kind {
                    NpakEntryKind::Image
                } else {
                    NpakEntryKind::TileSet
                },
                tileset().encode_cooked().unwrap(),
            ),
            (IMAGE.parse().unwrap(), NpakEntryKind::Image, Vec::new()),
        ]));
        let world = app.world_mut().unwrap();
        let original = switch_scene_sync(world, first).unwrap();
        let root = *world
            .resource::<SceneManager>()
            .entities(original)
            .unwrap()
            .values()
            .next()
            .unwrap();
        let assert_error = |error: SceneError| {
            if wrong_kind {
                assert!(
                    matches!(
                        error,
                        SceneError::AssetKindMismatch {
                            expected: NpakEntryKind::TileSet,
                            ..
                        }
                    ),
                    "{error}"
                );
            } else {
                assert!(
                    matches!(error, SceneError::DependencyValidationFailed { ref message, .. } if message.contains("selects tile 2")),
                    "{error}"
                );
            }
        };
        assert_error(switch_scene_sync(world, second).unwrap_err());
        assert_error(
            instantiate_prefab_sync(world, prefab, PrefabInstantiateOptions::default())
                .unwrap_err(),
        );
        let pending = world.resource_mut::<SceneManager>().switch_scene(second);
        drive_until(&mut app, |world| {
            matches!(
                world.resource::<SceneManager>().state(pending),
                Some(SceneLoadState::Failed(_))
            )
        });
        let world = app.world_mut().unwrap();
        assert_eq!(
            world.resource::<SceneManager>().main_instance(),
            Some(original)
        );
        assert!(world.get_entity(root).is_ok());
        assert_eq!(world.query::<&TilemapSource>().iter(world).count(), 0);
    }
}
