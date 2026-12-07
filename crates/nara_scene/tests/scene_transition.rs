#![cfg(all(feature = "runtime", feature = "cook"))]

use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bevy_ecs::{
    hierarchy::ChildOf,
    lifecycle::HookContext,
    message::MessageCursor,
    prelude::{Component, Entity, Messages, Resource, World},
    world::DeferredWorld,
};
use nara_app::{App, RuntimeTimeSettings, VirtualTime};
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetLoadContext, AssetLoadError,
    AssetLoader, AssetPlugin, AssetProductRef, AssetServer, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource, SegmentBudgetConfig, SegmentError, SegmentGet, SegmentHttpResponse,
    SegmentMemory, SegmentSink, SegmentTransport, SegmentedAssetBackend,
    cooked::{
        AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression,
        NpakInput, SegmentId, encode_npak,
    },
    load_asset_sync, prepare_asset_product,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, Schema};
use nara_scene::{
    RegisterSceneComponent, SceneAsset, SceneError, SceneInstanceId, SceneLoadState, SceneManager,
    SceneMember, ScenePlugin, SceneTransition, SceneTransitionClock, SceneTransitionEvent,
    SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    cook::cook_scene,
    switch_scene_sync,
};

const A: u128 = 1;
const B: u128 = 2;
const BAD: u128 = 3;
const SHARED: u128 = 4;
const A_ONLY: u128 = 5;
const LEAF: u128 = 6;
const OPTIONAL: u128 = 7;
const EMBEDDED: u128 = 8;
const EMBEDDED_LEAF: u128 = 9;

fn asset(id: u128) -> AssetId {
    AssetId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap()
}

fn product(id: u128) -> AssetProductRef {
    AssetProductRef::primary(asset(id))
}

fn entity(id: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap()
}

#[derive(Component, Default)]
struct RequiredMarker;

#[derive(Component, Schema, Debug, PartialEq)]
#[require(RequiredMarker)]
#[schema(crate = "nara_reflect", id = "fixture.TransitionSector", version = 1)]
struct Sector {
    number: u32,
}

struct ImageLoader(Option<AssetProductRef>);

impl AssetLoader for ImageLoader {
    type Asset = Vec<u8>;
    type Error = AssetLoadError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Image)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if let Some(reference) = self.0 {
            context.read_product_dependency(reference, Some(NpakEntryKind::Raw))?;
        }
        context.record_dependency(AssetDependencyEdge::new(
            product(LEAF),
            Some(NpakEntryKind::Raw),
            AssetDependencyKind::Preload,
        ));
        context.record_dependency(AssetDependencyEdge::new(
            product(OPTIONAL),
            Some(NpakEntryKind::Audio),
            AssetDependencyKind::Weak,
        ));
        Ok(bytes.to_vec())
    }
}

struct RawLoader;

impl AssetLoader for RawLoader {
    type Asset = usize;
    type Error = Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Ok(bytes.len())
    }
}

struct MaterialLoader;

impl AssetLoader for MaterialLoader {
    type Asset = ();
    type Error = Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Material)
    }

    fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Ok(())
    }
}

fn scene(id: u128) -> Vec<u8> {
    let schema = ComponentSchemaCatalog::from_components([Sector::type_schema().unwrap()]).unwrap();
    let mut scene =
        SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap());
    let mut root = SceneEntity::new(entity(21), "Sector");
    root.set(&Sector { number: id as u32 }).unwrap();
    root.set(&SpriteSource {
        image: Some(asset(SHARED)),
        material: (id == A).then(|| asset(A_ONLY)),
        ..Default::default()
    })
    .unwrap();
    let mut child = SceneEntity::new(entity(22), "Child");
    child.parent = Some(root.id);
    scene.entities.extend([root, child]);
    cook_scene(&scene, &schema, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap()
    .bytes
}

fn memory_source() -> RuntimeAssetSource {
    let entries = [
        (A, NpakEntryKind::Scene, scene(A)),
        (B, NpakEntryKind::Scene, scene(B)),
        (BAD, NpakEntryKind::Scene, b"invalid scene".to_vec()),
        (SHARED, NpakEntryKind::Image, vec![1]),
        (A_ONLY, NpakEntryKind::Material, vec![2]),
        (LEAF, NpakEntryKind::Raw, vec![3]),
        (EMBEDDED, NpakEntryKind::Raw, vec![4]),
        (EMBEDDED_LEAF, NpakEntryKind::Raw, vec![5]),
    ];
    let mut files = MemoryAssetSource::new();
    let kinds = entries.map(|(id, kind, bytes)| {
        files
            .insert(&asset_product_path(product(id)), bytes)
            .unwrap();
        (product(id), kind)
    });
    RuntimeAssetSource::from_memory_products(RuntimeAssetMode::Cooked, files, kinds)
}

fn app(source: RuntimeAssetSource, register_hooks: impl FnOnce(&mut World)) -> App {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<Sector>().unwrap();
    app.register_asset_loader(ImageLoader(None)).unwrap();
    app.register_asset_loader(RawLoader).unwrap();
    app.register_asset_loader(MaterialLoader).unwrap();
    app.set_asset_source(source).unwrap();
    register_hooks(app.world_mut().unwrap());
    app.update_with_delta(Duration::ZERO).unwrap();
    app
}

fn remove_required_marker(mut world: DeferredWorld<'_>, context: HookContext) {
    if world.get::<Sector>(context.entity).unwrap().number == B as u32 {
        world
            .commands()
            .entity(context.entity)
            .remove::<RequiredMarker>();
    }
}

fn install_failing_hook(world: &mut World) {
    world
        .register_component_hooks::<Sector>()
        .on_add(remove_required_marker);
}

fn leases(world: &World, ids: impl IntoIterator<Item = u128>) -> Vec<usize> {
    let registry = world.resource::<AssetServer>().leases();
    ids.into_iter()
        .map(|id| registry.lease_count(product(id)))
        .collect()
}

fn assert_original(
    world: &World,
    instance: SceneInstanceId,
    snapshot: &BTreeMap<EntityUuid, Entity>,
    revision: u64,
    entity_count: usize,
) {
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(instance));
    assert_eq!(manager.entities(instance), Some(snapshot));
    assert_eq!(manager.revision(), revision);
    assert_eq!(
        manager.ready_instances().collect::<Vec<_>>(),
        [(instance, asset(A))]
    );
    assert_eq!(
        world.get::<Sector>(snapshot[&entity(21)]),
        Some(&Sector { number: A as u32 })
    );
    assert!(world.get::<RequiredMarker>(snapshot[&entity(21)]).is_some());
    assert_eq!(
        world
            .get::<ChildOf>(snapshot[&entity(22)])
            .unwrap()
            .parent(),
        snapshot[&entity(21)]
    );
    assert_eq!(world.iter_entities().count(), entity_count);
    assert_eq!(
        leases(world, [A, B, SHARED, A_ONLY, LEAF, OPTIONAL]),
        [1, 0, 1, 1, 1, 0]
    );
}

#[test]
fn staged_component_loss_and_invalid_scene_roll_back_without_superseding_a_queued_switch() {
    let mut app = app(memory_source(), install_failing_hook);
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    let manager = world.resource::<SceneManager>();
    let snapshot = manager.entities(original).unwrap().clone();
    let revision = manager.revision();
    let entity_count = world.iter_entities().count();
    let pending = world.resource_mut::<SceneManager>().switch_scene(asset(A));
    assert!(switch_scene_sync(world, asset(BAD)).is_err());
    assert_original(world, original, &snapshot, revision, entity_count);
    assert!(
        matches!(switch_scene_sync(world, asset(B)), Err(SceneError::ActivationCancelled { scene_id }) if scene_id == asset(B))
    );
    assert_original(world, original, &snapshot, revision, entity_count);
    assert_eq!(
        world.resource::<SceneManager>().state(pending),
        Some(&SceneLoadState::LoadingScene)
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(pending)
    );
}

#[test]
fn retirement_observes_overlapping_pins_and_unload_releases_the_new_closure() {
    #[derive(Resource, Default)]
    struct RetiringCounts(Vec<usize>);

    let mut app = app(memory_source(), |world| {
        world.init_resource::<RetiringCounts>();
        world
            .register_component_hooks::<Sector>()
            .on_remove(|mut world, _| {
                let registry = world.resource::<AssetServer>().leases();
                let counts =
                    [A, B, SHARED, A_ONLY, LEAF].map(|id| registry.lease_count(product(id)));
                world.resource_mut::<RetiringCounts>().0.extend(counts);
            });
    });
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    let new = switch_scene_sync(world, asset(B)).unwrap();
    let manager = world.resource::<SceneManager>();
    assert_eq!(
        manager.asset_lease(original).map(|lease| lease.products()),
        None
    );
    assert_eq!(
        manager.asset_lease(new).unwrap().products(),
        [B, SHARED, LEAF].map(product)
    );
    assert_eq!(world.resource::<RetiringCounts>().0, [1, 1, 2, 1, 2]);
    assert_eq!(
        leases(world, [A, B, SHARED, A_ONLY, LEAF, OPTIONAL]),
        [0, 1, 1, 0, 1, 0]
    );
    world.resource_mut::<SceneManager>().despawn_scene(new);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .leased_products()
            .is_empty()
    );
}

#[test]
fn scene_closure_follows_registered_edges_of_an_embedded_product() {
    let source = memory_source();
    let mut app = app(source.clone(), |_| {});
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, asset(SHARED)).unwrap();
    prepare_asset_product(
        &source,
        product(SHARED),
        &ImageLoader(Some(product(EMBEDDED))),
    )
    .unwrap()
    .publish(world, handle)
    .unwrap();
    world.resource_mut::<AssetServer>().set_dependencies(
        product(EMBEDDED),
        [AssetDependencyEdge::new(
            product(EMBEDDED_LEAF),
            Some(NpakEntryKind::Raw),
            AssetDependencyKind::Hard,
        )],
    );
    let instance = switch_scene_sync(world, asset(B)).unwrap();
    assert_eq!(
        world
            .resource::<SceneManager>()
            .asset_lease(instance)
            .unwrap()
            .products(),
        [B, SHARED, LEAF, EMBEDDED, EMBEDDED_LEAF].map(product)
    );
    let server = world.resource::<AssetServer>();
    assert!(
        server
            .get_product_handle::<usize>(product(EMBEDDED_LEAF))
            .is_some()
    );
    assert!(
        server
            .get_product_handle::<usize>(product(EMBEDDED))
            .is_none()
    );
}

fn begin(
    world: &mut World,
    request: SceneTransitionRequest,
) -> MessageCursor<SceneTransitionEvent> {
    let cursor = world
        .resource::<Messages<SceneTransitionEvent>>()
        .get_cursor_current();
    world
        .resource_mut::<SceneTransition>()
        .begin_transition(request)
        .unwrap();
    cursor
}

fn step(
    app: &mut App,
    millis: u64,
    cursor: &mut MessageCursor<SceneTransitionEvent>,
    events: &mut Vec<SceneTransitionEvent>,
) {
    app.update_with_delta(Duration::from_millis(millis))
        .unwrap();
    events.extend(
        cursor
            .read(app.world().resource::<Messages<SceneTransitionEvent>>())
            .cloned(),
    );
}

fn progress(app: &App, phase: SceneTransitionPhase, alpha: f32) {
    let transition = app.world().resource::<SceneTransition>();
    assert_eq!(transition.phase(), phase);
    assert_eq!(transition.fade_alpha(), alpha);
}

#[test]
fn immediate_replacement_emits_the_full_ordered_lifecycle_in_one_ready_tick() {
    let mut app = app(memory_source(), |_| {});
    progress(&app, SceneTransitionPhase::Idle, 0.0);
    let world = app.world_mut().unwrap();
    let old = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let scene_id = asset(B);
    let mut cursor = begin(
        world,
        SceneTransitionRequest::new(scene_id, SceneTransitionKind::Immediate),
    );
    let mut events = Vec::new();
    step(&mut app, 0, &mut cursor, &mut events);
    let new = app
        .world()
        .resource::<SceneManager>()
        .main_instance()
        .unwrap();
    assert_ne!(old, new);
    assert_eq!(
        events,
        [
            SceneTransitionEvent::Started { scene_id },
            SceneTransitionEvent::PhaseChanged {
                scene_id,
                phase: SceneTransitionPhase::Exiting { progress: 0.0 }
            },
            SceneTransitionEvent::PhaseChanged {
                scene_id,
                phase: SceneTransitionPhase::Loading {
                    progress: 1.0,
                    loaded: 3,
                    total: 3
                }
            },
            SceneTransitionEvent::Committed {
                old_instance: Some(old),
                new_instance: new,
                scene_id
            },
            SceneTransitionEvent::PhaseChanged {
                scene_id,
                phase: SceneTransitionPhase::Entering { progress: 0.0 }
            },
            SceneTransitionEvent::PhaseChanged {
                scene_id,
                phase: SceneTransitionPhase::Idle
            },
            SceneTransitionEvent::Completed {
                instance: new,
                scene_id
            },
        ]
    );
    progress(&app, SceneTransitionPhase::Idle, 0.0);
}

#[test]
fn fade_uses_real_time_while_paused_and_holds_before_committing() {
    let mut app = app(memory_source(), |_| {});
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let old = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let parent = world.spawn_empty().id();
    let mut request = SceneTransitionRequest::new(
        asset(B),
        SceneTransitionKind::Fade {
            out_duration: Duration::from_millis(100),
            hold_min_duration: Duration::from_millis(80),
            in_duration: Duration::from_millis(100),
        },
    );
    request.options = request.options.with_parent(parent);
    request.hold_min_duration = Some(Duration::from_millis(100));
    let mut cursor = begin(world, request);
    let mut events = Vec::new();
    step(&mut app, 25, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Exiting { progress: 0.25 }, 0.25);
    assert_eq!(leases(app.world(), [A, B, SHARED]), [1, 1, 2]);
    step(&mut app, 75, &mut cursor, &mut events);
    progress(
        &app,
        SceneTransitionPhase::Loading {
            progress: 1.0,
            loaded: 3,
            total: 3,
        },
        1.0,
    );
    step(&mut app, 99, &mut cursor, &mut events);
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(old)
    );
    step(&mut app, 1, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Entering { progress: 0.0 }, 1.0);
    let manager = app.world().resource::<SceneManager>();
    let new = manager.main_instance().unwrap();
    assert_ne!(new, old);
    let root = manager.entities(new).unwrap()[&entity(21)];
    assert_eq!(app.world().get::<ChildOf>(root).unwrap().parent(), parent);
    assert!(
        !app.world_mut()
            .unwrap()
            .resource_mut::<SceneTransition>()
            .cancel_transition()
    );
    step(&mut app, 25, &mut cursor, &mut events);
    progress(
        &app,
        SceneTransitionPhase::Entering { progress: 0.25 },
        0.75,
    );
    step(&mut app, 75, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Idle, 0.0);
    assert_eq!(
        app.world().resource::<VirtualTime>().elapsed,
        Duration::ZERO
    );
    assert!(events.contains(&SceneTransitionEvent::Committed {
        old_instance: Some(old),
        new_instance: new,
        scene_id: asset(B)
    }));
    assert_eq!(
        events.last(),
        Some(&SceneTransitionEvent::Completed {
            instance: new,
            scene_id: asset(B)
        })
    );
}

#[test]
fn virtual_clock_can_stay_paused_and_cancel_releases_a_ready_preload() {
    let mut app = app(memory_source(), |_| {});
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let manager = world.resource::<SceneManager>();
    let snapshot = manager.entities(original).unwrap().clone();
    let revision = manager.revision();
    let entity_count = world.iter_entities().count();
    let mut request = SceneTransitionRequest::new(
        asset(B),
        SceneTransitionKind::Custom {
            out_duration: Duration::from_millis(50),
            in_duration: Duration::from_millis(50),
        },
    );
    request.clock = SceneTransitionClock::Virtual;
    let mut cursor = begin(world, request);
    assert!(matches!(
        world
            .resource_mut::<SceneTransition>()
            .begin_transition(request),
        Err(SceneError::TransitionInProgress)
    ));
    let mut events = Vec::new();
    step(&mut app, 150, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Exiting { progress: 0.0 }, 0.0);
    assert_eq!(leases(app.world(), [A, B, SHARED, LEAF]), [1, 1, 2, 2]);
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneTransition>()
            .cancel_transition()
    );
    step(&mut app, 0, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Idle, 0.0);
    assert_eq!(
        events.last(),
        Some(&SceneTransitionEvent::Cancelled { scene_id: asset(B) })
    );
    assert_original(app.world(), original, &snapshot, revision, entity_count);
}

#[test]
fn transitions_report_preload_and_commit_failures_and_release_all_incoming_pins() {
    let mut app = app(memory_source(), install_failing_hook);
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let manager = world.resource::<SceneManager>();
    let snapshot = manager.entities(original).unwrap().clone();
    let revision = manager.revision();
    let entity_count = world.iter_entities().count();
    for (target, expected) in [(BAD, "failed"), (B, "cancelled during activation")] {
        let scene_id = asset(target);
        let mut cursor = begin(
            app.world_mut().unwrap(),
            SceneTransitionRequest::new(scene_id, SceneTransitionKind::Immediate),
        );
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            step(&mut app, 0, &mut cursor, &mut events);
            if app.world().resource::<SceneTransition>().phase() == SceneTransitionPhase::Idle {
                break;
            }
            assert!(Instant::now() < deadline, "transition did not settle");
            std::thread::yield_now();
        }
        assert!(
            matches!(events.last(), Some(SceneTransitionEvent::Failed { scene_id: id, message }) if *id == scene_id && message.contains(expected))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SceneTransitionEvent::Committed { .. }))
        );
        assert_eq!(leases(app.world(), [target]), [0]);
        assert_original(app.world(), original, &snapshot, revision, entity_count);
    }
}

#[derive(Clone, Default)]
struct ManualTransport(Arc<Mutex<Vec<(SegmentGet, SegmentSink)>>>);

impl SegmentTransport for ManualTransport {
    fn get(
        &self,
        request: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        self.0.lock().unwrap().push((request, sink));
        Ok(Box::new(()))
    }
}

fn segment(bytes: &[u8]) -> AssetSegmentDescriptor {
    AssetSegmentDescriptor {
        digest: blake3::hash(bytes),
        byte_len: bytes.len() as u64,
        product_count: 1,
        dependencies: vec![],
    }
}

#[test]
fn a_cold_transition_cancels_its_fetch_and_can_restart_to_commit() {
    let boot = product(99);
    let later = SegmentId(1);
    let boot_pack = encode_npak(&[NpakInput::for_product(
        boot,
        NpakEntryKind::Raw,
        b"boot",
        NpakCompression::None,
    )])
    .unwrap();
    let target = scene(B);
    let later_pack = encode_npak(&[NpakInput::for_product(
        product(B),
        NpakEntryKind::Scene,
        &target,
        NpakCompression::None,
    )])
    .unwrap();
    let manifest = AssetBuildManifest::new(
        segment(&boot_pack),
        vec![segment(&later_pack)],
        [
            (
                boot,
                AssetSegmentProduct {
                    segment: SegmentId::BOOT,
                    kind: NpakEntryKind::Raw,
                },
            ),
            (
                product(B),
                AssetSegmentProduct {
                    segment: later,
                    kind: NpakEntryKind::Scene,
                },
            ),
        ]
        .into(),
    )
    .unwrap();
    let transport = ManualTransport::default();
    let backend =
        SegmentedAssetBackend::new(manifest, transport.clone(), SegmentBudgetConfig::default());
    let source =
        RuntimeAssetSource::new(backend.clone()).with_product_overrides([], Some(memory_source()));
    let mut app = app(source, |_| {});
    let original = switch_scene_sync(app.world_mut().unwrap(), asset(A)).unwrap();
    let request = SceneTransitionRequest::new(asset(B), SceneTransitionKind::Immediate);
    for attempt in 1..=2 {
        let mut cursor = begin(app.world_mut().unwrap(), request);
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (get, sink) = loop {
            step(&mut app, 0, &mut cursor, &mut events);
            if let Some(entry) = transport.0.lock().unwrap().get(attempt - 1).cloned() {
                break entry;
            }
            assert!(
                Instant::now() < deadline,
                "the cold transition stalled without requesting its segment"
            );
            std::thread::yield_now();
        };
        assert_eq!(get.segment, later);
        progress(
            &app,
            SceneTransitionPhase::Loading {
                progress: 0.0,
                loaded: 0,
                total: 1,
            },
            1.0,
        );
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            Some(original)
        );
        assert!(
            app.world()
                .resource::<AssetServer>()
                .leases()
                .is_leased(product(B))
        );
        if attempt == 1 {
            assert!(
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneTransition>()
                    .cancel_transition()
            );
            step(&mut app, 0, &mut cursor, &mut events);
            assert!(matches!(
                sink.response(SegmentHttpResponse::Full),
                Err(SegmentError::Cancelled)
            ));
            assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
            assert_eq!(leases(app.world(), [A, B]), [1, 0]);
        } else {
            sink.response(SegmentHttpResponse::Full).unwrap();
            for chunk in later_pack.chunks(get.max_chunk_bytes) {
                sink.push(chunk).unwrap();
            }
            sink.complete(Ok(()));
            assert!(!backend.evict_segment(later));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                step(&mut app, 0, &mut cursor, &mut events);
                if app.world().resource::<SceneTransition>().phase() == SceneTransitionPhase::Idle {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the fetched transition did not commit"
                );
                std::thread::yield_now();
            }
            let world = app.world_mut().unwrap();
            let mut manager = world.resource_mut::<SceneManager>();
            let new = manager.main_instance().unwrap();
            assert_ne!(new, original);
            assert_eq!(manager.entities(new).unwrap().len(), 2);
            assert!(events.contains(&SceneTransitionEvent::Completed {
                instance: new,
                scene_id: asset(B)
            }));
            assert!(!backend.evict_segment(later));
            manager.despawn_scene(new);
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(backend.evict_segment(later));
            assert_eq!(
                app.world_mut()
                    .unwrap()
                    .query::<&SceneMember>()
                    .iter(app.world())
                    .count(),
                0
            );
        }
    }
}
