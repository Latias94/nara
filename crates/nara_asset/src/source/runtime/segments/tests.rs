#![cfg(not(target_family = "wasm"))]

use std::future::Future;
use std::task::Context;

use nara_app::App;

use crate::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, AssetServer, Assets,
    RuntimeAssetSource,
    cooked::{AssetSegmentProduct, NpakCompression, NpakInput, encode_npak},
    load_asset_sync,
};

use super::*;

#[derive(Clone, Default)]
struct Manual {
    gets: Arc<Mutex<Vec<(SegmentGet, SegmentSink)>>>,
    dropped: Arc<AtomicUsize>,
}

struct TransferHandle(Arc<AtomicUsize>);

impl Drop for TransferHandle {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl SegmentTransport for Manual {
    fn get(
        &self,
        request: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        self.gets.lock().unwrap().push((request, sink));
        Ok(Box::new(TransferHandle(self.dropped.clone())))
    }
}

impl Manual {
    fn latest(&self) -> (SegmentGet, SegmentSink) {
        self.gets.lock().unwrap().last().unwrap().clone()
    }
}

const LATER: SegmentId = SegmentId(1);
const BOOT_BYTES: &[u8] = b"boot";
const LATER_BYTES: &[u8] = b"on demand";

fn output_bytes(bytes: &[u8]) -> usize {
    bytes.len() + std::mem::size_of::<ResidentProduct>()
}

fn key(id: u128) -> AssetProductRef {
    AssetProductRef::primary(AssetId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap())
}

fn pack(key: AssetProductRef, bytes: &[u8]) -> Vec<u8> {
    encode_npak(&[NpakInput::for_product(
        key,
        NpakEntryKind::Raw,
        bytes,
        NpakCompression::None,
    )])
    .unwrap()
}

fn descriptor(bytes: &[u8]) -> AssetSegmentDescriptor {
    AssetSegmentDescriptor {
        byte_len: bytes.len() as u64,
        digest: blake3::hash(bytes),
        product_count: 1,
        dependencies: Vec::new(),
    }
}

fn product(segment: SegmentId) -> AssetSegmentProduct {
    AssetSegmentProduct {
        segment,
        kind: NpakEntryKind::Raw,
    }
}

fn manifest(boot: &[u8], later: &[u8]) -> AssetBuildManifest {
    AssetBuildManifest::new(
        descriptor(boot),
        vec![descriptor(later)],
        [(key(1), product(SegmentId::BOOT)), (key(2), product(LATER))].into(),
    )
    .unwrap()
}

fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn feed(manual: &Manual, bytes: &[u8], response: SegmentHttpResponse) {
    let (get, sink) = manual.latest();
    assert_eq!(get.relative_url, descriptor(bytes).relative_url());
    sink.response(response).unwrap();
    for chunk in bytes.chunks(get.max_chunk_bytes.min(11)) {
        sink.push(chunk).unwrap();
    }
    sink.complete(Ok(()));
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
    assert_eq!(
        backend.budget_used(SegmentMemory::ResidentOutput),
        output_bytes(LATER_BYTES)
    );
}

#[test]
fn full_range_and_a_server_ignoring_range_share_the_same_verifier() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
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
fn failed_verification_never_publishes_and_can_be_retried() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let mut corrupt = later.clone();
    corrupt[26] ^= 1;
    let mut bad_toc = later.clone();
    bad_toc[10] ^= 1;
    let wrong_index = pack(key(3), LATER_BYTES);
    let wrong_kind = encode_npak(&[NpakInput::for_product(
        key(2),
        NpakEntryKind::Image,
        LATER_BYTES,
        NpakCompression::None,
    )])
    .unwrap();
    let len = later.len() as u64;
    let mut oversized = later.clone();
    oversized.push(0);
    for (signed, delivered, error) in [
        (
            later.as_slice(),
            &later[..later.len() - 1],
            SegmentError::Length {
                expected: len,
                actual: len - 1,
            },
        ),
        (
            &later,
            &oversized,
            SegmentError::Length {
                expected: len,
                actual: len + 1,
            },
        ),
        (&later, &corrupt, SegmentError::Digest),
        (&bad_toc, &bad_toc, SegmentError::Archive("".into())),
        (&wrong_index, &wrong_index, SegmentError::ProductIndex),
        (&wrong_kind, &wrong_kind, SegmentError::ProductIndex),
    ] {
        let manual = Manual::default();
        let backend = SegmentedAssetBackend::new(
            manifest(&boot, signed),
            manual.clone(),
            SegmentBudgetConfig::default(),
        );
        let cancel = SegmentCancellation::default();
        let mut preload = std::pin::pin!(backend.request_segment(SegmentId::BOOT, &cancel));
        assert!(poll(preload.as_mut()).is_pending());
        feed(&manual, &boot, SegmentHttpResponse::Full);
        assert_eq!(poll(preload.as_mut()), Poll::Ready(Ok(())));
        let bad_build = blake3::hash(b"other build");
        assert_eq!(
            poll(std::pin::pin!(backend.request_build_segment(bad_build, LATER, &cancel)).as_mut()),
            Poll::Ready(Err(SegmentError::BuildMismatch))
        );
        let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
        assert!(poll(request.as_mut()).is_pending());
        let (_, sink) = manual.latest();
        sink.response(SegmentHttpResponse::Full).unwrap();
        for chunk in delivered.chunks(8) {
            if sink.push(chunk).is_err() {
                break;
            }
        }
        sink.complete(Ok(()));
        let Poll::Ready(Err(actual)) = poll(request.as_mut()) else {
            panic!("fault was not rejected")
        };
        if matches!(error, SegmentError::Archive(_)) {
            assert!(matches!(actual, SegmentError::Archive(_)));
        } else {
            assert_eq!(actual, error);
        }
        assert!(matches!(
            backend.read_asset(key(2).source_id(), None),
            Err(AssetLoadError::NotResident { .. })
        ));
        assert_eq!(
            backend.read_asset(key(1).source_id(), None).unwrap(),
            BOOT_BYTES
        );
        assert_eq!(
            backend.budget_used(SegmentMemory::ResidentOutput),
            output_bytes(BOOT_BYTES)
        );
        assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
        if signed == later {
            let mut retry = std::pin::pin!(backend.request_segment(LATER, &cancel));
            assert!(poll(retry.as_mut()).is_pending());
            feed(&manual, &later, SegmentHttpResponse::Full);
            assert_eq!(poll(retry.as_mut()), Poll::Ready(Ok(())));
        }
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
    assert!(matches!(
        backend.read_resident(key(3), None),
        Err(AssetLoadError::NotResident { .. })
    ));
    feed(&manual, &linked, SegmentHttpResponse::Full);
    assert!(matches!(poll(product.as_mut()), Poll::Ready(Ok(()))));
}

#[test]
fn all_four_budgets_are_enforced_and_boot_cannot_be_evicted() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let cancel = SegmentCancellation::default();
    let build = manifest(&boot, &later);
    for (memory, config) in [
        (
            SegmentMemory::Transfer,
            SegmentBudgetConfig {
                transfer_bytes: 0,
                ..Default::default()
            },
        ),
        (
            SegmentMemory::InputDecode,
            SegmentBudgetConfig {
                input_decode_bytes: later.len(),
                ..Default::default()
            },
        ),
    ] {
        let manual = Manual::default();
        let backend = SegmentedAssetBackend::new(build.clone(), manual.clone(), config);
        let result = poll(std::pin::pin!(backend.request_segment(LATER, &cancel)).as_mut());
        assert!(
            matches!(result, Poll::Ready(Err(SegmentError::Budget { memory: actual, .. })) if actual == memory)
        );
        assert!(manual.gets.lock().unwrap().is_empty());
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
    }
    let manual = Manual::default();
    let backend = SegmentedAssetBackend::new(
        build,
        manual.clone(),
        SegmentBudgetConfig {
            transfer_bytes: 16,
            resident_output_bytes: output_bytes(LATER_BYTES),
            gpu_staging_bytes: 12,
            ..Default::default()
        },
    );
    let mut load = std::pin::pin!(backend.request_segment(SegmentId::BOOT, &cancel));
    assert!(poll(load.as_mut()).is_pending());
    assert_eq!(backend.budget_used(SegmentMemory::Transfer), 16);
    let blocked = poll(std::pin::pin!(backend.request_segment(LATER, &cancel)).as_mut());
    assert!(matches!(
        blocked,
        Poll::Ready(Err(SegmentError::Budget {
            memory: SegmentMemory::Transfer,
            ..
        }))
    ));
    feed(&manual, &boot, SegmentHttpResponse::Full);
    assert_eq!(poll(load.as_mut()), Poll::Ready(Ok(())));
    assert!(!backend.evict_segment(SegmentId::BOOT));
    let mut load = std::pin::pin!(backend.request_segment(LATER, &cancel));
    assert!(poll(load.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert!(matches!(
        poll(load.as_mut()),
        Poll::Ready(Err(SegmentError::Budget {
            memory: SegmentMemory::ResidentOutput,
            ..
        }))
    ));
    let lease = backend.reserve_gpu_staging(12).unwrap();
    assert_eq!(backend.budget_used(SegmentMemory::GpuStaging), 12);
    assert!(matches!(
        backend.reserve_gpu_staging(1),
        Err(SegmentError::Budget {
            memory: SegmentMemory::GpuStaging,
            ..
        })
    ));
    drop(lease);
    assert_eq!(backend.budget_used(SegmentMemory::GpuStaging), 0);
    assert_eq!(
        backend.budget_used(SegmentMemory::ResidentOutput),
        output_bytes(BOOT_BYTES)
    );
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
        Err(crate::cooked::AssetBuildManifestError::BuildId)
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
fn tiny_segments_charge_exact_catalog_sizes() {
    let boot = pack(key(1), b"");
    let later: Vec<_> = (2..8).map(|id| pack(key(id), b"!")).collect();
    let manifest = AssetBuildManifest::new(
        descriptor(&boot),
        later.iter().map(|bytes| descriptor(bytes)).collect(),
        (1..8)
            .map(|id| (key(id), product(SegmentId(id as u32 - 1))))
            .collect(),
    )
    .unwrap();
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let limit = output_bytes(b"") + output_bytes(b"!") * 5;
    let backend = SegmentedAssetBackend::new(
        manifest,
        manual.clone(),
        SegmentBudgetConfig {
            resident_output_bytes: limit,
            ..Default::default()
        },
    );
    for (id, bytes) in std::iter::once(&boot).chain(&later).enumerate() {
        let mut request = std::pin::pin!(backend.request_segment(SegmentId(id as u32), &cancel));
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, bytes, SegmentHttpResponse::Full);
        if id == 6 {
            assert!(matches!(
                poll(request.as_mut()),
                Poll::Ready(Err(SegmentError::Budget {
                    memory: SegmentMemory::ResidentOutput,
                    ..
                }))
            ));
        } else {
            assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
            assert_eq!(
                backend.budget_used(SegmentMemory::ResidentOutput),
                output_bytes(b"") + output_bytes(b"!") * id
            );
        }
    }
    assert!(!backend.evict_segment(SegmentId::BOOT));
    assert!(backend.evict_segment(LATER));
    assert_eq!(
        backend.budget_used(SegmentMemory::ResidentOutput),
        limit - output_bytes(b"!")
    );
}

#[test]
fn compressed_segments_reserve_inspected_workspace_and_release_it_on_errors() {
    let boot = pack(key(1), BOOT_BYTES);
    let decoded = vec![0x42; 64 * 1024];
    let compressed = encode_npak(&[NpakInput::for_product(
        key(2),
        NpakEntryKind::Raw,
        &decoded,
        NpakCompression::Zstd,
    )])
    .unwrap();
    let entry = &staged_entries(&compressed, 1).unwrap()[0];
    assert_eq!(entry.compression, NpakCompression::Zstd);
    let workspace = staged_decode_workspace(&compressed, entry).unwrap();
    let base = compressed.len() + std::mem::size_of::<NpakEntry>() + 8192;
    let mut oversized_frame = compressed.clone();
    // A non-single-segment header with a 256 MiB window and the same 64 KiB content size.
    oversized_frame[26..34].copy_from_slice(b"\x28\xb5\x2f\xfd\x80\x90\x00\x00");
    oversized_frame[34..36].copy_from_slice(b"\x01\x00");
    let mut broken_block = compressed.clone();
    let payload_end = (entry.offset + entry.stored_len) as usize;
    broken_block[payload_end - 1] ^= 0xff;
    for (pack, budget, expected) in [
        (&compressed, base + workspace - 1, "budget"),
        (&oversized_frame, base + workspace, "window"),
        (&broken_block, base + workspace, "decode"),
        (&compressed, base + workspace, "ok"),
    ] {
        let manual = Manual::default();
        let backend = SegmentedAssetBackend::new(
            manifest(&boot, pack),
            manual.clone(),
            SegmentBudgetConfig {
                input_decode_bytes: budget,
                ..Default::default()
            },
        );
        let cancel = SegmentCancellation::default();
        let mut request = std::pin::pin!(backend.request_segment(LATER, &cancel));
        assert!(poll(request.as_mut()).is_pending());
        feed(&manual, pack, SegmentHttpResponse::Full);
        let result = poll(request.as_mut());
        match expected {
            "budget" => assert!(matches!(
                result,
                Poll::Ready(Err(SegmentError::Budget {
                    memory: SegmentMemory::InputDecode,
                    ..
                }))
            )),
            "window" => assert!(
                matches!(result, Poll::Ready(Err(SegmentError::Archive(message))) if message.contains("window exceeds"))
            ),
            "decode" => assert!(matches!(result, Poll::Ready(Err(SegmentError::Archive(_))))),
            _ => assert_eq!(result, Poll::Ready(Ok(()))),
        }
        assert_eq!(backend.budget_used(SegmentMemory::InputDecode), 0);
        assert_eq!(
            backend.budget_used(SegmentMemory::ResidentOutput),
            if expected == "ok" {
                output_bytes(&decoded)
            } else {
                0
            }
        );
    }
}

#[test]
fn nested_not_resident_is_retryable_on_the_same_parent_handle() {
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
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(ParentLoader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        matches!(load_asset_sync::<Parent>(world, key(1).source_id()),
        Err(AssetLoadError::NotResident { reference }) if reference == key(2))
    );
    let before = world
        .resource::<AssetServer>()
        .get_product_handle::<Parent>(key(1))
        .unwrap()
        .id();
    assert_eq!(
        world
            .resource::<crate::AssetStates>()
            .state(before)
            .unwrap()
            .load_state(),
        &crate::LoadState::NotResident { reference: key(2) }
    );
    fetch(LATER, &later);
    let loaded = load_asset_sync::<Parent>(world, key(1).source_id()).unwrap();
    assert_eq!(loaded.id(), before);
    assert_eq!(
        world.resource::<Assets<Parent>>().get(loaded).unwrap().0,
        LATER_BYTES
    );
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
