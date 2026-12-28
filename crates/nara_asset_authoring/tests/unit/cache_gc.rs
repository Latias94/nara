use super::*;

#[test]
fn capacity_uses_wide_totals_and_continues_after_unlink_errors() {
    let now = SystemTime::now();
    let mut candidates = ["first", "second", "third"].map(|name| Candidate {
        name: name.into(),
        entry: CacheEntry {
            bytes: u64::MAX,
            modified: now,
        },
        staging: false,
    });
    let mut report = ImportCacheGcReport::default();
    sweep(
        &mut candidates,
        ImportCacheGcPolicy {
            max_bytes: u64::MAX,
            max_age: None,
            ..Default::default()
        },
        now,
        &mut report,
        || false,
        |candidate| {
            if candidate.name == "first" {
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
    let mut candidates = ["first", "second"].map(|name| Candidate {
        name: name.into(),
        entry: CacheEntry {
            bytes: 1,
            modified: now,
        },
        staging: false,
    });
    let mut report = ImportCacheGcReport::default();
    let stopped = std::cell::Cell::new(false);
    let result = sweep(
        &mut candidates,
        ImportCacheGcPolicy {
            max_bytes: 0,
            ..Default::default()
        },
        now,
        &mut report,
        || stopped.get(),
        |_| {
            stopped.set(true);
            Ok(true)
        },
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(report.removed_entries, 1);
}
