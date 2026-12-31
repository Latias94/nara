use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetError, AssetId, AssetLoadContext,
    AssetLoadError, AssetLoader, AssetPlugin, AssetProductRef, AssetServer, AssetSetAttempt,
    AssetSetBlockingReason, AssetSetRequest, AssetSetTracker, Assets, NpakEntryKind,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
    load_asset_product_sync, reload_asset_product_sync,
};

fn id(number: u128) -> AssetId {
    AssetId::try_from_uuid(uuid::Uuid::from_u128(number)).unwrap()
}

fn product(number: u128) -> AssetProductRef {
    AssetProductRef::primary(id(number))
}

struct Backend {
    stage: Arc<AtomicU8>,
}

impl RuntimeAssetBackend for Backend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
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
        _: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if (reference == product(3) || reference == secondary("cold"))
            && self.stage.load(Ordering::Acquire) == 0
        {
            return Err(AssetLoadError::NotResident { reference });
        }
        if (reference == product(3) || reference == secondary("failed"))
            && self.stage.load(Ordering::Acquire) == 2
        {
            return Err(AssetLoadError::ReadProduct {
                reference,
                source: std::io::Error::other("texture refresh failed"),
            });
        }
        if reference == product(4) {
            return Err(AssetLoadError::NotFound { reference });
        }
        let byte = self.stage.load(Ordering::Acquire);
        Ok(RuntimeAssetPayload::new(vec![byte], self.mode()))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        if reference == product(4) {
            Ok(None)
        } else {
            Ok(Some(NpakEntryKind::Raw))
        }
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        if reference == secondary("unknown") {
            return Err(AssetLoadError::ResidencyUnknown { reference });
        }
        if reference == secondary("cold") && self.stage.load(Ordering::Acquire) == 0 {
            return Err(AssetLoadError::NotResident { reference });
        }
        if let Some(expected) = expected.filter(|kind| *kind != NpakEntryKind::Raw) {
            return Err(AssetLoadError::Request(
                AssetError::WrongRuntimeProductKind {
                    reference,
                    expected,
                    actual: NpakEntryKind::Raw,
                },
            ));
        }
        if reference == product(4) {
            return Err(AssetLoadError::NotFound { reference });
        }
        if (reference == product(3) || reference == secondary("cold"))
            && self.stage.load(Ordering::Acquire) == 0
        {
            return Err(AssetLoadError::NotResident { reference });
        }
        Ok(())
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(self.stage.load(Ordering::Acquire) as u64)
    }
}

struct RawLoader;

impl AssetLoader for RawLoader {
    type Asset = u8;
    type Error = AssetLoadError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.reference() == product(5) {
            context.read_dependency(id(2), Some(NpakEntryKind::Raw))?;
        }
        Ok(bytes[0])
    }
}

fn app(stage: Arc<AtomicU8>) -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.register_asset_loader(RawLoader).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(Backend { stage }))
        .unwrap();
    app
}

fn graph(server: &mut AssetServer) {
    server.set_dependencies(
        product(1),
        [
            AssetDependencyEdge::new(
                product(2),
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Hard,
            ),
            AssetDependencyEdge::new(
                product(4),
                Some(NpakEntryKind::Raw),
                AssetDependencyKind::Weak,
            ),
        ],
    );
    server.set_dependencies(
        product(2),
        [AssetDependencyEdge::new(
            product(3),
            Some(NpakEntryKind::Raw),
            AssetDependencyKind::Hard,
        )],
    );
}

fn load(world: &mut nara_ecs::World, number: u128) {
    load_asset_product_sync::<u8>(world, product(number)).unwrap();
}

#[test]
fn dress_up_set_keeps_last_usable_revision_through_failed_refresh() {
    let stage = Arc::new(AtomicU8::new(0));
    let mut app = app(stage.clone());
    {
        let world = app.world_mut().unwrap();
        load(world, 1);
        load(world, 2);
        assert!(load_asset_product_sync::<u8>(world, product(3)).is_err());
        graph(&mut world.resource_mut::<AssetServer>());
    }

    let request = AssetSetRequest::from_sources([id(1)]).with_optional_asset(id(4));
    let mut tracker = AssetSetTracker::new();
    let subscription = tracker.subscribe(request);
    let first = tracker.poll(subscription, app.world()).unwrap();
    assert_eq!(first.usable_revision, None);
    assert!(
        first
            .blocking_paths()
            .iter()
            .any(|path| path.chain == [product(1), product(2), product(3)])
    );
    assert_eq!(first.optional_missing, [product(4)]);

    stage.store(1, Ordering::Release);
    load(app.world_mut().unwrap(), 3);
    let first = tracker.poll(subscription, app.world()).unwrap();
    let revision = first.usable_revision.unwrap();
    assert!(matches!(
        first.latest_attempt,
        AssetSetAttempt::Ready { .. }
    ));
    assert_eq!(
        tracker.lease(subscription).unwrap().products,
        [product(1), product(2), product(3)]
    );

    stage.store(2, Ordering::Release);
    assert!(reload_asset_product_sync::<u8>(app.world_mut().unwrap(), product(3)).is_err());
    let failed = tracker.poll(subscription, app.world()).unwrap();
    assert_eq!(failed.usable_revision, Some(revision));
    assert_eq!(failed.latest_attempt, AssetSetAttempt::Failed);
    assert!(failed.stale);

    stage.store(3, Ordering::Release);
    reload_asset_product_sync::<u8>(app.world_mut().unwrap(), product(3)).unwrap();
    let recovered = tracker.poll(subscription, app.world()).unwrap();
    assert_eq!(recovered.usable_revision, Some(revision + 1));
    assert!(!recovered.stale);

    let second = tracker.subscribe(
        AssetSetRequest::from_sources([id(1)])
            .with_optional_dependency_kind(AssetDependencyKind::Weak),
    );
    tracker.poll_all(app.world());
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .lease_count(product(3)),
        2
    );
    assert!(tracker.cancel(subscription));
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .lease_count(product(3)),
        1
    );
    assert!(tracker.cancel(second));
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .lease_count(product(3)),
        0
    );
}

#[test]
fn cycles_are_safe_and_repeated_polls_keep_the_cached_closure() {
    let stage = Arc::new(AtomicU8::new(1));
    let mut app = app(stage);
    {
        let world = app.world_mut().unwrap();
        load(world, 1);
        load(world, 2);
        world.resource_mut::<AssetServer>().set_dependencies(
            product(1),
            [AssetDependencyEdge::new(
                product(2),
                None,
                AssetDependencyKind::Hard,
            )],
        );
        world.resource_mut::<AssetServer>().set_dependencies(
            product(2),
            [AssetDependencyEdge::new(
                product(1),
                None,
                AssetDependencyKind::Hard,
            )],
        );
    }
    let mut tracker = AssetSetTracker::new();
    let subscription = tracker.subscribe(AssetSetRequest::from_sources([id(1)]));
    tracker.poll(subscription, app.world());
    let before = tracker.status(subscription).unwrap().clone();
    tracker.poll(subscription, app.world());
    assert_eq!(tracker.status(subscription).unwrap(), &before);
    assert_eq!(
        tracker.lease(subscription).unwrap().products,
        [product(1), product(2)]
    );
}

#[test]
fn expected_kind_is_reported_as_a_blocking_mismatch() {
    let stage = Arc::new(AtomicU8::new(1));
    let mut app = app(stage);
    {
        let world = app.world_mut().unwrap();
        load(world, 3);
    }
    let mut tracker = AssetSetTracker::new();
    let subscription = tracker.subscribe(
        AssetSetRequest::from_sources([id(3)]).with_expected_kind(product(3), NpakEntryKind::Image),
    );
    let status = tracker.poll(subscription, app.world()).unwrap();
    assert!(status.blocking_paths().iter().any(|path| matches!(
        path.reason,
        AssetSetBlockingReason::KindMismatch {
            expected: NpakEntryKind::Image,
            actual: NpakEntryKind::Raw
        }
    )));
}

fn poll<'a>(
    tracker: &'a mut AssetSetTracker,
    subscription: u64,
    world: &nara_ecs::World,
) -> &'a nara_asset::AssetSetStatus {
    tracker.poll(subscription, world).unwrap()
}

#[test]
fn resident_bytes_only_satisfy_embedded_edges() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_sources([id(5)]));
    assert_eq!(poll(&mut tracker, set, world).pending_sources(), [id(5)]);
    load(world, 5);
    assert!(poll(&mut tracker, set, world).is_up_to_date());
    load(world, 6);
    world.resource_mut::<AssetServer>().set_dependencies(
        product(6),
        [AssetDependencyEdge::new(
            product(2),
            None,
            AssetDependencyKind::Preload,
        )],
    );
    let both = tracker.subscribe(AssetSetRequest::from_sources([id(5), id(6)]));
    assert_eq!(poll(&mut tracker, both, world).pending_sources(), [id(2)]);
    load(world, 2);
    assert!(poll(&mut tracker, both, world).is_up_to_date());
}

#[test]
fn remount_requires_republication_of_every_typed_member() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    load(world, 2);
    let stage = Arc::new(AtomicU8::new(3));
    let source = RuntimeAssetSource::new(Backend { stage });
    nara_asset::set_runtime_asset_source(world, source).unwrap();
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    load(world, 1);
    world.resource_mut::<AssetServer>().set_dependencies(
        product(1),
        [AssetDependencyEdge::new(
            product(2),
            None,
            AssetDependencyKind::Hard,
        )],
    );
    let mut tracker = AssetSetTracker::new();
    let request = AssetSetRequest::from_sources([id(1)]).with_source_generation(generation);
    let set = tracker.subscribe(request);
    assert_eq!(poll(&mut tracker, set, world).pending_sources(), [id(2)]);
    reload_asset_product_sync::<u8>(world, product(2)).unwrap();
    assert!(poll(&mut tracker, set, world).is_up_to_date());
}

#[test]
fn empty_set_waits_for_the_requested_mount() {
    let app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world();
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    let mut tracker = AssetSetTracker::new();
    let future =
        tracker.subscribe(AssetSetRequest::from_sources([]).with_source_generation(generation + 1));
    let status = poll(&mut tracker, future, world);
    assert_eq!(status.latest_attempt, AssetSetAttempt::Pending);
    assert!(!status.is_usable());
    assert!(tracker.lease(future).is_none());

    let current =
        tracker.subscribe(AssetSetRequest::from_sources([]).with_source_generation(generation));
    assert!(poll(&mut tracker, current, world).is_up_to_date());
    assert!(tracker.lease(current).unwrap().products.is_empty());
}

#[test]
fn removal_and_republication_between_polls_end_the_old_lease() {
    let stage = Arc::new(AtomicU8::new(1));
    let mut app = app(stage.clone());
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<u8>(world, product(1)).unwrap();
    load(world, 3);
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_sources([id(1), id(3)]));
    let first = poll(&mut tracker, set, world).usable_revision.unwrap();

    let mut removal = nara_asset::AssetBatch::default();
    removal.stage(handle, None);
    removal.commit(world).unwrap();
    let mut replacement = nara_asset::AssetBatch::default();
    replacement.stage(handle, Some(2));
    replacement.commit(world).unwrap();
    stage.store(2, Ordering::Release);
    assert!(reload_asset_product_sync::<u8>(world, product(3)).is_err());

    let status = poll(&mut tracker, set, world);
    assert_eq!(status.latest_attempt, AssetSetAttempt::Failed);
    assert_eq!(status.failed_products(), [product(3)]);
    assert!(!status.is_usable());
    assert!(tracker.lease(set).is_none());

    stage.store(3, Ordering::Release);
    reload_asset_product_sync::<u8>(world, product(3)).unwrap();
    assert!(poll(&mut tracker, set, world).usable_revision.unwrap() > first);
}

#[test]
fn explicit_removal_releases_the_lease_without_reusing_its_revision() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<u8>(world, product(1)).unwrap();
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_sources([id(1)]));
    let first = poll(&mut tracker, set, world).usable_revision.unwrap();
    let mut batch = nara_asset::AssetBatch::default();
    batch.stage(handle, None);
    batch.commit(world).unwrap();
    let status = poll(&mut tracker, set, world);
    assert!(!status.is_usable());
    assert_eq!(
        status.blocking_paths()[0].reason,
        AssetSetBlockingReason::MissingProduct
    );
    assert!(tracker.lease(set).is_none());
    let mut batch = nara_asset::AssetBatch::default();
    batch.stage(handle, Some(2));
    batch.commit(world).unwrap();
    assert!(poll(&mut tracker, set, world).usable_revision.unwrap() > first);
}

#[test]
fn required_kind_constraints_merge_by_exact_product() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    load(world, 1);
    load(world, 2);
    let auxiliary = AssetProductRef::named(id(2), "icon").unwrap();
    load_asset_product_sync::<u8>(world, auxiliary).unwrap();
    let edge =
        |target, kind| AssetDependencyEdge::new(target, Some(kind), AssetDependencyKind::Hard);
    world
        .resource_mut::<AssetServer>()
        .set_dependencies(product(1), [edge(auxiliary, NpakEntryKind::Raw)]);
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(
        AssetSetRequest::from_sources([id(1)]).with_expected_kind(product(2), NpakEntryKind::Image),
    );
    assert!(poll(&mut tracker, set, world).is_up_to_date());
    world
        .resource_mut::<AssetServer>()
        .set_dependencies(product(2), [edge(auxiliary, NpakEntryKind::Image)]);
    let both = tracker.subscribe(AssetSetRequest::from_sources([id(1), id(2)]));
    assert!(matches!(
        poll(&mut tracker, both, world).blocking_paths()[0].reason,
        AssetSetBlockingReason::ConflictingKinds { .. }
    ));
}

fn secondary(name: &str) -> AssetProductRef {
    AssetProductRef::named(id(7), name).unwrap()
}

#[test]
fn siblings_keep_exact_roots_paths_and_pins() {
    let stage = Arc::new(AtomicU8::new(2));
    let mut app = app(stage.clone());
    let world = app.world_mut().unwrap();
    let [ready, failed, cold, pending] = ["ready", "failed", "cold", "pending"].map(secondary);
    load_asset_product_sync::<u8>(world, ready).unwrap();
    assert!(load_asset_product_sync::<u8>(world, failed).is_err());
    stage.store(0, Ordering::Release);
    assert!(matches!(
        load_asset_product_sync::<u8>(world, cold),
        Err(AssetLoadError::NotResident { .. })
    ));
    world.resource_mut::<AssetServer>().set_dependencies(
        ready,
        [AssetDependencyEdge::new(
            failed,
            None,
            AssetDependencyKind::Hard,
        )],
    );
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_products([
        ready, cold, pending, ready,
    ]));
    let status = poll(&mut tracker, set, world);
    assert_eq!(status.failed_products(), [failed]);
    assert_eq!(status.pending_sources(), [id(7)]);
    let mut waiting = [pending, cold];
    waiting.sort();
    assert_eq!(status.pending_products(), waiting);
    assert!(
        status
            .blocking_paths()
            .iter()
            .any(|path| path.chain == [ready, failed]
                && matches!(path.reason, AssetSetBlockingReason::Failed { .. }))
    );
    assert!(
        status
            .blocking_paths()
            .iter()
            .any(|path| path.chain == [cold]
                && matches!(path.reason, AssetSetBlockingReason::MissingSegment { .. }))
    );
    stage.store(1, Ordering::Release);
    for product in [failed, cold, pending] {
        reload_asset_product_sync::<u8>(world, product).unwrap();
    }
    assert!(poll(&mut tracker, set, world).is_up_to_date());
    let mut products = [ready, failed, cold, pending];
    products.sort();
    assert_eq!(tracker.lease(set).unwrap().products, products);
}

#[test]
fn known_kind_mismatches_win_over_unknown_and_cold_residency() {
    let mut app = app(Arc::new(AtomicU8::new(0)));
    let world = app.world_mut().unwrap();
    let unknown = secondary("unknown");
    let cold = secondary("cold");
    load_asset_product_sync::<u8>(world, unknown).unwrap();
    assert!(load_asset_product_sync::<u8>(world, cold).is_err());
    for reference in [unknown, cold] {
        let mut tracker = AssetSetTracker::new();
        let set = tracker.subscribe(
            AssetSetRequest::from_products([reference])
                .with_expected_kind(reference, NpakEntryKind::Image),
        );
        let status = poll(&mut tracker, set, world);
        assert_eq!(status.failed_products(), [reference]);
        assert_eq!(
            status.blocking_paths()[0].reason,
            AssetSetBlockingReason::KindMismatch {
                expected: NpakEntryKind::Image,
                actual: NpakEntryKind::Raw,
            }
        );
        assert!(!status.is_usable());
    }
}

#[test]
fn direct_removal_and_unpublished_replacement_invalidate_the_lease() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let product = secondary("ready");
    let handle = load_asset_product_sync::<u8>(world, product).unwrap();
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_products([product]));
    let initial = poll(&mut tracker, set, world).usable_revision.unwrap();
    assert!(nara_asset::runtime_assets_ready(world));
    assert!(nara_asset::is_runtime_asset_resident(world, handle.id()));
    world.resource_mut::<Assets<u8>>().remove(handle);
    assert!(!nara_asset::runtime_assets_ready(world));
    assert!(!nara_asset::is_runtime_asset_resident(world, handle.id()));
    assert!(!poll(&mut tracker, set, world).is_usable());
    assert!(tracker.lease(set).is_none());
    assert_eq!(
        world
            .resource::<AssetServer>()
            .leases()
            .lease_count(product),
        0
    );
    world.resource_mut::<Assets<u8>>().insert(handle, 4);
    assert!(!nara_asset::runtime_assets_ready(world));
    assert!(!nara_asset::is_runtime_asset_resident(world, handle.id()));
    assert!(!poll(&mut tracker, set, world).is_usable());
    reload_asset_product_sync::<u8>(world, product).unwrap();
    assert!(poll(&mut tracker, set, world).usable_revision.unwrap() > initial);
    world.resource_mut::<Assets<u8>>().insert(handle, 5);
    assert!(!poll(&mut tracker, set, world).is_usable());
}

#[test]
fn direct_replacement_requires_new_publication_for_sync_and_managed_loads() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let product = secondary("ready");
    let handle = load_asset_product_sync::<u8>(world, product).unwrap();
    let original = *world.resource::<Assets<u8>>().get(handle).unwrap();
    world.resource_mut::<Assets<u8>>().insert(handle, 99);
    assert_eq!(
        load_asset_product_sync::<u8>(world, product).unwrap(),
        handle
    );
    assert_eq!(world.resource::<Assets<u8>>().get(handle), Some(&original));
    world.resource_mut::<Assets<u8>>().insert(handle, 98);
    let slot = nara_asset::AssetSlot::<u8>::Product(product);
    let stale = nara_asset::AssetResolver::resolve(world, Some(&slot));
    assert_eq!(stale.state, nara_asset::AssetResolutionState::Pending);
    assert!(stale.value.is_none());
    let ticket = world
        .resource_mut::<nara_asset::AssetRequests>()
        .request_product::<u8>(product);
    for _ in 0..1000 {
        app.update().unwrap();
        if let nara_asset::AssetRequestStatus::Ready(value) = ticket.status() {
            assert_eq!(value, handle);
            let world = app.world_mut().unwrap();
            assert_eq!(world.resource::<Assets<u8>>().get(handle), Some(&original));
            assert!(nara_asset::runtime_assets_ready(world));
            assert!(ticket.is_resident(world));
            world.resource_mut::<Assets<u8>>().insert(handle, 77);
            assert!(!ticket.is_resident(world));
            assert!(matches!(
                ticket.status(),
                nara_asset::AssetRequestStatus::Ready(_)
            ));
            load_asset_product_sync::<u8>(world, product).unwrap();
            assert!(!ticket.is_resident(world));
            return;
        }
        std::thread::yield_now();
    }
    panic!("managed request did not republish the stale slot");
}

#[test]
fn resolver_requeues_replaced_slot_without_an_explicit_retry() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let product = secondary("ready");
    let handle = load_asset_product_sync::<u8>(world, product).unwrap();
    world.resource_mut::<Assets<u8>>().insert(handle, 99);
    let slot = nara_asset::AssetSlot::<u8>::Product(product);
    assert_eq!(
        nara_asset::AssetResolver::request(world, &slot).unwrap(),
        Some(handle)
    );
    for _ in 0..1000 {
        app.update().unwrap();
        if nara_asset::runtime_assets_ready(app.world()) {
            assert_eq!(app.world().resource::<Assets<u8>>().get(handle), Some(&1));
            return;
        }
        std::thread::yield_now();
    }
    panic!("stale slot was never requested");
}

#[test]
fn reserved_product_requires_publication_even_through_its_handle() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    let product = secondary("ready");
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<u8>(product)
        .unwrap();
    world.resource_mut::<Assets<u8>>().insert(handle, 42);
    for slot in [
        nara_asset::AssetSlot::Product(product),
        nara_asset::AssetSlot::Handle(handle),
    ] {
        let result = nara_asset::AssetResolver::resolve(world, Some(&slot));
        assert!(result.value.is_none());
        assert_eq!(result.state, nara_asset::AssetResolutionState::Pending);
    }
    assert!(!nara_asset::is_runtime_asset_resident(world, handle.id()));
    let mut tracker = AssetSetTracker::new();
    let set = tracker.subscribe(AssetSetRequest::from_products([product]));
    assert!(!poll(&mut tracker, set, world).is_usable());
    let anonymous = nara_asset::allocate_anonymous_handle::<u8>().unwrap();
    world.resource_mut::<Assets<u8>>().insert(anonymous, 77);
    let slot = nara_asset::AssetSlot::Handle(anonymous);
    assert_eq!(
        nara_asset::AssetResolver::resolve(world, Some(&slot)).value,
        Some(&77)
    );
}

#[test]
fn normal_load_recovers_invalidated_failed_refresh() {
    for sync in [true, false] {
        let stage = Arc::new(AtomicU8::new(1));
        let mut app = app(stage.clone());
        let world = app.world_mut().unwrap();
        let product = secondary("failed");
        let handle = load_asset_product_sync::<u8>(world, product).unwrap();
        stage.store(2, Ordering::Release);
        assert!(reload_asset_product_sync::<u8>(world, product).is_err());
        world.resource_mut::<Assets<u8>>().insert(handle, 99);
        stage.store(1, Ordering::Release);
        if sync {
            load_asset_product_sync::<u8>(world, product).unwrap();
        } else {
            world
                .resource_mut::<AssetServer>()
                .load_product::<u8>(product)
                .unwrap();
            for _ in 0..1000 {
                app.update().unwrap();
                if nara_asset::is_runtime_asset_resident(app.world(), handle.id()) {
                    break;
                }
                std::thread::yield_now();
            }
        }
        assert!(nara_asset::is_runtime_asset_resident(
            app.world(),
            handle.id()
        ));
    }
}

#[test]
fn batch_replacement_and_revocation_refresh_graph_and_cached_closure() {
    let mut app = app(Arc::new(AtomicU8::new(1)));
    let world = app.world_mut().unwrap();
    load(world, 1);
    load(world, 2);
    let handle = world
        .resource::<AssetServer>()
        .get_product_handle::<u8>(product(1))
        .unwrap();
    let mut tracker = AssetSetTracker::new();
    let subscription = tracker.subscribe(AssetSetRequest::from_sources([id(1)]));
    for value in [Some(9), None] {
        world.resource_mut::<AssetServer>().set_dependencies(
            product(1),
            [AssetDependencyEdge::new(
                product(2),
                None,
                AssetDependencyKind::Hard,
            )],
        );
        tracker.poll(subscription, world);
        assert_eq!(
            tracker.lease(subscription).unwrap().products,
            [product(1), product(2)]
        );
        let mut batch = nara_asset::AssetBatch::default();
        batch.stage(handle, value);
        batch.commit(world).unwrap();
        let server = world.resource::<AssetServer>();
        assert!(
            server
                .dependency_graph()
                .dependents_of(product(2))
                .is_empty()
        );
        assert_eq!(
            server.acquire_lease_closure(product(1)).products(),
            [product(1)]
        );
        tracker.poll(subscription, world);
        if value.is_some() {
            assert_eq!(tracker.lease(subscription).unwrap().products, [product(1)]);
        } else {
            assert!(tracker.lease(subscription).is_none());
        }
    }
}

#[test]
fn a_reentrant_mount_switch_requeues_the_rest_of_the_batch() {
    use nara_ecs::{Resource, World};
    #[derive(Resource)]
    struct Switch(Option<RuntimeAssetSource>);
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .register_component_hooks::<Assets<u8>>()
        .on_add(|mut world, _| {
            if let Some(source) = world
                .get_resource_mut::<Switch>()
                .and_then(|mut switch| switch.0.take())
            {
                world.commands().queue(move |world: &mut World| {
                    nara_asset::set_runtime_asset_source(world, source).unwrap()
                });
            }
        });
    let mount = |stage| {
        RuntimeAssetSource::new(Backend {
            stage: Arc::new(AtomicU8::new(stage)),
        })
    };
    app.register_asset_loader(RawLoader).unwrap();
    app.set_asset_source(mount(1)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(Switch(Some(mount(7))));
    let handles = [1, 2].map(|n| {
        world
            .resource_mut::<AssetServer>()
            .load_product::<u8>(product(n))
            .unwrap()
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !nara_asset::runtime_assets_ready(app.world()) {
        app.update().unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let world = app.world();
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    assert!(world.resource::<Switch>().0.is_none());
    let values = handles.map(|handle| {
        let state = world
            .resource::<nara_asset::AssetStates>()
            .state(handle.id())
            .unwrap();
        let value = *world.resource::<Assets<u8>>().get(handle).unwrap();
        assert_eq!(
            value,
            if state.published_source_generation() == generation {
                7
            } else {
                1
            }
        );
        value
    });
    assert!(values.contains(&7));
}

#[test]
fn batch_removal_invalidates_hook_loads_even_after_nested_removal_or_remount() {
    use nara_asset::{AssetBatch, AssetStates, LoadState};
    use nara_ecs::{Resource, World};
    #[derive(Resource)]
    struct Hook(u8);
    for scenario in 0..3 {
        let mut app = app(Arc::new(AtomicU8::new(1)));
        let world = app.world_mut().unwrap();
        let handle = load_asset_product_sync::<u8>(world, product(1)).unwrap();
        world.insert_resource(Hook(scenario));
        world
            .register_component_hooks::<Assets<u64>>()
            .on_add(|mut world, _| {
                world.commands().queue(|world: &mut World| {
                    let scenario = world.remove_resource::<Hook>().unwrap().0;
                    let handle = world
                        .resource::<AssetServer>()
                        .get_product_handle::<u8>(product(1))
                        .unwrap();
                    if scenario == 1 {
                        let mut nested = AssetBatch::default();
                        nested.stage(handle, None);
                        nested.commit(world).unwrap();
                    }
                    world
                        .resource_mut::<AssetServer>()
                        .load_product::<u8>(product(1))
                        .unwrap();
                    if scenario == 2 {
                        nara_asset::set_runtime_asset_source(
                            world,
                            RuntimeAssetSource::new(Backend {
                                stage: Arc::new(AtomicU8::new(7)),
                            }),
                        )
                        .unwrap();
                    }
                });
            });
        let mut batch = AssetBatch::default();
        batch.stage(handle, None);
        batch.stage(
            nara_asset::allocate_anonymous_handle::<u64>().unwrap(),
            Some(1),
        );
        batch.commit(world).unwrap();
        assert!(!world.contains_resource::<Hook>());
        app.update().unwrap();
        assert!(nara_asset::runtime_assets_ready(app.world()));
        assert_eq!(app.world().resource::<Assets<u8>>().get(handle), None);
        assert_eq!(
            app.world()
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .load_state(),
            &LoadState::Removed
        );
    }
}
