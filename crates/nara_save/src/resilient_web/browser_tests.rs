use nara_reflect::Schema;
use web_sys::js_sys::{Promise, futures::JsFuture};
use web_sys::wasm_bindgen::prelude::wasm_bindgen;

use super::*;
use crate::{
    ResilientWebSaveBackend, SaveMutation, WebSaveBackendKind, WebSaveInstallError, WebSaveStatus,
    install_web_save_backend,
};
use nara_app::App;

#[derive(Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "test.WebSaveProgress", version = 1)]
struct Progress {
    checkpoint: u16,
}

const ROLE: &str = "campaign";
const CHECKPOINT: u16 = 42;

#[wasm_bindgen(
    wasm_bindgen = web_sys::wasm_bindgen,
    js_sys = web_sys::js_sys,
    inline_js = r#"
export function denyProbeWrite(name, error) {
    const write = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function (value, key) {
        if (this.transaction.db.name === name && key === "@probe") {
            throw new DOMException("Injected save probe failure", error);
        }
        return write.apply(this, arguments);
    };
    return () => { IDBObjectStore.prototype.put = write; };
}

export function nextSlotWrite(name) {
    return new Promise(resolve => {
        const write = IDBObjectStore.prototype.put;
        IDBObjectStore.prototype.put = function(value, key) {
            const request = write.apply(this, arguments);
            if (this.transaction.db.name === name && key !== "@probe" && key !== "@incarnation") {
                IDBObjectStore.prototype.put = write;
                resolve();
            }
            return request;
        };
    });
}
export function denySlotWrite(name, error) {
    const write = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function (value, key) {
        if (this.transaction.db.name === name && key !== "@probe") {
            throw new DOMException("Injected live write failure", error);
        }
        return write.apply(this, arguments);
    };
    return () => { IDBObjectStore.prototype.put = write; };
}

export function reportBlockedOpen(name) {
    const open = IDBFactory.prototype.open;
    IDBFactory.prototype.open = function (database, version) {
        const request = open.call(this, database, version);
        if (database === name) {
            queueMicrotask(() => request.dispatchEvent(new Event("blocked")));
        }
        return request;
    };
    return () => { IDBFactory.prototype.open = open; };
}

export function deleteTestDatabase(name) {
    return new Promise((resolve, reject) => {
        const request = indexedDB.deleteDatabase(name);
        request.onsuccess = () => resolve();
        request.onerror = () => reject(request.error);
        request.onblocked = () => reject(new Error("Test database still has an open connection"));
    });
}
"#
)]
extern "C" {
    #[wasm_bindgen(js_name = denyProbeWrite)]
    pub(crate) fn deny_probe_write(database: &str, exception: &str) -> Function;
    #[wasm_bindgen(js_name = denySlotWrite)]
    fn deny_slot_write(database: &str, error: &str) -> Function;
    #[wasm_bindgen(js_name = nextSlotWrite)]
    pub(crate) fn next_slot_write(database: &str) -> Promise;
    #[wasm_bindgen(js_name = reportBlockedOpen)]
    fn report_blocked_open(database: &str) -> Function;
    #[wasm_bindgen(js_name = deleteTestDatabase)]
    fn delete_test_database(database: &str) -> Promise;
}

pub(crate) fn block_open(backend: &IndexedDbSaveBackend) -> Function {
    report_blocked_open(&backend.database)
}

async fn chain_commit_keeps_embedded_source(database: &IndexedDbSaveBackend) {
    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "test.WebSaveProgress", version = 2)]
    struct Current {
        checkpoint: u16,
    }

    let key = SaveSlotKey::new("chain").unwrap();
    let store = crate::SaveStore::with_backend(database.clone());
    store
        .commit_async(
            &key,
            None,
            database.new_operation_id().unwrap(),
            &Progress {
                checkpoint: CHECKPOINT,
            },
        )
        .await
        .unwrap();
    let original = database.load_slot(&key).await.unwrap().unwrap();
    let mut chain = crate::SaveMigrationChain::new();
    chain
        .register(crate::SaveMigrationStep::new(1, 2, Ok))
        .unwrap();
    let receipt = store
        .commit_with_chain_async::<Current>(&key, database.new_operation_id().unwrap(), &chain)
        .await
        .unwrap()
        .unwrap();
    let current = database.load_slot(&key).await.unwrap().unwrap();
    assert_eq!(current.revision, receipt.revision);
    assert_eq!(current.backup(), original.primary());
    assert_eq!(
        current
            .decode::<Current>()
            .unwrap()
            .value
            .unwrap()
            .checkpoint,
        CHECKPOINT
    );
}

/// Build the nara_save lib test artifact for wasm32 with web-save, generate web bindings,
/// and await this export from a browser page. All writes use a dedicated test database.
#[wasm_bindgen(
    wasm_bindgen = web_sys::wasm_bindgen,
    js_sys = web_sys::js_sys,
    wasm_bindgen_futures = web_sys::js_sys::futures
)]
pub async fn run_indexed_db_browser_tests() {
    let random = random_bytes(&SaveLocation::Slot("test project ID".into())).unwrap();
    let project = format!("{:032x}", u128::from_le_bytes(random) | 1)
        .parse::<DocumentId>()
        .unwrap();
    let indexed_db = IndexedDbSaveBackend::new(project, ROLE).unwrap();
    chain_commit_keeps_embedded_source(&indexed_db).await;
    let key = SaveSlotKey::new("progress").unwrap();
    let mut backend = ResilientWebSaveBackend::open(project, ROLE).await.unwrap();
    let mut receipt = backend
        .commit(
            SaveCommitRequest::put(
                key.clone(),
                None,
                backend.new_operation_id().unwrap(),
                &Progress {
                    checkpoint: CHECKPOINT,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

    #[derive(Schema)]
    #[schema(
        crate = "nara_reflect",
        id = "test.WebChapters",
        version = 1,
        transparent
    )]
    struct Chapters(Vec<u8>);
    let mut tight = indexed_db.clone();
    tight.set_limits(crate::SaveLimits::new(128, 1).unwrap());
    let request = SaveCommitRequest::put(
        key.clone(),
        Some(receipt.revision),
        tight.new_operation_id().unwrap(),
        &Chapters(vec![1, 2]),
    )
    .unwrap();
    assert!(matches!(
        indexed_db
            .commit_notifying(
                request,
                Some(Box::new(|| panic!("unexpected IndexedDB publication")))
            )
            .await,
        Err(SaveError::ElementBudgetExceeded { .. })
    ));
    tight.set_limits(Default::default());
    assert_progress(&indexed_db.load_slot(&key).await.unwrap().unwrap(), receipt);
    for mut writer in [
        backend.clone(),
        ResilientWebSaveBackend::memory_fallback(SaveError::PermissionDenied),
    ] {
        let sibling = writer.clone();
        writer.set_limits(crate::SaveLimits::new(128, 1).unwrap());
        let request = SaveCommitRequest::put(
            key.clone(),
            None,
            sibling.new_operation_id().unwrap(),
            &Chapters(vec![1, 2]),
        )
        .unwrap();
        assert!(matches!(
            sibling.commit(request).await,
            Err(SaveError::ElementBudgetExceeded { .. })
        ));
        writer.set_limits(Default::default());
    }
    let restore = deny_probe_write(&indexed_db.database, "QuotaExceededError");
    let mut retry = indexed_db.clone().probe().await.unwrap();
    restore.call0(&JsValue::UNDEFINED).unwrap();
    assert!(!indexed_db.capabilities().writable);
    retry.retry_access().await.unwrap();
    assert!(indexed_db.capabilities().writable);
    assert!(indexed_db.write_unavailable_reason().is_none());

    for exception in ["ReadOnlyError", "QuotaExceededError"] {
        let restore = deny_probe_write(&indexed_db.database, exception);
        let opened = ResilientWebSaveBackend::open(project, ROLE).await;
        restore.call0(&JsValue::UNDEFINED).unwrap();
        let read_only = opened.unwrap();
        assert_eq!(read_only.kind(), WebSaveBackendKind::IndexedDb);
        assert!(read_only.fallback_reason().is_none());
        assert!(!read_only.capabilities().writable);
        let mut manager = crate::SaveManager::<Progress>::open_named_with_store(
            crate::SaveStore::with_backend(read_only.clone()),
            key.as_str(),
            Default::default(),
        )
        .await
        .unwrap();
        let config = crate::manager::SaveManagerConfig::<Progress>::new(project, key.clone());
        let fallback = ResilientWebSaveBackend::memory_fallback(SaveError::PermissionDenied);
        assert!(matches!(
            manager.open_with_backend(config.clone().with_role("settings"), fallback),
            Err(SaveError::WrongSlotRole { expected, actual, .. })
                if expected == ROLE && actual == "settings"
        ));
        assert!(matches!(
            manager.open_with_backend(config.clone(), read_only.clone()),
            Err(SaveError::WrongSlotRole { .. })
        ));
        let slot = manager.get(key.as_str()).unwrap();
        assert_eq!(slot.namespace(), project.to_string());
        assert_eq!(slot.role(), ROLE);
        assert_eq!(
            slot.status(),
            &crate::prelude::SaveSlotStatus::ReadOnly(
                read_only.write_unavailable_reason().unwrap().to_string()
            )
        );
        assert_eq!(slot.snapshot().unwrap().checkpoint, CHECKPOINT);
        let mut standard =
            crate::manager::WebSaveSlot::with_backend(config, read_only.clone()).unwrap();
        for _ in 0..32 {
            // Yield to another IndexedDB transaction so the background load can settle.
            read_only.load_slot(&key).await.unwrap();
            standard.poll(std::time::Duration::ZERO);
            if standard.snapshot().is_some() {
                break;
            }
        }
        assert_eq!(slot.storage_identity(), standard.storage_identity());
        assert_eq!(slot.status(), standard.status());
        assert_eq!(slot.snapshot(), standard.snapshot());
        let loaded = read_only.load_slot(&key).await.unwrap().unwrap();
        assert!(!loaded.capabilities.writable);
        assert_progress(&loaded, receipt);
        let write = read_only
            .commit(SaveCommitRequest::new(
                key.clone(),
                Some(receipt.revision),
                read_only.new_operation_id().unwrap(),
                SaveMutation::Delete,
            ))
            .await;
        match exception {
            "ReadOnlyError" => {
                assert!(matches!(
                    read_only.write_unavailable_reason(),
                    Some(SaveError::PermissionDenied)
                ));
                assert!(matches!(write, Err(SaveError::PermissionDenied)));
                assert!(matches!(
                    standard.retry_access().await,
                    Err(SaveError::PermissionDenied)
                ));
            }
            _ => {
                assert!(matches!(
                    read_only.write_unavailable_reason(),
                    Some(SaveError::QuotaExceeded { .. })
                ));
                assert!(matches!(write, Err(SaveError::QuotaExceeded { .. })));
                for (slot, checkpoint) in [
                    (manager.get_mut(key.as_str()).unwrap(), CHECKPOINT + 1),
                    (&mut standard, CHECKPOINT),
                ] {
                    let identity = slot.storage_identity();
                    assert!(matches!(
                        slot.delete(),
                        Err(SaveError::QuotaExceeded { .. })
                    ));
                    let rejected = slot.request_state().clone();
                    assert!(matches!(
                        rejected,
                        crate::manager::SaveRequestState::Rejected(_)
                    ));
                    slot.retry_access().await.unwrap();
                    assert_eq!(slot.request_state(), &rejected);
                    assert_eq!(slot.status(), &crate::prelude::SaveSlotStatus::Ready);
                    assert_eq!(slot.storage_identity(), identity);
                    // The second slot must observe the first slot's new revision on retry.
                    assert_eq!(
                        slot.snapshot().unwrap().checkpoint,
                        if checkpoint == CHECKPOINT {
                            CHECKPOINT + 1
                        } else {
                            CHECKPOINT
                        }
                    );
                    slot.checkpoint(Progress { checkpoint }).unwrap();
                    settle_write(slot, &indexed_db, &key).await;
                    let committed = slot.last_receipt().unwrap();
                    assert_eq!(committed.revision.revision, receipt.revision.revision + 1);
                    receipt = committed;
                    assert_eq!(slot.snapshot().unwrap().checkpoint, checkpoint);
                }
            }
        }
    }
    // Live failures and re-probes retain their exact classification.
    for initial in ["ReadOnlyError", "QuotaExceededError"] {
        let backend = ResilientWebSaveBackend::open(project, ROLE).await.unwrap();
        let mut managed = crate::SaveManager::<Progress>::open_named_with_store(
            crate::SaveStore::with_backend(backend.clone()),
            key.as_str(),
            Default::default(),
        )
        .await
        .unwrap();
        let slot = managed.get_mut(key.as_str()).unwrap();
        let restore = deny_slot_write(&indexed_db.database, initial);
        slot.delete().unwrap();
        settle_write(slot, &indexed_db, &key).await;
        restore.call0(&JsValue::UNDEFINED).unwrap();
        let restore = deny_probe_write(&indexed_db.database, "ReadOnlyError");
        assert!(matches!(
            slot.retry_access().await,
            Err(SaveError::PermissionDenied)
        ));
        restore.call0(&JsValue::UNDEFINED).unwrap();
        assert!(matches!(
            slot.retry_access().await,
            Err(SaveError::PermissionDenied)
        ));
        assert!(matches!(slot.delete(), Err(SaveError::PermissionDenied)));
    }
    // After a failed live write, only an actual write probe can restore access.
    let mut live = crate::SaveManager::<Progress>::open_named_with_store(
        crate::SaveStore::with_backend(backend.clone()),
        key.as_str(),
        Default::default(),
    )
    .await
    .unwrap();
    let slot = live.get_mut(key.as_str()).unwrap();
    let identity = slot.storage_identity();
    let restore = deny_slot_write(&indexed_db.database, "QuotaExceededError");
    slot.checkpoint(Progress { checkpoint: 99 }).unwrap();
    settle_write(slot, &indexed_db, &key).await;
    restore.call0(&JsValue::UNDEFINED).unwrap();
    // The managed write latched the failure for every handle, even after the
    // injected storage fault was removed. Only a successful probe may clear it.
    assert!(!backend.capabilities().writable);
    let failed = backend
        .commit(SaveCommitRequest::new(
            key.clone(),
            Some(receipt.revision),
            backend.new_operation_id().unwrap(),
            SaveMutation::Delete,
        ))
        .await;
    assert!(matches!(failed, Err(SaveError::QuotaExceeded { .. })));
    assert!(matches!(
        slot.request_state(),
        crate::manager::SaveRequestState::Rejected(_)
    ));
    assert!(slot.drain_events().any(|event| matches!(event,
        crate::SaveLifecycleEvent::Failed(_, failure) if failure.quota_exceeded)));
    assert_progress(&backend.load_slot(&key).await.unwrap().unwrap(), receipt);
    let restore = deny_probe_write(&indexed_db.database, "QuotaExceededError");
    assert!(matches!(
        slot.retry_access().await,
        Err(SaveError::QuotaExceeded { .. })
    ));
    assert!(matches!(
        slot.status(),
        crate::manager::SaveSlotStatus::ReadOnly(_)
    ));
    restore.call0(&JsValue::UNDEFINED).unwrap();
    slot.retry_access().await.unwrap();
    assert!(backend.capabilities().writable);
    assert!(backend.write_unavailable_reason().is_none());
    assert!(matches!(
        slot.request_state(),
        crate::manager::SaveRequestState::Rejected(_)
    ));
    for checkpoint in [CHECKPOINT + 1, CHECKPOINT] {
        slot.checkpoint(Progress { checkpoint }).unwrap();
        settle_write(slot, &indexed_db, &key).await;
        assert_eq!(slot.storage_identity(), identity);
        assert_eq!(slot.status(), &crate::prelude::SaveSlotStatus::Ready);
        let committed = slot.last_receipt().unwrap();
        assert_eq!(committed.revision.revision, receipt.revision.revision + 1);
        receipt = committed;
    }
    let reopened = ResilientWebSaveBackend::open(project, ROLE).await.unwrap();
    assert!(reopened.capabilities().writable);
    assert_progress(&reopened.load_slot(&key).await.unwrap().unwrap(), receipt);

    let location = indexed_db.location();
    let name = &indexed_db.database;
    let restore = report_blocked_open(name);
    let blocked = ResilientWebSaveBackend::open(project, ROLE).await;
    restore.call0(&JsValue::UNDEFINED).unwrap();
    assert!(matches!(blocked, Err(SaveError::Blocked)));
    drop(wait_for_pending_open(name, DB_VERSION).await);
    let recovered = ResilientWebSaveBackend::open(project, ROLE).await.unwrap();
    assert_eq!(recovered.kind(), WebSaveBackendKind::IndexedDb);
    assert_progress(&recovered.load_slot(&key).await.unwrap().unwrap(), receipt);

    let mut existing = crate::SaveManager::<Progress>::open_named_with_store(
        crate::SaveStore::with_backend(recovered.clone()),
        key.as_str(),
        Default::default(),
    )
    .await
    .unwrap();
    // Establish a new quota failure before testing a permanent version change.
    let restore = deny_slot_write(name, "QuotaExceededError");
    let failed = backend
        .commit(SaveCommitRequest::new(
            key.clone(),
            Some(receipt.revision),
            backend.new_operation_id().unwrap(),
            SaveMutation::Delete,
        ))
        .await;
    restore.call0(&JsValue::UNDEFINED).unwrap();
    assert!(matches!(failed, Err(SaveError::QuotaExceeded { .. })));
    assert!(matches!(
        backend.write_unavailable_reason(),
        Some(SaveError::QuotaExceeded { .. })
    ));
    let mut quota = crate::SaveManager::<Progress>::open_named_with_store(
        crate::SaveStore::with_backend(backend.clone()),
        key.as_str(),
        Default::default(),
    )
    .await
    .unwrap();
    let next_version = DB_VERSION + 1;
    let blocking_connection = open_database(name, DB_VERSION, &location).await.unwrap();
    assert!(matches!(
        open_database(name, next_version, &location).await,
        Err(SaveError::Blocked)
    ));
    drop(blocking_connection);
    drop(wait_for_pending_open(name, next_version).await);
    let limited = quota.get_mut(key.as_str()).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            backend.retry_access().await,
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
        assert!(matches!(
            backend.write_unavailable_reason(),
            Some(SaveError::UnsupportedDatabaseVersion)
        ));
        assert!(matches!(
            limited.retry_access().await,
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
        assert!(matches!(
            limited.delete(),
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
    }

    let mut app = App::new();
    assert!(matches!(
        install_web_save_backend(&mut app, project, ROLE).await,
        Err(WebSaveInstallError::Open(
            SaveError::UnsupportedDatabaseVersion
        ))
    ));
    assert!(!app.world().contains_resource::<WebSaveStatus>());
    assert!(!app.world().contains_resource::<ResilientWebSaveBackend>());

    let mut opening = crate::manager::WebSaveSlot::<Progress>::new(
        crate::manager::SaveManagerConfig::new(project, key.clone()).with_role(ROLE),
    )
    .unwrap();
    for slot in [&mut opening, existing.get_mut(key.as_str()).unwrap()] {
        slot.checkpoint(Progress { checkpoint: 99 }).unwrap();
        for _ in 0..32 {
            drop(open_database(name, next_version, &location).await.unwrap());
            slot.poll(std::time::Duration::ZERO);
            if !slot.has_pending_write() {
                break;
            }
        }
        assert!(!slot.has_pending_write());
        assert!(!slot.write_wait_timed_out(std::time::Duration::ZERO));
        assert!(matches!(
            slot.retry_access().await,
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
        assert_eq!(
            slot.request_state(),
            &crate::manager::SaveRequestState::Rejected(
                SaveError::UnsupportedDatabaseVersion.to_string()
            )
        );
        slot.poll(std::time::Duration::from_secs(5));
        assert!(matches!(
            slot.delete(),
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
    }
    assert_eq!(
        existing.snapshot(key.as_str()).unwrap().checkpoint,
        CHECKPOINT
    );

    let ephemeral = ResilientWebSaveBackend::memory_fallback(SaveError::UnsupportedDatabaseVersion);
    assert_eq!(
        ephemeral.capabilities().cross_session_persistence,
        SavePersistence::Ephemeral
    );
    assert!(ephemeral.load_slot(&key).await.unwrap().unwrap().is_empty());
    let status = ephemeral.install(&mut app).unwrap();
    assert_eq!(status.kind(), WebSaveBackendKind::MemoryFallback);
    assert!(matches!(
        status.fallback_reason(),
        Some(SaveError::UnsupportedDatabaseVersion)
    ));

    let database = open_database(name, next_version, &location).await.unwrap();
    let record = indexed_db
        .transact_open(
            database,
            &indexed_db.slot_name(&key),
            Transaction::Read,
            indexed_db.limits.get(),
            |_, record, _, _| Ok(record),
        )
        .await
        .unwrap()
        .unwrap();
    assert_progress(
        &record.into_loaded(indexed_db.capabilities(), key.location()),
        receipt,
    );
    JsFuture::from(delete_test_database(name)).await.unwrap();

    let backend = IndexedDbSaveBackend::new(project, ROLE).unwrap();
    backend
        .transact(
            PROBE_KEY,
            Transaction::Probe,
            backend.limits.get(),
            |store, _, _, _| {
                store.delete(&JsValue::from_str(INCARNATION_KEY)).unwrap();
                Ok(())
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        ResilientWebSaveBackend::open(project, ROLE).await,
        Err(SaveError::Corrupt {
            reason: "invalid database incarnation",
            ..
        })
    ));
    JsFuture::from(delete_test_database(name)).await.unwrap();
}

async fn wait_for_pending_open(name: &str, version: u32) -> Option<Rc<Database>> {
    let completion = Rc::new(Completion::default());
    let pending = OPENING.with_borrow(|opening| opening.get(&(name.to_owned(), version)).cloned());
    if let Some(pending) = pending {
        pending
            .waiters
            .borrow_mut()
            .push(Rc::downgrade(&completion));
        drop(pending);
        Some(completion.wait().await.unwrap())
    } else {
        None
    }
}

async fn settle_write(
    slot: &mut crate::manager::WebSaveSlot<Progress>,
    database: &IndexedDbSaveBackend,
    key: &SaveSlotKey,
) {
    for _ in 0..64 {
        database.load_slot(key).await.unwrap();
        slot.poll(std::time::Duration::ZERO);
        if !slot.has_pending_write() {
            return;
        }
    }
    panic!("managed write did not settle");
}

fn assert_progress(loaded: &LoadedSaveSlot, receipt: SaveCommitReceipt) {
    assert_eq!(loaded.revision, receipt.revision);
    assert_eq!(
        loaded.decode::<Progress>().unwrap().value,
        Some(Progress {
            checkpoint: CHECKPOINT
        })
    );
}
