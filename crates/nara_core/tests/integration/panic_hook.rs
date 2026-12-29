use nara_core::{BreadcrumbRing, PanicHookOptions, install_panic_hook};
use std::{
    panic,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

// A separate process keeps unrelated test panics out of the global hook.
#[test]
fn chains_prior_hook_and_publishes_bounded_report_despite_callback_failure() {
    const CHILD: &str = "NARA_TEST_PANIC_HOOK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args(["--exact", "panic_hook::chains_prior_hook_and_publishes_bounded_report_despite_callback_failure"])
            .status().unwrap();
        assert!(status.success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ring = Arc::new(BreadcrumbRing::new(512));
    for _ in 0..512 {
        ring.record("frame", "x".repeat(256));
    }
    let previous = panic::take_hook();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    panic::set_hook(Box::new(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
    }));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let reports = captured.clone();
    install_panic_hook(
        ring.clone(),
        PanicHookOptions {
            directory: Some(dir.path().to_owned()),
            callback: Some(Arc::new(move |report| {
                reports.lock().unwrap().push(report.clone());
                if report.payload == "first" {
                    panic!("failed callback");
                }
            })),
        },
    );
    let duplicate = Arc::new(AtomicUsize::new(0));
    let counter = duplicate.clone();
    install_panic_hook(
        ring.clone(),
        PanicHookOptions {
            callback: Some(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
            })),
            directory: None,
        },
    );
    assert_eq!(Arc::strong_count(&duplicate), 1);
    let first = panic::catch_unwind(|| panic!("first"));
    let bytes = std::fs::read_to_string(dir.path().join("crash.log"));
    ring.clear();
    let second = panic::catch_unwind(|| panic!("second"));
    panic::set_hook(previous);
    assert!(first.is_err() && second.is_err());
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(bytes.unwrap().len(), 64 * 1024);
    let reports = captured.lock().unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].payload, "first");
    assert_eq!(reports[0].breadcrumbs.len(), 512);
    assert!(
        reports[0]
            .location
            .as_ref()
            .unwrap()
            .contains("panic_hook.rs")
    );
    assert!(reports[1].breadcrumbs.is_empty());
    assert!(
        std::fs::read_to_string(dir.path().join("crash.log"))
            .unwrap()
            .contains("second")
    );
}
