use std::{
    fs::{self, OpenOptions},
    io::Write,
    sync::atomic::Ordering,
    thread,
    time::Duration,
};

use nara_cook::{
    process::{IsolatedBreach, ProcessLimits, exchange_isolated},
    project::AuthoringSession,
};
use nara_dev_session::{
    events::{EventChannel, EventLevel, EventSpool, EventStamp, MAX_EVENT_ENTRY_BYTES},
    ops::{BackgroundOpManager, BackgroundOpState},
};
use serde_json::json;

#[test]
fn event_spool_enforces_budget_tracks_drops_and_recovers_post_crash() {
    let dir = tempfile::tempdir().unwrap();
    let spool_path = dir.path().join(".nara/session-events.jsonl");
    let spool = EventSpool::with_file(&spool_path, 4).unwrap();
    let stamp = EventStamp {
        session_epoch: Some(7),
        fixed_tick: Some(42),
        frame_index: Some(99),
        scene_revision: Some("rev-abc".into()),
    };

    for idx in 0..6u64 {
        let huge = if idx == 5 {
            "x".repeat(MAX_EVENT_ENTRY_BYTES * 2)
        } else {
            format!("event-{idx}")
        };
        let rec = spool.push(
            EventChannel::Shader,
            EventLevel::Error,
            &stamp,
            Some(format!("E{idx}")),
            huge,
            None,
        );
        let serialized = serde_json::to_vec(&rec).unwrap();
        assert!(
            serialized.len() <= MAX_EVENT_ENTRY_BYTES,
            "entry exceeded 16 KiB cap: {}",
            serialized.len()
        );
    }
    assert_eq!(spool.dropped_count(), 2);

    // Simulate a torn crash write at the tail of the spool file.
    let mut file = OpenOptions::new().append(true).open(&spool_path).unwrap();
    file.write_all(b"{\"seq\":999,\"truncated_crash_line")
        .unwrap();
    drop(file);
    drop(spool);

    // Post-crash recovery reads intact entries and ignores the torn tail cleanly.
    let recovered = EventSpool::with_file(&spool_path, 4).unwrap();
    let page = recovered.query(0, 10, Some(&[EventChannel::Shader]), None);
    assert_eq!(page.events.len(), 4);
    assert_eq!(page.dropped_count, 2);
    assert!(page.events.last().unwrap().truncated);
    assert_eq!(page.events[0].session_epoch, Some(7));
    assert_eq!(page.events[0].fixed_tick, Some(42));
}

#[test]
fn background_op_manager_cancels_non_blockingly_and_paginates_reports() {
    let mgr = BackgroundOpManager::new();
    let op = mgr.spawn("slow_build", |cancel| {
        for _ in 0..200 {
            if cancel.load(Ordering::Acquire) {
                return Err(json!({ "summary": "cancelled cleanly" }));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(json!({ "summary": "completed" }))
    });
    assert_eq!(op.state, BackgroundOpState::Running);

    let cancelled = mgr.cancel(&op.op_id).expect("cancel existing op");
    assert_eq!(cancelled.state, BackgroundOpState::Cancelled);

    let payload = json!({ "items": (0..200).map(|i| format!("entry-{i:04}")).collect::<Vec<_>>() });
    let report_id = mgr.store_report(&payload, "rev-001").unwrap();
    let first = mgr
        .read_report_page(&report_id, Some("rev-001"), 0, 512)
        .unwrap();
    assert!(first.has_more);
    assert!(first.next_cursor.is_some());
    assert!(
        mgr.read_report_page(&report_id, Some("rev-stale"), 0, 512)
            .is_err()
    );

    let mut reassembled = first.chunk;
    let mut cursor = first.next_cursor;
    while let Some(next) = cursor {
        let page = mgr
            .read_report_page(&report_id, Some("rev-001"), next, 512)
            .unwrap();
        reassembled.push_str(&page.chunk);
        cursor = page.next_cursor;
    }
    let decoded: serde_json::Value = serde_json::from_str(&reassembled).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn metadata_only_open_never_executes_or_fails_on_untrusted_external_importers() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("assets")).unwrap();
    fs::write(
        dir.path().join("nara.toml"),
        r#"[project]
name = "untrusted_plugin_game"
version = "0.1.0"

[plugins.external_importers]
tools = [{ tool_id = "custom.tool", executable = "bin/does-not-exist", extensions = ["foo"], version = "1", timeout_ms = 1000, max_stdout_bytes = 4096, max_stderr_bytes = 4096 }]
"#,
    )
    .unwrap();

    // Standard untrusted open rejects external importers, while metadata-only succeeds with zero execution.
    assert!(AuthoringSession::open(dir.path()).is_err());
    let session = AuthoringSession::open_metadata_only(dir.path()).unwrap();
    assert!(session.is_metadata_only());
    assert!(session.external_importers_skipped());
}

#[test]
fn isolated_process_enforces_wallclock_cap_without_zombies() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let (exe, args): (&str, Vec<std::ffi::OsString>) = (
        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
        vec![
            "-NoProfile".into(),
            "-Command".into(),
            "Start-Sleep -Seconds 30".into(),
        ],
    );
    #[cfg(unix)]
    let (exe, args): (&str, Vec<std::ffi::OsString>) =
        ("/bin/sh", vec!["-c".into(), "sleep 30".into()]);

    let limits = ProcessLimits {
        memory_bytes: Some(512 * 1024 * 1024),
        cpu_time_secs: Some(3),
        wall_time: Duration::from_millis(600),
        max_active_processes: Some(4),
        read_only_fs: true,
        max_stdout_bytes: 64 * 1024,
        max_stderr_bytes: 64 * 1024,
    };
    let run = exchange_isolated(
        dir.path(),
        std::path::Path::new(exe),
        &args,
        &[],
        b"",
        &limits,
        || false,
    )
    .unwrap();
    assert_eq!(run.breach, Some(IsolatedBreach::WallTime));
}
