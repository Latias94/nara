use nara_reflect::Schema;

use super::{session::Session, *};
use crate::{MemorySaveBackend, MemorySaveFault, SaveOperationId, SaveStore, wire};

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
fn startup_deadline_uses_real_time_and_can_be_disabled() {
    let mut startup = StartupDeadline(Some(Duration::from_millis(500)));
    assert!(!startup.expired(Duration::from_millis(499)));
    assert!(startup.expired(Duration::from_millis(1)));
    assert!(!StartupDeadline(None).expired(Duration::MAX));
}

#[test]
fn save_slot_key_string_traits_share_the_same_validation() {
    use std::collections::BTreeSet;

    let key: SaveSlotKey = "chapter_1".parse().unwrap();
    assert_eq!(key, SaveSlotKey::try_from("chapter_1").unwrap());
    assert_eq!(key.to_string(), "chapter_1");
    assert_eq!(key.as_ref(), "chapter_1");
    assert!(BTreeSet::from([key]).contains("chapter_1"));
    assert!("../save".parse::<SaveSlotKey>().is_err());
    assert!(SaveSlotKey::try_from("../save").is_err());
}

async fn recover_uncertain_and_aborted_writes() {
    let config = config();
    let backend = MemorySaveBackend::default();
    let mut session = Session::new(&config, SaveStore::with_backend(backend.clone()));
    session.advance(|_| unreachable!(), false).await.unwrap();
    for (i, fault) in [
        MemorySaveFault::Indeterminate,
        MemorySaveFault::LoseReceiptAfterCommit,
        MemorySaveFault::Abort,
    ]
    .into_iter()
    .enumerate()
    {
        let number = i as u16 + 1;
        let id = SaveOperationId(u128::from(number));
        let mut ids_requested = 0;
        backend.fail_next_commit(fault).unwrap();
        session.queue(Progress::new(number, 0), false);
        session
            .advance(
                |_| {
                    ids_requested += 1;
                    Ok(id)
                },
                false,
            )
            .await
            .unwrap();
        let receipt = session.view.receipt.unwrap();
        assert_eq!(ids_requested, 1);
        assert_eq!(receipt.operation_id, id);
        assert_eq!(receipt.revision.revision, u64::from(number));
        assert_eq!(
            session.view.snapshot.as_deref(),
            Some(&Progress::new(number, 0))
        );
        assert_eq!(session.view.status, SaveSlotStatus::Ready);
    }
}

async fn recover_newer_revision_and_skip_redundant_write() {
    let config = config();
    let backend = MemorySaveBackend::default();
    let external = SaveStore::with_backend(backend.clone());
    let malformed = wire::encode(
        wire::SaveSchema::of::<Progress>().unwrap(),
        &[],
        Default::default(),
    )
    .unwrap();
    let bad = external
        .import_async(&config.slot, None, SaveOperationId(1), malformed)
        .await
        .unwrap();
    let mut session = Session::new(&config, SaveStore::with_backend(backend));
    session.queue(Progress::new(8, 1), false);
    assert!(matches!(
        session.advance(|_| unreachable!(), false).await,
        Err(SaveError::Decode { .. })
    ));
    assert!(matches!(session.view.status, SaveSlotStatus::Error(_)));
    assert!(matches!(
        session.advance(|_| unreachable!(), false).await,
        Err(SaveError::Quarantined { revision }) if revision == bad.revision
    ));
    assert!(session.view.snapshot.is_none());
    let repaired = external
        .commit_async(
            &config.slot,
            Some(bad.revision),
            SaveOperationId(2),
            &Progress::new(9, 2),
        )
        .await
        .unwrap();
    session
        .advance(|_| Ok(SaveOperationId(3)), false)
        .await
        .unwrap();
    assert_eq!(session.view.status, SaveSlotStatus::Ready);
    assert_eq!(session.view.snapshot.as_deref(), Some(&Progress::new(9, 2)));
    assert_eq!(session.view.receipt, None);
    let saved = external.load_async::<Progress>(&config.slot).await.unwrap();
    assert_eq!(saved.revision, Some(repaired.revision));
    assert_eq!(saved.value, Some(Progress::new(9, 2)));
}

#[cfg(any(unix, windows))]
mod native {
    #[test]
    fn background_read_and_waiting_checkpoint_count_once_even_with_ready_snapshot() {
        let mut slot = DesktopSaveSlot::with_store(
            config(),
            SaveStore::with_backend(MemorySaveBackend::default()),
        );
        // Model a cross-tab refresh: a read task owns the session while the
        // previously verified snapshot is still published as Ready.
        slot.view.status = SaveSlotStatus::Ready;
        slot.view.capabilities = Some(MemorySaveBackend::default().capabilities());
        let mut manager = SaveManager::from_slot(slot).unwrap();
        assert!(!manager.get("progress").unwrap().has_pending_write());
        assert_eq!(manager.readiness().pending_slots, 1);
        assert!(!manager.is_ready("progress"));
        manager.checkpoint("progress", Progress::new(3, 4)).unwrap();
        assert!(manager.get("progress").unwrap().has_pending_write());
        assert_eq!(manager.readiness().pending_slots, 1);
        assert!(!manager.readiness().is_ready());
        manager
            .get_mut("progress")
            .unwrap()
            .flush_blocking()
            .unwrap();
        assert!(manager.readiness().is_ready());
    }

    #[test]
    fn failure_snapshot_includes_rejected_outer_checkpoint() {
        let key = config().slot;
        let mut view = session::SaveView::<Progress>::default();
        let mut worker = session::SaveView {
            status: SaveSlotStatus::ReadOnly("denied".into()),
            request_state: SaveRequestState::Idle,
            ..Default::default()
        };
        view.publish(&key, &mut worker, true);
        let expected = SaveRequestState::Rejected("denied".into());
        assert_eq!(view.request_state, expected);
        assert!(
            matches!(view.events.pop_front(), Some(SaveLifecycleEvent::Failed(_, failure)) if failure.request_state == expected)
        );
    }

    #[test]
    fn latest_unconsumed_failure_survives_bounded_history() {
        let mut view = session::SaveView::<Progress>::default();
        let key = config().slot;
        for reason in ["first", "latest"] {
            view.transition(&key, SaveSlotStatus::Error(reason.into()));
            view.transition(&key, SaveSlotStatus::Ready);
            for _ in 0..512 {
                view.emit(SaveLifecycleEvent::Ready(key.clone()));
            }
        }
        assert_eq!(view.events.len(), 256);
        assert!(
            matches!(view.events.front(), Some(SaveLifecycleEvent::Failed(_, failure)) if failure.status == SaveSlotStatus::Error("latest".into()))
        );
    }

    #[test]
    fn removing_a_dynamic_slot_transfers_pending_io_and_events() {
        let slot = DesktopSaveSlot::with_store_blocking(
            config(),
            SaveStore::with_backend(MemorySaveBackend::default()),
        );
        let mut manager = SaveManager::from_slot(slot).unwrap();
        manager.checkpoint("progress", Progress::new(1, 2)).unwrap();
        let mut removed = manager.remove("progress").unwrap();
        assert!(removed.had_pending_write);
        assert!(manager.remove("progress").is_none());
        assert_eq!(manager.iter().len(), 0);
        assert_eq!(
            manager.readiness().persistence,
            SavePersistence::Unavailable
        );
        assert_eq!(manager.drain_events().count(), 0);
        // Stopping after one event leaves the rest available on the returned slot.
        removed.slot.flush_blocking().unwrap();
        assert!(matches!(
            removed.slot.drain_events().next(),
            Some(SaveLifecycleEvent::Ready(_))
        ));
        assert!(matches!(
            removed.slot.drain_events().collect::<Vec<_>>().as_slice(),
            [
                SaveLifecycleEvent::Committed(..),
                SaveLifecycleEvent::Ready(_)
            ]
        ));
        assert_eq!(removed.slot.drain_events().count(), 0);
    }

    #[test]
    fn readiness_and_events_follow_registration_writes_failure_and_retry() {
        let mut manager = SaveManager::<Progress, MemorySaveBackend>::default();
        assert_eq!(
            manager.readiness().persistence,
            SavePersistence::Unavailable
        );
        let backend = MemorySaveBackend::default();
        for name in ["one", "two"] {
            let config = SaveManagerConfig::for_app("test", name).unwrap();
            manager
                .try_insert(DesktopSaveSlot::with_store(
                    config,
                    SaveStore::with_backend(backend.clone()),
                ))
                .unwrap();
        }
        assert_eq!(manager.readiness().pending_slots, 2);
        for name in ["one", "two"] {
            manager.get_mut(name).unwrap().flush_blocking().unwrap();
        }
        assert!(manager.readiness().is_ready());
        assert_eq!(
            manager.readiness().persistence,
            SavePersistence::SessionOnly
        );
        assert_eq!(manager.drain_events().count(), 2);
        backend
            .fail_next_commit(MemorySaveFault::QuotaExceeded)
            .unwrap();
        manager.checkpoint("one", Progress::new(1, 0)).unwrap();
        assert_eq!(manager.readiness().pending_slots, 1);
        assert!(matches!(
            manager.get_mut("one").unwrap().flush_blocking(),
            Err(SaveError::QuotaExceeded)
        ));
        assert_eq!(manager.readiness().failed_slots, 1);
        assert!(manager.readiness().has_failures());
        assert!(!manager.readiness().is_ready());
        assert_eq!(manager.readiness().persistence, SavePersistence::ReadOnly);
        assert!(
            matches!(manager.drain_events().collect::<Vec<_>>().as_slice(),
            [SaveLifecycleEvent::Failed(key, SaveFailure{status: SaveSlotStatus::ReadOnly(_), request_state: SaveRequestState::Rejected(_)})]
            if key.as_str() == "one")
        );
        manager
            .get_mut("one")
            .unwrap()
            .checkpoint_blocking(Progress::new(2, 0))
            .unwrap();
        assert!(manager.readiness().is_ready());
        assert!(matches!(
            manager.drain_events().collect::<Vec<_>>().as_slice(),
            [
                SaveLifecycleEvent::Committed(..),
                SaveLifecycleEvent::Recovered(_),
                SaveLifecycleEvent::Ready(_)
            ]
        ));
        manager.poll(Duration::ZERO);
        assert_eq!(manager.drain_events().count(), 0);
    }

    #[test]
    fn managed_slot_migrates_a_matching_same_version_hash_once() {
        #[derive(Schema)]
        #[schema(crate = "nara_reflect", id = "test.ManagedProgress", version = 1)]
        struct Original {
            level: u16,
        }

        block_on(async {
            let config = config().with_migration(|old: Original| Ok(Progress::new(old.level, 0)));
            let store = SaveStore::with_backend(MemorySaveBackend::default());
            store
                .commit_async(
                    &config.slot,
                    None,
                    SaveOperationId(1),
                    &Original { level: 3 },
                )
                .await
                .unwrap();
            let mut session = Session::new(&config, store);
            session
                .advance(|_| Ok(SaveOperationId(2)), false)
                .await
                .unwrap();
            assert_eq!(session.view.snapshot.as_deref(), Some(&Progress::new(3, 0)));
            assert_eq!(session.view.receipt.unwrap().revision.revision, 2);
            assert_eq!(
                session.view.request_state,
                SaveRequestState::Committed(session.view.receipt.unwrap())
            );
            session.advance(|_| unreachable!(), true).await.unwrap();
            assert!(matches!(session.view.events.make_contiguous(),
                [SaveLifecycleEvent::Migrated(_), SaveLifecycleEvent::Committed(_, revision)] if revision.revision == 2));
        });
    }

    #[test]
    fn a_fresh_id_collision_cannot_confirm_an_old_payload() {
        block_on(async {
            let config = config();
            let backend = MemorySaveBackend::default();
            let remote = SaveStore::with_backend(backend.clone());
            remote
                .commit_async(&config.slot, None, SaveOperationId(1), &Progress::new(1, 0))
                .await
                .unwrap();
            let mut session = Session::new(&config, SaveStore::with_backend(backend));
            session.advance(|_| unreachable!(), false).await.unwrap();
            session.queue(Progress::new(2, 0), false);
            let mut next = 0;
            session
                .advance(
                    |_| {
                        next += 1;
                        Ok(SaveOperationId(next))
                    },
                    false,
                )
                .await
                .unwrap();
            assert_eq!(next, 2);
            assert_eq!(
                remote
                    .load_async::<Progress>(&config.slot)
                    .await
                    .unwrap()
                    .value,
                Some(Progress::new(2, 0))
            );
        });
    }

    #[test]
    fn explicit_memory_store_verifies_before_returning() {
        let backend = MemorySaveBackend::default();
        let open = |limits| {
            SaveManager::<Progress>::open_with_store(
                SaveStore::with_backend(backend.clone()),
                limits,
            )
        };
        let mut first = open(Default::default()).unwrap();
        assert!(first.is_ready("default"));
        assert_eq!(first.get("default").unwrap().namespace(), "");
        let other = DesktopSaveSlot::with_store_blocking(
            config(),
            SaveStore::with_backend(MemorySaveBackend::default()),
        );
        assert!(matches!(
            first.try_insert(other),
            Err(SaveError::WrongNamespace { .. })
        ));
        let value = Progress::new(8, 13);
        first
            .get_mut("default")
            .unwrap()
            .checkpoint_blocking(value.clone())
            .unwrap();
        assert!(matches!(
            open(crate::SaveLimits::new(1, 8).unwrap()),
            Err(SaveError::PayloadTooLarge(_))
        ));
        assert_eq!(
            open(Default::default()).unwrap().snapshot("default"),
            Some(&value)
        );
    }

    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use nara_app::tasks::block_on;
    use nara_ecs::World;
    use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, TypeSchema};

    use super::*;
    use crate::{
        LoadedSaveSlot, SaveBackend, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest,
        SaveFuture,
    };

    #[derive(Clone, Debug, PartialEq, Schema)]
    #[schema(crate = "nara_reflect", id = "test.ManagedProgress", version = 2)]
    struct ProgressV2 {
        level: u16,
        discoveries: u16,
        intro_complete: bool,
    }

    #[test]
    fn damaged_primary_migrates_backup_even_after_losing_the_commit_receipt() {
        struct MigrationStore {
            backend: crate::FileSaveBackend,
            lose_receipt: bool,
        }

        impl SaveBackend for MigrationStore {
            fn capabilities(&self) -> SaveCapabilities {
                self.backend.capabilities()
            }

            fn load_slot<'a>(
                &'a self,
                key: &'a SaveSlotKey,
            ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
                self.backend.load_slot(key)
            }

            fn commit(
                &self,
                request: SaveCommitRequest,
            ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
                Box::pin(async move {
                    let receipt = self.backend.commit(request).await?;
                    if self.lose_receipt {
                        return Err(SaveError::Indeterminate {
                            operation_id: receipt.operation_id,
                        });
                    }
                    Ok(receipt)
                })
            }

            fn inspect_operation<'a>(
                &'a self,
                key: &'a SaveSlotKey,
                id: SaveOperationId,
            ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
                self.backend.inspect_operation(key, id)
            }
        }

        for lose_receipt in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let old = config();
            let key = old.slot;
            let store = SaveStore::in_dir(dir.path());
            store.save(key.as_str(), &Progress::new(2, 1)).unwrap();
            let latest = Progress::new(5, 1);
            store.save(key.as_str(), &latest).unwrap();
            let path = store.backend().path(&key, ".slot.nsav");
            let mut bytes = std::fs::read(&path).unwrap();
            let primary = SaveStore::<MemorySaveBackend>::encode_snapshot(&latest).unwrap();
            let start = bytes
                .windows(primary.len())
                .position(|copy| copy == primary)
                .unwrap();
            bytes[start + wire::HEADER_BYTES] ^= 1;
            std::fs::write(path, bytes).unwrap();

            let config = SaveManagerConfig::with_namespace(old.namespace, key.clone())
                .with_migration(|old: Progress| {
                    Ok(ProgressV2 {
                        level: old.level,
                        discoveries: old.discoveries,
                        intro_complete: true,
                    })
                });
            let backend = MigrationStore {
                backend: crate::FileSaveBackend::in_dir(dir.path()),
                lose_receipt,
            };
            let mut slot =
                DesktopSaveSlot::try_with_store_blocking(config, SaveStore::with_backend(backend))
                    .unwrap();
            assert_eq!(slot.snapshot().unwrap().level, 2);
            let receipt = slot.last_receipt().unwrap();
            assert_eq!(slot.request_state(), &SaveRequestState::Committed(receipt));
            assert_eq!(
                slot.drain_events().collect::<Vec<_>>(),
                [
                    SaveLifecycleEvent::Recovered(key.clone()),
                    SaveLifecycleEvent::Migrated(key.clone()),
                    SaveLifecycleEvent::Committed(key.clone(), receipt.revision),
                    SaveLifecycleEvent::Ready(key),
                ]
            );
        }
    }

    #[test]
    fn future_schema_stays_quarantined_without_repeated_failure_events() {
        let backend = MemorySaveBackend::default();
        let store = SaveStore::with_backend(backend.clone());
        let newer = ProgressV2 {
            level: 5,
            discoveries: 9,
            intro_complete: true,
        };
        let config = config().with_migration(|_: Progress| panic!("future schema"));
        let key = config.slot.clone();
        block_on(store.commit_async(&key, None, SaveOperationId(1), &newer)).unwrap();
        let mut manager = SaveManager::default();
        manager
            .try_insert(DesktopSaveSlot::with_store_blocking(
                config,
                SaveStore::with_backend(backend),
            ))
            .unwrap();
        assert_eq!(
            manager.readiness().persistence,
            SavePersistence::Unavailable
        );
        assert!(matches!(
            manager.drain_events().collect::<Vec<_>>().as_slice(),
            [SaveLifecycleEvent::Failed(
                _,
                SaveFailure {
                    status: SaveSlotStatus::Error(_),
                    ..
                }
            )]
        ));
        let slot = manager.get_mut(key.as_str()).unwrap();
        assert!(matches!(
            slot.checkpoint_blocking(Progress::new(0, 0)),
            Err(SaveError::Quarantined { .. })
        ));
        assert_eq!(manager.drain_events().count(), 0);
        assert_eq!(
            block_on(store.load_async::<ProgressV2>(&key))
                .unwrap()
                .value,
            Some(newer)
        );
    }

    #[test]
    fn tightened_collection_budget_quarantines_newer_revision() {
        #[derive(Clone, Debug, PartialEq, Schema)]
        #[schema(crate = "nara_reflect", id = "test.Queue", version = 1, transparent)]
        struct Queue(Vec<u8>);
        let initial = config();
        let config = SaveManagerConfig::<Queue>::with_namespace(initial.namespace, initial.slot)
            .with_limits(crate::SaveLimits::new(128, 1).unwrap());
        let backend = MemorySaveBackend::default();
        let writer = SaveStore::with_backend(backend.clone());
        let slot = config.slot.as_str();
        writer.save(slot, &Queue(vec![1])).unwrap();
        let newer = Queue(vec![1, 2]);
        let second = writer.save(slot, &newer).unwrap();
        let mut session = Session::new(&config, SaveStore::with_backend(backend));
        assert!(matches!(
            block_on(session.advance(|_| unreachable!(), false)),
            Err(SaveError::ElementBudgetExceeded { .. })
        ));
        assert!(session.view.snapshot.is_none());
        session.queue(Queue(vec![3]), false);
        assert!(
            matches!(block_on(session.advance(|_| unreachable!(), true)), Err(SaveError::Quarantined { revision }) if revision == second.revision)
        );
        assert_eq!(writer.load::<Queue>(slot).unwrap(), newer);
    }

    #[test]
    fn managed_session_applies_slot_limits_before_publication() {
        let config = config().with_limits(crate::SaveLimits::new(1, 10).unwrap());
        let backend = MemorySaveBackend::default();
        let mut session = Session::new(&config, SaveStore::with_backend(backend.clone()));
        block_on(session.advance(|_| unreachable!(), false)).unwrap();
        session.queue(Progress::new(1, 1), false);
        assert!(matches!(
            block_on(session.advance(|_| Ok(SaveOperationId(1)), false)),
            Err(SaveError::PayloadTooLarge(2))
        ));
        assert!(
            block_on(SaveStore::with_backend(backend).load_async::<Progress>(&config.slot))
                .unwrap()
                .value
                .is_none()
        );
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
    fn session_builds_metadata_once_for_loads_commits_and_backup_validation() {
        static BUILDS: AtomicUsize = AtomicUsize::new(0);

        #[derive(Clone)]
        struct Counted(Progress);

        impl Schema for Counted {
            const COMPONENT_ID: &'static str = Progress::COMPONENT_ID;

            fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
                BUILDS.fetch_add(1, Ordering::Relaxed);
                Progress::type_schema()
            }

            fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
                Progress::decode_component(value).map(Self)
            }

            fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
                self.0.encode_component()
            }

            fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
                Progress::decode_postcard(bytes).map(Self)
            }

            fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
                self.0.encode_postcard()
            }
        }

        block_on(async {
            let initial = config();
            let config =
                SaveManagerConfig::<Counted>::with_namespace(initial.namespace, initial.slot);
            let backend = MemorySaveBackend::default();
            let store = SaveStore::with_backend(backend.clone());
            store
                .commit_async(&config.slot, None, SaveOperationId(1), &Progress::new(1, 0))
                .await
                .unwrap();
            let mut session = Session::new(&config, SaveStore::with_backend(backend.clone()));
            session.advance(|_| unreachable!(), false).await.unwrap();
            assert_eq!(
                session.view.snapshot.as_deref().unwrap().0,
                Progress::new(1, 0)
            );
            for level in 2..=3 {
                let previous = store.export_async(&config.slot).await.unwrap().unwrap();
                session.queue(Counted(Progress::new(level, 0)), false);
                session
                    .advance(|_| Ok(SaveOperationId(level.into())), true)
                    .await
                    .unwrap();
                let raw = backend.load_slot(&config.slot).await.unwrap().unwrap();
                assert_eq!(raw.backup(), Some(previous.as_slice()));
            }
            session.advance(|_| unreachable!(), true).await.unwrap();
            assert_eq!(
                session.view.snapshot.as_deref().unwrap().0,
                Progress::new(3, 0)
            );
            assert_eq!(BUILDS.load(Ordering::Relaxed), 1);
        });
    }

    #[test]
    fn plugin_manages_named_slots_and_migrates_only_the_older_one() {
        let directory = tempfile::tempdir().unwrap();
        let store = SaveStore::in_dir(directory.path());
        let old = config();
        store.save(old.slot.as_str(), &Progress::new(3, 2)).unwrap();
        let archived = block_on(store.backend().load_slot(&old.slot))
            .unwrap()
            .unwrap();

        let mut app = App::new();
        app.add_plugin(SavePlugin::default().with_slots::<ProgressV2>())
            .unwrap();
        let mut manager = app
            .world_mut()
            .unwrap()
            .resource_mut::<SaveManager<ProgressV2>>();
        let current = SaveManagerConfig::with_namespace(old.namespace.clone(), old.slot.clone())
            .with_migration(|old: Progress| {
                Ok(ProgressV2 {
                    level: old.level,
                    discoveries: old.discoveries,
                    intro_complete: true,
                })
            });
        let other_key = SaveSlotKey::new("slot_two").unwrap();
        let other = SaveManagerConfig::with_namespace(old.namespace.clone(), other_key.clone());
        manager
            .try_insert(ManagedSaveSlot::with_store_blocking(
                current,
                SaveStore::in_dir(directory.path()),
            ))
            .unwrap();
        manager
            .try_insert(ManagedSaveSlot::with_store_blocking(
                other,
                SaveStore::in_dir(directory.path()),
            ))
            .unwrap();
        let migrated = ProgressV2 {
            level: 3,
            discoveries: 2,
            intro_complete: true,
        };
        let slot = manager.get(old.slot.as_str()).unwrap();
        assert_eq!(slot.snapshot(), Some(&migrated));
        let revision = slot.last_receipt().unwrap().revision;
        assert_eq!(revision.revision, 2);
        assert!(manager.is_ready(old.slot.as_str()));
        assert_eq!(
            manager.drain_events().collect::<Vec<_>>(),
            [
                SaveLifecycleEvent::Migrated(old.slot.clone()),
                SaveLifecycleEvent::Committed(old.slot.clone(), revision),
                SaveLifecycleEvent::Ready(old.slot.clone()),
                SaveLifecycleEvent::Ready(other_key.clone()),
            ]
        );
        assert_eq!(
            manager.status(other_key.as_str()),
            Some(&SaveSlotStatus::Ready)
        );
        assert_eq!(
            manager.slot_names().collect::<Vec<_>>(),
            [old.slot.as_str(), other_key.as_str()]
        );
        assert_eq!(manager.iter().len(), 2);
        assert!(matches!(
            manager.checkpoint("missing", migrated.clone()),
            Err(SaveError::NotFound(_))
        ));
        let persisted = block_on(store.backend().load_slot(&old.slot))
            .unwrap()
            .unwrap();
        assert_eq!(persisted.backup(), archived.primary());
        assert_eq!(
            persisted.decode::<ProgressV2>().unwrap().value,
            Some(migrated.clone())
        );

        manager
            .checkpoint(other_key.as_str(), migrated.clone())
            .unwrap();
        manager
            .get_mut(other_key.as_str())
            .unwrap()
            .flush_blocking()
            .unwrap();
        let slot = manager.get_mut(old.slot.as_str()).unwrap();
        slot.delete_blocking().unwrap();
        assert!(slot.snapshot().is_none());
        assert!(
            block_on(store.backend().load_slot(&old.slot))
                .unwrap()
                .unwrap()
                .is_tombstone()
        );
        assert_eq!(manager.snapshot(other_key.as_str()), Some(&migrated));
        app.update_with_delta(Duration::from_secs(1)).unwrap();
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
    fn replacing_a_checkpoint_after_a_conflict_keeps_the_remote_merge() {
        block_on(async {
            let config = config();
            let backend = MemorySaveBackend::default();
            let mut session = Session::new(&config, SaveStore::with_backend(backend.clone()));
            session.advance(|_| unreachable!(), false).await.unwrap();
            let remote = SaveStore::with_backend(backend.clone());
            remote
                .commit_async(&config.slot, None, SaveOperationId(1), &Progress::new(1, 9))
                .await
                .unwrap();

            session.queue(Progress::new(4, 0), false);
            let mut operation = 1;
            assert!(matches!(
                session
                    .advance(
                        |backend| {
                            operation += 1;
                            if operation == 3 {
                                backend.fail_next_commit(MemorySaveFault::QuotaExceeded)?;
                            }
                            Ok(SaveOperationId(operation))
                        },
                        false
                    )
                    .await,
                Err(SaveError::QuotaExceeded)
            ));
            assert_eq!(session.view.snapshot.as_deref(), Some(&Progress::new(1, 9)));

            session.queue(Progress::new(5, 0), false);
            session
                .advance(|_| Ok(SaveOperationId(4)), false)
                .await
                .unwrap();
            assert_eq!(
                remote
                    .load_async::<Progress>(&config.slot)
                    .await
                    .unwrap()
                    .value,
                Some(Progress::new(5, 9))
            );
        });
    }

    #[test]
    fn replays_unpublished_indeterminate_requests_and_retries_transient_aborts() {
        block_on(recover_uncertain_and_aborted_writes());
    }

    #[test]
    fn quarantines_a_bad_revision_until_a_replacement_arrives() {
        block_on(recover_newer_revision_and_skip_redundant_write());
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

    #[test]
    fn dedup_and_quarantine_recheck_the_primary_at_the_same_revision() {
        let dir = tempfile::tempdir().unwrap();
        let config = config();
        let store = SaveStore::in_dir(dir.path());
        let slot_path = store.backend().path(&config.slot, ".slot.nsav");
        let value = Progress::new(5, 1);
        let receipt = store.save(config.slot.as_str(), &value).unwrap();
        let mut slot = DesktopSaveSlot::with_store_blocking(config, SaveStore::in_dir(dir.path()));
        assert_eq!(slot.snapshot(), Some(&value));

        let original = std::fs::read(&slot_path).unwrap();
        let copy = SaveStore::<MemorySaveBackend>::encode_snapshot(&value).unwrap();
        let primary = original
            .windows(copy.len())
            .position(|bytes| bytes == copy)
            .unwrap();
        let mut damaged = original.clone();
        damaged[primary + wire::HEADER_BYTES] ^= 1;
        std::fs::write(&slot_path, damaged).unwrap();
        assert!(matches!(
            slot.checkpoint_blocking(value.clone()),
            Err(SaveError::Corrupt { .. })
        ));
        assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));

        std::fs::write(&slot_path, original).unwrap();
        slot.poll(RETRY_INTERVAL);
        slot.flush_blocking().unwrap();
        assert_eq!(slot.status(), &SaveSlotStatus::Ready);
        assert_eq!(slot.snapshot(), Some(&value));
        assert_eq!(slot.last_receipt(), None);
        assert_eq!(
            store
                .load_with_backup::<Progress>("progress")
                .unwrap()
                .revision,
            Some(receipt.revision)
        );
    }

    struct InspectFault {
        backend: MemorySaveBackend,
        blocked: Arc<AtomicBool>,
    }

    impl SaveBackend for InspectFault {
        fn capabilities(&self) -> SaveCapabilities {
            self.backend.capabilities()
        }

        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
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
        slot.poll(RETRY_INTERVAL);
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
        slot.poll(RETRY_INTERVAL);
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
    fn save_manager_rejects_cross_project_same_slot() {
        reject_foreign_namespace("progress");
    }

    #[test]
    fn save_manager_rejects_cross_project_different_slot() {
        reject_foreign_namespace("other_slot");
    }

    fn reject_foreign_namespace(foreign_slot: &str) {
        let dir = tempfile::tempdir().unwrap();
        let first = config();
        let second_project: DocumentId = "5a0dc93e-8d9d-4c8d-b2d1-93c8a1f05f11".parse().unwrap();
        let mut manager = SaveManager::<Progress>::default();
        manager
            .try_insert(ManagedSaveSlot::with_store(
                first.clone(),
                SaveStore::in_dir(dir.path()),
            ))
            .unwrap();
        let conflicting =
            SaveManagerConfig::new(second_project, SaveSlotKey::new(foreign_slot).unwrap());
        let make_slot =
            || ManagedSaveSlot::with_store(conflicting.clone(), SaveStore::in_dir(dir.path()));
        assert!(
            matches!(manager.open(conflicting.clone()), Err(SaveError::WrongNamespace { expected, actual })
            if expected == first.namespace() && actual == second_project.to_string())
        );
        assert!(matches!(
            manager.try_insert(make_slot()),
            Err(SaveError::WrongNamespace { .. })
        ));
        assert!(matches!(
            manager.replace(make_slot()),
            Err(SaveError::WrongNamespace { .. })
        ));
        assert_eq!(manager.slots.len(), 1);
        assert_eq!(
            manager.get("progress").unwrap().namespace(),
            first.namespace()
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
        app.step_fixed(RETRY_INTERVAL).unwrap();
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
        for _ in 0..200 {
            slot.poll(Duration::from_millis(16));
            if matches!(slot.request_state(), SaveRequestState::Committed(_)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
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
        let mut slot =
            DesktopSaveSlot::with_store(config(), SaveStore::with_backend(backend.clone()));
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
        let mut slot = DesktopSaveSlot::with_store_blocking(
            config(),
            SaveStore::with_backend(backend.clone()),
        );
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
        let mut slot = DesktopSaveSlot::with_store_blocking(
            config(),
            SaveStore::with_backend(backend.clone()),
        );
        backend
            .fail_next_commit(MemorySaveFault::QuotaExceeded)
            .unwrap();
        assert!(matches!(
            slot.checkpoint_blocking(Progress::new(2, 1)),
            Err(SaveError::QuotaExceeded)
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
    }

    #[test]
    fn independent_modules_register_each_schema_once() {
        use nara_ecs::bevy_ecs::schedule::Schedules;

        let mut app = App::new();
        let name = format!("test-{}", SaveOperationId::generate().unwrap().0);
        let progress = SaveManagerConfig::<Progress>::for_app(&name, "progress").unwrap();
        app.register_save_slot(progress.clone()).unwrap();
        app.register_save_slot(progress).unwrap();
        app.register_save_slot(SaveManagerConfig::<ProgressV2>::for_app(&name, "second").unwrap())
            .unwrap();
        app.add_plugin(SavePlugin::default().with_slots::<Progress>())
            .unwrap();
        let world = app.world();
        let schedule = world
            .resource::<Schedules>()
            .get(CoreStage::TaskUpdate)
            .unwrap();
        assert_eq!(schedule.systems_len(), 2);
        assert_eq!(world.resource::<SaveManager<Progress>>().slots.len(), 1);
        assert!(
            world
                .resource::<SaveManager<ProgressV2>>()
                .get("second")
                .is_some()
        );
    }

    #[test]
    fn portable_app_names_select_a_validated_desktop_directory() {
        let config = SaveManagerConfig::<Progress>::for_app("My-Game", "slot1").unwrap();
        assert_eq!(config.namespace(), "my-game");
        assert_eq!(config.slot.as_str(), "slot1");
        let store = SaveStore::for_app(config.namespace()).unwrap();
        assert!(
            store
                .backend()
                .app_directory
                .as_ref()
                .unwrap()
                .ends_with("my-game")
        );
        assert!(matches!(
            SaveManagerConfig::<Progress>::for_app("../game", "slot1"),
            Err(SaveError::InvalidAppId(_))
        ));
        assert!(matches!(
            SaveManagerConfig::<Progress>::for_app("my-game", "CON"),
            Err(SaveError::InvalidSlot(_))
        ));
    }
}

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
mod browser;
