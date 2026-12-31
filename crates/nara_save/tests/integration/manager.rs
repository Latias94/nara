mod close;
mod cloud;
use nara_app::{App, tasks::block_on};
use nara_ecs::World;
use nara_reflect::Schema;
use nara_save::{manager::*, *};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "test.ManagedProgress", version = 1)]
struct Progress {
    level: u16,
    discoveries: u16,
}

impl Progress {
    fn new(level: u16, discoveries: u16) -> Self {
        Self { level, discoveries }
    }
}

fn config() -> SaveManagerConfig<Progress> {
    SaveManagerConfig::new(
        "d87fca78-dbe2-49e7-980e-a2b3146323ee".parse().unwrap(),
        SaveSlotKey::new("progress").unwrap(),
    )
    .with_merge(|local: &Progress, remote: &Progress| {
        Progress::new(
            local.level.max(remote.level),
            local.discoveries.max(remote.discoveries),
        )
    })
}

#[test]
fn desktop_coordinates_are_checked_before_opening_or_writing() {
    let store = || SaveStore::for_app_role("night-relay", "settings").unwrap();
    for (app, role) in [("other", "settings"), ("night-relay", "game")] {
        let cfg = SaveManagerConfig::<Progress>::for_app(app, "slot")
            .unwrap()
            .with_role(role);
        let mismatch = |error| match error {
            SaveError::WrongNamespace { expected, actual } => {
                expected == "other" && actual == "night-relay"
            }
            SaveError::WrongSlotRole {
                expected, actual, ..
            } => expected == "settings" && actual == "game",
            _ => false,
        };
        assert!(
            DesktopSaveSlot::try_with_store_blocking(cfg.clone(), store()).is_err_and(mismatch)
        );
        for mut slot in [
            DesktopSaveSlot::with_store(cfg.clone(), store()),
            DesktopSaveSlot::with_store_blocking(cfg.clone(), store()),
        ] {
            slot.poll(Duration::MAX);
            assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));
            assert!(slot.checkpoint(Progress::new(1, 0)).is_err_and(mismatch));
            assert!(slot.flush_blocking().is_err_and(mismatch));
            assert!(SaveManager::default().try_insert(slot).is_err_and(mismatch));
        }
    }
}

#[test]
fn plain_schema_round_trips_through_store_and_managed_slot() {
    let config = config();
    let key = config.slot.clone();
    let backend = MemorySaveBackend::default();
    let store = SaveStore::with_backend(backend.clone());
    let initial = Progress::new(3, 2);
    store.save(key.as_str(), &initial).unwrap();
    assert_eq!(store.load::<Progress>(key.as_str()).unwrap(), initial);

    let mut managed =
        ManagedSaveSlot::with_store_blocking(config, SaveStore::with_backend(backend));
    assert_eq!(managed.snapshot(), Some(&initial));
    let updated = Progress::new(4, 6);
    managed.checkpoint_blocking(updated.clone()).unwrap();
    assert_eq!(managed.snapshot(), Some(&updated));
    assert_eq!(store.load::<Progress>(key.as_str()).unwrap(), updated);
}

#[test]
fn desktop_merges_a_file_conflict_through_the_managed_resource() {
    let dir = tempfile::tempdir().unwrap();
    let config = config();
    let mut first =
        DesktopSaveSlot::with_store_blocking(config.clone(), SaveStore::in_dir(dir.path()));
    let second =
        DesktopSaveSlot::with_store_blocking(config.clone(), SaveStore::in_dir(dir.path()));
    let mut world = World::new();
    world.insert_resource(second);
    first.checkpoint_blocking(Progress::new(4, 0)).unwrap();
    let mut second = world.resource_mut::<ManagedSaveSlot<Progress>>();
    second.checkpoint_blocking(Progress::new(1, 9)).unwrap();
    assert_eq!(second.snapshot(), Some(&Progress::new(4, 9)));
    assert_eq!(second.last_receipt().unwrap().revision.revision, 2);
    assert_eq!(
        SaveStore::in_dir(dir.path())
            .load::<Progress>(config.slot.as_str())
            .unwrap(),
        Progress::new(4, 9)
    );
}

#[test]
fn a_redundant_local_checkpoint_still_observes_external_updates() {
    let backend = MemorySaveBackend::default();
    let config = config().with_merge(LastWriteWins);
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config.clone(),
        SaveStore::with_backend(backend.clone()),
    );
    slot.checkpoint_blocking(Progress::new(5, 1)).unwrap();
    let original = slot.last_receipt().unwrap();
    slot.checkpoint_blocking(Progress::new(5, 1)).unwrap();
    assert_eq!(slot.last_receipt(), Some(original));
    let remote = SaveStore::with_backend(backend);
    let updated = remote
        .commit(
            &config.slot,
            Some(original.revision),
            SaveOperationId(1),
            &Progress::new(3, 2),
        )
        .unwrap();
    slot.checkpoint_blocking(Progress::new(5, 1)).unwrap();
    assert_eq!(
        slot.last_receipt().unwrap().revision.revision,
        updated.revision.revision + 1
    );
    assert_eq!(
        remote.load::<Progress>(config.slot.as_str()).unwrap(),
        Progress::new(5, 1)
    );
}

struct InspectFault {
    backend: MemorySaveBackend,
    blocked: Arc<AtomicBool>,
    inspections: Arc<std::sync::atomic::AtomicUsize>,
    abort_load: Arc<AtomicBool>,
}

impl SaveBackend for InspectFault {
    fn capabilities(&self) -> SaveCapabilities {
        self.backend.capabilities()
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        if self.abort_load.load(Ordering::Relaxed) {
            return Box::pin(async { Err(SaveError::Aborted) });
        }
        self.backend.load_slot(key)
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        self.backend.commit(request)
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        self.inspections.fetch_add(1, Ordering::Relaxed);
        if self.blocked.load(Ordering::Relaxed) {
            Box::pin(async { Err(SaveError::Aborted) })
        } else {
            self.backend.inspect_operation(key, id)
        }
    }
}

#[test]
fn flush_reconciles_a_lost_receipt_before_the_waiting_checkpoint() {
    let backend = MemorySaveBackend::default();
    let blocked = Arc::new(AtomicBool::new(true));
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: blocked.clone(),
            inspections: Default::default(),
            abort_load: Default::default(),
        }),
    );
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    slot.checkpoint(Progress::new(1, 0)).unwrap();
    slot.checkpoint(Progress::new(2, 1)).unwrap();
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
    assert!(slot.has_pending_write());

    blocked.store(false, Ordering::Relaxed);
    slot.flush_blocking().unwrap();
    assert!(!slot.has_pending_write());
    assert_eq!(slot.last_receipt().unwrap().revision.revision, 2);
    assert_eq!(slot.snapshot(), Some(&Progress::new(2, 1)));
}

#[test]
fn a_recovered_receipt_does_not_mask_a_newer_snapshot() {
    let config = config();
    let backend = MemorySaveBackend::default();
    let blocked = Arc::new(AtomicBool::new(true));
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config.clone(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: blocked.clone(),
            inspections: Default::default(),
            abort_load: Default::default(),
        }),
    );
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    assert!(matches!(
        slot.checkpoint_blocking(Progress::new(1, 0)),
        Err(SaveError::Aborted)
    ));
    let remote = SaveStore::with_backend(backend);
    assert_eq!(
        remote.load::<Progress>(config.slot.as_str()).unwrap(),
        Progress::new(1, 0)
    );
    let newer = Progress::new(8, 9);
    let receipt = remote.save(config.slot.as_str(), &newer).unwrap();

    blocked.store(false, Ordering::Relaxed);
    slot.poll(Duration::from_secs(1));
    slot.flush_blocking().unwrap();
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&newer));
    assert_eq!(
        slot.last_receipt().unwrap().revision.revision + 1,
        receipt.revision.revision
    );
}

#[test]
fn desktop_recovers_after_an_indeterminate_receipt_is_evicted() {
    let config = config();
    let backend = MemorySaveBackend::default();
    let blocked = Arc::new(AtomicBool::new(true));
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config.clone(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: blocked.clone(),
            inspections: Default::default(),
            abort_load: Default::default(),
        }),
    );
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    assert!(matches!(
        slot.checkpoint_blocking(Progress::new(100, 0)),
        Err(SaveError::Aborted)
    ));
    assert_eq!(slot.last_receipt(), None);
    let remote = SaveStore::with_backend(backend);
    remote.load::<Progress>(config.slot.as_str()).unwrap();
    for value in 1..=32 {
        remote
            .save(config.slot.as_str(), &Progress::new(1, value))
            .unwrap();
    }
    blocked.store(false, Ordering::Relaxed);
    slot.poll(Duration::from_secs(1));
    slot.flush_blocking().unwrap();
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&Progress::new(100, 32)));
    assert_eq!(slot.last_receipt().unwrap().revision.revision, 34);
}

#[test]
fn stale_delete_returns_conflict_without_deleting_unseen_remote_revision() {
    let config = config();
    let backend = MemorySaveBackend::default();
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config.clone(),
        SaveStore::with_backend(backend.clone()),
    );
    slot.checkpoint_blocking(Progress::new(1, 0)).unwrap();

    let remote = SaveStore::with_backend(backend);
    remote.load::<Progress>(config.slot.as_str()).unwrap();
    let newer = remote
        .save(config.slot.as_str(), &Progress::new(9, 4))
        .unwrap();

    assert!(matches!(
        slot.delete_blocking(),
        Err(SaveError::Conflict { .. })
    ));
    assert_eq!(slot.snapshot(), Some(&Progress::new(9, 4)));
    let stored = remote
        .load_with_backup::<Progress>(config.slot.as_str())
        .unwrap();
    assert_eq!(stored.revision, Some(newer.revision));
    assert_eq!(stored.value, Progress::new(9, 4));

    // Once the newer revision is observed, an explicit delete succeeds.
    slot.delete_blocking().unwrap();
    assert_eq!(slot.snapshot(), None);
    assert!(
        block_on(remote.backend().load_slot(&config.slot))
            .unwrap()
            .unwrap()
            .is_tombstone()
    );
}

#[test]
fn same_project_replacement_returns_the_displaced_slot_and_pending_write() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"regular file").unwrap();
    let mut old = ManagedSaveSlot::with_store_blocking(config(), SaveStore::in_dir(&blocked));
    assert!(old.checkpoint_blocking(Progress::new(3, 1)).is_err());
    let mut manager = SaveManager::default();
    manager.try_insert(old).unwrap();
    let make_slot =
        || ManagedSaveSlot::with_store_blocking(config(), SaveStore::in_dir(dir.path()));
    assert!(
        matches!(manager.try_insert(make_slot()), Err(SaveError::SlotAlreadyRegistered(name)) if name == "progress")
    );
    let previous = manager.replace(make_slot()).unwrap().unwrap();
    assert!(previous.had_pending_write);
    assert!(previous.slot.has_pending_write());
    let new = manager.get_mut("progress").unwrap();
    assert!(!new.has_pending_write());
    new.checkpoint_blocking(Progress::new(4, 2)).unwrap();
    assert_eq!(new.snapshot(), Some(&Progress::new(4, 2)));
}

#[test]
fn exact_step_polls_a_pending_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("saves");
    std::fs::write(&path, b"blocked").unwrap();
    let mut slot = ManagedSaveSlot::with_store_blocking(config(), SaveStore::in_dir(&path));
    let progress = Progress::new(3, 1);
    assert!(slot.checkpoint_blocking(progress.clone()).is_err());
    assert!(slot.has_pending_write());
    std::fs::remove_file(&path).unwrap();

    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_slots::<Progress>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress>>()
        .try_insert(slot)
        .unwrap();
    app.step_fixed(Duration::from_secs(1)).unwrap();
    let start = std::time::Instant::now();
    loop {
        let manager = app.world().resource::<SaveManager<Progress>>();
        let slot = manager.get("progress").unwrap();
        if !slot.has_pending_write() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "checkpoint stalled: {:?}, {:?}",
            slot.status(),
            slot.request_state()
        );
        std::thread::yield_now();
        app.step_fixed(Duration::from_millis(16)).unwrap();
    }
    let mut manager = app
        .world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress>>();
    let slot = manager.get("progress").unwrap();
    assert_eq!(slot.snapshot(), Some(&progress));
    assert!(!slot.has_pending_write());
    assert!(manager.readiness().is_ready());
    assert!(manager.drain_events().any(|event| matches!(event,
        SaveLifecycleEvent::Recovered(key) if key.as_str() == "progress")));
}

#[test]
fn desktop_slot_runs_non_blocking_and_reports_request_state_and_identity() {
    let backend = MemorySaveBackend::default();
    let cfg = config().with_role("profile");
    let mut slot =
        DesktopSaveSlot::with_store(cfg.clone(), SaveStore::with_backend(backend.clone()));
    let identity = slot.storage_identity();
    assert_eq!(identity.namespace.as_ref(), cfg.namespace());
    assert_eq!(identity.role.as_ref(), "profile");
    assert_eq!(identity.backend, "memory");
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Opening | SaveRequestState::Idle
    ));

    let progress = Progress::new(7, 3);
    slot.checkpoint(progress.clone()).unwrap();
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Accepted | SaveRequestState::Writing
    ));
    let deadline = std::time::Instant::now() + Duration::from_millis(400);
    loop {
        slot.poll(Duration::from_millis(16));
        if matches!(slot.request_state(), SaveRequestState::Committed(_)) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "checkpoint did not commit"
        );
        std::thread::yield_now();
    }
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Committed(_)
    ));
    assert_eq!(slot.snapshot(), Some(&progress));
    assert!(!slot.has_pending_write());
}

#[test]
fn async_flush_drains_queued_writes_and_retries_without_a_frame_poll() {
    let backend = MemorySaveBackend::default();
    let mut slot = DesktopSaveSlot::with_store(config(), SaveStore::with_backend(backend.clone()));
    backend.fail_next_commit(MemorySaveFault::Blocked).unwrap();
    let value = Progress::new(8, 2);
    slot.checkpoint(value.clone()).unwrap();
    assert!(matches!(block_on(slot.flush()), Err(SaveError::Blocked)));
    assert!(slot.has_pending_write());
    block_on(slot.flush()).unwrap();
    assert_eq!(slot.snapshot(), Some(&value));
    slot.delete().unwrap();
    block_on(slot.flush()).unwrap();
    assert_eq!(slot.snapshot(), None);
    assert!(!slot.has_pending_write());
}

#[test]
fn explicit_flush_retries_pending_writes_during_frame_backoff() {
    let backend = MemorySaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    let progress = Progress::new(7, 3);
    backend.fail_next_commit(MemorySaveFault::Blocked).unwrap();
    slot.checkpoint(progress.clone()).unwrap();
    let start = std::time::Instant::now();
    loop {
        slot.poll(Duration::ZERO);
        if matches!(slot.request_state(), SaveRequestState::Retrying { .. }) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    assert!(slot.has_pending_write());
    // Memory faults apply to one commit. Keep the explicit attempt blocked too.
    backend.fail_next_commit(MemorySaveFault::Blocked).unwrap();
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Blocked)));
    assert!(slot.has_pending_write());
    assert_eq!(slot.last_receipt(), None);

    slot.flush_blocking().unwrap();
    assert!(!slot.has_pending_write());
    assert_eq!(slot.snapshot(), Some(&progress));
    assert_eq!(slot.last_receipt().unwrap().revision.revision, 1);
    assert_eq!(
        SaveStore::with_backend(backend)
            .load::<Progress>("progress")
            .unwrap(),
        progress
    );
}

#[test]
fn terminal_write_error_clears_pending_write_and_transitions_to_rejected() {
    let backend = MemorySaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    backend
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    assert!(matches!(
        slot.checkpoint_blocking(Progress::new(2, 1)),
        Err(SaveError::QuotaExceeded { .. })
    ));
    assert!(
        !slot.has_pending_write(),
        "terminal write error must not leave has_pending_write stuck true"
    );
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Rejected(_)
    ));
    assert!(matches!(slot.status(), SaveSlotStatus::ReadOnly(_)));
    for _ in 0..100 {
        slot.poll(Duration::from_secs(2));
        assert!(!slot.has_pending_write());
        assert!(slot.last_receipt().is_none());
    }
    slot.checkpoint_blocking(Progress::new(3, 1)).unwrap();
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Committed(_)
    ));
    assert_eq!(slot.snapshot(), Some(&Progress::new(3, 1)));
}

#[test]
fn quota_retry_merges_concurrent_revision_and_reports_background_failure_once() {
    let backend = MemorySaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    backend
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    slot.checkpoint(Progress::new(11, 0)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while slot.has_pending_write() {
        slot.poll(Duration::ZERO);
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let remote = SaveStore::with_backend(backend);
    remote.save("progress", &Progress::new(5, 1)).unwrap();
    slot.checkpoint(Progress::new(2, 3)).unwrap();
    assert!(matches!(
        slot.flush_blocking(),
        Err(SaveError::QuotaExceeded { .. })
    ));
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&Progress::new(5, 3)));
    assert_eq!(slot.last_receipt().unwrap().revision.revision, 2);
    slot.flush_blocking().unwrap();
}
