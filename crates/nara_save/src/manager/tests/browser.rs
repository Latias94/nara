use nara_ecs::World;
use web_sys::{
    js_sys::{Promise, futures::JsFuture},
    wasm_bindgen::{JsValue, prelude::wasm_bindgen},
};

use super::*;
use crate::{IndexedDbSaveBackend, ResilientWebSaveBackend};

/// Runs the shared recovery scenarios in a Wasm host without browser storage.
#[wasm_bindgen(
    wasm_bindgen = web_sys::wasm_bindgen,
    js_sys = web_sys::js_sys,
    wasm_bindgen_futures = web_sys::js_sys::futures
)]
pub async fn run_save_session_wasm_tests() {
    let backend = MemorySaveBackend::default();
    let remote = SaveStore::with_backend(backend.clone());
    let key = SaveSlotKey::new("default").unwrap();
    remote
        .commit_async(&key, None, SaveOperationId(1), &Progress::new(1, 0))
        .await
        .unwrap();
    let mut manager = SaveManager::<Progress>::open_with_store(
        SaveStore::with_backend(backend),
        Default::default(),
    )
    .await
    .unwrap();
    let slot = manager.get_mut("default").unwrap();
    slot.checkpoint(Progress::new(2, 0)).unwrap();
    for _ in 0..32 {
        JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
            .await
            .unwrap();
        slot.poll(Duration::ZERO);
        if !slot.has_pending_write() {
            break;
        }
    }
    assert_ne!(
        slot.last_receipt().unwrap().operation_id,
        SaveOperationId(1)
    );
    assert_eq!(
        remote.load_async::<Progress>(&key).await.unwrap().value,
        Some(Progress::new(2, 0))
    );
    startup_deadline_uses_real_time_and_can_be_disabled();
    recover_uncertain_and_aborted_writes().await;
    recover_newer_revision_and_skip_redundant_write().await;
    let backend = ResilientWebSaveBackend::memory_fallback(SaveError::PermissionDenied);
    let mut slot = ManagedSaveSlot::with_backend(
        config().with_startup_timeout(Some(Duration::ZERO)),
        backend.clone(),
    )
    .unwrap();
    slot.poll(Duration::ZERO);
    assert!(matches!(slot.status(), SaveSlotStatus::ReadOnly(_)));
    // Opening is still pending. Superseding the queued checkpoint starts a new
    // wait budget, and the opening read cannot complete that request.
    let budget = Duration::from_secs(1);
    slot.checkpoint(Progress::new(1, 0)).unwrap();
    slot.poll(budget);
    assert!(slot.write_wait_timed_out(budget));
    slot.checkpoint(Progress::new(2, 0)).unwrap();
    assert!(!slot.write_wait_timed_out(budget));
    slot.poll(budget);
    assert!(slot.write_wait_timed_out(budget));
    for _ in 0..32 {
        JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
            .await
            .unwrap();
        slot.poll(Duration::ZERO);
        if slot.status() == &SaveSlotStatus::Ready {
            break;
        }
        assert!(slot.write_wait_timed_out(budget));
    }
    assert!(!slot.write_wait_timed_out(budget));
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&Progress::new(2, 0)));
    assert_eq!(slot.last_receipt().unwrap().revision.revision, 1);

    for (config, expected) in [
        (config().with_role("settings"), None),
        (
            SaveManagerConfig::for_app("other", "progress").unwrap(),
            None,
        ),
        (config(), Some(Progress::new(2, 0))),
    ] {
        let mut reopened = ManagedSaveSlot::with_backend(config, backend.clone()).unwrap();
        for _ in 0..32 {
            JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
                .await
                .unwrap();
            reopened.poll(Duration::ZERO);
            if reopened.status() == &SaveSlotStatus::Ready {
                break;
            }
        }
        assert_eq!(reopened.status(), &SaveSlotStatus::Ready);
        assert_eq!(reopened.snapshot(), expected.as_ref());
    }
}

/// Run from a browser on a fresh origin alongside `run_indexed_db_browser_tests`.
#[wasm_bindgen(
    wasm_bindgen = web_sys::wasm_bindgen,
    js_sys = web_sys::js_sys,
    wasm_bindgen_futures = web_sys::js_sys::futures
)]
pub async fn run_managed_save_browser_tests() {
    let config = config().with_startup_timeout(Some(Duration::ZERO));
    let backend = IndexedDbSaveBackend::for_namespace(config.namespace(), "game").unwrap();
    let remote = SaveStore::with_backend(backend);
    remote
        .commit_async(
            &config.slot,
            None,
            remote.backend().new_operation_id().unwrap(),
            &Progress::new(5, 0),
        )
        .await
        .unwrap();

    let explicit = SaveManager::<Progress>::open_named_with_store(
        SaveStore::with_backend(remote.backend().clone()),
        config.slot.as_str(),
        config.limits,
    )
    .await
    .unwrap();
    assert_eq!(
        explicit.snapshot(config.slot.as_str()),
        Some(&Progress::new(5, 0))
    );
    let mut managed = ManagedSaveSlot::<Progress>::new(config.clone()).unwrap();
    assert_eq!(managed.status(), &SaveSlotStatus::Loading);
    managed.poll(Duration::ZERO);
    assert!(matches!(managed.status(), SaveSlotStatus::ReadOnly(_)));
    managed.checkpoint(Progress::new(1, 2)).unwrap();
    let mut world = World::new();
    world.insert_resource(managed);
    let mut managed = world.resource_mut::<ManagedSaveSlot<Progress>>();
    wait_ready(&mut managed, 2).await;
    assert_eq!(managed.snapshot(), Some(&Progress::new(5, 2)));

    // This external writer doesn't send a change hint. CAS still reloads and merges.
    let first = managed.last_receipt().unwrap();
    remote
        .commit_async(
            &config.slot,
            Some(first.revision),
            remote.backend().new_operation_id().unwrap(),
            &Progress::new(9, 2),
        )
        .await
        .unwrap();
    managed.checkpoint(Progress::new(5, 4)).unwrap();
    managed.checkpoint(Progress::new(5, 6)).unwrap();
    managed.checkpoint(Progress::new(5, 8)).unwrap();
    wait_ready(&mut managed, 5).await;
    assert_eq!(managed.snapshot(), Some(&Progress::new(9, 8)));
    assert_eq!(
        remote
            .load_async::<Progress>(&config.slot)
            .await
            .unwrap()
            .value,
        Some(Progress::new(9, 8))
    );

    let restore = crate::indexed_db::browser_tests::block_open(remote.backend());
    let mut blocked = ManagedSaveSlot::<Progress>::new(config).unwrap();
    blocked.checkpoint(Progress::new(20, 20)).unwrap();
    for _ in 0..32 {
        JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
            .await
            .unwrap();
        blocked.poll(Duration::ZERO);
        if matches!(blocked.request_state(), SaveRequestState::Retrying { .. }) {
            break;
        }
    }
    restore.call0(&JsValue::UNDEFINED).unwrap();
    assert!(matches!(
        blocked.request_state(),
        SaveRequestState::Retrying { .. }
    ));
    blocked.closing = true;
    blocked.poll(RETRY_INTERVAL);
    assert!(!blocked.has_active_task());
    assert!(!blocked.has_pending_write());
    assert!(matches!(
        blocked.request_state(),
        SaveRequestState::Rejected(_)
    ));

    notify_web_save_status(Some("Managed save test"));
    notify_web_save_status(None);
}

async fn wait_ready(slot: &mut ManagedSaveSlot<Progress>, revision: u64) {
    for _ in 0..1_000 {
        slot.poll(Duration::from_millis(5));
        // Drain the change hint from our own commit before starting the next CAS.
        // Otherwise all three following checkpoints can coalesce behind a read.
        if !slot.has_active_task()
            && slot.status() == &SaveSlotStatus::Ready
            && slot
                .last_receipt()
                .is_some_and(|receipt| receipt.revision.revision == revision)
        {
            return;
        }
        let mut after_turn = |resolve, _| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 5)
                .unwrap();
        };
        JsFuture::from(Promise::new(&mut after_turn)).await.unwrap();
    }
    panic!(
        "checkpoint {revision} did not settle ({:?}, {:?})",
        slot.status(),
        slot.last_receipt()
    );
}
