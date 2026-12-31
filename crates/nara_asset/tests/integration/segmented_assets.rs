use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use nara_app::App;
use nara_asset as asset_api;
use nara_asset::{
    AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoader, AssetPlugin, AssetServer,
    AssetSourcePath, AssetStates, Assets, LoadState, NpakEntryKind, RuntimeAssetBackend,
    RuntimeAssetMode, RuntimeAssetSource, SegmentBudgetConfig, SegmentCancellation, SegmentError,
    SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
    cooked::{
        AssetBuildManifest, AssetBuildManifestError, NpakCompression, NpakInput, SegmentId,
        encode_npak_with_paths,
    },
    load_asset_sync,
};

#[path = "../support/segmented_assets.rs"]
mod fixtures;

use fixtures::{
    BOOT_BYTES, LATER, LATER_BYTES, Manual, descriptor, feed, key, manifest, pack, poll, product,
};

#[test]
fn full_range_and_a_server_ignoring_range_share_the_same_verifier() {
    let boot = pack(key(1), BOOT_BYTES);
    let path = AssetSourcePath::new("quests/later.bin").unwrap();
    let id = key(2).source_id();
    let later = encode_npak_with_paths(
        &[NpakInput::new(
            id,
            NpakEntryKind::Raw,
            LATER_BYTES,
            NpakCompression::None,
        )],
        &[(&path, id)],
    )
    .unwrap();
    let size = later.len() as u64;
    let range = SegmentHttpResponse::Partial {
        start: 0,
        end_inclusive: size - 1,
        total: size,
    };
    for response in [range, SegmentHttpResponse::Full] {
        let manual = Manual::default();
        let cancel = SegmentCancellation::default();
        let backend = SegmentedAssetBackend::new(
            manifest(&boot, &later),
            manual.clone(),
            SegmentBudgetConfig::default(),
        );
        let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, &later, response);
        assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
    }
}

#[test]
fn concurrent_waiters_share_a_get_and_the_last_cancellation_frees_it() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let first = SegmentCancellation::default();
    let second = SegmentCancellation::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    let mut leader = Box::pin(backend.request_segment(LATER, &first));
    let mut follower = Box::pin(backend.request_segment(LATER, &second));
    assert!(poll(leader.as_mut()).is_pending());
    assert!(poll(follower.as_mut()).is_pending());
    assert_eq!(manual.gets.lock().unwrap().len(), 1);
    let (_, stale) = manual.latest();
    stale.response(SegmentHttpResponse::Full).unwrap();
    stale.push(&later[..5]).unwrap();
    drop(leader);
    assert_eq!(manual.dropped.load(Ordering::Relaxed), 0);
    second.cancel();
    assert_eq!(manual.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
    assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
    assert_eq!(
        poll(follower.as_mut()),
        Poll::Ready(Err(SegmentError::Cancelled))
    );
    let mut retry = std::pin::pin!(backend.request_segment(LATER, &first));
    assert!(poll(retry.as_mut()).is_pending());
    assert_eq!(stale.push(&later[5..]), Err(SegmentError::Cancelled));
    stale.complete(Ok(()));
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert_eq!(poll(retry.as_mut()), Poll::Ready(Ok(())));
}

#[test]
fn a_shared_get_survives_one_cancellation_and_product_waits_for_linked_packs() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let linked = pack(key(3), b"linked");
    let linked_segment = SegmentId(2);
    let mut later_descriptor = descriptor(&later);
    later_descriptor.dependencies = vec![linked_segment];
    let build = AssetBuildManifest::new(
        descriptor(&boot),
        vec![later_descriptor, descriptor(&linked)],
        [
            (key(1), product(SegmentId::BOOT)),
            (key(2), product(LATER)),
            (key(3), product(linked_segment)),
        ]
        .into(),
    )
    .unwrap();
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(build, manual.clone(), SegmentBudgetConfig::default());
    let first = SegmentCancellation::default();
    let second = SegmentCancellation::default();
    let mut product = std::pin::pin!(backend.request_product(key(2), &first));
    let mut segment = std::pin::pin!(backend.request_segment(LATER, &second));
    assert!(poll(product.as_mut()).is_pending());
    assert!(poll(segment.as_mut()).is_pending());
    second.cancel();
    assert_eq!(
        poll(segment.as_mut()),
        Poll::Ready(Err(SegmentError::Cancelled))
    );
    assert_eq!(manual.gets.lock().unwrap().len(), 1);
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert!(poll(product.as_mut()).is_pending());
    assert_eq!(manual.latest().0.segment, linked_segment);
    let policy = nara_asset::AssetResidencyPolicy {
        bytes: Some((0, 0)),
        ..Default::default()
    };
    for _ in 0..3 {
        backend.maintain_residency(policy);
    }
    assert!(!backend.evict_segment(LATER));
    assert_eq!(
        backend.read_resident(key(2), None).unwrap().bytes,
        LATER_BYTES
    );
    assert!(matches!(
        backend.read_resident(key(3), None),
        Err(AssetLoadError::NotResident { .. })
    ));
    feed(&manual, &linked, SegmentHttpResponse::Full);
    assert!(!backend.evict_segment(linked_segment));
    assert!(matches!(poll(product.as_mut()), Poll::Ready(Ok(()))));
    assert!(backend.evict_segment(linked_segment));
    assert!(backend.evict_segment(LATER));
}

#[test]
fn product_overlay_forwards_gpu_staging_and_preserves_budget_errors() {
    let backend = |limit| {
        SegmentedAssetBackend::new(
            manifest(&pack(key(1), BOOT_BYTES), &pack(key(2), LATER_BYTES)),
            Manual::default(),
            SegmentBudgetConfig {
                gpu_staging_bytes: limit,
                ..Default::default()
            },
        )
    };
    let primary = backend(12);
    let fallback = backend(24);
    let overlay = RuntimeAssetSource::new(primary.clone()).with_product_overrides(
        [(key(1), NpakEntryKind::Raw, b"override".to_vec())],
        Some(RuntimeAssetSource::new(fallback.clone())),
    );
    let lease = overlay.reserve_gpu_staging(12).unwrap().unwrap();
    assert_eq!(primary.budget_used(SegmentMemory::GpuStaging), 12);
    assert!(matches!(
        overlay.reserve_gpu_staging(1),
        Err(AssetLoadError::GpuStagingBusy {
            requested: 1,
            limit: 12,
        })
    ));
    assert!(matches!(
        overlay.reserve_gpu_staging(13),
        Err(AssetLoadError::Segment(SegmentError::Budget {
            memory: SegmentMemory::GpuStaging,
            requested: 13,
            limit: 12,
        }))
    ));
    assert_eq!(fallback.budget_used(SegmentMemory::GpuStaging), 0);
    drop(lease);
    assert_eq!(primary.budget_used(SegmentMemory::GpuStaging), 0);

    let overlay = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default())
        .with_product_overrides([], Some(RuntimeAssetSource::new(fallback.clone())));
    let lease = overlay.reserve_gpu_staging(24).unwrap().unwrap();
    assert_eq!(fallback.budget_used(SegmentMemory::GpuStaging), 24);
    drop(lease);
    assert_eq!(fallback.budget_used(SegmentMemory::GpuStaging), 0);
}

#[test]
fn canonical_manifest_and_sync_archive_overlay_have_deterministic_parity() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let build = manifest(&boot, &later);
    let mut encoded = build.encode();
    assert_eq!(AssetBuildManifest::decode(&encoded).unwrap(), build);
    encoded[8] ^= 1;
    assert!(matches!(
        AssetBuildManifest::decode(&encoded),
        Err(AssetBuildManifestError::BuildId)
    ));
    let sync = RuntimeAssetSource::from_npak_bytes(boot.clone()).unwrap();
    let overlay = sync.clone().with_product_overrides(
        [],
        Some(RuntimeAssetSource::from_npak_bytes(later.clone()).unwrap()),
    );
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(build, manual.clone(), SegmentBudgetConfig::default());
    let cancel = SegmentCancellation::default();
    for (source, id, bytes, reference) in [
        (&sync, SegmentId::BOOT, boot, key(1)),
        (&overlay, LATER, later, key(2)),
    ] {
        let mut load = std::pin::pin!(backend.request_segment(id, &cancel));
        assert!(poll(load.as_mut()).is_pending());
        feed(&manual, &bytes, SegmentHttpResponse::Full);
        assert_eq!(poll(load.as_mut()), Poll::Ready(Ok(())));
        let original = source
            .backend()
            .read_resident(reference, Some(NpakEntryKind::Raw))
            .unwrap();
        let streamed = backend
            .read_resident(reference, Some(NpakEntryKind::Raw))
            .unwrap();
        assert_eq!(original.bytes, streamed.bytes);
        assert_eq!(original.mode, streamed.mode);
    }
    assert!(backend.evict_segment(LATER));
    assert!(matches!(
        backend.read_resident(key(2), None),
        Err(AssetLoadError::NotResident { .. })
    ));
}

#[test]
fn manifest_rejects_multi_segment_dependency_cycles() {
    use nara_asset::cooked::{AssetSegmentDescriptor, AssetSegmentProduct};

    let boot = pack(key(1), BOOT_BYTES);
    let seg1 = pack(key(2), LATER_BYTES);
    let seg2 = pack(key(3), LATER_BYTES);
    let result = AssetBuildManifest::new(
        AssetSegmentDescriptor {
            digest: blake3::hash(&boot),
            byte_len: boot.len() as u64,
            product_count: 1,
            dependencies: Vec::new(),
        },
        vec![
            AssetSegmentDescriptor {
                digest: blake3::hash(&seg1),
                byte_len: seg1.len() as u64,
                product_count: 1,
                dependencies: vec![SegmentId(2)],
            },
            AssetSegmentDescriptor {
                digest: blake3::hash(&seg2),
                byte_len: seg2.len() as u64,
                product_count: 1,
                dependencies: vec![SegmentId(1)],
            },
        ],
        std::collections::BTreeMap::from([
            (
                key(1),
                AssetSegmentProduct {
                    segment: SegmentId::BOOT,
                    kind: NpakEntryKind::Raw,
                },
            ),
            (
                key(2),
                AssetSegmentProduct {
                    segment: SegmentId(1),
                    kind: NpakEntryKind::Raw,
                },
            ),
            (
                key(3),
                AssetSegmentProduct {
                    segment: SegmentId(2),
                    kind: NpakEntryKind::Raw,
                },
            ),
        ]),
    );
    assert!(matches!(result, Err(AssetBuildManifestError::Invalid(_))));
}

#[test]
fn chunk_copy_can_read_and_cancel_its_own_flight() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
    assert!(poll(request.as_mut()).is_pending());
    let (_, sink) = manual.latest();
    sink.response(SegmentHttpResponse::Full).unwrap();
    assert_eq!(
        sink.copy_chunk(3, |output| {
            output.copy_from_slice(&later[..3]);
            assert!(matches!(
                backend.read_resident(key(2), None),
                Err(AssetLoadError::NotResident { .. })
            ));
            cancel.cancel();
        }),
        Err(SegmentError::Cancelled)
    );
    assert_eq!(
        poll(request.as_mut()),
        Poll::Ready(Err(SegmentError::Cancelled))
    );
    assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
    assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
    assert_eq!(manual.dropped.load(Ordering::Relaxed), 1);
}

#[test]
fn cold_parent_load_waits_for_residency_and_reuses_the_same_handle() {
    use std::{
        sync::{Arc, atomic::AtomicUsize},
        time::{Duration, Instant},
    };

    use nara_asset::{AssetProductRef, AssetResolver, AssetSlot};
    use nara_core::AssetId;

    struct CountingBackend {
        backend: SegmentedAssetBackend,
        reads: Arc<AtomicUsize>,
    }

    impl RuntimeAssetBackend for CountingBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if id == key(1).source_id() {
                self.reads.fetch_add(1, Ordering::Relaxed);
            }
            self.backend.read_asset(id, expected)
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            self.backend.probe_resident(reference, expected)
        }
    }

    struct Parent(Vec<u8>);
    struct ParentLoader;
    #[derive(Debug, thiserror::Error)]
    #[error(transparent)]
    struct LoaderError(#[from] AssetLoadError);

    impl AssetLoader for ParentLoader {
        type Asset = Parent;
        type Error = LoaderError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(
            &self,
            _: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Parent, LoaderError> {
            Ok(Parent(context.read_product_dependency(
                key(2),
                Some(NpakEntryKind::Raw),
            )?))
        }
    }

    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    let fetch = |id, bytes: &[u8]| {
        let mut request = std::pin::pin!(backend.request_segment(id, &cancel));
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, bytes, SegmentHttpResponse::Full);
        assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
    };
    fetch(SegmentId::BOOT, &boot);
    let reads = Arc::new(AtomicUsize::new(0));
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(ParentLoader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(CountingBackend {
            backend: backend.clone(),
            reads: reads.clone(),
        }))
        .unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        matches!(load_asset_sync::<Parent>(world, key(1).source_id()),
        Err(AssetLoadError::NotResident { reference }) if reference == key(2))
    );
    let before = world
        .resource::<AssetServer>()
        .get_product_handle::<Parent>(key(1))
        .unwrap();
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(before.id())
            .unwrap()
            .load_state(),
        &LoadState::NotResident { reference: key(2) }
    );

    let request = |app: &mut App| {
        let world = app.world_mut().unwrap();
        for slot in [AssetSlot::Handle(before), AssetSlot::Product(key(1))] {
            assert_eq!(AssetResolver::request(world, &slot).unwrap(), Some(before));
        }
    };
    for _ in 0..8 {
        request(&mut app);
        app.update().unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetStates>()
                .state(before.id())
                .unwrap()
                .load_state(),
            &LoadState::NotResident { reference: key(2) }
        );
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    fetch(LATER, &later);
    let publish = |app: &mut App| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            request(app);
            app.update().unwrap();
            if let Some(parent) = app.world().resource::<Assets<Parent>>().get(before) {
                assert_eq!(parent.0, LATER_BYTES);
                break;
            }
            assert!(Instant::now() < deadline, "parent did not publish");
            std::thread::yield_now();
        }
    };
    publish(&mut app);
    request(&mut app);
    app.update().unwrap();
    assert_eq!(reads.load(Ordering::Relaxed), 2);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<Parent>>()
        .remove(before);
    publish(&mut app);
    assert_eq!(reads.load(Ordering::Relaxed), 3);
}

#[test]
fn wrong_typed_load_cannot_claim_an_uncached_slot() {
    #[derive(Clone)]
    struct Raw;
    #[derive(Clone)]
    struct Image;
    struct Loader<T>(T, NpakEntryKind);
    impl<T: Clone + Send + Sync + 'static> AssetLoader for Loader<T> {
        type Asset = T;
        type Error = std::convert::Infallible;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(self.1)
        }
        fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<T, Self::Error> {
            Ok(self.0.clone())
        }
    }
    #[derive(Clone)]
    struct TestAsset<T>(std::marker::PhantomData<T>);
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(Loader(
            TestAsset::<Image>(std::marker::PhantomData),
            NpakEntryKind::Image,
        ))
        .unwrap()
        .register_asset_loader(Loader(
            TestAsset::<Raw>(std::marker::PhantomData),
            NpakEntryKind::Raw,
        ))
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();
    let world = app.world_mut().unwrap();
    assert!(load_asset_sync::<TestAsset<Image>>(world, key(2).source_id()).is_err());
    assert!(
        world
            .resource_mut::<AssetServer>()
            .load_linked_product::<TestAsset<Image>>(key(2))
            .is_err()
    );
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<TestAsset<Image>>(key(2))
            .is_none()
    );
    let cancel = SegmentCancellation::default();
    let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
    assert!(poll(request.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
    assert!(load_asset_sync::<TestAsset<Raw>>(world, key(2).source_id()).is_ok());
}

#[test]
fn transport_start_keeps_the_handle_while_the_first_chunk_is_copying() {
    use std::sync::{Barrier, mpsc};

    struct Transfer(Arc<AtomicBool>);

    impl Drop for Transfer {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct OverlappingStart {
        sink: mpsc::Sender<SegmentSink>,
        copying: Arc<Barrier>,
        dropped: Arc<AtomicBool>,
    }

    impl SegmentTransport for OverlappingStart {
        fn get(
            &self,
            _: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            self.sink.send(sink).unwrap();
            self.copying.wait();
            Ok(Box::new(Transfer(self.dropped.clone())))
        }
    }

    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let (sink, copy_sink) = mpsc::channel::<SegmentSink>();
    let copying = Arc::new(Barrier::new(2));
    let release = Barrier::new(2);
    let dropped = Arc::new(AtomicBool::new(false));
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        OverlappingStart {
            sink,
            copying: copying.clone(),
            dropped: dropped.clone(),
        },
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
    std::thread::scope(|scope| {
        let copying = &copying;
        let release = &release;
        let worker = scope.spawn(move || {
            let sink = copy_sink.recv().unwrap();
            sink.response(SegmentHttpResponse::Full).unwrap();
            sink.copy_chunk(later.len(), |output| {
                copying.wait();
                release.wait();
                output.copy_from_slice(&later);
            })
            .unwrap();
            sink.complete(Ok(()));
        });
        let pending = poll(request.as_mut());
        let dropped_during_copy = dropped.load(Ordering::Acquire);
        release.wait();
        worker.join().unwrap();
        assert!(pending.is_pending());
        assert!(!dropped_during_copy);
    });
    assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
    assert!(dropped.load(Ordering::Acquire));
}

mod managed {
    use super::*;
    use nara_asset::{AssetProductRef, AssetRequestStatus, AssetRequests};
    use std::time::{Duration, Instant};

    struct Loader;
    fn secondary() -> AssetProductRef {
        AssetProductRef::named(key(1).source_id(), "payload").unwrap()
    }
    impl AssetLoader for Loader {
        type Asset = Vec<u8>;
        type Error = AssetLoadError;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if bytes == b"decode" {
                context.decode_product_dependency(secondary(), &Reject)
            } else if context.reference() == key(1) {
                context.read_product_dependency(secondary(), Some(NpakEntryKind::Raw))
            } else {
                Ok(bytes.to_owned())
            }
        }
    }

    fn fixture() -> (App, Manual, SegmentedAssetBackend) {
        let manual = Manual::default();
        let (app, backend) = with_transport(manual.clone());
        (app, manual, backend)
    }

    fn with_transport(transport: impl SegmentTransport) -> (App, SegmentedAssetBackend) {
        let boot = pack(key(1), BOOT_BYTES);
        let later = pack(secondary(), LATER_BYTES);
        let manifest = AssetBuildManifest::new(
            descriptor(&boot),
            vec![descriptor(&later)],
            [
                (key(1), product(SegmentId::BOOT)),
                (secondary(), product(LATER)),
            ]
            .into(),
        )
        .unwrap();
        let backend = SegmentedAssetBackend::new(manifest, transport, Default::default());
        let mut app = App::new();
        app.add_plugin(AssetPlugin)
            .unwrap()
            .register_asset_loader(Loader)
            .unwrap()
            .set_asset_source(RuntimeAssetSource::new(backend.clone()))
            .unwrap();
        (app, backend)
    }

    fn advance(app: &mut App, until: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !until() {
            app.update().unwrap();
            assert!(Instant::now() < deadline, "managed request stalled");
            std::thread::yield_now();
        }
    }

    #[test]
    fn cold_root_resumes_after_a_second_deferred_product() {
        let (mut app, manual, backend) = fixture();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request::<Vec<u8>>(key(1).source_id());
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        assert!(
            matches!(ticket.status(), AssetRequestStatus::Pending(p) if p.blocking_product == key(1))
        );
        feed(
            &manual,
            &pack(key(1), BOOT_BYTES),
            SegmentHttpResponse::Full,
        );
        advance(&mut app, || manual.gets.lock().unwrap().len() == 2);
        assert!(
            matches!(ticket.status(), AssetRequestStatus::Pending(p) if p.blocking_product == secondary())
        );
        feed(
            &manual,
            &pack(secondary(), LATER_BYTES),
            SegmentHttpResponse::Full,
        );
        advance(&mut app, || {
            !matches!(ticket.status(), AssetRequestStatus::Pending(_))
        });
        let AssetRequestStatus::Ready(handle) = ticket.status() else {
            panic!("{:?}", ticket.status())
        };
        assert_eq!(
            app.world()
                .resource::<Assets<Vec<u8>>>()
                .get(handle)
                .unwrap(),
            LATER_BYTES
        );
        assert!(!ticket.cancel());
        assert!(!backend.evict_segment(LATER));
        drop(ticket);
        assert!(backend.evict_segment(LATER));
    }

    #[test]
    fn cancellation_is_per_consumer_and_transport_failure_retains_identity() {
        let (mut app, manual, backend) = fixture();
        let mut requests = app.world_mut().unwrap().resource_mut::<AssetRequests>();
        let first = requests.request_product::<Vec<u8>>(secondary());
        let second = requests.request_product::<Vec<u8>>(secondary());
        assert_ne!(first.id(), second.id());
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        assert!(first.cancel());
        assert_eq!(manual.dropped.load(Ordering::Relaxed), 0);
        assert!(second.cancel());
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
        let retry = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(secondary());
        advance(&mut app, || manual.gets.lock().unwrap().len() == 2);
        manual.latest().1.complete(Err(SegmentError::HttpResponse));
        app.update().unwrap();
        assert!(matches!(first.status(), AssetRequestStatus::Cancelled));
        let AssetRequestStatus::Failed(error) = retry.status() else {
            panic!("expected failure")
        };
        assert_eq!(error.id, retry.id());
        assert_eq!(error.product, secondary());
        assert_eq!(error.blocking_product, secondary());
        assert!(matches!(
            *error.source,
            AssetLoadError::Segment(SegmentError::HttpResponse)
        ));
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .leases()
                .lease_count(secondary()),
            0
        );
    }

    #[test]
    fn cancel_before_submission_does_not_claim_a_handle() {
        let (mut app, _, _) = fixture();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(secondary());
        assert!(ticket.cancel());
        assert!(!ticket.cancel());
        app.update().unwrap();
        assert!(matches!(ticket.status(), AssetRequestStatus::Cancelled));
        assert!(
            app.world()
                .resource::<AssetServer>()
                .get_product_handle::<Vec<u8>>(secondary())
                .is_none()
        );
    }

    type Ticket = nara_asset::AssetRequest<Vec<u8>>;
    struct Reentrant(Arc<std::sync::OnceLock<std::sync::Weak<Ticket>>>);

    impl SegmentTransport for Reentrant {
        fn get(&self, _: SegmentGet, _: SegmentSink) -> Result<Box<dyn Send + Sync>, SegmentError> {
            let ticket = self.0.get().unwrap().upgrade().unwrap();
            assert!(matches!(ticket.status(), AssetRequestStatus::Pending(_)));
            assert!(ticket.cancel());
            Ok(Box::new(CheckOnDrop(ticket)))
        }
    }

    struct CheckOnDrop(Arc<Ticket>);
    impl Drop for CheckOnDrop {
        fn drop(&mut self) {
            assert!(matches!(self.0.status(), AssetRequestStatus::Cancelled));
        }
    }

    #[test]
    fn transport_can_inspect_and_cancel_its_own_request() {
        let slot = Arc::new(std::sync::OnceLock::new());
        let (mut app, backend) = with_transport(Reentrant(slot.clone()));
        let ticket = Arc::new(
            app.world_mut()
                .unwrap()
                .resource_mut::<AssetRequests>()
                .request_product::<Vec<u8>>(secondary()),
        );
        slot.set(Arc::downgrade(&ticket)).unwrap();
        advance(&mut app, || {
            matches!(ticket.status(), AssetRequestStatus::Cancelled)
        });
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .leases()
                .lease_count(secondary()),
            0
        );
    }

    #[test]
    fn remount_cancels_previous_dependency_fetch_on_the_first_frame() {
        let (mut app, manual, backend) = fixture();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(key(1));
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        feed(
            &manual,
            &pack(key(1), BOOT_BYTES),
            SegmentHttpResponse::Full,
        );
        advance(&mut app, || manual.gets.lock().unwrap().len() == 2);
        let sink = manual.latest().1;
        let (_, next, replacement) = fixture();
        nara_asset::set_runtime_asset_source(
            app.world_mut().unwrap(),
            RuntimeAssetSource::new(replacement),
        )
        .unwrap();
        app.update().unwrap();
        assert_eq!(
            sink.response(SegmentHttpResponse::Full),
            Err(SegmentError::Cancelled)
        );
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
        assert!(
            matches!(ticket.status(), AssetRequestStatus::Pending(p) if p.blocking_product == key(1))
        );
        advance(&mut app, || !next.gets.lock().unwrap().is_empty());
        assert!(ticket.cancel());
    }

    #[test]
    fn cancelled_or_dropped_last_consumer_does_not_restart_on_remount() {
        for cancel in [false, true] {
            let (mut app, manual, _) = fixture();
            let ticket = app
                .world_mut()
                .unwrap()
                .resource_mut::<AssetRequests>()
                .request_product::<Vec<u8>>(secondary());
            advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
            if cancel {
                assert!(ticket.cancel());
                app.update().unwrap();
                assert!(nara_asset::runtime_assets_ready(app.world()));
            }
            drop(ticket);
            let (_, next, backend) = fixture();
            nara_asset::set_runtime_asset_source(
                app.world_mut().unwrap(),
                RuntimeAssetSource::new(backend),
            )
            .unwrap();
            app.update().unwrap();
            assert!(nara_asset::runtime_assets_ready(app.world()));
            assert!(next.gets.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn cancelled_queued_managed_retry_does_not_survive_remount() {
        for cancel in [false, true] {
            let (mut app, manual, _) = fixture();
            let request = |app: &mut App| {
                app.world_mut()
                    .unwrap()
                    .resource_mut::<AssetRequests>()
                    .request_product::<Vec<u8>>(secondary())
            };
            let first = request(&mut app);
            advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
            let handle = app
                .world()
                .resource::<AssetServer>()
                .get_product_handle::<Vec<u8>>(secondary())
                .unwrap();
            let second = request(&mut app);
            app.update().unwrap();
            assert!(matches!(
                app.world()
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .unwrap()
                    .load_state(),
                LoadState::NotResident { .. }
            ));
            if cancel {
                assert!(first.cancel() && second.cancel());
            }
            drop((first, second));
            let (_, next, backend) = fixture();
            nara_asset::set_runtime_asset_source(
                app.world_mut().unwrap(),
                RuntimeAssetSource::new(backend),
            )
            .unwrap();
            assert!(
                app.world()
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .is_none()
            );
            assert!(nara_asset::runtime_assets_ready(app.world()));
            app.update().unwrap();
            assert!(nara_asset::runtime_assets_ready(app.world()));
            assert!(next.gets.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn surviving_managed_and_standalone_demand_keep_the_attempt() {
        let (mut app, manual, _) = fixture();
        let mut requests = app.world_mut().unwrap().resource_mut::<AssetRequests>();
        let first = requests.request_product::<Vec<u8>>(secondary());
        let survivor = requests.request_product::<Vec<u8>>(secondary());
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        assert!(first.cancel());
        app.update().unwrap();
        assert!(!nara_asset::runtime_assets_ready(app.world()));
        feed(
            &manual,
            &pack(secondary(), LATER_BYTES),
            SegmentHttpResponse::Full,
        );
        advance(&mut app, || {
            matches!(survivor.status(), AssetRequestStatus::Ready(_))
        });
        let (mut app, manual, _) = fixture();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(secondary());
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        let handle = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_product::<Vec<u8>>(secondary())
            .unwrap();
        assert!(ticket.cancel());
        app.update().unwrap();
        assert!(matches!(
            app.world()
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .load_state(),
            LoadState::NotResident { .. }
        ));
        assert!(!nara_asset::runtime_assets_ready(app.world()));
    }

    struct PanicOnce(AtomicBool, Manual);
    impl SegmentTransport for PanicOnce {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            assert!(!self.0.swap(false, Ordering::Relaxed), "transport failed");
            self.1.get(request, sink)
        }
    }

    #[test]
    fn transport_panic_fails_one_ticket_and_releases_the_flight_for_retry() {
        let manual = Manual::default();
        let (mut app, backend) = with_transport(PanicOnce(AtomicBool::new(true), manual.clone()));
        let request = |app: &mut App| {
            app.world_mut()
                .unwrap()
                .resource_mut::<AssetRequests>()
                .request_product::<Vec<u8>>(secondary())
        };
        let ticket = request(&mut app);
        advance(&mut app, || {
            !matches!(ticket.status(), AssetRequestStatus::Pending(_))
        });
        let AssetRequestStatus::Failed(error) = ticket.status() else {
            panic!("expected failure")
        };
        assert_eq!(error.blocking_product, secondary());
        assert!(
            matches!(*error.source, AssetLoadError::LoaderPanicked { reference, .. } if reference == secondary())
        );
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
        let retry = request(&mut app);
        advance(&mut app, || !manual.gets.lock().unwrap().is_empty());
        feed(
            &manual,
            &pack(secondary(), LATER_BYTES),
            SegmentHttpResponse::Full,
        );
        advance(&mut app, || {
            matches!(retry.status(), AssetRequestStatus::Ready(_))
        });
    }

    struct Reject;
    impl AssetLoader for Reject {
        type Asset = Vec<u8>;
        type Error = std::io::Error;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            Err(std::io::Error::other("invalid nested payload"))
        }
    }

    #[test]
    fn nested_decode_reports_the_secondary_product_and_original_decoder_error() {
        let (mut app, _, _) = fixture();
        let source = app
            .world()
            .resource::<RuntimeAssetSource>()
            .clone()
            .with_product_overrides(
                [
                    (key(1), NpakEntryKind::Raw, b"decode".to_vec()),
                    (secondary(), NpakEntryKind::Raw, vec![0]),
                ],
                None,
            );
        nara_asset::set_runtime_asset_source(app.world_mut().unwrap(), source).unwrap();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(key(1));
        advance(&mut app, || {
            !matches!(ticket.status(), AssetRequestStatus::Pending(_))
        });
        let AssetRequestStatus::Failed(error) = ticket.status() else {
            panic!("expected failure")
        };
        assert_eq!(error.blocking_product, secondary());
        let AssetLoadError::Decode { reference, source } = error.source.as_ref() else {
            panic!("{error}")
        };
        assert_eq!(*reference, secondary());
        assert_eq!(
            source.downcast_ref::<std::io::Error>().unwrap().to_string(),
            "invalid nested payload"
        );
    }

    struct PanickingFuture;

    impl RuntimeAssetBackend for PanickingFuture {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: nara_asset::AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            Err(AssetLoadError::NotResident {
                reference: AssetProductRef::primary(id),
            })
        }

        fn request<'a>(
            &'a self,
            _: AssetProductRef,
            _: &'a SegmentCancellation,
        ) -> nara_asset::RuntimeAssetRequest<'a> {
            let mut polled = false;
            Box::pin(std::future::poll_fn(move |_| {
                assert!(!polled, "prefetch failed on the next frame");
                polled = true;
                Poll::Pending
            }))
        }
    }

    #[test]
    fn a_later_prefetch_poll_panic_discards_the_future() {
        let (mut app, _, _) = fixture();
        nara_asset::set_runtime_asset_source(
            app.world_mut().unwrap(),
            RuntimeAssetSource::new(PanickingFuture),
        )
        .unwrap();
        let ticket = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(key(1));
        advance(&mut app, || {
            !matches!(ticket.status(), AssetRequestStatus::Pending(_))
        });
        let AssetRequestStatus::Failed(error) = ticket.status() else {
            panic!("expected failure")
        };
        assert_eq!(error.blocking_product, key(1));
        assert!(
            matches!(*error.source, AssetLoadError::LoaderPanicked { reference, .. } if reference == key(1))
        );
        app.update().unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .leases()
                .lease_count(key(1)),
            0
        );
    }
}

fn linked_build() -> (AssetBuildManifest, Vec<Vec<u8>>) {
    let packs: Vec<_> = (1..=4).map(|id| pack(key(id), b"data")).collect();
    let mut descriptors: Vec<_> = packs[1..].iter().map(|bytes| descriptor(bytes)).collect();
    descriptors[2].dependencies.push(SegmentId(2));
    descriptors[1].dependencies.push(LATER);
    let build = AssetBuildManifest::new(
        descriptor(&packs[0]),
        descriptors,
        (0..4)
            .map(|i| (key(u128::from(i) + 1), product(SegmentId(i))))
            .collect(),
    )
    .unwrap();
    (build, packs)
}

#[test]
fn impossible_closure_fails_before_transport_and_cancellation_releases_pins() {
    let (build, packs) = linked_build();
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let backend = SegmentedAssetBackend::new(
        build.clone(),
        manual.clone(),
        SegmentBudgetConfig {
            resident_output_bytes: SegmentBudgetConfig::resident_product_bytes(4) as usize * 2,
            ..Default::default()
        },
    );
    let mut request = Box::pin(backend.request_product(key(4), &cancel));
    assert!(matches!(
        poll(request.as_mut()),
        Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Budget {
            memory: SegmentMemory::ResidentOutput,
            ..
        })))
    ));
    assert!(manual.gets.lock().unwrap().is_empty());
    let backend = SegmentedAssetBackend::new(build, manual.clone(), SegmentBudgetConfig::default());
    let mut request = Box::pin(backend.request_product(key(4), &cancel));
    assert!(poll(request.as_mut()).is_pending());
    feed(&manual, &packs[1], SegmentHttpResponse::Full);
    assert!(poll(request.as_mut()).is_pending());
    assert!(!backend.evict_segment(LATER));
    cancel.cancel();
    assert!(backend.evict_segment(LATER));
    assert!(matches!(
        poll(request.as_mut()),
        Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Cancelled)))
    ));
    assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
}

#[test]
fn managed_prefetch_hands_transitive_pack_pins_to_publication_lease() {
    let (build, packs) = linked_build();
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(build, manual.clone(), SegmentBudgetConfig::default());
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();
    let world = app.world();
    let mut prefetch = nara_asset::AssetPrefetches::default();
    let policy = nara_asset::AssetResidencyPolicy {
        bytes: Some((0, 0)),
        ..Default::default()
    };
    for (i, pack) in packs.iter().enumerate().skip(1) {
        assert!(!prefetch.advance(world, key(4)).unwrap());
        assert_eq!(manual.latest().0.segment, SegmentId(i as u32));
        feed(&manual, pack, SegmentHttpResponse::Full);
        for _ in 0..3 {
            backend.maintain_residency(policy);
        }
    }
    assert!(prefetch.advance(world, key(4)).unwrap());
    let published = world
        .resource::<AssetServer>()
        .acquire_lease_closure(key(4));
    drop(prefetch);
    for id in 1..=3 {
        assert!(!backend.evict_segment(SegmentId(id)));
    }
    drop(published);
    for id in 1..=3 {
        assert!(backend.evict_segment(SegmentId(id)));
    }
}

#[test]
fn verified_pack_sizes_reject_an_over_budget_closure_even_after_eviction() {
    let (build, packs) = linked_build();
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let limit = SegmentBudgetConfig::resident_product_bytes(4) as usize * 3 - 1;
    let backend = SegmentedAssetBackend::new(
        build,
        manual.clone(),
        SegmentBudgetConfig {
            resident_output_bytes: limit,
            ..Default::default()
        },
    );
    for (i, pack) in packs.iter().enumerate().skip(1) {
        let id = SegmentId(i as u32);
        let mut request = Box::pin(backend.request_segment(id, &cancel));
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, pack, SegmentHttpResponse::Full);
        assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
        assert!(backend.evict_segment(id));
    }
    let mut request = Box::pin(backend.request_product(key(4), &cancel));
    assert!(
        matches!(poll(request.as_mut()),Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Budget{memory:SegmentMemory::ResidentOutput,requested,..}))) if requested == limit+1)
    );
    assert_eq!(manual.gets.lock().unwrap().len(), 3);
}

#[test]
fn standalone_prefetch_lease_spans_decode_and_releases_together() {
    let (build, packs) = linked_build();
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let backend = SegmentedAssetBackend::new(build, manual.clone(), SegmentBudgetConfig::default());
    let mut request = Box::pin(backend.request_product_pinned(key(4), &cancel));
    for pack in &packs[1..] {
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, pack, SegmentHttpResponse::Full);
    }
    let Poll::Ready(Ok(pin)) = poll(request.as_mut()) else {
        panic!("missing closure pin")
    };
    for id in 1..=3 {
        assert!(!backend.evict_segment(SegmentId(id)));
        assert_eq!(
            backend
                .read_resident(key(u128::from(id) + 1), None)
                .unwrap()
                .bytes,
            b"data"
        );
    }
    drop(pin);
    for id in 1..=3 {
        assert!(backend.evict_segment(SegmentId(id)));
    }
}

#[test]
fn cancel_after_last_transfer_wins_before_pin_handoff() {
    let (build, packs) = linked_build();
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let backend = SegmentedAssetBackend::new(build, manual.clone(), Default::default());
    let mut request = Box::pin(backend.request_product_pinned(key(4), &cancel));
    for pack in &packs[1..] {
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, pack, SegmentHttpResponse::Full);
    }
    cancel.cancel();
    for id in 1..=3 {
        assert!(backend.evict_segment(SegmentId(id)));
    }
    assert!(matches!(
        poll(request.as_mut()),
        Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Cancelled)))
    ));
}

#[test]
fn shared_startup_panic_finishes_joined_waiter_and_releases_budget() {
    use std::sync::Barrier;
    struct BlockOnce(Arc<Barrier>, AtomicBool, Manual);
    impl SegmentTransport for BlockOnce {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            if self.1.swap(false, Ordering::SeqCst) {
                self.0.wait();
                self.0.wait();
                panic!("startup failed");
            }
            self.2.get(request, sink)
        }
    }
    let barrier = Arc::new(Barrier::new(2));
    let manual = Manual::default();
    let later = pack(key(2), LATER_BYTES);
    let backend = SegmentedAssetBackend::new(
        manifest(&pack(key(1), BOOT_BYTES), &later),
        BlockOnce(barrier.clone(), AtomicBool::new(true), manual.clone()),
        Default::default(),
    );
    let leader = backend.clone();
    let thread = std::thread::spawn(move || {
        let token = SegmentCancellation::default();
        poll(Box::pin(leader.request_segment(LATER, &token)).as_mut())
    });
    barrier.wait();
    let token = SegmentCancellation::default();
    let mut joined = Box::pin(backend.request_segment(LATER, &token));
    assert!(poll(joined.as_mut()).is_pending());
    barrier.wait();
    assert!(thread.join().is_err());
    assert!(matches!(
        poll(joined.as_mut()),
        Poll::Ready(Err(SegmentError::Transport(_)))
    ));
    for budget in [SegmentMemory::Transfer, SegmentMemory::InputDecode] {
        assert_eq!(backend.budget_used(budget), 0);
    }
    let mut retry = Box::pin(backend.request_segment(LATER, &token));
    assert!(poll(retry.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert_eq!(poll(retry.as_mut()), Poll::Ready(Ok(())));
}
