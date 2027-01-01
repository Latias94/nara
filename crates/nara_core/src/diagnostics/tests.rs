use super::*;

#[test]
fn bounded_history_returns_discarded_values_and_preserves_loss_count() {
    let mut disabled = BoundedHistory::new(0);
    assert_eq!(disabled.items.capacity(), 0);
    assert_eq!(disabled.push(1), Some(1));
    assert!(disabled.is_empty());
    assert_eq!(disabled.dropped(), 1);
    let mut history = BoundedHistory::new(2);
    assert!(history.items.capacity() >= 2);
    assert_eq!(history.push(1), None);
    assert_eq!(history.push(2), None);
    assert_eq!(history.push(3), Some(1));
    assert_eq!(history.len(), 2);
    assert!(history.iter().copied().eq([2, 3]));
    history.clear();
    assert!(history.is_empty());
    assert_eq!(history.overwritten(), 1);
}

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

#[cfg(not(target_family = "wasm"))]
#[test]
fn hook_worker_skips_busy_reports_recovers_from_panic_and_exits_on_disconnect() {
    use std::time::Duration;
    let (sent, seen) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let worker = callback_worker(Arc::new(move |report| {
        sent.send(report.payload.clone()).unwrap();
        match report.payload.as_str() {
            "blocked" => wait
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            "panic" => panic!("callback failed"),
            _ => (),
        }
    }))
    .unwrap();
    let notify = |payload: &str| {
        worker.notify(PanicReport {
            thread: String::new(),
            location: None,
            payload: payload.to_owned(),
            breadcrumbs: vec![],
        })
    };
    std::thread::scope(|scope| {
        scope.spawn(|| notify("blocked"));
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            "blocked"
        );
        notify("skipped");
        release.send(()).unwrap();
    });
    // notify may time out while the callback or panic hook is still running.
    let wait_idle = || {
        let start = std::time::Instant::now();
        while worker.busy.load(std::sync::atomic::Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(15));
            std::thread::yield_now();
        }
    };
    wait_idle();
    notify("panic");
    wait_idle();
    notify("recovered");
    drop(worker.tx);
    worker.handle.join().unwrap();
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["panic", "recovered"]);
}
