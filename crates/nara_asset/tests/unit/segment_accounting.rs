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

#[test]
fn plain_get_stream_is_invisible_until_verified_eof_and_server_can_retry() {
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
