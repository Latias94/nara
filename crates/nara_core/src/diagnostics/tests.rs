use super::*;

#[test]
fn ring_keeps_latest_complete_utf8_and_never_reuses_cleared_numbers() {
    let ring = BreadcrumbRing::default();
    for i in 0..65 {
        ring.record_at(i, "frame", i.to_string());
    }
    ring.record("scene", format!("{}🦀", "界".repeat(85)));
    let events = ring.snapshot();
    assert_eq!(events.len(), 64);
    assert_eq!(events[0].seq, 3);
    assert_eq!(events[0].elapsed_ms, 2);
    assert!(events.windows(2).all(|pair| pair[0].seq + 1 == pair[1].seq));
    assert_eq!(events[63].message, "界".repeat(85));
    ring.clear();
    assert!(ring.snapshot().is_empty());
    ring.record("app", "🦀".repeat(65));
    assert_eq!(ring.snapshot()[0].message.len(), 256);
    assert_eq!(ring.snapshot()[0].seq, 67);
}

#[test]
fn crash_snapshot_skips_busy_locks_and_recovers_poison() {
    let ring = BreadcrumbRing::new(2);
    ring.record_at(7, "load", "prefab");
    {
        let _guard = ring.history.lock().unwrap();
        assert!(ring.panic_snapshot().is_empty());
    }
    let _ = panic::catch_unwind(|| {
        let _guard = ring.history.lock().unwrap();
        panic!("poison");
    });
    ring.record_at(8, "scene", "enter");
    let report = PanicReport {
        thread: "main".into(),
        location: None,
        payload: "failure".into(),
        breadcrumbs: ring.panic_snapshot(),
    };
    assert_eq!(report.breadcrumbs, ring.snapshot());
    let text = report.to_string();
    assert!(text.contains("<unknown>"));
    assert!(text.contains("failure"));
    assert!(text.contains("#1 +7ms [load]"));
    assert!(text.contains("#2 +8ms [scene]"));
}
