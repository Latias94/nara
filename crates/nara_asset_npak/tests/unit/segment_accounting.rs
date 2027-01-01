use super::*;
use crate::cooked::{AssetSegmentProduct, NpakCompression, NpakInput, encode_npak};
use std::task::{Poll, Waker};

#[path = "../support/segmented_assets.rs"]
mod fixtures;

use fixtures::{
    BOOT_BYTES, LATER, LATER_BYTES, Manual, descriptor, feed, key, manifest, pack, poll, product,
};

fn output_bytes(bytes: &[u8]) -> usize {
    SegmentBudgetConfig::resident_product_bytes(bytes.len() as u64) as usize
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
        let backend = SegmentedArchive::new(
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
        assert_eq!(backend.read_product(key(2), None).unwrap(), None);
        assert_eq!(
            backend.read_product(key(1), None).unwrap().as_deref(),
            Some(BOOT_BYTES)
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
        let backend = SegmentedArchive::new(build.clone(), manual.clone(), config);
        let result = poll(std::pin::pin!(backend.request_segment(LATER, &cancel)).as_mut());
        assert!(
            matches!(result, Poll::Ready(Err(SegmentError::Budget { memory: actual, .. })) if actual == memory)
        );
        assert!(manual.gets.lock().unwrap().is_empty());
        assert_eq!(backend.budget_used(SegmentMemory::Transfer), 0);
    }
    let manual = Manual::default();
    let backend = SegmentedArchive::new(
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
    let backend = SegmentedArchive::new(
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
    let policy = AssetResidencyPolicy {
        count: Some((4, 2)),
        ..Default::default()
    };
    assert_eq!(backend.maintain_residency(policy).resident_count, 5);
    let mut touch = std::pin::pin!(backend.request_segment(SegmentId(2), &cancel));
    assert_eq!(poll(touch.as_mut()), Poll::Ready(Ok(())));
    let stats = backend.maintain_residency(policy);
    assert_eq!(
        (
            stats.resident_count,
            stats.evicted_count,
            stats.pinned_count
        ),
        (2, 3, 1)
    );
    assert_eq!(
        backend.budget_used(SegmentMemory::ResidentOutput),
        output_bytes(b"") + output_bytes(b"!")
    );
    assert!(backend.evict_segment(SegmentId(2)));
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
    let mut workspace = 0;
    let mut entry = None;
    SegmentBudgetConfig::inspect_staged_pack(
        &mut std::io::Cursor::new(&compressed),
        compressed.len() as u64,
        1,
        |item, bytes| {
            entry = Some(*item);
            workspace = bytes;
        },
    )
    .unwrap();
    let entry = entry.unwrap();
    assert_eq!(entry.compression, NpakCompression::Zstd);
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
        let backend = SegmentedArchive::new(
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
fn shared_product_retains_budget_lease_after_segment_eviction_until_last_consumer_drops() {
    let boot = pack(key(1), BOOT_BYTES);
    let bgm_bytes = vec![0x7Au8; 16 * 1024];
    let other_bytes = vec![0x3Cu8; 8 * 1024];
    let region_a = encode_npak(&[
        NpakInput::for_product(
            key(2),
            NpakEntryKind::Audio,
            &bgm_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            key(3),
            NpakEntryKind::Raw,
            &other_bytes,
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let region_b = pack(key(4), &vec![0x55u8; 16 * 1024]);
    let manifest = AssetBuildManifest::new(
        descriptor(&boot),
        vec![
            AssetSegmentDescriptor {
                product_count: 2,
                ..descriptor(&region_a)
            },
            descriptor(&region_b),
        ],
        [
            (key(1), product(SegmentId::BOOT)),
            (
                key(2),
                AssetSegmentProduct {
                    segment: SegmentId(1),
                    kind: NpakEntryKind::Audio,
                },
            ),
            (key(3), product(SegmentId(1))),
            (key(4), product(SegmentId(2))),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();

    // Budget fits BOOT + region_a + region_b ONLY if region_a is evicted; keeping BGM alive
    // must keep BGM's exact quota charged even after region_a is evicted!
    let bgm_cost = output_bytes(&bgm_bytes);
    let other_cost = output_bytes(&other_bytes);
    let boot_cost = output_bytes(BOOT_BYTES);
    let region_b_cost = output_bytes(&vec![0x55u8; 16 * 1024]);
    let tight_limit = boot_cost + bgm_cost + region_b_cost - 1;
    let manual = Manual::default();
    let archive = SegmentedArchive::new(
        manifest,
        manual.clone(),
        SegmentBudgetConfig {
            resident_output_bytes: tight_limit.max(boot_cost + bgm_cost + other_cost),
            ..SegmentBudgetConfig::wasm_constrained()
        },
    );
    let cancel = SegmentCancellation::default();

    let mut req_boot = std::pin::pin!(archive.request_segment(SegmentId::BOOT, &cancel));
    assert!(poll(req_boot.as_mut()).is_pending());
    feed(&manual, &boot, SegmentHttpResponse::Full);
    assert_eq!(poll(req_boot.as_mut()), Poll::Ready(Ok(())));

    let mut req_a = std::pin::pin!(archive.request_segment(SegmentId(1), &cancel));
    assert!(poll(req_a.as_mut()).is_pending());
    feed(&manual, &region_a, SegmentHttpResponse::Full);
    assert_eq!(poll(req_a.as_mut()), Poll::Ready(Ok(())));
    assert_eq!(
        archive.budget_used(SegmentMemory::ResidentOutput),
        boot_cost + bgm_cost + other_cost
    );

    // An external audio stream holds SharedProductBytes + reopenable reader for BGM (key 2).
    let shared_bgm = archive
        .read_product_shared(key(2), Some(NpakEntryKind::Audio))
        .unwrap()
        .unwrap();
    let reopenable = shared_bgm.clone().into_reopenable();
    assert_eq!(reopenable.byte_len(), bgm_bytes.len() as u64);

    // Evicting region_a frees `other_bytes` immediately, but BGM stays charged until dropped!
    assert!(archive.evict_segment(SegmentId(1)));
    assert!(!archive.is_resident(SegmentId(1)));
    assert_eq!(
        archive.budget_used(SegmentMemory::ResidentOutput),
        boot_cost + bgm_cost
    );

    // While BGM is held, loading region_b must NOT bypass the budget cap.
    let mut req_b = std::pin::pin!(archive.request_segment(SegmentId(2), &cancel));
    assert!(poll(req_b.as_mut()).is_pending());
    feed(&manual, &region_b, SegmentHttpResponse::Full);
    assert!(matches!(
        poll(req_b.as_mut()),
        Poll::Ready(Err(SegmentError::Budget {
            memory: SegmentMemory::ResidentOutput,
            ..
        }))
    ));

    // Dropping one clone still retains the quota until the final consumer drops.
    drop(shared_bgm);
    assert_eq!(
        archive.budget_used(SegmentMemory::ResidentOutput),
        boot_cost + bgm_cost
    );
    drop(reopenable);
    assert_eq!(
        archive.budget_used(SegmentMemory::ResidentOutput),
        boot_cost
    );

    // Now region_b fits cleanly.
    let mut req_b2 = std::pin::pin!(archive.request_segment(SegmentId(2), &cancel));
    assert!(poll(req_b2.as_mut()).is_pending());
    feed(&manual, &region_b, SegmentHttpResponse::Full);
    assert_eq!(poll(req_b2.as_mut()), Poll::Ready(Ok(())));
    assert_eq!(
        archive.budget_used(SegmentMemory::ResidentOutput),
        boot_cost + region_b_cost
    );
}

#[test]
fn segment_budget_presets_preserve_default_and_tier_hierarchy() {
    let default_cfg = SegmentBudgetConfig::default();
    let desktop = SegmentBudgetConfig::desktop_default();
    let wasm_std = SegmentBudgetConfig::wasm_standard();
    let wasm_low = SegmentBudgetConfig::wasm_constrained();
    assert_eq!(default_cfg, desktop);
    assert_eq!(default_cfg.resident_output_bytes, 256 * 1024 * 1024);
    assert!(desktop.resident_output_bytes > wasm_std.resident_output_bytes);
    assert!(wasm_std.resident_output_bytes > wasm_low.resident_output_bytes);
    assert!(desktop.input_decode_bytes > wasm_std.input_decode_bytes);
    assert!(wasm_std.input_decode_bytes > wasm_low.input_decode_bytes);
    assert!(wasm_std.gpu_staging_bytes > wasm_low.gpu_staging_bytes);
    assert_eq!(SegmentBudgetConfig::for_target(), desktop);
}

#[test]
fn segmented_archive_mirrors_resident_bytes_and_shared_handles_into_memory_ledger() {
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};

    let boot = pack(key(1), BOOT_BYTES);
    let bgm_bytes = vec![0xA5_u8; 4_096];
    let other_bytes = vec![0x5A_u8; 2_048];
    let region_a = encode_npak(&[
        NpakInput::for_product(
            key(2),
            NpakEntryKind::Audio,
            &bgm_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            key(3),
            NpakEntryKind::Raw,
            &other_bytes,
            NpakCompression::None,
        ),
    ])
    .unwrap();
    let manifest = AssetBuildManifest::new(
        descriptor(&boot),
        vec![AssetSegmentDescriptor {
            product_count: 2,
            ..descriptor(&region_a)
        }],
        [
            (key(1), product(SegmentId::BOOT)),
            (
                key(2),
                AssetSegmentProduct {
                    segment: SegmentId(1),
                    kind: NpakEntryKind::Audio,
                },
            ),
            (key(3), product(SegmentId(1))),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();

    let boot_cost = output_bytes(BOOT_BYTES) as u64;
    let bgm_cost = output_bytes(&bgm_bytes) as u64;
    let other_cost = output_bytes(&other_bytes) as u64;

    let ledger = MemoryLedger::new(MemoryCeilingProfile::Desktop);
    let manual = Manual::default();
    let cancel = SegmentCancellation::default();
    let archive = SegmentedArchive::new(manifest, manual.clone(), SegmentBudgetConfig::default())
        .with_memory_ledger(ledger.clone());
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), 0);

    {
        let mut req_boot = std::pin::pin!(archive.request_segment(SegmentId::BOOT, &cancel));
        assert!(poll(req_boot.as_mut()).is_pending());
        feed(&manual, &boot, SegmentHttpResponse::Full);
        assert_eq!(poll(req_boot.as_mut()), Poll::Ready(Ok(())));
    }
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), boot_cost);

    {
        let mut req_a = std::pin::pin!(archive.request_segment(SegmentId(1), &cancel));
        assert!(poll(req_a.as_mut()).is_pending());
        feed(&manual, &region_a, SegmentHttpResponse::Full);
        assert_eq!(poll(req_a.as_mut()), Poll::Ready(Ok(())));
    }
    assert_eq!(
        ledger.domain_used(MemoryDomain::CpuSegmentCache),
        boot_cost + bgm_cost + other_cost
    );

    // External handle outlives segment eviction.
    let shared_bgm = archive
        .read_product_shared(key(2), Some(NpakEntryKind::Audio))
        .unwrap()
        .unwrap();
    let positional = shared_bgm.clone().into_positional();
    assert!(archive.evict_segment(SegmentId(1)));
    assert!(!archive.is_resident(SegmentId(1)));
    assert_eq!(
        ledger.domain_used(MemoryDomain::CpuSegmentCache),
        boot_cost + bgm_cost
    );

    // Dropping the archive frees the boot segment, leaving only the externally held product.
    drop(archive);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), bgm_cost);

    drop(shared_bgm);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), bgm_cost);

    drop(positional);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuSegmentCache), 0);
}

#[test]
fn replacing_a_pending_waker_runs_its_destructor_outside_the_waiter_lock() {
    use std::task::{Context, Wake};
    struct CheckDrop {
        cancel: SegmentCancellation,
        dropped: Arc<AtomicBool>,
    }
    impl Wake for CheckDrop {
        fn wake(self: Arc<Self>) {
            panic!("replacing a pending waker must not wake it");
        }
    }
    impl Drop for CheckDrop {
        fn drop(&mut self) {
            self.cancel.assert_waiter_unlocked();
            self.dropped.store(true, Ordering::SeqCst);
        }
    }
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let backend = SegmentedArchive::new(
        manifest(&boot, &later),
        Manual::default(),
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    let dropped = Arc::new(AtomicBool::new(false));
    let mut request = std::pin::pin!(backend.request_segment(SegmentId::BOOT, &cancel));
    let waker = Waker::from(Arc::new(CheckDrop {
        cancel: cancel.clone(),
        dropped: dropped.clone(),
    }));
    assert!(
        request
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    drop(waker);
    assert!(!dropped.load(Ordering::SeqCst));
    assert!(poll(request.as_mut()).is_pending());
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn cooperative_decode_yields_between_products_and_drop_cancels_without_publication() {
    let boot = pack(key(1), BOOT_BYTES);
    let inputs: Vec<_> = (2..=34)
        .map(|id| {
            NpakInput::for_product(key(id), NpakEntryKind::Raw, b"bytes", NpakCompression::None)
        })
        .collect();
    let later = encode_npak(&inputs).unwrap();
    let mut desc = descriptor(&later);
    desc.product_count = 33;
    let index = std::iter::once((key(1), product(SegmentId::BOOT)))
        .chain((2..=34).map(|id| (key(id), product(LATER))))
        .collect();
    let manifest = AssetBuildManifest::new(descriptor(&boot), vec![desc], index).unwrap();
    let manual = Manual::default();
    let archive = SegmentedArchive::new(manifest, manual.clone(), SegmentBudgetConfig::default());
    let cancel = SegmentCancellation::default();
    let mut request = Box::pin(archive.request_segment(LATER, &cancel));
    assert!(poll(request.as_mut()).is_pending());
    let (_, sink) = manual.latest();
    sink.response(SegmentHttpResponse::Full).unwrap();
    sink.push(&later).unwrap();
    let mut work = Box::pin(sink.complete_cooperatively(Ok(()), || {
        let mut first = true;
        std::future::poll_fn(move |cx| {
            if std::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
    }));
    for _ in 0..3 {
        assert!(poll(work.as_mut()).is_pending());
        assert!(!archive.is_resident(LATER));
        assert!(poll(request.as_mut()).is_pending());
    }
    assert!(archive.budget_used(SegmentMemory::ResidentOutput) > 0);
    drop(work);
    assert_eq!(
        poll(request.as_mut()),
        Poll::Ready(Err(SegmentError::Cancelled))
    );
    assert_eq!(archive.budget_used(SegmentMemory::ResidentOutput), 0);
    assert_eq!(archive.budget_used(SegmentMemory::InputDecode), 0);
    assert!(!archive.is_resident(LATER));
}

thread_local! {
    static EVICTION_GATE: std::cell::Cell<Option<Arc<std::sync::Barrier>>> = const { std::cell::Cell::new(None) };
}

pub(super) fn pause_before_removal() {
    if let Some(gate) = EVICTION_GATE.take() {
        gate.wait();
        gate.wait();
    }
}

#[test]
fn acquire_cannot_complete_between_pin_check_and_slot_removal() {
    let manual = Manual::default();
    let later = pack(key(2), LATER_BYTES);
    let archive = SegmentedArchive::new(
        manifest(&pack(key(1), BOOT_BYTES), &later),
        manual.clone(),
        Default::default(),
    );
    let registry = Arc::new(AssetLeaseRegistry::new());
    archive.attach_lease_registry(&registry);
    let cancel = SegmentCancellation::default();
    let mut request = Box::pin(archive.request_segment(LATER, &cancel));
    assert!(poll(request.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    assert_eq!(poll(request.as_mut()), Poll::Ready(Ok(())));
    let gate = Arc::new(std::sync::Barrier::new(2));
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            EVICTION_GATE.set(Some(gate.clone()));
            assert!(archive.evict_segment(LATER));
        });
        gate.wait();
        scope.spawn(|| {
            send.send(registry.acquire(key(2))).unwrap();
        });
        let early = recv.recv_timeout(std::time::Duration::from_millis(100));
        gate.wait();
        assert!(early.is_err());
        let _lease = recv
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!archive.is_resident(LATER));
    });
}

#[test]
fn verified_scratch_and_unrelated_pinned_residents_prevent_impossible_gets() {
    let boot = pack(key(1), BOOT_BYTES);
    let later = pack(key(2), LATER_BYTES);
    let third = pack(key(3), b"third");
    let build = AssetBuildManifest::new(
        descriptor(&boot),
        vec![descriptor(&later), descriptor(&third)],
        [
            (key(1), product(SegmentId::BOOT)),
            (key(2), product(LATER)),
            (key(3), product(SegmentId(2))),
        ]
        .into(),
    )
    .unwrap();
    let manual = Manual::default();
    let archive = SegmentedArchive::new(
        build,
        manual.clone(),
        SegmentBudgetConfig {
            resident_output_bytes: output_bytes(LATER_BYTES),
            ..Default::default()
        },
    );
    let cancel = SegmentCancellation::default();
    let mut first = Box::pin(archive.request_closure_pinned(LATER, &cancel));
    assert!(poll(first.as_mut()).is_pending());
    feed(&manual, &later, SegmentHttpResponse::Full);
    let Poll::Ready(Ok(_lease)) = poll(first.as_mut()) else {
        panic!("missing pin")
    };
    assert!(archive.pin_prefetch(LATER).is_ok());
    let mut second = Box::pin(archive.request_closure_pinned(SegmentId(2), &cancel));
    assert!(matches!(
        poll(second.as_mut()),
        Poll::Ready(Err(SegmentError::Budget {
            memory: SegmentMemory::ResidentOutput,
            ..
        }))
    ));
    assert_eq!(manual.gets.lock().unwrap().len(), 1);

    let decoded = vec![42; 64 * 1024];
    let compressed = encode_npak(&[NpakInput::for_product(
        key(2),
        NpakEntryKind::Raw,
        &decoded,
        NpakCompression::Zstd,
    )])
    .unwrap();
    let archive = SegmentedArchive::new(
        manifest(&boot, &compressed),
        manual.clone(),
        SegmentBudgetConfig {
            input_decode_bytes: SegmentBudgetConfig::staged_input_bytes(compressed.len() as u64, 1)
                as usize,
            ..Default::default()
        },
    );
    for attempt in 0..2 {
        let mut request = Box::pin(archive.request_closure_pinned(LATER, &cancel));
        if attempt == 0 {
            assert!(poll(request.as_mut()).is_pending());
            feed(&manual, &compressed, SegmentHttpResponse::Full);
        }
        assert!(matches!(
            poll(request.as_mut()),
            Poll::Ready(Err(SegmentError::Budget {
                memory: SegmentMemory::InputDecode,
                ..
            }))
        ));
    }
    assert_eq!(manual.gets.lock().unwrap().len(), 2);
}

#[test]
fn startup_releases_displaced_and_rejected_handles_outside_storage() {
    use std::sync::OnceLock;

    struct Probe {
        archive: Weak<Inner>,
        _handle: Box<dyn Send + Sync>,
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            let inner = self.archive.upgrade().unwrap();
            assert!(inner.storage.try_lock().is_ok());
        }
    }
    struct Transport(Manual, Arc<OnceLock<Weak<Inner>>>);
    impl SegmentTransport for Transport {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            if self.0.dropped.load(Ordering::Relaxed) == 1 {
                sink.complete(Err(SegmentError::Cancelled));
            }
            Ok(Box::new(Probe {
                archive: self.1.get().unwrap().clone(),
                _handle: self.0.get(request, sink)?,
            }))
        }
    }
    let manual = Manual::default();
    let inner = Arc::new(OnceLock::new());
    let archive = SegmentedArchive::new(
        manifest(&pack(key(1), BOOT_BYTES), &pack(key(2), LATER_BYTES)),
        Transport(manual.clone(), inner.clone()),
        SegmentBudgetConfig::default(),
    );
    inner.set(Arc::downgrade(&archive.0)).unwrap();
    let cancel = SegmentCancellation::default();
    let mut request = std::pin::pin!(archive.request_segment(LATER, &cancel));
    assert!(poll(request.as_mut()).is_pending());
    let (get, sink) = manual.latest();
    archive.start(get.clone(), sink.clone());
    assert_eq!(manual.dropped.load(Ordering::Relaxed), 1);
    // Synchronous completion retires the active handle and rejects the one returned by get.
    archive.start(get, sink);
    assert_eq!(manual.dropped.load(Ordering::Relaxed), 3);
    assert_eq!(
        poll(request.as_mut()),
        Poll::Ready(Err(SegmentError::Cancelled))
    );
}
