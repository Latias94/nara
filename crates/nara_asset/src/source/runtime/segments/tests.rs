#![cfg(not(target_family = "wasm"))]

use nara_app::App;

use crate as asset_api;
use crate::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, AssetServer, Assets,
    RuntimeAssetSource,
    cooked::{NpakCompression, NpakInput, encode_npak},
    load_asset_sync,
};

use super::*;

#[path = "../../../../tests/support/segmented_assets.rs"]
mod fixtures;

use fixtures::{
    BOOT_BYTES, LATER, LATER_BYTES, Manual, descriptor, feed, key, manifest, pack, poll, product,
};

fn output_bytes(bytes: &[u8]) -> usize {
    bytes.len() + std::mem::size_of::<ResidentProduct>()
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
