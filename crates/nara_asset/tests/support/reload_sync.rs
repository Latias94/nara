use super::{
    AssetLoadContext, AssetLoader, AssetProductRef, Assets, ImporterRegistry, NpakEntryKind,
    fixtures,
};
use ReloadSyncReason::*;
use ReloadSyncStage::*;
use ReloadSyncStatus::{Ok as Success, Partial, Rejected, TimedOut};
use nara_app::App;
use nara_asset::{RuntimeAssetSource, load_asset_sync, sync::*};
use std::{fs, time::Duration};

const LIMIT: Duration = Duration::from_secs(10);
struct Bytes;
impl AssetLoader for Bytes {
    type Asset = Vec<u8>;
    type Error = std::io::Error;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }
    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
        if bytes == b"invalid" {
            return Err(std::io::Error::other("invalid fixture"));
        }
        Ok(bytes.to_vec())
    }
    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

fn setup(snapshot: bool) -> (tempfile::TempDir, App) {
    let (dir, entry, _) = fixtures::project(ImporterRegistry::new(), b"original");
    let id = fixtures::ENTRY.parse().unwrap();
    fs::write(
        entry.with_extension("fixture.meta"),
        format!(r#"(id: "{id}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let mut source = RuntimeAssetSource::from_project_dir(dir.path(), "assets").unwrap();
    if snapshot {
        source = source.with_product_overrides(
            [(
                AssetProductRef::primary(id),
                NpakEntryKind::Raw,
                b"snapshot".to_vec(),
            )],
            None,
        );
    }
    let mut app = fixtures::app(&source, Bytes);
    for source in [id, fixtures::COMPANION.parse().unwrap()] {
        load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), source).unwrap();
    }
    (dir, app)
}

fn request(app: &mut App, stage: ReloadSyncStage) -> u64 {
    begin_sync(
        app.world_mut().unwrap(),
        stage,
        vec!["entry.fixture".into()],
        LIMIT,
        None,
    )
}
fn drive(app: &mut App, id: u64, state: ReloadPresentationState) -> ReloadSyncPoll {
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let result = poll_sync(app.world_mut().unwrap(), id, state);
        if result
            != (ReloadSyncPoll::Pending {
                needs_present: false,
            })
        {
            return result;
        }
        std::thread::yield_now();
    }
}
fn complete(poll: ReloadSyncPoll) -> ReloadSyncReceipt {
    let ReloadSyncPoll::Complete(receipt) = poll else {
        panic!("pending: {poll:?}")
    };
    receipt
}
fn frame(index: u64) -> ReloadPresentationState {
    ReloadPresentationState {
        output_applicable: true,
        renderer_generation: Some(7),
        output_frame_index: Some(index),
        ..Default::default()
    }
}

#[test]
fn superseded_edits_cannot_publish_or_complete_the_latest_request() {
    let (dir, mut app) = setup(false);
    let path = dir.path().join("assets/entry.fixture");
    fs::write(&path, b"first").unwrap();
    let first = request(&mut app, Applied);
    fs::write(&path, b"original").unwrap();
    let second = request(&mut app, Presented);
    fs::write(&path, b"latest").unwrap();
    let latest = request(&mut app, Applied);
    assert!(!is_sync_idle(app.world()));
    let result = complete(drive(&mut app, latest, Default::default()));
    assert_eq!(result.status, Success, "{result:?}");
    assert_eq!(result.reached_stage, Some(Applied));
    assert_eq!(result.products.len(), 1);
    assert_eq!(result.products[0].published_version, Some(2));
    for (request, stage) in [(second, Presented), (first, Applied)] {
        let old = complete(poll_sync(app.world_mut().unwrap(), request, frame(100)));
        assert_eq!(
            (old.status, old.reason, old.target_stage),
            (Rejected, Some(Superseded), stage)
        );
        assert!(old.input_generation < result.input_generation);
    }
    let handle = app
        .world()
        .resource::<super::AssetServer>()
        .get_product_handle::<Vec<u8>>(AssetProductRef::primary(fixtures::ENTRY.parse().unwrap()))
        .unwrap();
    assert_eq!(
        app.world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle)
            .unwrap(),
        b"latest"
    );
    assert!(is_sync_idle(app.world()));
}

#[test]
fn snapshot_override_is_rejected_alone_and_partial_with_a_successful_sibling() {
    let (dir, mut app) = setup(true);
    let id = request(&mut app, Applied);
    let blocked = complete(drive(&mut app, id, Default::default()));
    assert_eq!(
        (blocked.status, blocked.reason),
        (Rejected, Some(SnapshotOverride))
    );
    assert_eq!(blocked.products[0].reason, Some(SnapshotOverride));
    fs::write(dir.path().join("assets/companion.bin"), b"changed").unwrap();
    let id = begin_sync(app.world_mut().unwrap(), Applied, vec![], LIMIT, None);
    let mixed = complete(drive(&mut app, id, Default::default()));
    assert_eq!(
        (mixed.status, mixed.reason),
        (Partial, Some(SnapshotOverride))
    );
    assert_eq!(mixed.products.len(), 2);
    assert!(
        mixed
            .products
            .iter()
            .any(|p| p.published_version == Some(2))
    );
}

#[test]
fn decode_failure_has_a_product_diagnostic() {
    let (dir, mut app) = setup(false);
    fs::write(dir.path().join("assets/entry.fixture"), b"invalid").unwrap();
    let id = request(&mut app, Applied);
    let receipt = complete(drive(&mut app, id, Default::default()));
    assert_eq!(
        (receipt.status, receipt.reason),
        (Rejected, Some(ConsumerRejected))
    );
    assert!(receipt.products[0].detail.is_some());
}

#[test]
fn unchanged_needs_a_fresh_output_and_non_regressing_renderer() {
    let (_dir, mut app) = setup(false);
    let id = request(&mut app, Presented);
    let wait = ReloadSyncPoll::Pending {
        needs_present: true,
    };
    assert_eq!(drive(&mut app, id, frame(19)), wait);
    let world = app.world_mut().unwrap();
    for state in [
        frame(19),
        frame(18),
        ReloadPresentationState {
            renderer_generation: Some(6),
            ..frame(20)
        },
    ] {
        assert_eq!(poll_sync(world, id, state), wait);
    }
    let receipt = complete(poll_sync(world, id, frame(21)));
    assert_eq!(
        (receipt.status, receipt.reason, receipt.reached_stage),
        (Success, Some(Unchanged), Some(Presented))
    );
    assert_eq!(receipt.products[0].reason, Some(Unchanged));
    assert_eq!(
        (receipt.renderer_generation, receipt.output_frame_index),
        (Some(7), Some(21))
    );
}

#[test]
fn unavailable_presentation_and_missing_watchers_are_not_successes() {
    let mut empty = App::new();
    let id = begin_sync(empty.world_mut().unwrap(), Observed, vec![], LIMIT, None);
    assert_eq!(
        complete(poll_sync(
            empty.world_mut().unwrap(),
            id,
            Default::default()
        ))
        .reason,
        Some(MissingWatcher)
    );
    let (_dir, mut app) = setup(false);
    for (state, reason) in [
        (ReloadPresentationState::default(), UnsupportedMode),
        (
            ReloadPresentationState {
                device_lost: true,
                ..frame(2)
            },
            DeviceLost,
        ),
        (
            ReloadPresentationState {
                renderer_fallback: true,
                ..frame(2)
            },
            RendererFallback,
        ),
    ] {
        let id = request(&mut app, Presented);
        let receipt = complete(poll_sync(app.world_mut().unwrap(), id, state));
        assert_eq!((receipt.status, receipt.reason), (Rejected, Some(reason)));
    }
}

#[test]
fn timeouts_only_claim_completed_stages() {
    let (_dir, mut app) = setup(false);
    let world = app.world_mut().unwrap();
    let id = begin_sync(world, Applied, vec![], Duration::ZERO, None);
    let receipt = complete(poll_sync(world, id, Default::default()));
    assert_eq!(
        (receipt.status, receipt.reason, receipt.reached_stage),
        (TimedOut, Some(Timeout), None)
    );
    let mut sync = ReloadSyncCoordinator::default();
    let id = sync.begin_request(Presented, vec![], Duration::ZERO, None);
    let receipt = complete(sync.poll(id, frame(9)));
    assert_eq!(
        (receipt.status, receipt.reason, receipt.reached_stage),
        (TimedOut, Some(Timeout), Some(Applied))
    );
}

#[cfg(feature = "tasks")]
#[test]
fn stale_worker_failure_cannot_poison_the_next_generation() {
    use std::sync::{Mutex, mpsc};
    struct Blocked {
        started: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl AssetLoader for Blocked {
        type Asset = Vec<u8>;
        type Error = std::io::Error;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes == b"stale" {
                self.started.send(()).unwrap();
                self.resume.lock().unwrap().recv_timeout(LIMIT).unwrap();
                return Err(std::io::Error::other("stale worker"));
            }
            Ok(bytes.to_vec())
        }
    }
    let (_dir, path, source) = fixtures::project(fixtures::compound_registry(), b"original");
    let (started, pending) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let mut app = fixtures::app(
        &source,
        Blocked {
            started,
            resume: Mutex::new(resume),
        },
    );
    let handle =
        load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), fixtures::ENTRY.parse().unwrap())
            .unwrap();
    fs::write(&path, b"stale").unwrap();
    let old = request(&mut app, Applied);
    let deadline = std::time::Instant::now() + LIMIT;
    while pending.try_recv().is_err() {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    fs::write(&path, b"new").unwrap();
    let new = request(&mut app, Applied);
    release.send(()).unwrap();
    let superseded = complete(poll_sync(app.world_mut().unwrap(), old, Default::default()));
    assert_eq!(superseded.reason, Some(Superseded));
    let receipt = complete(drive(&mut app, new, Default::default()));
    assert_eq!(receipt.status, Success, "{receipt:?}");
    assert_eq!(receipt.products[0].published_version, Some(2));
    assert_eq!(
        app.world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle)
            .unwrap(),
        b"new"
    );
}

#[test]
fn first_present_after_a_missing_output_baseline_and_all_deferred_consumers() {
    let mut sync = ReloadSyncCoordinator::default();
    let id = sync.begin_request(Presented, vec![], LIMIT, None);
    let initial = ReloadPresentationState {
        output_frame_index: None,
        ..frame(0)
    };
    assert_eq!(
        sync.poll(id, initial),
        ReloadSyncPoll::Pending {
            needs_present: true
        }
    );
    assert_eq!(
        complete(sync.poll(id, frame(0))).reached_stage,
        Some(Presented)
    );
    let id = sync.begin_request(Applied, vec![], LIMIT, None);
    sync.record_consumer_proof(ReloadConsumerProof {
        consumer_id: 123,
        kind: "scene".into(),
        accepted: false,
        reason: Some(Deferred),
        detail: None,
        product_ref: None,
        input_generation: None,
    });
    let receipt = complete(sync.poll(id, Default::default()));
    assert_eq!((receipt.status, receipt.reason), (Rejected, Some(Deferred)));
}

#[test]
fn applied_products_must_survive_until_presentation() {
    use nara_asset::{AssetServer, PreparedAsset, evict_runtime_asset};
    for remove in [false, true] {
        let (dir, mut app) = setup(false);
        fs::write(dir.path().join("assets/entry.fixture"), b"changed").unwrap();
        let id = request(&mut app, Presented);
        assert_eq!(
            drive(&mut app, id, frame(10)),
            ReloadSyncPoll::Pending {
                needs_present: true
            }
        );
        let world = app.world_mut().unwrap();
        let product = AssetProductRef::primary(fixtures::ENTRY.parse().unwrap());
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<Vec<u8>>(product)
            .unwrap();
        if remove {
            assert!(
                evict_runtime_asset::<Vec<u8>>(world, product)
                    .unwrap()
                    .is_some()
            );
        } else {
            PreparedAsset::from_value(b"direct".to_vec())
                .publish(world, handle)
                .unwrap();
        }
        let receipt = complete(poll_sync(world, id, frame(11)));
        assert_eq!(receipt.products[0].published_version, Some(2));
        assert_eq!(
            (receipt.status, receipt.reason, receipt.reached_stage),
            (Rejected, Some(Superseded), Some(Applied))
        );
    }
}

#[test]
fn consumer_decisions_are_scoped_to_the_generation_and_product() {
    let mut sync = ReloadSyncCoordinator::default();
    let id = sync.begin_request(Applied, vec![], LIMIT, None);
    let generation = sync.input_generation();
    let source = fixtures::ENTRY.parse().unwrap();
    let primary = AssetProductRef::primary(source);
    let auxiliary = AssetProductRef::named(source, "auxiliary").unwrap();
    let proof = |product: AssetProductRef, generation, reason: Option<ReloadSyncReason>| {
        ReloadConsumerProof {
            consumer_id: 12,
            kind: "scene".into(),
            product_ref: Some(product.to_string()),
            input_generation: Some(generation),
            accepted: reason.is_none(),
            reason,
            detail: None,
        }
    };
    sync.record_consumer_proof(proof(primary, generation, Some(Deferred)));
    sync.record_consumer_proof(proof(primary, generation - 1, None));
    sync.record_consumer_proof(proof(auxiliary, generation, None));
    sync.record_consumer_proof(proof(auxiliary, generation + 1, Some(ConsumerRejected)));
    let receipt = complete(sync.poll(id, Default::default()));
    assert_eq!((receipt.status, receipt.reason), (Partial, Some(Deferred)));
    assert_eq!(receipt.consumers.len(), 2);
    assert!(
        receipt
            .consumers
            .contains(&proof(primary, generation, Some(Deferred)))
    );
    assert!(
        receipt
            .consumers
            .contains(&proof(auxiliary, generation, None))
    );
}

#[test]
fn submitted_frames_at_apply_cannot_prove_presentation() {
    let mut sync = ReloadSyncCoordinator::default();
    let id = sync.begin_request(Presented, vec![], LIMIT, Some(7));
    let pending = ReloadSyncPoll::Pending {
        needs_present: true,
    };
    assert_eq!(
        sync.poll(
            id,
            ReloadPresentationState {
                submitted_frame_index: Some(10),
                ..frame(8)
            }
        ),
        pending
    );
    assert_eq!(sync.poll(id, frame(9)), pending);
    assert_eq!(sync.poll(id, frame(10)), pending);
    let receipt = complete(sync.poll(
        id,
        ReloadPresentationState {
            submitted_frame_index: Some(12),
            ..frame(11)
        },
    ));
    assert_eq!(
        (receipt.status, receipt.reached_stage),
        (Success, Some(Presented))
    );
}

#[test]
fn auxiliary_only_change_does_not_require_a_primary_consumer() {
    use nara_asset::{ProjectReloadConsumer, ProjectReloadValidation, load_asset_product_sync};
    let (_dir, entry, source) = fixtures::project(fixtures::compound_registry(), b"main|aux");
    let mut app = fixtures::app(&source, Bytes);
    let source = fixtures::ENTRY.parse().unwrap();
    let primary = AssetProductRef::primary(source);
    let auxiliary = AssetProductRef::named(source, "auxiliary").unwrap();
    for product in [primary, auxiliary] {
        load_asset_product_sync::<Vec<u8>>(app.world_mut().unwrap(), product).unwrap();
    }
    app.insert_resource(
        ProjectReloadValidation::new(
            |_| {
                vec![ProjectReloadConsumer {
                    id: 1,
                    sources: [fixtures::ENTRY.parse().unwrap()].into(),
                    defer: false,
                }]
            },
            |_, _| Ok(None),
        )
        .with_product_filter(|_, _, product| {
            product == AssetProductRef::primary(product.source_id())
        }),
    )
    .unwrap();
    fs::write(entry, b"main|new").unwrap();
    let id = request(&mut app, Applied);
    let receipt = complete(drive(&mut app, id, Default::default()));
    assert_eq!(receipt.status, Success, "{receipt:?}");
    assert!(receipt.consumers.is_empty());
    assert_eq!(receipt.products.len(), 2);
    assert!(
        receipt
            .products
            .iter()
            .any(|p| p.product_ref == primary.to_string()
                && p.published_version == Some(1)
                && p.reason == Some(Unchanged))
    );
    assert!(
        receipt
            .products
            .iter()
            .any(|p| p.product_ref == auxiliary.to_string() && p.published_version == Some(2))
    );
}

#[test]
fn evicted_target_is_rejected_even_when_no_sources_remain_to_queue() {
    let (_dir, mut app) = setup(false);
    let id = request(&mut app, Applied);
    let product = AssetProductRef::primary(fixtures::ENTRY.parse().unwrap());
    assert!(
        nara_asset::evict_runtime_asset::<Vec<u8>>(app.world_mut().unwrap(), product)
            .unwrap()
            .is_some()
    );
    let receipt = complete(drive(&mut app, id, Default::default()));
    assert_eq!(
        (receipt.status, receipt.reason),
        (Rejected, Some(ConsumerRejected))
    );
    assert_eq!(receipt.products.len(), 1);
    assert_eq!(receipt.products[0].product_ref, product.to_string());
    assert!(
        receipt.products[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("no longer resident")
    );
}

#[test]
fn a_live_consumer_that_drops_its_subscription_completes_with_a_diagnostic() {
    use nara_asset::{ProjectReloadConsumer, ProjectReloadValidation};
    let (dir, mut app) = setup(false);
    let world = app.world_mut().unwrap();
    world.insert_resource(ProjectReloadValidation::new(
        |_| {
            vec![ProjectReloadConsumer {
                id: 42,
                sources: [fixtures::ENTRY.parse().unwrap()].into(),
                defer: false,
            }]
        },
        |_, _| Ok(None),
    ));
    fs::write(dir.path().join("assets/entry.fixture"), b"changed").unwrap();
    let id = request(&mut app, Applied);
    app.world_mut()
        .unwrap()
        .insert_resource(ProjectReloadValidation::new(
            |_| {
                vec![ProjectReloadConsumer {
                    id: 42,
                    sources: Default::default(),
                    defer: false,
                }]
            },
            |_, _| Ok(None),
        ));
    let receipt = complete(drive(&mut app, id, Default::default()));
    assert_eq!(
        (receipt.status, receipt.reason),
        (Rejected, Some(ConsumerRejected))
    );
    assert_eq!(receipt.consumers.len(), 1);
    let proof = &receipt.consumers[0];
    assert_eq!(proof.consumer_id, 42);
    assert_eq!(
        proof.product_ref.as_ref(),
        Some(&receipt.products[0].product_ref)
    );
    assert_eq!(proof.input_generation, Some(receipt.input_generation));
    assert!(proof.detail.as_deref().unwrap().contains("unsubscribed"));
}

#[test]
fn proof_order_cannot_change_failed_or_superseded_receipts() {
    let run = |order: [u64; 2], supersede: bool| {
        let mut sync = ReloadSyncCoordinator::default();
        let id = sync.begin_request(Applied, vec![], LIMIT, None);
        for index in order {
            let reason = Some(if index == 1 {
                Deferred
            } else {
                ConsumerRejected
            });
            sync.record_product_proof(ReloadProductProof {
                source_id: fixtures::ENTRY.parse().unwrap(),
                product_ref: index.to_string(),
                published_version: None,
                status: Rejected,
                reason,
                detail: None,
            });
            sync.record_consumer_proof(ReloadConsumerProof {
                consumer_id: index,
                kind: "test".into(),
                accepted: false,
                reason,
                detail: None,
                product_ref: Some(index.to_string()),
                input_generation: Some(sync.input_generation()),
            });
        }
        if supersede {
            sync.note_input_generation(sync.input_generation() + 1);
        }
        let ReloadSyncPoll::Complete(receipt) = sync.poll(id, Default::default()) else {
            panic!("expected terminal receipt");
        };
        assert_eq!(sync.last_receipt(), Some(&receipt));
        assert_eq!(
            receipt.reason,
            Some(if supersede { Superseded } else { Deferred })
        );
        assert_eq!((receipt.products.len(), receipt.consumers.len()), (2, 2));
        receipt
    };
    for supersede in [false, true] {
        assert_eq!(run([1, 2], supersede), run([2, 1], supersede));
    }
}
