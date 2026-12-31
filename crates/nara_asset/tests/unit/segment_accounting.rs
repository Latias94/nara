#![cfg(not(target_family = "wasm"))]

use nara_app::App;

use crate as asset_api;
use crate::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, AssetServer, Assets,
    RuntimeAssetSource, load_asset_sync,
};

use super::*;
use std::task::Poll;

#[path = "../support/segmented_assets.rs"]
mod fixtures;

use fixtures::{BOOT_BYTES, LATER_BYTES, Manual, feed, key, manifest, pack, poll};

#[test]
fn interleaved_boot_preloads_return_independent_sources() {
    let later = pack(key(2), LATER_BYTES);
    let first = pack(key(1), b"first");
    let second = pack(key(1), b"second");
    let start = |boot: &[u8], manual: Manual| {
        SegmentedAssetBackend::new(
            manifest(boot, &later),
            manual,
            SegmentBudgetConfig::default(),
        )
        .preload_boot()
    };
    let a = Manual::default();
    let b = Manual::default();
    let mut one = std::pin::pin!(start(&first, a.clone()));
    let mut two = std::pin::pin!(start(&second, b.clone()));
    assert!(poll(one.as_mut()).is_pending());
    assert!(poll(two.as_mut()).is_pending());
    feed(&b, &second, SegmentHttpResponse::Full);
    feed(&a, &first, SegmentHttpResponse::Full);
    let (Poll::Ready(Ok(one)), Poll::Ready(Ok(two))) = (poll(one), poll(two)) else {
        panic!("both boot packs should be ready");
    };
    let first = RuntimeAssetSource::new(one);
    let second = RuntimeAssetSource::new(two);
    let read = |source: &RuntimeAssetSource| {
        source
            .backend()
            .read_asset(key(1).source_id(), None)
            .unwrap()
    };
    assert_eq!(read(&second), b"second");
    drop(second);
    assert_eq!(read(&first), b"first");
}

struct Bytes(Vec<u8>);

struct Loader;

impl AssetLoader for Loader {
    type Asset = Bytes;
    type Error = std::convert::Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Bytes, Self::Error> {
        Ok(Bytes(bytes.to_vec()))
    }
}

#[test]
fn plain_get_stream_is_invisible_until_verified_eof_and_server_can_retry() {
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
        .register_asset_loader(Loader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = key(2).source_id();
    assert!(matches!(
        load_asset_sync::<Bytes>(world, id),
        Err(AssetLoadError::NotResident { .. })
    ));
    assert!(manual.gets.lock().unwrap().is_empty());
    let mut prefetch = std::pin::pin!(
        world
            .resource::<AssetServer>()
            .prefetch_product(key(2), SegmentCancellation::default())
    );
    assert!(poll(prefetch.as_mut()).is_pending());
    let (request, sink) = manual.latest();
    assert_eq!(request.build_id, backend.manifest().build_id());
    sink.response(SegmentHttpResponse::Full).unwrap();
    for chunk in later.chunks(7) {
        sink.push(chunk).unwrap();
        assert!(matches!(
            backend.read_resident(key(2), None),
            Err(AssetLoadError::NotResident { .. })
        ));
    }
    assert!(poll(prefetch.as_mut()).is_pending());
    sink.complete(Ok(()));
    assert!(matches!(poll(prefetch.as_mut()), Poll::Ready(Ok(()))));
    let handle = load_asset_sync::<Bytes>(world, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Bytes>>().get(handle).unwrap().0,
        LATER_BYTES
    );
    assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
    assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
    assert!(backend.budget_used(SegmentMemory::ResidentOutput) >= LATER_BYTES.len());
}

#[test]
fn mounting_segmented_source_attaches_world_memory_ledger_resource() {
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};

    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    // Preload boot BEFORE mounting into App to prove retroactive ledger attachment works too.
    let cancel = SegmentCancellation::default();
    let mut boot_req = std::pin::pin!(backend.request_segment(SegmentId::BOOT, &cancel));
    assert!(poll(boot_req.as_mut()).is_pending());
    feed(&manual, &boot, SegmentHttpResponse::Full);
    assert_eq!(poll(boot_req.as_mut()), Poll::Ready(Ok(())));

    let ledger = MemoryLedger::new(MemoryCeilingProfile::Desktop);
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.insert_resource(crate::MemoryLedgerResource::new(ledger.clone()))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();

    let boot_used = backend.budget_used(SegmentMemory::ResidentOutput) as u64;
    assert!(boot_used > 0);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), boot_used);

    // Subsequent segment loads also mirror into the world's ledger.
    let mut later_req = std::pin::pin!(backend.request_segment(fixtures::LATER, &cancel));
    assert!(poll(later_req.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert_eq!(poll(later_req.as_mut()), Poll::Ready(Ok(())));
    assert_eq!(
        ledger.domain_used(MemoryDomain::CpuSegmentCache),
        backend.budget_used(SegmentMemory::ResidentOutput) as u64
    );

    assert!(backend.evict_segment(fixtures::LATER));
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), boot_used);
}

#[test]
fn cold_prefetch_and_typed_requests_share_limits_and_release_on_group_drop() {
    use crate::{AssetPrefetches, IoLimits};
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    assert_eq!(
        backend.estimated_read_bytes(key(2)),
        Some(later.len() as u64)
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(Loader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AssetServer>().set_io_limits(IoLimits {
        max_in_flight_reads: 1,
        max_in_flight_bytes: later.len() as u64,
    });
    let typed = world
        .resource_mut::<AssetServer>()
        .load_product::<Bytes>(key(1))
        .unwrap();
    crate::plugin::publish_asset(world, typed, Bytes(vec![])).unwrap();
    crate::evict_runtime_asset::<Bytes>(world, key(1)).unwrap();
    world
        .resource_mut::<AssetServer>()
        .load_product::<Bytes>(key(1))
        .unwrap();
    let mut first = AssetPrefetches::default();
    let mut second = AssetPrefetches::default();
    assert!(!first.advance(world, key(2)).unwrap());
    assert!(!second.advance(world, key(1)).unwrap());
    let stats = world.resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(
        (
            stats.in_flight_reads,
            stats.queued_requests,
            stats.in_flight_bytes
        ),
        (1, 2, later.len() as u64)
    );
    assert_eq!(manual.gets.lock().unwrap().len(), 1);
    app.update().unwrap();
    let world = app.world();
    assert_eq!(
        world
            .resource::<crate::AssetStates>()
            .state(typed.id())
            .unwrap()
            .load_state(),
        &crate::LoadState::Loading
    );
    drop(first);
    assert_eq!(
        world
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_bytes,
        0
    );
    drop(second);
    let mut second = AssetPrefetches::default();
    assert!(!second.advance(app.world(), key(1)).unwrap());
    // The typed request is still queued. Warm the product with a fresh GET.
    assert_eq!(manual.gets.lock().unwrap().len(), 2);
    feed(&manual, &boot, SegmentHttpResponse::Full);
    assert!(second.advance(app.world(), key(1)).unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !app.world().resource::<Assets<Bytes>>().contains(typed) {
        assert!(std::time::Instant::now() < deadline);
        app.update().unwrap();
        std::thread::yield_now();
    }
    assert_eq!(
        app.world()
            .resource::<Assets<Bytes>>()
            .get(typed)
            .unwrap()
            .0,
        BOOT_BYTES
    );
    drop(second);
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_reads,
        0
    );
}

#[test]
fn compressed_toc_and_overlay_overrides_charge_nonzero_lengths() {
    use crate::cooked::{NpakCompression, NpakInput, encode_npak};
    let bytes = vec![42; 4096];
    let archive = encode_npak(&[NpakInput::for_product(
        key(1),
        NpakEntryKind::Raw,
        &bytes,
        NpakCompression::Lz4,
    )])
    .unwrap();
    assert!(archive.len() < bytes.len());
    let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
    assert_eq!(source.backend().estimated_read_bytes(key(1)), Some(4096));
    let overlay = source.with_product_overrides([(key(1), NpakEntryKind::Raw, vec![0; 17])], None);
    assert_eq!(overlay.backend().estimated_read_bytes(key(1)), Some(17));
}

#[test]
fn automatic_pressure_through_overlay_keeps_boot_and_external_backing_accounted() {
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};
    let ledger = MemoryLedger::new(MemoryCeilingProfile::MinimalTest);
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        manifest(&boot, &later),
        manual.clone(),
        SegmentBudgetConfig::default(),
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.insert_resource(crate::MemoryLedgerResource::new(ledger.clone()))
        .unwrap();
    let shared = RuntimeAssetSource::new(backend.clone());
    app.set_asset_source(shared.clone().with_product_overrides([], Some(shared)))
        .unwrap();
    let cancel = SegmentCancellation::default();
    for (id, bytes) in [(SegmentId::BOOT, &boot), (fixtures::LATER, &later)] {
        let mut job = std::pin::pin!(backend.request_segment(id, &cancel));
        assert!(poll(job.as_mut()).is_pending());
        feed(&manual, bytes, SegmentHttpResponse::Full);
        assert_eq!(poll(job), Poll::Ready(Ok(())));
    }
    let external = backend.read_product_shared(key(2), None).unwrap().unwrap();
    let old = ledger.domain_used(MemoryDomain::CpuSegmentCache);
    let _pressure = ledger
        .try_reserve(MemoryDomain::CpuAudioPcm, 60 << 20)
        .unwrap();
    app.update().unwrap();
    assert!(backend.is_resident(key(2), None));
    assert_eq!(
        backend.estimated_read_bytes(key(2)),
        Some(later.len() as u64)
    );
    app.update().unwrap();
    assert!(!backend.is_resident(key(2), None));
    assert!(backend.is_resident(key(1), None));
    assert_eq!(external.as_slice(), LATER_BYTES);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), old);
    drop(external);
    assert!(ledger.domain_used(MemoryDomain::CpuSegmentCache) < old);
}

#[test]
fn remount_invalidates_queued_prefetch_and_releases_active_transfer() {
    use crate::IoLimits;
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let manual = Manual::default();
    let source = || {
        RuntimeAssetSource::new(SegmentedAssetBackend::new(
            manifest(&boot, &later),
            manual.clone(),
            SegmentBudgetConfig::default(),
        ))
    };
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .set_asset_source(source())
        .unwrap();
    let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
    server.set_io_limits(IoLimits {
        max_in_flight_reads: 1,
        max_in_flight_bytes: 1024,
    });
    let mut active =
        std::pin::pin!(server.prefetch_product(key(1), SegmentCancellation::default()));
    let mut queued =
        std::pin::pin!(server.prefetch_product(key(2), SegmentCancellation::default()));
    assert!(poll(active.as_mut()).is_pending());
    assert!(poll(queued.as_mut()).is_pending());
    app.set_asset_source(source()).unwrap();
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(
        (
            stats.in_flight_reads,
            stats.in_flight_bytes,
            stats.queued_requests
        ),
        (0, 0, 0)
    );
    assert!(matches!(
        poll(queued),
        Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Cancelled)))
    ));
    assert!(matches!(
        poll(active),
        Poll::Ready(Err(AssetLoadError::Segment(SegmentError::Cancelled)))
    ));
    assert_eq!(manual.gets.lock().unwrap().len(), 1);
}

#[test]
fn polling_only_the_second_dependency_reaps_the_first_transfer() {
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
        .set_asset_source(RuntimeAssetSource::new(backend))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(crate::IoLimits {
            max_in_flight_reads: 1,
            ..Default::default()
        });
    let mut group = crate::AssetPrefetches::default();
    assert!(!group.advance(app.world(), key(1)).unwrap());
    feed(&manual, &boot, SegmentHttpResponse::Full);
    app.update().unwrap();
    assert!(!group.advance(app.world(), key(2)).unwrap());
    assert_eq!(manual.gets.lock().unwrap().len(), 2);
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert!(group.advance(app.world(), key(2)).unwrap());
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_reads,
        0
    );
}
