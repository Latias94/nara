use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use nara_cook::{
    process::{IsolatedBreach, ProcessLimits, exchange_isolated},
    project::AuthoringSession,
};
use nara_project::dev_session::{
    events::{EventChannel, EventLevel, EventSpool, EventStamp, MAX_EVENT_ENTRY_BYTES},
    ops::{BackgroundOpManager, BackgroundOpState},
};
use serde_json::json;

#[test]
fn event_spool_enforces_serialized_budget_recovers_crash_tail_and_coordinates_writers() {
    let dir = tempfile::tempdir().unwrap();
    let spool_path = nara_core::ProjectWorkspaceLayout::new(dir.path()).session_events();
    let spool_a = EventSpool::with_file(&spool_path, 8).unwrap();
    let spool_b = EventSpool::with_file(&spool_path, 8).unwrap();
    let stamp = EventStamp {
        session_epoch: Some(7),
        fixed_tick: Some(42),
        frame_index: Some(99),
        scene_revision: Some("rev-abc".into()),
    };

    // Interleaved pushes across two independent spool instances must never duplicate seq.
    let mut seqs = Vec::new();
    for idx in 0..6u64 {
        let writer = if idx % 2 == 0 { &spool_a } else { &spool_b };
        let payload = if idx == 5 {
            // Pathological JSON escaping (6x expansion) must still fit <= 16 KiB serialized.
            "\u{0001}\"\\\n".repeat(4_000)
        } else {
            format!("event-{idx}")
        };
        let rec = writer.push(
            EventChannel::Shader,
            EventLevel::Error,
            &stamp,
            Some(format!("E{idx}")),
            payload,
            None,
        );
        let serialized = serde_json::to_vec(&rec).unwrap();
        assert!(
            serialized.len() < MAX_EVENT_ENTRY_BYTES,
            "entry exceeded 16 KiB serialized cap: {}",
            serialized.len() + 1
        );
        seqs.push(rec.seq);
    }
    assert_eq!(seqs, vec![1, 2, 3, 4, 5, 6]);

    // Simulate a torn crash write without a trailing newline.
    let mut file = OpenOptions::new().append(true).open(&spool_path).unwrap();
    file.write_all(b"{\"seq\":999,\"truncated_crash_line")
        .unwrap();
    drop(file);
    drop(spool_a);
    drop(spool_b);

    // Read-only recovery sees all 6 intact events without touching disk, matching writable open.
    let ro = EventSpool::read_only_file(&spool_path, 4).unwrap();
    let ro_page = ro.query(0, 10, Some(&[EventChannel::Shader]), None);
    assert_eq!(ro_page.events.len(), 4);
    assert_eq!(ro_page.dropped_count, 2);
    assert!(ro_page.events.last().unwrap().truncated);
    assert_eq!(ro_page.events[0].session_epoch, Some(7));
    assert_eq!(ro_page.events[0].fixed_tick, Some(42));

    // Reopen writable, append after the torn tail, then reopen again and verify event #7 survived.
    let recovered = EventSpool::with_file(&spool_path, 4).unwrap();
    assert_eq!(recovered.dropped_count(), ro.dropped_count());
    let after = recovered.push(
        EventChannel::Lifecycle,
        EventLevel::Info,
        &stamp,
        None,
        "after-crash",
        None,
    );
    assert_eq!(after.seq, 7);
    drop(recovered);

    let reopened = EventSpool::read_only_file(&spool_path, 8).unwrap();
    let mut cursor = 0;
    let mut seen = Vec::new();
    loop {
        let page = reopened.query(cursor, 1, None, None);
        if page.events.is_empty() {
            break;
        }
        seen.push(page.events[0].seq);
        cursor = page.next_cursor;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(seen, vec![1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn background_op_manager_handles_panics_cancel_races_eviction_and_small_pages() {
    let mgr = BackgroundOpManager::new();

    // 1. Panic inside a worker settles to Failed instead of hanging Running forever.
    let panicking = mgr
        .spawn("panic_op", |_| panic!("synthetic panic"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let settled = loop {
        let status = mgr.status(&panicking.op_id).unwrap().unwrap();
        if status.state != BackgroundOpState::Running {
            break status;
        }
        assert!(Instant::now() < deadline, "panicking op stayed Running");
        thread::yield_now();
    };
    assert_eq!(settled.state, BackgroundOpState::Failed);

    // 2. Late completion after cancel() never overwrites Cancelled with Completed.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let op = mgr
        .spawn("cancel_race", move |_cancel| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(json!({ "summary": "would have completed" }))
        })
        .unwrap();
    entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let (cancelled, changed) = mgr.cancel(&op.op_id).unwrap().expect("cancel existing op");
    assert!(changed);
    assert_eq!(cancelled.state, BackgroundOpState::CancelRequested);
    assert!(!mgr.cancel(&op.op_id).unwrap().unwrap().1);
    release_tx.send(()).unwrap();
    // Report publication and the terminal state check share the manager lock.
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.status(&op.op_id).unwrap().unwrap().report_id.is_none() {
        assert!(
            Instant::now() < deadline,
            "cancelled worker did not publish its report"
        );
        thread::yield_now();
    }
    assert_eq!(
        mgr.status(&op.op_id).unwrap().unwrap().state,
        BackgroundOpState::Cancelled
    );

    // 3. Old completed ops evict cleanly even while the earliest op stays Running.
    let (hold_tx, hold_rx) = mpsc::channel();
    let long_running = mgr
        .spawn("pinned_running", move |_| {
            let _ = hold_rx.recv_timeout(Duration::from_secs(5));
            Ok(json!({ "summary": "done" }))
        })
        .unwrap();
    for i in 0..80 {
        let short = mgr
            .spawn(format!("short-{i}"), |_| Ok(json!({ "ok": true })))
            .unwrap();
        let wait = Instant::now() + Duration::from_secs(2);
        while mgr
            .status(&short.op_id)
            .unwrap()
            .is_some_and(|s| s.state == BackgroundOpState::Running)
        {
            assert!(Instant::now() < wait);
            thread::yield_now();
        }
    }
    assert!(mgr.list_ops().unwrap().len() <= 64);
    assert!(mgr.status(&long_running.op_id).unwrap().is_some());
    let _ = hold_tx.send(());

    // 4. Revision-pinned pagination honors small max_bytes and rejects bad cursors.
    let payload = json!({ "items": (0..20).map(|i| format!("entry-{i:04}")).collect::<Vec<_>>() });
    let rev = mgr.next_revision();
    let report_id = mgr.store_report(&payload, &rev).unwrap();
    assert!(mgr.read_report_page(&report_id, Some(&rev), 0, 0).is_err());
    assert!(
        mgr.read_report_page(&report_id, Some("rev-stale"), 0, 64)
            .is_err()
    );
    let small = mgr.read_report_page(&report_id, Some(&rev), 0, 32).unwrap();
    assert!(small.chunk.len() <= 32, "chunk exceeded requested 32 bytes");
    assert!(small.has_more);

    let mut reassembled = small.chunk;
    let mut cursor = small.next_cursor;
    while let Some(next) = cursor {
        let page = mgr
            .read_report_page(&report_id, Some(&rev), next, 32)
            .unwrap();
        assert!(page.chunk.len() <= 32);
        reassembled.push_str(&page.chunk);
        cursor = page.next_cursor;
    }
    let decoded: serde_json::Value = serde_json::from_str(&reassembled).unwrap();
    assert_eq!(decoded, payload);

    // Separate manager instance produces distinct report IDs & revisions.
    let other = BackgroundOpManager::new();
    let other_rev = other.next_revision();
    assert_ne!(rev, other_rev);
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
    let (exe, args): (PathBuf, Vec<std::ffi::OsString>) = {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"\Windows"));
        (
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
            vec![
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
        )
    };
    #[cfg(unix)]
    let (exe, args): (PathBuf, Vec<std::ffi::OsString>) = (
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), "sleep 30".into()],
    );

    let limits = ProcessLimits {
        memory_bytes: Some(512 * 1024 * 1024),
        cpu_time_secs: Some(3),
        wall_time: Duration::from_millis(600),
        max_active_processes: Some(4),
        read_only_fs: true,
        max_stdout_bytes: 64 * 1024,
        max_stderr_bytes: 64 * 1024,
    };
    let started = Instant::now();
    let run = exchange_isolated(dir.path(), &exe, &args, &[], b"", &limits, || false).unwrap();
    assert_eq!(run.breach, Some(IsolatedBreach::WallTime));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "isolated wallclock termination took {:?}",
        started.elapsed()
    );
}
