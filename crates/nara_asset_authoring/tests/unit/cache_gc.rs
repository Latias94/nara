use super::*;

#[test]
fn capacity_uses_wide_totals_and_continues_after_unlink_errors() {
    let now = SystemTime::now();
    let mut candidates = Candidates::default();
    for name in ["first", "second", "third"] {
        candidates.insert(
            name.into(),
            CacheEntry {
                bytes: u64::MAX,
                modified: now,
            },
            false,
        );
    }
    let mut report = ImportCacheGcReport::default();
    sweep(
        candidates,
        ImportCacheGcPolicy {
            max_bytes: u64::MAX,
            max_age: None,
            ..Default::default()
        },
        now,
        &mut report,
        || false,
        |name, _, _| {
            if name == "first" {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(true)
            }
        },
    )
    .unwrap();
    assert_eq!(report.removed_entries, 2);
    assert_eq!(report.skipped_entries, 1);
    assert_eq!(report.reclaimed_bytes, u64::MAX);
    assert_eq!(report.retained_bytes, u64::MAX);
}

#[test]
fn sweep_checks_for_shutdown_between_unlinks() {
    let now = SystemTime::now();
    let mut candidates = Candidates::default();
    for name in ["first", "second"] {
        candidates.insert(
            name.into(),
            CacheEntry {
                bytes: 1,
                modified: now,
            },
            false,
        );
    }
    let mut report = ImportCacheGcReport::default();
    let stopped = std::cell::Cell::new(false);
    let result = sweep(
        candidates,
        ImportCacheGcPolicy {
            max_bytes: 0,
            ..Default::default()
        },
        now,
        &mut report,
        || stopped.get(),
        |_, _, _| {
            stopped.set(true);
            Ok(true)
        },
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(report.removed_entries, 1);
}

#[test]
fn idle_window_bounds_work_and_counts_bytes_outside_the_window() {
    let mut candidates = Candidates::default();
    let now = SystemTime::now();
    for i in (0..IDLE_CANDIDATES * 2).rev() {
        candidates.insert(
            format!("{i:05}"),
            CacheEntry {
                bytes: 1,
                modified: now,
            },
            false,
        );
        candidates.trim_idle_window();
        assert!(candidates.sizes.len() <= IDLE_CANDIDATES);
    }
    assert_eq!(candidates.retained, (IDLE_CANDIDATES * 2) as u128);
    assert_eq!(candidates.sizes.first_key_value().unwrap().0.name, "00000");
    let mut report = ImportCacheGcReport::default();
    sweep(
        candidates,
        ImportCacheGcPolicy {
            max_bytes: IDLE_CANDIDATES as u64,
            ..Default::default()
        },
        now,
        &mut report,
        || false,
        |_, _, _| Ok(true),
    )
    .unwrap();
    assert_eq!(report.removed_entries, IDLE_CANDIDATES);
    assert_eq!(report.retained_bytes, IDLE_CANDIDATES as u64);
}

#[cfg(feature = "runtime")]
#[test]
fn idle_cursor_moves_past_a_whole_window_of_locked_stages() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(tmp.path())
        .unwrap()
        .with_max_cache_bytes(0);
    let dir = nara_core::ProjectWorkspaceLayout::new(tmp.path()).import_cache_dir();
    let mut locks = Vec::new();
    for i in 0..IDLE_CANDIDATES {
        let path = dir.join(format!("{STAGING_PREFIX}{i:032x}"));
        let file = std::fs::File::create(path).unwrap();
        file.set_modified(SystemTime::now() - STAGING_GRACE * 2)
            .unwrap();
        file.try_lock().unwrap();
        locks.push(file);
    }
    let bundle = dir.join(format!("bundle-{}.bin", "a".repeat(64)));
    std::fs::write(&bundle, b"evict").unwrap();
    let mut cursor = IdleCursor::default();
    assert!(matches!(
        cache.try_prune_idle(&mut cursor, &mut || false).unwrap(),
        IdleProgress::MoreWorkPending
    ));
    assert!(bundle.exists());
    assert!(matches!(
        cache.try_prune_idle(&mut cursor, &mut || false).unwrap(),
        IdleProgress::Complete
    ));
    assert!(!bundle.exists());
    drop(locks);
    assert_eq!(
        cache.prune_configured().unwrap().removed_entries,
        IDLE_CANDIDATES
    );
}
