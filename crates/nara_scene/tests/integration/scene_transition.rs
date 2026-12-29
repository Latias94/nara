use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nara_app::{App, RuntimeTimeSettings, VirtualTime};
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetLoadContext, AssetLoadError,
    AssetLoader, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
    SegmentBudgetConfig, SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink,
    SegmentTransport, SegmentedAssetBackend,
    cooked::{
        AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression,
        NpakInput, SegmentId, encode_npak,
    },
    evict_runtime_asset, load_asset_sync, prepare_asset_product,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_ecs::{
    ChildOf, Component, Entity, Messages, Resource, World, bevy_ecs::lifecycle::HookContext,
    bevy_ecs::message::MessageCursor, bevy_ecs::world::DeferredWorld,
};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, Schema};
use nara_scene::{
    PrefabAsset, RegisterSceneComponent, SceneAsset, SceneError, SceneEvent, SceneInstanceId,
    SceneInstantiateOptions, SceneLoadProgress, SceneLoadState, SceneManager, SceneMember,
    ScenePlugin, SceneSpawnOptions, SceneTransition, SceneTransitionClock, SceneTransitionEvent,
    SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    components::SceneAssetLinks,
    cook::{cook_prefab, cook_scene},
    cooked::UnknownComponentPolicy,
    register_scene_dependency_kinds, register_scene_dependency_validator,
    switch_scene_asset_sync_with_options, switch_scene_sync,
};

#[test]
fn scene_builders_and_load_progress_share_transition_conventions() {
    let delay = Duration::from_millis(200);
    let options = SceneInstantiateOptions::default()
        .with_unknown_components(UnknownComponentPolicy::Skip)
        .with_skip_unregistered_dependencies(true);
    let request = SceneTransitionRequest::new(asset(A), SceneTransitionKind::fade(delay))
        .with_options(options)
        .with_hold_min_duration(delay * 2)
        .with_clock(SceneTransitionClock::Virtual);
    assert_eq!(
        request.kind,
        SceneTransitionKind::Fade {
            out_duration: delay,
            hold_min_duration: Duration::ZERO,
            in_duration: delay,
        }
    );
    assert_eq!(request.clock, SceneTransitionClock::Virtual);
    assert_eq!(request.hold_min_duration, Some(delay * 2));
    assert_eq!(
        request.options.unknown_components,
        UnknownComponentPolicy::Skip
    );
    assert!(request.options.skip_unregistered_dependencies);
    let spawn = SceneSpawnOptions::default()
        .with_unknown_components(UnknownComponentPolicy::Skip)
        .with_skip_unregistered_dependencies(true);
    assert_eq!(spawn.unknown_components, UnknownComponentPolicy::Skip);
    assert!(spawn.skip_unregistered_dependencies);

    let progress = SceneLoadProgress::LoadingDependencies {
        loaded: 1,
        total: 3,
    };
    assert!(!progress.is_ready());
    assert!(!progress.is_failed());
    assert_eq!(progress.fraction(), 0.5);
    assert_eq!(
        SceneLoadState::LoadingDependencies {
            loaded: 1,
            total: 3
        }
        .fraction(),
        0.5
    );
    assert_eq!(SceneLoadProgress::Stale.fraction(), 0.0);
    assert!(SceneLoadProgress::Failed(String::new()).is_failed());
    assert!(SceneLoadState::Failed(String::new()).is_failed());
    assert!(SceneLoadProgress::Ready.is_ready());
    assert!(SceneLoadState::Ready.is_ready());
    assert_eq!(SceneLoadProgress::Ready.fraction(), 1.0);
    assert_eq!(SceneLoadState::Ready.fraction(), 1.0);
}

const A: u128 = 1;
const B: u128 = 2;
const BAD: u128 = 3;
const SHARED: u128 = 4;
const A_ONLY: u128 = 5;
const LEAF: u128 = 6;
const OPTIONAL: u128 = 7;
const EMBEDDED: u128 = 8;
const EMBEDDED_LEAF: u128 = 9;
const RELOADED_LEAF: u128 = 10;
const PREFAB: u128 = 11;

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

struct ImageLoader {
    embedded: Option<AssetProductRef>,
    preload: Option<AssetProductRef>,
}

impl Default for ImageLoader {
    fn default() -> Self {
        Self {
            embedded: None,
            preload: Some(product(LEAF)),
        }
    }
}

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
        if bytes == b"nested decode" {
            context.decode_product_dependency(product(LEAF), &prefab_requests::InvalidLeaf)?;
        }
        if let Some(reference) = self.embedded {
            context.read_product_dependency(reference, Some(NpakEntryKind::Raw))?;
        }
        if let Some(reference) = self.preload {
            context.record_dependency(AssetDependencyEdge::new(
                reference,
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Preload,
            ));
        }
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
        Some(NpakEntryKind::Material2d)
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
        image: Some(product(SHARED)),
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
        (A_ONLY, NpakEntryKind::Material2d, vec![2]),
        (LEAF, NpakEntryKind::Raw, vec![3]),
        (EMBEDDED, NpakEntryKind::Raw, vec![4]),
        (EMBEDDED_LEAF, NpakEntryKind::Raw, vec![5]),
        (RELOADED_LEAF, NpakEntryKind::Raw, vec![6]),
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
    app_with_raw_loader(source, RawLoader, register_hooks)
}

fn app_with_raw_loader(
    source: RuntimeAssetSource,
    raw: impl AssetLoader<Asset = usize>,
    register_hooks: impl FnOnce(&mut World),
) -> App {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<Sector>().unwrap();
    app.register_asset_loader(ImageLoader::default()).unwrap();
    app.register_asset_loader(raw).unwrap();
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
        &ImageLoader {
            embedded: Some(product(EMBEDDED)),
            ..ImageLoader::default()
        },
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

struct SharedDependencyLoader {
    embedded_first: bool,
}

impl AssetLoader for SharedDependencyLoader {
    type Asset = usize;
    type Error = AssetLoadError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(&self, bytes: &[u8], context: &mut AssetLoadContext<'_>) -> Result<usize, Self::Error> {
        let embedded_bridge = if self.embedded_first { 3 } else { 6 };
        match bytes {
            [bridge] if *bridge == embedded_bridge => {
                context.read_product_dependency(product(EMBEDDED), Some(NpakEntryKind::Raw))?;
            }
            [3 | 6] => context.record_dependency(AssetDependencyEdge::new(
                product(EMBEDDED),
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Preload,
            )),
            [4] => context.record_dependency(AssetDependencyEdge::new(
                product(EMBEDDED_LEAF),
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Hard,
            )),
            _ => {}
        }
        Ok(bytes.len())
    }
}

fn assert_embedded_and_linked_closure(embedded_first: bool, warm: bool) {
    let mut app = app_with_raw_loader(
        memory_source(),
        SharedDependencyLoader { embedded_first },
        |_| {},
    );
    let world = app.world_mut().unwrap();
    load_asset_sync::<Vec<u8>>(world, asset(SHARED)).unwrap();
    world.resource_mut::<AssetServer>().set_dependencies(
        product(SHARED),
        [LEAF, RELOADED_LEAF].map(|id| {
            AssetDependencyEdge::new(
                product(id),
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Hard,
            )
        }),
    );
    if warm {
        load_asset_sync::<usize>(world, asset(EMBEDDED)).unwrap();
    }
    let instance = switch_scene_sync(world, asset(B)).unwrap();
    assert_eq!(
        world
            .resource::<SceneManager>()
            .asset_lease(instance)
            .unwrap()
            .products(),
        [B, SHARED, LEAF, EMBEDDED, EMBEDDED_LEAF, RELOADED_LEAF].map(product),
    );
    let server = world.resource::<AssetServer>();
    for id in [EMBEDDED, EMBEDDED_LEAF] {
        let handle = server.get_product_handle::<usize>(product(id)).unwrap();
        assert!(world.resource::<Assets<usize>>().get(handle).is_some());
    }
}

#[test]
fn scene_upgrades_embedded_bytes_to_a_typed_dependency_cold_and_warm() {
    for warm in [false, true] {
        assert_embedded_and_linked_closure(true, warm);
    }
}

#[test]
fn scene_keeps_a_typed_dependency_when_it_is_later_read_as_bytes_cold_and_warm() {
    for warm in [false, true] {
        assert_embedded_and_linked_closure(false, warm);
    }
}

#[test]
fn reloading_a_resident_dependency_refreshes_the_active_scene_lease() {
    let source = memory_source();
    let mut app = app(source.clone(), |_| {});
    let world = app.world_mut().unwrap();
    let instance = switch_scene_sync(world, asset(A)).unwrap();
    let snapshot = world
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()
        .clone();
    let handle = load_asset_sync::<Vec<u8>>(world, asset(SHARED)).unwrap();
    load_asset_sync::<usize>(world, asset(RELOADED_LEAF)).unwrap();
    assert_eq!(
        leases(world, [A, SHARED, LEAF, RELOADED_LEAF]),
        [1, 1, 1, 0]
    );

    prepare_asset_product(
        &source,
        product(SHARED),
        &ImageLoader {
            preload: Some(product(RELOADED_LEAF)),
            ..ImageLoader::default()
        },
    )
    .unwrap()
    .publish(world, handle)
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(instance));
    assert_eq!(manager.entities(instance), Some(&snapshot));
    assert_eq!(
        manager.asset_lease(instance).unwrap().products(),
        [A, SHARED, A_ONLY, RELOADED_LEAF].map(product)
    );
    assert_eq!(
        leases(world, [A, SHARED, LEAF, RELOADED_LEAF]),
        [1, 1, 0, 1]
    );
    assert_eq!(
        evict_runtime_asset::<usize>(world, product(RELOADED_LEAF)).unwrap(),
        None
    );
    assert_eq!(
        evict_runtime_asset::<usize>(world, product(LEAF)).unwrap(),
        Some(1)
    );
}

#[test]
fn a_ready_preload_rejects_root_and_dependency_slot_changes_during_staging() {
    #[derive(Resource, Clone, Copy)]
    enum ReplaceSlot {
        Root,
        Dependency,
    }

    for slot in [ReplaceSlot::Root, ReplaceSlot::Dependency] {
        let mut app = app(memory_source(), |world| {
            world.insert_resource(slot);
            world
                .register_component_hooks::<Sector>()
                .on_add(|mut world, hook| {
                    if world.get::<Sector>(hook.entity).unwrap().number != B as u32 {
                        return;
                    }
                    let slot = *world.resource::<ReplaceSlot>();
                    world.commands().queue(move |world: &mut World| match slot {
                        ReplaceSlot::Root => {
                            let handle = world
                                .resource::<AssetServer>()
                                .get_product_handle(product(B))
                                .unwrap();
                            let replacement = SceneAsset::from_cooked(scene(A)).unwrap();
                            world
                                .resource_mut::<Assets<SceneAsset>>()
                                .insert(handle, replacement);
                        }
                        ReplaceSlot::Dependency => {
                            let handle = world
                                .resource::<AssetServer>()
                                .get_product_handle(product(SHARED))
                                .unwrap();
                            world
                                .resource_mut::<Assets<Vec<u8>>>()
                                .get_mut(handle)
                                .unwrap()
                                .clear();
                        }
                    });
                });
        });
        register_scene_dependency_validator::<Sector>(&mut app, |world, _, sector| {
            if sector.number == B as u32 {
                let handle = world
                    .resource::<AssetServer>()
                    .get_product_handle(product(SHARED))
                    .unwrap();
                if world
                    .resource::<Assets<Vec<u8>>>()
                    .get(handle)
                    .unwrap()
                    .is_empty()
                {
                    return Err("the image must have bytes".into());
                }
            }
            Ok(())
        })
        .unwrap();
        let world = app.world_mut().unwrap();
        let original = switch_scene_sync(world, asset(A)).unwrap();
        load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
        let manager = world.resource::<SceneManager>();
        let snapshot = manager.entities(original).unwrap().clone();
        let revision = manager.revision();
        let entity_count = world.iter_entities().count();
        let preload = world.resource_mut::<SceneManager>().preload_scene(asset(B));
        app.update_with_delta(Duration::ZERO).unwrap();

        let world = app.world_mut().unwrap();
        let mut manager = world.resource_mut::<SceneManager>();
        assert_eq!(
            manager.preload_progress(preload),
            Some(&SceneLoadProgress::Ready)
        );
        let candidate = manager.switch_to_preloaded_scene(preload).unwrap();
        let mut cursor = world
            .resource::<Messages<SceneEvent>>()
            .get_cursor_current();
        app.update_with_delta(Duration::ZERO).unwrap();

        let world = app.world();
        let message = match slot {
            ReplaceSlot::Root => SceneError::PreloadStale { scene_id: asset(B) },
            ReplaceSlot::Dependency => SceneError::DependencyChanged {
                scene_id: asset(B),
                reference: product(SHARED),
            },
        }
        .to_string();
        assert_eq!(
            world.resource::<SceneManager>().state(candidate),
            Some(&SceneLoadState::Failed(message.clone()))
        );
        assert_eq!(
            cursor
                .read(world.resource::<Messages<SceneEvent>>())
                .cloned()
                .collect::<Vec<_>>(),
            [SceneEvent::Failed {
                instance: candidate,
                scene_id: asset(B),
                message,
            }]
        );
        assert_original(world, original, &snapshot, revision, entity_count);
    }
}

#[test]
fn rollback_and_unload_reclaim_members_created_by_removal_hooks() {
    #[derive(Resource, Default)]
    struct LateMembers(Vec<Entity>);

    let mut app = app(memory_source(), |world| {
        world.init_resource::<LateMembers>();
        world
            .register_component_hooks::<Sector>()
            .on_add(remove_required_marker)
            .on_remove(|mut world, hook| {
                let member = *world.get::<SceneMember>(hook.entity).unwrap();
                world.commands().queue(move |world: &mut World| {
                    let late = world.spawn(member).id();
                    world.resource_mut::<LateMembers>().0.push(late);
                });
            });
    });
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let manager = world.resource::<SceneManager>();
    let snapshot = manager.entities(original).unwrap().clone();
    let revision = manager.revision();
    let entity_count = world.iter_entities().count();
    let candidate = world.resource_mut::<SceneManager>().switch_scene(asset(B));
    let mut cursor = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    assert_original(world, original, &snapshot, revision, entity_count);
    let message = SceneError::ActivationCancelled { scene_id: asset(B) }.to_string();
    assert_eq!(
        world.resource::<SceneManager>().state(candidate),
        Some(&SceneLoadState::Failed(message.clone()))
    );
    assert_eq!(
        cursor
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [SceneEvent::Failed {
            instance: candidate,
            scene_id: asset(B),
            message,
        }]
    );
    assert_eq!(world.resource::<LateMembers>().0.len(), 1);
    for &late in &world.resource::<LateMembers>().0 {
        assert!(world.get_entity(late).is_err());
    }

    world.resource_mut::<SceneManager>().despawn_scene(original);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<SceneManager>().state(original), None);
    assert_eq!(world.resource::<LateMembers>().0.len(), 2);
    assert!(
        world
            .iter_entities()
            .all(|entity| !entity.contains::<SceneMember>())
    );
    assert!(
        world
            .resource::<AssetServer>()
            .leases()
            .leased_products()
            .is_empty()
    );
}

struct ImportPayloadSource(RuntimeAssetSource);

impl RuntimeAssetBackend for ImportPayloadSource {
    fn mode(&self) -> RuntimeAssetMode {
        self.0.backend().mode()
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), expected)
            .map(|payload| payload.bytes)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let mut payload = self.0.backend().read_product(reference, expected)?;
        if reference == product(SHARED) {
            payload.dependencies.push(product(EMBEDDED));
        }
        Ok(payload)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.0.backend().kind(id)
    }
}

#[test]
fn an_imported_raw_companion_is_pinned_without_a_raw_loader() {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<Sector>().unwrap();
    app.register_asset_loader(ImageLoader {
        embedded: None,
        preload: None,
    })
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::new(
        ImportPayloadSource(memory_source()),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let instance = switch_scene_sync(world, asset(B)).unwrap();
    let server = world.resource::<AssetServer>();
    assert_eq!(
        server.dependency_graph().dependents_of(product(EMBEDDED)),
        [product(SHARED)]
    );
    assert_eq!(
        world
            .resource::<SceneManager>()
            .asset_lease(instance)
            .unwrap()
            .products(),
        [B, SHARED, EMBEDDED].map(product)
    );
    assert!(!world.contains_resource::<Assets<usize>>());
}

#[test]
fn a_loaded_prefab_indexes_hard_and_weak_edges_and_leases_only_required_products() {
    #[derive(Component, Schema)]
    #[schema(crate = "nara_reflect", id = "fixture.DeferredPrefabLink", version = 1)]
    struct DeferredPrefabLink {
        #[schema(asset_demand = deferred)]
        target: AssetId,
    }

    let mut document =
        SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(PREFAB)).unwrap());
    let mut root = SceneEntity::new(entity(21), "Prefab root");
    root.set(&SpriteSource {
        image: Some(product(SHARED)),
        ..Default::default()
    })
    .unwrap();
    root.set(&DeferredPrefabLink {
        target: asset(OPTIONAL),
    })
    .unwrap();
    document.entities.push(root);
    let schemas =
        ComponentSchemaCatalog::from_components([DeferredPrefabLink::type_schema().unwrap()])
            .unwrap();
    let cooked = cook_prefab(asset(PREFAB), &document, &schemas, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    let source = memory_source().with_product_overrides(
        [(product(PREFAB), NpakEntryKind::Prefab, cooked.bytes)],
        None,
    );
    let mut app = app(source, |_| {});
    register_scene_dependency_kinds(&mut app, SpriteSource::visit_asset_links).unwrap();
    let world = app.world_mut().unwrap();
    load_asset_sync::<PrefabAsset>(world, asset(PREFAB)).unwrap();
    let server = world.resource::<AssetServer>();
    let graph = server.dependency_graph();
    assert_eq!(
        graph.dependencies_of(product(PREFAB)),
        [
            AssetDependencyEdge::new(
                product(SHARED),
                Some(NpakEntryKind::Image),
                AssetDependencyKind::Hard,
            ),
            AssetDependencyEdge::new(product(OPTIONAL), None, AssetDependencyKind::Weak),
        ]
    );
    assert_eq!(graph.dependents_of(product(SHARED)), [product(PREFAB)]);
    assert_eq!(graph.dependents_of(product(OPTIONAL)), [product(PREFAB)]);
    let lease = server.acquire_lease_closure(product(PREFAB));
    assert_eq!(lease.products(), [SHARED, PREFAB].map(product));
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

#[test]
fn failed_placeholder_despawn_preserves_unfinished_rollback() {
    #[derive(Component, Clone, Copy)]
    struct FollowOn(SceneMember, u8);

    let mut app = app(memory_source(), |world| {
        world
            .register_component_hooks::<FollowOn>()
            .on_remove(|mut world, hook| {
                let FollowOn(member, remaining) = *world.get::<FollowOn>(hook.entity).unwrap();
                if remaining > 0 {
                    world
                        .commands()
                        .spawn((member, FollowOn(member, remaining - 1)));
                }
            });
        world
            .register_component_hooks::<Sector>()
            .on_add(|mut world, hook| {
                if world.get::<Sector>(hook.entity).unwrap().number == B as u32 {
                    assert_eq!(
                        world.resource::<SceneManager>().ready_instances().count(),
                        1
                    );
                    let member = *world.get::<SceneMember>(hook.entity).unwrap();
                    world.commands().spawn((member, FollowOn(member, 24)));
                    remove_required_marker(world, hook);
                }
            });
    });
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let candidate = world.resource_mut::<SceneManager>().switch_scene(asset(B));
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        events
            .read(app.world().resource())
            .any(|event| matches!(event,SceneEvent::Failed{instance,..} if *instance==candidate))
    );
    assert!(
        app.world()
            .iter_entities()
            .any(|e| e.contains::<FollowOn>())
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(candidate);
    for _ in 0..5 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(!events.read(app.world().resource()).any(
            |event| matches!(event,SceneEvent::Unloaded{instance,..} if *instance==candidate)
        ));
    }
    assert!(
        app.world()
            .iter_entities()
            .all(|e| e.get::<SceneMember>().is_none_or(|m| m.0 == original))
    );
}

#[test]
fn cancelled_staging_retires_twelve_rounds_of_follow_on_members_without_unloading() {
    #[derive(Component, Clone, Copy)]
    struct FollowOn(SceneMember, u8);

    let mut app = app(memory_source(), |world| {
        world
            .register_component_hooks::<FollowOn>()
            .on_remove(|mut world, hook| {
                let FollowOn(member, remaining) = *world.get::<FollowOn>(hook.entity).unwrap();
                if remaining > 0 {
                    world
                        .commands()
                        .spawn((member, FollowOn(member, remaining - 1)));
                }
            });
        world
            .register_component_hooks::<Sector>()
            .on_add(|mut world, hook| {
                if world.get::<Sector>(hook.entity).unwrap().number == B as u32 {
                    assert_eq!(
                        world.resource::<SceneManager>().ready_instances().count(),
                        1
                    );
                    let member = *world.get::<SceneMember>(hook.entity).unwrap();
                    world.commands().spawn((member, FollowOn(member, 12)));
                    assert!(world.resource_mut::<SceneTransition>().cancel_transition());
                }
            });
    });
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let manager = world.resource::<SceneManager>();
    let snapshot = manager.entities(original).unwrap().clone();
    let revision = manager.revision();
    let entity_count = world.iter_entities().count();
    let mut scene_events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let mut cursor = begin(
        world,
        SceneTransitionRequest::new(asset(B), SceneTransitionKind::Immediate),
    );
    let mut events = Vec::new();
    step(&mut app, 0, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Idle, 0.0);
    assert_eq!(
        events.last(),
        Some(&SceneTransitionEvent::Cancelled { scene_id: asset(B) })
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        SceneTransitionEvent::Committed { .. } | SceneTransitionEvent::Failed { .. }
    )));
    assert!(
        app.world()
            .iter_entities()
            .any(|e| e.contains::<FollowOn>())
    );
    assert_eq!(scene_events.read(app.world().resource()).count(), 0);
    step(&mut app, 0, &mut cursor, &mut events);
    assert_eq!(scene_events.read(app.world().resource()).count(), 0);
    assert!(
        app.world()
            .iter_entities()
            .all(|e| e.get::<SceneMember>().is_none_or(|m| m.0 == original))
    );
    assert_original(app.world(), original, &snapshot, revision, entity_count);
}

#[test]
fn retirement_that_unloads_the_published_main_ends_the_transition() {
    let mut app = app(memory_source(), |world| {
        world
            .register_component_hooks::<Sector>()
            .on_remove(|mut world, hook| {
                if world.get::<Sector>(hook.entity).unwrap().number == A as u32 {
                    let mut manager = world.resource_mut::<SceneManager>();
                    let incoming = manager.main_instance().unwrap();
                    assert_eq!(manager.state(incoming), Some(&SceneLoadState::Ready));
                    manager.despawn_scene(incoming);
                    assert!(!world.resource_mut::<SceneTransition>().cancel_transition());
                }
            });
    });
    let world = app.world_mut().unwrap();
    let original = switch_scene_sync(world, asset(A)).unwrap();
    load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
    let request = SceneTransitionRequest::new(
        asset(B),
        SceneTransitionKind::Custom {
            out_duration: Duration::ZERO,
            in_duration: Duration::from_millis(100),
        },
    );
    let mut cursor = begin(world, request);
    let mut events = Vec::new();
    step(&mut app, 0, &mut cursor, &mut events);
    progress(&app, SceneTransitionPhase::Idle, 0.0);
    step(&mut app, 200, &mut cursor, &mut events);
    let incoming = events
        .iter()
        .find_map(|event| match event {
            SceneTransitionEvent::Committed {
                old_instance,
                new_instance,
                scene_id,
            } => {
                assert_eq!(*old_instance, Some(original));
                assert_eq!(*scene_id, asset(B));
                Some(*new_instance)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        events.last(),
        Some(&SceneTransitionEvent::Cancelled { scene_id: asset(B) })
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        SceneTransitionEvent::Completed { .. }
            | SceneTransitionEvent::PhaseChanged {
                phase: SceneTransitionPhase::Entering { .. },
                ..
            }
    )));
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), None);
    assert_eq!(manager.state(incoming), None);
    assert!(
        world
            .resource::<AssetServer>()
            .leases()
            .leased_products()
            .is_empty()
    );
}

#[test]
fn failed_sync_switches_preserve_transitions_during_exit_and_loading() {
    for phase_time in [25, 100] {
        let mut app = app(memory_source(), |world| {
            world
                .register_component_hooks::<Sector>()
                .on_add(|mut world, hook| {
                    if world.get::<Sector>(hook.entity).unwrap().number == 99 {
                        world
                            .commands()
                            .entity(hook.entity)
                            .remove::<RequiredMarker>();
                    }
                });
        });
        let world = app.world_mut().unwrap();
        let original = switch_scene_sync(world, asset(A)).unwrap();
        let invalid = SceneAsset::from_cooked(scene(99)).unwrap();
        load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
        let incoming_id = asset(B);
        let mut cursor = begin(
            world,
            SceneTransitionRequest::new(
                incoming_id,
                SceneTransitionKind::Fade {
                    out_duration: Duration::from_millis(100),
                    hold_min_duration: Duration::from_millis(100),
                    in_duration: Duration::from_millis(100),
                },
            ),
        );
        let mut events = Vec::new();
        step(&mut app, phase_time, &mut cursor, &mut events);
        let phase = app.world().resource::<SceneTransition>().phase();
        assert!(matches!(
            (phase_time, phase),
            (25, SceneTransitionPhase::Exiting { .. })
                | (100, SceneTransitionPhase::Loading { .. })
        ));
        let world = app.world_mut().unwrap();
        if phase_time == 25 {
            assert!(switch_scene_sync(world, asset(BAD)).is_err());
            assert!(switch_scene_sync(world, asset(99)).is_err());
        } else {
            assert!(matches!(
                switch_scene_asset_sync_with_options(
                    world,
                    asset(99),
                    &invalid,
                    SceneSpawnOptions::default()
                ),
                Err(SceneError::ActivationCancelled { .. })
            ));
        }
        assert_eq!(world.resource::<SceneTransition>().phase(), phase);
        assert_eq!(
            world.resource::<SceneManager>().main_instance(),
            Some(original)
        );
        step(&mut app, 200, &mut cursor, &mut events);
        step(&mut app, 100, &mut cursor, &mut events);
        let instance = app
            .world()
            .resource::<SceneManager>()
            .main_instance()
            .unwrap();
        assert_ne!(instance, original);
        assert_eq!(
            events.last(),
            Some(&SceneTransitionEvent::Completed {
                instance,
                scene_id: incoming_id
            })
        );
    }
}

#[test]
fn direct_switches_supersede_older_transitions_during_exit_or_loading() {
    for synchronous in [false, true] {
        let mut app = app(memory_source(), |_| {});
        let world = app.world_mut().unwrap();
        let original = switch_scene_sync(world, asset(A)).unwrap();
        load_asset_sync::<SceneAsset>(world, asset(B)).unwrap();
        let request = SceneTransitionRequest::new(
            asset(B),
            SceneTransitionKind::Fade {
                out_duration: Duration::from_millis(100),
                hold_min_duration: Duration::from_millis(100),
                in_duration: Duration::from_millis(100),
            },
        );
        let mut cursor = begin(world, request);
        let mut events = Vec::new();
        step(
            &mut app,
            if synchronous { 100 } else { 25 },
            &mut cursor,
            &mut events,
        );
        if synchronous {
            progress(
                &app,
                SceneTransitionPhase::Loading {
                    progress: 1.0,
                    loaded: 3,
                    total: 3,
                },
                1.0,
            );
        } else {
            progress(&app, SceneTransitionPhase::Exiting { progress: 0.25 }, 0.25);
        }
        assert_eq!(leases(app.world(), [B, SHARED]), [1, 2]);
        let world = app.world_mut().unwrap();
        let winner = if synchronous {
            switch_scene_sync(world, asset(A)).unwrap()
        } else {
            world.resource_mut::<SceneManager>().switch_scene(asset(A))
        };
        step(&mut app, 300, &mut cursor, &mut events);
        assert_ne!(winner, original);
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            Some(winner)
        );
        assert_eq!(leases(app.world(), [A, B, SHARED]), [1, 0, 1]);
        progress(&app, SceneTransitionPhase::Idle, 0.0);
        assert_eq!(
            events.last(),
            Some(&SceneTransitionEvent::Cancelled { scene_id: asset(B) })
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SceneTransitionEvent::Committed { .. }))
        );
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

mod prefab_requests {
    use super::*;
    use nara_ecs::{On, ResMut};
    use nara_scene::{
        PrefabReady, PrefabSpawnFailed, PrefabSpawnRequest, PrefabSpawnRequests, PrefabSpawnTicket,
    };

    #[derive(Default, Resource)]
    struct Ready(Vec<PrefabReady>);

    struct Fixture {
        app: App,
        transport: ManualTransport,
        packs: [Vec<u8>; 3],
        ticket: PrefabSpawnTicket,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_image(&[1])
        }

        fn with_image(image: &[u8]) -> Self {
            let mut doc = SceneDocument::new(
                DocumentId::try_from_uuid(uuid::Uuid::from_u128(PREFAB)).unwrap(),
            );
            let mut root = SceneEntity::new(entity(21), "Sprite");
            root.set(&SpriteSource {
                image: Some(product(SHARED)),
                ..Default::default()
            })
            .unwrap();
            doc.entities.push(root);
            let schema =
                ComponentSchemaCatalog::from_components([Sector::type_schema().unwrap()]).unwrap();
            let prefab =
                cook_prefab(asset(PREFAB), &doc, &schema, |_| Err("unexpected prefab")).unwrap();
            let pack = |id, kind, bytes: &[u8]| {
                encode_npak(&[NpakInput::for_product(
                    product(id),
                    kind,
                    bytes,
                    NpakCompression::None,
                )])
                .unwrap()
            };
            let packs = [
                pack(PREFAB, NpakEntryKind::Prefab, &prefab.bytes),
                pack(SHARED, NpakEntryKind::Image, image),
                pack(LEAF, NpakEntryKind::Raw, &[2]),
            ];
            let manifest = AssetBuildManifest::new(
                segment(&packs[0]),
                vec![segment(&packs[1]), segment(&packs[2])],
                [
                    (
                        product(PREFAB),
                        AssetSegmentProduct {
                            segment: SegmentId::BOOT,
                            kind: NpakEntryKind::Prefab,
                        },
                    ),
                    (
                        product(SHARED),
                        AssetSegmentProduct {
                            segment: SegmentId(1),
                            kind: NpakEntryKind::Image,
                        },
                    ),
                    (
                        product(LEAF),
                        AssetSegmentProduct {
                            segment: SegmentId(2),
                            kind: NpakEntryKind::Raw,
                        },
                    ),
                ]
                .into(),
            )
            .unwrap();
            let transport = ManualTransport::default();
            let backend =
                SegmentedAssetBackend::new(manifest, transport.clone(), Default::default());
            let mut app = app(RuntimeAssetSource::new(backend), |world| {
                world.init_resource::<Ready>();
                world.add_observer(|event: On<PrefabReady>, mut ready: ResMut<Ready>| {
                    ready.0.push(*event.event())
                });
            });
            let ticket = app
                .world_mut()
                .unwrap()
                .resource_mut::<PrefabSpawnRequests>()
                .request_spawn(PrefabSpawnRequest::new(asset(PREFAB)));
            Self {
                app,
                transport,
                packs,
                ticket,
            }
        }

        fn until(&mut self, condition: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !condition(self) {
                self.app.update_with_delta(Duration::ZERO).unwrap();
                assert!(Instant::now() < deadline, "prefab request stalled");
                std::thread::yield_now();
            }
        }

        fn wait_for(&mut self, index: usize) -> SegmentSink {
            self.until(|this| this.transport.0.lock().unwrap().len() > index || !this.pending());
            assert!(self.pending());
            assert!(self.app.world().resource::<Ready>().0.is_empty());
            let (get, sink) = self.transport.0.lock().unwrap()[index].clone();
            assert_eq!(get.segment, SegmentId(index as u32));
            sink
        }

        fn feed(&mut self, index: usize) {
            let sink = self.wait_for(index);
            sink.response(SegmentHttpResponse::Full).unwrap();
            for chunk in self.packs[index].chunks(32) {
                sink.push(chunk).unwrap();
            }
            sink.complete(Ok(()));
        }

        fn pending(&self) -> bool {
            self.app
                .world()
                .resource::<PrefabSpawnRequests>()
                .is_pending(self.ticket)
        }
    }

    #[test]
    fn ready_only_after_transitive_cold_products_publish() {
        let mut fixture = Fixture::new();
        fixture.feed(0);
        fixture.feed(1);
        fixture.feed(2);
        fixture.until(|this| !this.pending());
        let world = fixture.app.world();
        let [ready] = world.resource::<Ready>().0.as_slice() else {
            panic!(
                "expected one spawn, got {:?}",
                MessageCursor::default()
                    .read(world.resource::<Messages<PrefabSpawnFailed>>())
                    .next()
            )
        };
        assert_eq!(ready.request, Some(fixture.ticket));
        assert_eq!(
            world.get::<SceneMember>(ready.entity),
            Some(&SceneMember(ready.instance))
        );
        assert_eq!(leases(world, [PREFAB, SHARED, LEAF]), [1, 1, 1]);
    }

    #[test]
    fn cancel_releases_inflight_root_and_dependency_subscriptions() {
        for index in 0..=2 {
            let mut fixture = Fixture::new();
            for prior in 0..index {
                fixture.feed(prior);
            }
            let sink = fixture.wait_for(index);
            assert!(
                fixture
                    .app
                    .world_mut()
                    .unwrap()
                    .resource_mut::<PrefabSpawnRequests>()
                    .cancel(fixture.ticket)
            );
            assert_eq!(
                sink.response(SegmentHttpResponse::Full),
                Err(SegmentError::Cancelled)
            );
            fixture.app.update().unwrap();
            let world = fixture.app.world();
            assert!(world.resource::<Ready>().0.is_empty());
            assert!(world.resource::<Messages<PrefabSpawnFailed>>().is_empty());
            assert_eq!(leases(world, [PREFAB, SHARED, LEAF]), [0, 0, 0]);
        }
    }

    #[test]
    fn failure_identifies_the_exact_prefab_or_dependency() {
        for (index, blocked) in [PREFAB, SHARED, LEAF].into_iter().enumerate() {
            let mut fixture = Fixture::new();
            for prior in 0..index {
                fixture.feed(prior);
            }
            fixture
                .wait_for(index)
                .complete(Err(SegmentError::HttpResponse));
            fixture.until(|this| !this.pending());
            let world = fixture.app.world();
            let events = world.resource::<Messages<PrefabSpawnFailed>>();
            let mut cursor = MessageCursor::default();
            let failure = cursor.read(events).next().unwrap();
            assert_eq!(failure.request, fixture.ticket);
            assert_eq!(failure.prefab, asset(PREFAB));
            assert_eq!(failure.blocking_product, product(blocked));
            assert!(
                failure
                    .source
                    .to_string()
                    .contains(&SegmentError::HttpResponse.to_string())
            );
            assert!(world.resource::<Ready>().0.is_empty());
            assert_eq!(leases(world, [PREFAB, SHARED, LEAF]), [0, 0, 0]);
        }
    }

    pub(super) struct InvalidLeaf;

    impl AssetLoader for InvalidLeaf {
        type Asset = usize;
        type Error = std::io::Error;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<usize, Self::Error> {
            Err(std::io::Error::other("leaf decode failed"))
        }
    }

    #[test]
    fn nested_dependency_failure_retains_decoder_source_and_leaf_product() {
        let mut fixture = Fixture::with_image(b"nested decode");
        for index in 0..3 {
            fixture.feed(index);
        }
        fixture.until(|this| !this.pending());
        let world = fixture.app.world();
        let mut cursor = MessageCursor::default();
        let failure = cursor
            .read(world.resource::<Messages<PrefabSpawnFailed>>())
            .next()
            .unwrap();
        assert_eq!(failure.request, fixture.ticket);
        assert_eq!(failure.prefab, asset(PREFAB));
        assert_eq!(failure.blocking_product, product(LEAF));
        let SceneError::DependencyLoad { source, .. } = &failure.source else {
            panic!("{failure:?}")
        };
        let AssetLoadError::Decode { reference, source } = source.as_ref() else {
            panic!("{source:?}")
        };
        assert_eq!(*reference, product(LEAF));
        assert_eq!(
            source.downcast_ref::<std::io::Error>().unwrap().to_string(),
            "leaf decode failed"
        );
        assert!(world.resource::<Ready>().0.is_empty());
    }

    #[test]
    fn replacing_or_removing_the_root_during_flush_rolls_back_the_spawn() {
        #[derive(Resource)]
        struct Replace(bool);
        for replace in [false, true] {
            let mut fixture = Fixture::new();
            let world = fixture.app.world_mut().unwrap();
            world.insert_resource(Replace(replace));
            world
                .register_component_hooks::<nara_scene::PrefabOrigin>()
                .on_add(|mut world, _| {
                    world.commands().queue(|world: &mut World| {
                        let handle = world
                            .resource::<AssetServer>()
                            .get_product_handle(product(PREFAB))
                            .unwrap();
                        let replace = world.resource::<Replace>().0;
                        let mut assets = world.resource_mut::<Assets<PrefabAsset>>();
                        let previous = assets.remove(handle).unwrap();
                        if replace {
                            assets.insert(handle, previous);
                        }
                    });
                });
            for index in 0..3 {
                fixture.feed(index);
            }
            fixture.until(|this| !this.pending());
            let world = fixture.app.world();
            let mut cursor = MessageCursor::default();
            let failure = cursor
                .read(world.resource::<Messages<PrefabSpawnFailed>>())
                .next()
                .unwrap();
            assert_eq!(failure.request, fixture.ticket);
            assert_eq!(failure.blocking_product, product(PREFAB));
            assert!(
                matches!(failure.source, SceneError::DependencyChanged { reference, .. } if reference == product(PREFAB))
            );
            assert!(world.resource::<Ready>().0.is_empty());
            assert!(
                world
                    .resource::<SceneManager>()
                    .ready_instances()
                    .next()
                    .is_none()
            );
            assert!(
                world
                    .iter_entities()
                    .all(|entity| !entity.contains::<SceneMember>())
            );
            assert_eq!(leases(world, [PREFAB, SHARED, LEAF]), [0, 0, 0]);
        }
    }

    #[test]
    fn stale_tickets_cannot_cancel_spawns_in_a_reinitialized_queue() {
        let mut world = World::new();
        world.init_resource::<PrefabSpawnRequests>();
        let request = PrefabSpawnRequest::new(asset(PREFAB));
        let old = world
            .resource_mut::<PrefabSpawnRequests>()
            .request_spawn(request);
        world.remove_resource::<PrefabSpawnRequests>();
        world.init_resource::<PrefabSpawnRequests>();
        let mut requests = world.resource_mut::<PrefabSpawnRequests>();
        let first = requests.request_spawn(request);
        let second = requests.request_spawn(request);
        assert_ne!(old, first);
        assert!(!requests.is_pending(old));
        assert!(!requests.cancel(old));
        assert!(requests.cancel(first));
        assert!(!requests.cancel(first));
        assert!(requests.is_pending(second));
    }

    fn replay(order: [usize; 2]) -> [EntityUuid; 2] {
        let ids = [A, B];
        let schema =
            ComponentSchemaCatalog::from_components([Sector::type_schema().unwrap()]).unwrap();
        let packs = ids.map(|id| {
            let mut doc =
                SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap());
            doc.entities.push(SceneEntity::new(entity(21), "Root"));
            let prefab =
                cook_prefab(asset(id), &doc, &schema, |_| Err("unexpected prefab")).unwrap();
            encode_npak(&[NpakInput::for_product(
                product(id),
                NpakEntryKind::Prefab,
                &prefab.bytes,
                NpakCompression::None,
            )])
            .unwrap()
        });
        let products = ids
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                (
                    product(id),
                    AssetSegmentProduct {
                        segment: SegmentId(index as u32),
                        kind: NpakEntryKind::Prefab,
                    },
                )
            })
            .collect();
        let manifest =
            AssetBuildManifest::new(segment(&packs[0]), vec![segment(&packs[1])], products)
                .unwrap();
        let transport = ManualTransport::default();
        let backend = SegmentedAssetBackend::new(manifest, transport.clone(), Default::default());
        let mut app = app(RuntimeAssetSource::new(backend), |world| {
            world.init_resource::<Ready>();
            world.add_observer(|event: On<PrefabReady>, mut ready: ResMut<Ready>| {
                ready.0.push(*event.event())
            });
        });
        let tickets = ids.map(|id| {
            app.world_mut()
                .unwrap()
                .resource_mut::<PrefabSpawnRequests>()
                .request_spawn(PrefabSpawnRequest::new(asset(id)))
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let tick = |app: &mut App| {
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(Instant::now() < deadline, "replay stalled");
            std::thread::yield_now();
        };
        while transport.0.lock().unwrap().len() < 2 {
            tick(&mut app);
        }
        for (position, index) in order.into_iter().enumerate() {
            let sink = transport
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|(get, _)| get.segment == SegmentId(index as u32))
                .unwrap()
                .1
                .clone();
            sink.response(SegmentHttpResponse::Full).unwrap();
            for chunk in packs[index].chunks(32) {
                sink.push(chunk).unwrap();
            }
            sink.complete(Ok(()));
            while app.world().resource::<Ready>().0.len() <= position {
                tick(&mut app);
            }
            assert_eq!(
                app.world().resource::<Ready>().0[position].request,
                Some(tickets[index])
            );
        }
        tickets.map(|ticket| {
            app.world()
                .resource::<Ready>()
                .0
                .iter()
                .find(|ready| ready.request == Some(ticket))
                .unwrap()
                .root_uuid
        })
    }

    #[test]
    fn default_instance_ids_follow_ticket_order_across_opposite_completion_orders() {
        let forward = replay([0, 1]);
        assert_ne!(forward[0], forward[1]);
        assert_eq!(forward, replay([1, 0]));
    }
}
