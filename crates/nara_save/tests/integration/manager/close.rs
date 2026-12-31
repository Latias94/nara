use super::*;
use nara_app::{
    RuntimeCandidateRetirementState, RuntimeCloseCause, RuntimeClosePolicy, RuntimeInstance,
};
use std::{
    sync::{Mutex, mpsc},
    time::Instant,
};

#[derive(Schema)]
#[schema(crate = "nara_reflect", id = "test.OtherSave", version = 1)]
struct Other {
    value: u16,
}
struct Gate {
    backend: MemorySaveBackend,
    first: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}
impl SaveBackend for Gate {
    fn capabilities(&self) -> SaveCapabilities {
        self.backend.capabilities()
    }
    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        self.backend.load_slot(key)
    }
    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        self.backend.inspect_operation(key, id)
    }
    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            if let Some((started, release)) = self.first.lock().unwrap().take() {
                started.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.backend.commit(request).await
        })
    }
}
#[test]
fn exit_frame_waits_for_game_owned_slots_and_queued_writes() {
    #[derive(nara_ecs::Resource)]
    struct Campaign(Option<DesktopSaveSlot<Progress, Gate>>);
    let (started, entered) = mpsc::channel();
    let (unblock, release) = mpsc::channel();
    let backend = MemorySaveBackend::default();
    let gate = Gate {
        backend: backend.clone(),
        first: Mutex::new(Some((started, release))),
    };
    let mut app = App::new();
    app.register_save_slot_close(|campaign: &mut Campaign| campaign.0.as_mut())
        .unwrap();
    let mut slot = DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(gate));
    slot.checkpoint(Progress::new(1, 0)).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    slot.checkpoint(Progress::new(2, 1)).unwrap();
    app.insert_resource(Campaign(Some(slot))).unwrap();
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut retiring = runtime.finish().unwrap_err();
    assert_eq!(retiring.close_evidence().pending_participants().len(), 1);
    unblock.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while retiring.drive_retirement() != RuntimeCandidateRetirementState::Retired {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(!retiring.close_evidence().has_terminal_failure());
    assert_eq!(
        SaveStore::with_backend(backend)
            .load::<Progress>("progress")
            .unwrap(),
        Progress::new(2, 1)
    );
}

#[test]
fn aggregate_close_retains_both_schemas_and_drains_the_queued_successor() {
    for delete in [false, true] {
        let (started, entered) = mpsc::channel();
        let (unblock, release) = mpsc::channel();
        let backend = MemorySaveBackend::default();
        let gate = Gate {
            backend: backend.clone(),
            first: Mutex::new(Some((started, release))),
        };
        let mut app = App::new();
        app.add_plugin(
            SavePlugin::default()
                .with_backend_slots::<Progress, Gate>()
                .with_backend_slots::<Other, MemorySaveBackend>(),
        )
        .unwrap();
        let mut slot =
            DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(gate));
        let other = MemorySaveBackend::default();
        let mut second = DesktopSaveSlot::with_store_blocking(
            SaveManagerConfig::for_app("test", "other").unwrap(),
            SaveStore::with_backend(other.clone()),
        );
        second.checkpoint(Other { value: 7 }).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<SaveManager<Other, MemorySaveBackend>>()
            .try_insert(second)
            .unwrap();
        slot.checkpoint(Progress::new(1, 0)).unwrap();
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        if delete {
            slot.delete().unwrap()
        } else {
            slot.checkpoint(Progress::new(2, 1)).unwrap()
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<SaveManager<Progress, Gate>>()
            .try_insert(slot)
            .unwrap();
        let runtime =
            RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
                .unwrap();
        let mut closing = runtime.finish().unwrap_err();
        assert!(
            closing
                .close_evidence()
                .causes()
                .contains(&RuntimeCloseCause::DeadlineExceeded)
        );
        assert_eq!(closing.close_evidence().pending_participants().len(), 1);
        let outcome = |closing: &nara_app::RuntimeRetirement| {
            closing
                .world()
                .resource::<SaveManager<Progress, Gate>>()
                .get("progress")
                .unwrap()
                .close_outcome(closing.close_evidence())
        };
        assert_eq!(outcome(&closing), Some(SaveCloseOutcome::TimedOut));
        unblock.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while closing.drive_retirement() != RuntimeCandidateRetirementState::Retired {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(!closing.close_evidence().has_terminal_failure());
        assert!(
            matches!(outcome(&closing),Some(SaveCloseOutcome::Committed(receipt)) if receipt.revision.revision==2)
        );
        let reopened =
            DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend));
        assert_eq!(reopened.observed_revision().unwrap().revision, 2);
        assert_eq!(
            reopened.snapshot().cloned(),
            (!delete).then_some(Progress::new(2, 1))
        );
        assert_eq!(
            SaveStore::with_backend(other)
                .load::<Other>("other")
                .unwrap()
                .value,
            7
        );
    }
}
#[test]
fn polling_does_not_hide_rejection_from_flush_or_close() {
    let backend = MemorySaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    backend
        .fail_next_commit(MemorySaveFault::QuotaExceeded)
        .unwrap();
    slot.checkpoint(Progress::new(1, 0)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while slot.has_pending_write() {
        slot.poll(Duration::ZERO);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(matches!(
        slot.flush_blocking(),
        Err(SaveError::QuotaExceeded { .. })
    ));
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, MemorySaveBackend>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, MemorySaveBackend>>()
        .try_insert(slot)
        .unwrap();
    let closing = RuntimeInstance::start(app).unwrap().finish().unwrap_err();
    assert!(closing.close_evidence().causes().iter().any(|c| matches!(
        c,
        RuntimeCloseCause::ParticipantError {
            code: "save-rejected",
            ..
        }
    )));
}

#[test]
fn acknowledging_quota_requires_a_successful_replacement_for_clean_close() {
    for retry in [false, true] {
        let backend = MemorySaveBackend::default();
        let mut slot = DesktopSaveSlot::with_store_blocking(
            config(),
            SaveStore::with_backend(backend.clone()),
        );
        backend
            .fail_next_commit(MemorySaveFault::QuotaExceeded)
            .unwrap();
        slot.checkpoint(Progress::new(1, 0)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while slot.has_pending_write() {
            slot.poll(Duration::ZERO);
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(slot.acknowledge_quota_rejection());
        assert!(!slot.acknowledge_quota_rejection());
        assert!(matches!(
            slot.request_state(),
            SaveRequestState::Rejected(_)
        ));
        if retry {
            slot.checkpoint(Progress::new(2, 1)).unwrap();
        }
        let mut app = App::new();
        app.register_save_slot_close(|slot: &mut DesktopSaveSlot<Progress, MemorySaveBackend>| {
            Some(slot)
        })
        .unwrap();
        app.insert_resource(slot).unwrap();
        let result = RuntimeInstance::start(app).unwrap().finish();
        if retry {
            result.unwrap();
            assert_eq!(
                SaveStore::with_backend(backend)
                    .load::<Progress>("progress")
                    .unwrap(),
                Progress::new(2, 1)
            );
        } else {
            assert!(
                result
                    .unwrap_err()
                    .close_evidence()
                    .causes()
                    .iter()
                    .any(|cause| matches!(
                        cause,
                        RuntimeCloseCause::ParticipantError {
                            code: "save-rejected",
                            ..
                        }
                    ))
            );
        }
    }
}

#[test]
fn indeterminate_import_is_reported_without_blind_retry() {
    let backend = MemorySaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    backend
        .fail_next_commit(MemorySaveFault::Indeterminate)
        .unwrap();
    slot.try_import_verified(ManagedImportRequest {
        expected_revision: slot.observed_revision(),
        operation_id: SaveOperationId(73),
        bytes: SaveStore::<MemorySaveBackend>::encode_snapshot(&Progress::new(5, 1)).unwrap(),
        policy: ManagedImportPolicy::RequireUnchanged,
    })
    .unwrap();
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, MemorySaveBackend>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, MemorySaveBackend>>()
        .try_insert(slot)
        .unwrap();
    let closing = RuntimeInstance::start(app).unwrap().finish().unwrap_err();
    assert!(closing.close_evidence().causes().iter().any(|c| matches!(
        c,
        RuntimeCloseCause::ParticipantError {
            code: "save-indeterminate",
            ..
        }
    )));
    assert_eq!(
        block_on(backend.load_slot(&config().slot))
            .unwrap()
            .unwrap()
            .revision
            .revision,
        0
    );
}

#[test]
fn recoverable_receipt_keeps_close_pending_without_poll_driven_retries() {
    let backend = MemorySaveBackend::default();
    let blocked = Arc::new(AtomicBool::new(true));
    let inspections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: blocked.clone(),
            inspections: inspections.clone(),
            abort_load: Default::default(),
        }),
    );
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    slot.checkpoint(Progress::new(1, 0)).unwrap();
    slot.checkpoint(Progress::new(2, 1)).unwrap();
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
    let before = inspections.load(Ordering::Relaxed);
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, InspectFault>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, InspectFault>>()
        .try_insert(slot)
        .unwrap();
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut closing = runtime.finish().unwrap_err();
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(40) {
        assert_ne!(
            closing.drive_retirement(),
            RuntimeCandidateRetirementState::Retired
        );
        std::thread::yield_now();
    }
    assert_eq!(inspections.load(Ordering::Relaxed), before + 1);
    assert!(!closing.close_evidence().has_terminal_failure());
    blocked.store(false, Ordering::Relaxed);
    while closing.drive_retirement() != RuntimeCandidateRetirementState::Retired {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!closing.close_evidence().has_terminal_failure());
    let reopened = DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend));
    assert_eq!(reopened.observed_revision().unwrap().revision, 2);
    assert_eq!(reopened.snapshot(), Some(&Progress::new(2, 1)));
}

#[test]
fn immediate_close_recovers_import_receipt_without_resubmission() {
    let backend = MemorySaveBackend::default();
    let inspections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut slot = DesktopSaveSlot::with_store_blocking(
        config(),
        SaveStore::with_backend(InspectFault {
            backend: backend.clone(),
            blocked: Default::default(),
            inspections: inspections.clone(),
            abort_load: Default::default(),
        }),
    );
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    slot.try_import_verified(cloud::request(slot.observed_revision(), 93))
        .unwrap();
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, InspectFault>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, InspectFault>>()
        .try_insert(slot)
        .unwrap();
    RuntimeInstance::start(app).unwrap().finish().unwrap();
    assert_eq!(inspections.load(Ordering::Relaxed), 1);
    let receipt = block_on(backend.inspect_operation(&config().slot, SaveOperationId(93)))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.revision.revision, 1);
}

#[derive(Default, Clone)]
struct QuotaGate {
    backend: MemorySaveBackend,
    blocked: Arc<AtomicBool>,
    panic_after_publish: Arc<AtomicBool>,
    inspect_error: Arc<Mutex<Option<SaveError>>>,
}
impl SaveBackend for QuotaGate {
    fn capabilities(&self) -> SaveCapabilities {
        self.backend.capabilities()
    }
    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        self.backend.load_slot(key)
    }
    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        if let Some(error) = self.inspect_error.lock().unwrap().take() {
            return Box::pin(async move { Err(error) });
        }
        self.backend.inspect_operation(key, id)
    }
    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            let result = self.backend.commit(request).await;
            if result.is_ok() && self.panic_after_publish.load(Ordering::Relaxed) {
                panic!("lost response after publication");
            }
            if self.blocked.load(Ordering::Relaxed) {
                self.backend
                    .fail_next_commit(MemorySaveFault::QuotaExceeded)
                    .unwrap();
            }
            result
        })
    }
}

#[test]
fn unresolved_checkpoint_survives_quota_failure_during_close() {
    let backend = QuotaGate::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config(), SaveStore::with_backend(backend.clone()));
    backend.blocked.store(true, Ordering::Relaxed);
    backend
        .backend
        .fail_next_commit(MemorySaveFault::Indeterminate)
        .unwrap();
    let Err(SaveError::Indeterminate { operation_id }) =
        slot.checkpoint_blocking(Progress::new(4, 2))
    else {
        panic!("quota cannot disprove the original submission")
    };
    assert!(
        matches!(slot.request_state(), SaveRequestState::Indeterminate {operation_id:id,..} if *id == operation_id)
    );
    assert!(slot.has_pending_write());
    assert!(matches!(slot.status(), SaveSlotStatus::ReadOnly(_)));
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Indeterminate {
            cause: SaveRecoveryCause::QuotaExceeded,
            ..
        }
    ));
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, QuotaGate>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, QuotaGate>>()
        .try_insert(slot)
        .unwrap();
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut closing = runtime.finish().unwrap_err();
    assert!(!closing.close_evidence().has_terminal_failure());
    backend.blocked.store(false, Ordering::Relaxed);
    let start = Instant::now();
    while closing.drive_retirement() != RuntimeCandidateRetirementState::Retired {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!closing.close_evidence().has_terminal_failure());
    let receipt = block_on(backend.inspect_operation(&config().slot, operation_id))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.revision.revision, 1);
    assert_eq!(
        SaveStore::with_backend(backend)
            .load::<Progress>("progress")
            .unwrap(),
        Progress::new(4, 2)
    );
}

#[test]
fn recovery_capacity_is_reserved_before_submission_and_released_on_confirmation() {
    let backend = QuotaGate::default();
    let store = SaveStore::with_backend(backend.clone());
    backend.blocked.store(true, Ordering::Relaxed);
    let mut first = None;
    for i in 0..8 {
        backend
            .backend
            .fail_next_commit(MemorySaveFault::Indeterminate)
            .unwrap();
        let Err(SaveError::Indeterminate { operation_id }) =
            store.save(&format!("slot{i}"), &Progress::new(i, 0))
        else {
            panic!("expected a retained write")
        };
        assert_eq!(
            store.pending_operation(&format!("slot{i}")).unwrap(),
            Some((operation_id, SaveRecoveryCause::QuotaExceeded))
        );
        first.get_or_insert(operation_id);
    }
    assert!(matches!(
        store.release_baseline("slot0"),
        Err(SaveError::SlotBusy)
    ));
    assert!(matches!(
        store.save("overflow", &Progress::new(9, 0)),
        Err(SaveError::RecoveryLimit)
    ));
    backend.blocked.store(false, Ordering::Relaxed);
    assert!(matches!(
        store.recover_pending("slot0"),
        Err(SaveError::Indeterminate { .. })
    ));
    assert_eq!(
        store
            .recover_pending("slot0")
            .unwrap()
            .unwrap()
            .operation_id,
        first.unwrap()
    );
    assert_eq!(store.recover_pending("slot0").unwrap(), None);
    store.release_baseline("slot0").unwrap();
    assert_eq!(
        store
            .save("overflow", &Progress::new(9, 0))
            .unwrap()
            .revision
            .revision,
        1
    );
}

fn lost_checkpoint() -> (DesktopSaveSlot<Progress, InspectFault>, SaveOperationId) {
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
    assert!(matches!(
        slot.checkpoint_blocking(Progress::new(4, 2)),
        Err(SaveError::Aborted)
    ));
    let SaveRequestState::Indeterminate {
        operation_id,
        cause: SaveRecoveryCause::Aborted,
        ..
    } = *slot.request_state()
    else {
        panic!("missing pending identity")
    };
    blocked.store(false, Ordering::Relaxed);
    (slot, operation_id)
}

fn assert_delete_rejected(slot: &DesktopSaveSlot<Progress, InspectFault>, id: SaveOperationId) {
    assert_eq!(slot.last_receipt().unwrap().operation_id, id);
    assert_eq!(slot.snapshot(), Some(&Progress::new(4, 2)));
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Rejected(_)
    ));
    assert!(!slot.has_pending_write());
}

#[test]
fn blocking_delete_conflict_survives_checkpoint_confirmation() {
    let (mut slot, id) = lost_checkpoint();
    assert!(matches!(
        slot.delete_blocking(),
        Err(SaveError::Conflict { .. })
    ));
    assert_delete_rejected(&slot, id);
}

#[test]
fn background_delete_conflict_reaches_flush_after_checkpoint_confirmation() {
    let (mut slot, id) = lost_checkpoint();
    slot.delete().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while slot.has_pending_write() {
        slot.poll(Duration::ZERO);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_delete_rejected(&slot, id);
    assert!(matches!(
        block_on(slot.flush()),
        Err(SaveError::Conflict { .. })
    ));
}

#[test]
fn close_rejects_delete_despite_recovered_checkpoint() {
    let (mut slot, id) = lost_checkpoint();
    slot.delete().unwrap();
    let mut app = App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, InspectFault>())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SaveManager<Progress, InspectFault>>()
        .try_insert(slot)
        .unwrap();
    let closing = RuntimeInstance::start(app).unwrap().finish().unwrap_err();
    let slot = closing
        .world()
        .resource::<SaveManager<Progress, InspectFault>>()
        .get("progress")
        .unwrap();
    assert_delete_rejected(slot, id);
    assert_eq!(
        slot.close_outcome(closing.close_evidence()),
        Some(SaveCloseOutcome::Rejected)
    );
    assert!(closing.close_evidence().has_terminal_failure());
}

#[test]
fn full_baseline_table_can_probe_and_recover_existing_operations() {
    let backend = MemorySaveBackend::default();
    let blocked = Arc::new(AtomicBool::new(true));
    let store = SaveStore::with_backend(InspectFault {
        backend: backend.clone(),
        blocked: blocked.clone(),
        inspections: Default::default(),
        abort_load: Default::default(),
    });
    for i in 0..4096 {
        assert!(matches!(
            store.load::<Progress>(&format!("slot{i}")),
            Err(SaveError::NotFound(_))
        ));
    }
    backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    assert!(matches!(
        store.save("slot0", &Progress::new(1, 0)),
        Err(SaveError::Aborted)
    ));
    let (id, cause) = store.pending_operation("slot0").unwrap().unwrap();
    assert_eq!(cause, SaveRecoveryCause::Aborted);
    assert_eq!(store.recover_pending("unknown").unwrap(), None);
    assert_eq!(store.recover_pending("slot1").unwrap(), None);
    blocked.store(false, Ordering::Relaxed);
    assert_eq!(
        store
            .recover_pending("slot0")
            .unwrap()
            .unwrap()
            .operation_id,
        id
    );
    assert_eq!(store.pending_operation("slot0").unwrap(), None);
}

#[test]
fn panic_after_publication_retains_turn_and_reservation_until_confirmed() {
    let backend = QuotaGate::default();
    let store = SaveStore::with_backend(backend.clone());
    backend.panic_after_publish.store(true, Ordering::Relaxed);
    for i in 0..8 {
        let slot = format!("slot{i}");
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || store.save(&slot, &Progress::new(i, 0))
            ))
            .is_err()
        );
        assert!(matches!(
            store.release_baseline(&slot),
            Err(SaveError::SlotBusy)
        ));
    }
    backend.panic_after_publish.store(false, Ordering::Relaxed);
    assert!(matches!(
        store.delete("overflow"),
        Err(SaveError::RecoveryLimit)
    ));
    let (id, _) = store.pending_operation("slot0").unwrap().unwrap();
    let recovered = store.recover_pending("slot0").unwrap().unwrap();
    assert_eq!(recovered.operation_id, id);
    assert_eq!(recovered.revision.revision, 1);
    store.release_baseline("slot0").unwrap();
    store.save("overflow", &Progress::new(9, 0)).unwrap();
}

#[test]
fn pending_identity_survives_typed_observation_failures() {
    use std::io::ErrorKind;
    let backend = QuotaGate::default();
    let store = SaveStore::with_backend(backend.clone());
    backend
        .backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    *backend.inspect_error.lock().unwrap() = Some(SaveError::Aborted);
    assert!(matches!(
        store.save("slot", &Progress::new(2, 1)),
        Err(SaveError::Aborted)
    ));
    let (id, cause) = store.pending_operation("slot").unwrap().unwrap();
    assert_eq!(cause, SaveRecoveryCause::Aborted);
    for (error, cause) in [
        (
            SaveError::Io {
                path: "slot".into(),
                source: ErrorKind::Interrupted.into(),
            },
            SaveRecoveryCause::Io(ErrorKind::Interrupted),
        ),
        (
            SaveError::Backend {
                location: SaveLocation::Slot("slot".into()),
                message: "offline".into(),
            },
            SaveRecoveryCause::Backend,
        ),
        (
            SaveError::PermissionDenied,
            SaveRecoveryCause::PermissionDenied,
        ),
        (
            SaveError::QuotaExceeded {
                required_bytes: None,
                available_bytes: None,
            },
            SaveRecoveryCause::QuotaExceeded,
        ),
        (
            SaveError::Conflict {
                current_revision: None,
            },
            SaveRecoveryCause::Conflict {
                current_revision: None,
            },
        ),
    ] {
        *backend.inspect_error.lock().unwrap() = Some(error);
        let result = store.recover_pending("slot");
        match cause {
            SaveRecoveryCause::Io(_) => assert!(matches!(result, Err(SaveError::Io { .. }))),
            SaveRecoveryCause::Backend => assert!(matches!(result, Err(SaveError::Backend { .. }))),
            _ => assert!(
                matches!(result,Err(SaveError::Indeterminate { operation_id }) if operation_id == id)
            ),
        }
        assert_eq!(store.pending_operation("slot").unwrap(), Some((id, cause)));
    }
    assert_eq!(
        store.recover_pending("slot").unwrap().unwrap().operation_id,
        id
    );
    let mut slot = DesktopSaveSlot::with_store_blocking(config(), store);
    backend
        .backend
        .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
        .unwrap();
    *backend.inspect_error.lock().unwrap() = Some(SaveError::PermissionDenied);
    let Err(SaveError::Indeterminate { operation_id }) =
        slot.checkpoint_blocking(Progress::new(3, 0))
    else {
        panic!("write must remain pending")
    };
    assert!(matches!(slot.status(), SaveSlotStatus::ReadOnly(_)));
    assert!(
        matches!(slot.request_state(),SaveRequestState::Indeterminate { operation_id:id,cause: SaveRecoveryCause::PermissionDenied, .. } if *id == operation_id)
    );
    slot.flush_blocking().unwrap();
}
