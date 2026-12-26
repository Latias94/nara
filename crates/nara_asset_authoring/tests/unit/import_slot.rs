#[test]
fn loading_releases_the_slot_mutex_and_dropping_the_leader_allows_a_retry() {
    let slot = super::ImportSlot::default();
    let (leader, cached) = slot.begin();
    assert!(cached.is_none());
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Loading
    ));
    drop(leader);
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Failed
    ));
    let (_retry, cached) = slot.begin();
    assert!(cached.is_none());
}

#[cfg(feature = "cook")]
#[test]
fn project_import_cache_retries_after_transient_init_failure() {
    use std::fs;
    use std::sync::Mutex;

    let temp = tempfile::tempdir().unwrap();
    let blocker = temp.path().join("project_root");
    // A regular file at the project root causes ImportCache::new to fail initially.
    fs::write(&blocker, b"not-a-dir").unwrap();

    let cache = super::ProjectImportCache {
        max_cache_bytes: 1024 * 1024,
        cache: Mutex::new(None),
        gc: crate::cook::IdleCacheGc::default(),
    };
    assert!(cache.open(&blocker).is_none());

    // Once the transient blocker clears and the directory exists, subsequent opens succeed.
    fs::remove_file(&blocker).unwrap();
    fs::create_dir(&blocker).unwrap();
    assert!(cache.open(&blocker).is_some());
}
