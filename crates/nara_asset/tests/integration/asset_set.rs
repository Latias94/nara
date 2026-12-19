use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetError, AssetId, AssetLoadContext,
    AssetLoadError, AssetLoader, AssetPlugin, AssetProductRef, AssetServer, AssetSetAttempt,
    AssetSetBlockingReason, AssetSetRequest, AssetSetTracker, AssetStates, NpakEntryKind,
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
        if reference == product(3) && self.stage.load(Ordering::Acquire) == 0 {
            return Err(AssetLoadError::NotResident { reference });
        }
        if reference == product(3) && self.stage.load(Ordering::Acquire) == 2 {
            return Err(AssetLoadError::ReadProduct {
                reference,
                source: std::io::Error::other("texture refresh failed"),
            });
        }
        if reference == product(4) {
            return Err(AssetLoadError::NotFound { reference });
        }
        Ok(RuntimeAssetPayload::new(vec![1], self.mode()))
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
        if reference == product(3) && self.stage.load(Ordering::Acquire) == 0 {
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

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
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

    let request = AssetSetRequest::new([id(1)]).with_optional_asset(id(4));
    let mut tracker = AssetSetTracker::new();
    let subscription = tracker.subscribe(request);
    let first = tracker
        .poll(
            subscription,
            app.world().resource::<AssetServer>(),
            app.world().resource::<AssetStates>(),
        )
        .unwrap();
    assert_eq!(first.usable_revision, None);
    assert!(
        first
            .blocking_paths
            .iter()
            .any(|path| path.chain == [id(1), id(2), id(3)])
    );
    assert_eq!(first.optional_missing, [id(4)]);

    stage.store(1, Ordering::Release);
    load(app.world_mut().unwrap(), 3);
    let first = tracker
        .poll(
            subscription,
            app.world().resource::<AssetServer>(),
            app.world().resource::<AssetStates>(),
        )
        .unwrap();
    let revision = first.usable_revision.unwrap();
    assert!(matches!(
        first.latest_attempt,
        AssetSetAttempt::Ready { .. }
    ));
    assert_eq!(
        tracker.lease(subscription).unwrap().products,
        [id(1), id(2), id(3)]
    );

    stage.store(2, Ordering::Release);
    assert!(reload_asset_product_sync::<u8>(app.world_mut().unwrap(), product(3)).is_err());
    let failed = tracker
        .poll(
            subscription,
            app.world().resource::<AssetServer>(),
            app.world().resource::<AssetStates>(),
        )
        .unwrap();
    assert_eq!(failed.usable_revision, Some(revision));
    assert_eq!(failed.latest_attempt, AssetSetAttempt::Failed);
    assert!(failed.stale);

    stage.store(3, Ordering::Release);
    reload_asset_product_sync::<u8>(app.world_mut().unwrap(), product(3)).unwrap();
    let recovered = tracker
        .poll(
            subscription,
            app.world().resource::<AssetServer>(),
            app.world().resource::<AssetStates>(),
        )
        .unwrap();
    assert_eq!(recovered.usable_revision, Some(revision + 1));
    assert!(!recovered.stale);

    let second = tracker.subscribe(
        AssetSetRequest::new([id(1)]).with_optional_dependency_kind(AssetDependencyKind::Weak),
    );
    tracker.poll_all(
        app.world().resource::<AssetServer>(),
        app.world().resource::<AssetStates>(),
    );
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
    let subscription = tracker.subscribe(AssetSetRequest::new([id(1)]));
    tracker.poll(
        subscription,
        app.world().resource::<AssetServer>(),
        app.world().resource::<AssetStates>(),
    );
    let before = tracker.status(subscription).unwrap().clone();
    tracker.poll(
        subscription,
        app.world().resource::<AssetServer>(),
        app.world().resource::<AssetStates>(),
    );
    assert_eq!(tracker.status(subscription).unwrap(), &before);
    assert_eq!(
        tracker.lease(subscription).unwrap().products,
        [id(1), id(2)]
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
    let subscription = tracker
        .subscribe(AssetSetRequest::new([id(3)]).with_expected_kind(id(3), NpakEntryKind::Image));
    let status = tracker
        .poll(
            subscription,
            app.world().resource::<AssetServer>(),
            app.world().resource::<AssetStates>(),
        )
        .unwrap();
    assert!(status.blocking_paths.iter().any(|path| matches!(
        path.reason,
        AssetSetBlockingReason::KindMismatch {
            expected: NpakEntryKind::Image,
            actual: NpakEntryKind::Raw
        }
    )));
}
