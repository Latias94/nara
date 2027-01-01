use super::*;
fn push_message(spool: &EventSpool, message: &str) -> EventRecord {
    spool.push(
        EventChannel::Runtime,
        EventLevel::Info,
        &EventStamp::default(),
        None,
        message,
        None,
    )
}
#[test]
fn refresh_does_not_authorize_appending_to_a_torn_record() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 8).unwrap();
    let mut torn = push_message(&spool, "one");
    torn.seq = 900;
    for tail in [serde_json::to_vec(&torn).unwrap(), vec![b'x'; 8200]] {
        open_spool_append(&path, false)
            .unwrap()
            .write_all(&tail)
            .unwrap();
        let last = spool.query(0, 8, None, None).next_cursor;
        assert!(last < 900);
        assert_eq!(push_message(&spool, "next").seq, last + 1);
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.ends_with(b"\n"));
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            serde_json::from_slice::<EventRecord>(line).unwrap();
        }
    }
    assert_eq!(read_spool_file(&path).unwrap().len(), 3);
}
#[test]
fn deleted_spool_never_resurrects_retired_entries_on_rotation() {
    for query_first in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.jsonl");
        let spool = EventSpool::with_file(&path, 8).unwrap();
        let fill = || {
            let mut file = open_spool_append(&path, false).unwrap();
            file.seek(SeekFrom::Start(MAX_SPOOL_FILE_BYTES - 1))
                .unwrap();
            file.write_all(b"\n").unwrap();
        };
        push_message(&spool, "deleted");
        fill();
        assert_eq!(spool.query(0, 8, None, None).next_cursor, 1);
        fs::remove_file(&path).unwrap();
        if query_first {
            assert!(spool.query(0, 8, None, None).events.is_empty());
            let state = spool.state();
            assert_eq!(state.file_bytes, 0);
            assert!(state.header.is_empty());
        }
        push_message(&spool, "new");
        fill();
        push_message(&spool, "rotated");
        let records = read_spool_file(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].seq, 2);
        assert_eq!(records[0].message, "new");
        assert_eq!(records[1].seq, 3);
    }
}
#[test]
fn visible_rotation_survives_directory_sync_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 8).unwrap();
    push_message(&spool, "before");
    let mut file = open_spool_append(&path, false).unwrap();
    file.seek(SeekFrom::Start(MAX_SPOOL_FILE_BYTES - 1))
        .unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    spool.inner.lock().unwrap().fail_directory_sync = true;
    assert_eq!(push_message(&spool, "rotated").seq, 2);
    assert_eq!(spool.durability_warnings(), 1);
    assert_eq!(spool.dropped_count(), 0);
    assert!(spool.take_uncommitted().is_empty());
    assert_eq!(push_message(&spool, "after").seq, 3);
    assert_eq!(read_spool_file(&path).unwrap().len(), 3);
}
#[test]
fn read_only_snapshot_retries_without_losing_live_events() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 8).unwrap();
    push_message(&spool, "history");
    let bytes = fs::read(&path).unwrap();
    let lock = open_lock_file(&path).unwrap();
    lock.lock().unwrap();
    let reader = EventSpool::snapshot_with_timeout(&path, 8, Duration::ZERO).unwrap();
    assert_eq!(push_message(&reader, "local").seq, 0);
    assert!(reader.query(0, 8, None, None).events.is_empty());
    assert!(reader.history_pending());
    drop(lock);
    let page = reader.query(0, 8, None, None);
    assert_eq!(
        page.events
            .iter()
            .map(|e| (e.seq, e.message.as_str()))
            .collect::<Vec<_>>(),
        [(1, "history"), (2, "local")]
    );
    assert!(!reader.history_pending());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}
#[test]
fn equal_length_rotations_refresh_writers_readers_and_drop_totals() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let push = |s: &EventSpool| {
        s.push(
            EventChannel::Runtime,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "same",
            None,
        )
    };
    let mut entry = push(&EventSpool::in_memory(1));
    let mut rotate = |seq, drops| {
        let lock = open_lock_file(&path).unwrap();
        lock.lock().unwrap();
        entry.seq = seq;
        rewrite_ring_file_atomic(&path, &VecDeque::from([entry.clone()]), drops).unwrap();
        path.metadata().unwrap().len()
    };
    let size = rotate(3, 1);
    let a = EventSpool::with_file(&path, 1).unwrap();
    let b = EventSpool::read_only_file(&path, 1).unwrap();
    let c = EventSpool::with_file(&path, 1).unwrap();
    assert_eq!(rotate(4, 2), size);
    assert_eq!(b.query(3, 1, None, None).next_cursor, 4);
    assert_eq!(b.dropped_count(), 5);
    assert_eq!(rotate(5, 3), size);
    assert_eq!(push(&a).seq, 6);
    assert_eq!(a.dropped_count(), 8);
    assert_eq!(rotate(7, 4), size);
    c.record_external_drops(2);
    assert_eq!(b.dropped_count(), 12);
    assert_eq!(push(&a).seq, 8);
}

#[test]
fn read_spool_skips_oversized_lines_and_recovers_neighboring_events() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let mem = EventSpool::in_memory(8);
    let first = mem.push(
        EventChannel::Lifecycle,
        EventLevel::Info,
        &EventStamp::default(),
        None,
        "before-oversized",
        None,
    );
    let second = mem.push(
        EventChannel::Lifecycle,
        EventLevel::Info,
        &EventStamp::default(),
        None,
        "after-oversized",
        None,
    );

    let mut payload = Vec::new();
    payload.extend_from_slice(&serde_json::to_vec(&first).unwrap());
    payload.push(b'\n');
    // Write a 256 KiB single line (16x larger than MAX_EVENT_ENTRY_BYTES) plus an
    // oversized trailing line without a newline.
    payload.extend(std::iter::repeat_n(b'X', 256 * 1024));
    payload.push(b'\n');
    payload.extend_from_slice(&serde_json::to_vec(&second).unwrap());
    payload.push(b'\n');
    payload.extend(std::iter::repeat_n(b'Y', MAX_EVENT_ENTRY_BYTES * 4));
    fs::write(&path, payload).unwrap();

    let (records, drops) = read_spool_with_drops(&path).unwrap();
    assert_eq!(drops, 0);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].message, "before-oversized");
    assert_eq!(records[1].message, "after-oversized");
}

#[test]
fn event_spool_rejects_symlink_targets_and_preserves_old_file_when_rotation_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let spool_path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&spool_path, 4).unwrap();
    let entry = spool.push(
        EventChannel::Runtime,
        EventLevel::Info,
        &EventStamp::default(),
        None,
        "initial",
        None,
    );
    drop(spool);

    // On Windows, holding the existing spool file open with share_mode(0) blocks replacement;
    // atomic rotation must fail WITHOUT deleting the existing spool file.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&spool_path)
            .unwrap();
        assert!(
            rewrite_ring_file_atomic(&spool_path, &VecDeque::from([entry.clone()]), 9).is_err()
        );
        drop(held);
        let recovered = read_spool_file(&spool_path).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].message, "initial");
    }
    #[cfg(not(windows))]
    let _ = entry;

    // Symlinked spool files must be rejected by confined opens.
    // Fail immediately on Unix if symlink creation fails; on Windows only skip on explicit
    // ERROR_PRIVILEGE_NOT_HELD (1314) when unprivileged symlink creation is disabled.
    let outside = tmp.path().join("outside.jsonl");
    fs::write(&outside, b"").unwrap();
    let linked = tmp.path().join("linked.jsonl");
    let created_link = {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &linked)
                .expect("creating symlink fixture must succeed on Unix");
            true
        }
        #[cfg(windows)]
        {
            const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
            match std::os::windows::fs::symlink_file(&outside, &linked) {
                Ok(()) => true,
                Err(err) if err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                    eprintln!(
                        "skipping Windows file-symlink spool check: ERROR_PRIVILEGE_NOT_HELD (1314): {err}"
                    );
                    false
                }
                Err(err) => {
                    panic!("unexpected error creating Windows symlink fixture: {err}")
                }
            }
        }
    };
    if created_link {
        assert_eq!(
            read_spool_with_drops(&linked).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            EventSpool::read_only_file(&linked, 4).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            EventSpool::with_file(&linked, 4).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

#[test]
fn fallback_never_masks_another_writer_after_refresh_and_rotation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stream.jsonl");
    let a = EventSpool::with_file_timeout(&path, 2, Duration::ZERO).unwrap();
    let b = EventSpool::with_file(&path, 2).unwrap();
    let push = |spool: &EventSpool, text: &str| {
        spool.push(
            EventChannel::Runtime,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            text,
            None,
        )
    };
    assert_eq!(push(&a, "first").seq, 1);
    let lock = open_lock_file(&path).unwrap();
    lock.try_lock().unwrap();
    for text in ["lost", "local1", "local2"] {
        assert_eq!(push(&a, text).seq, 0);
    }
    let cursor = a.query(0, 10, None, None).next_cursor;
    assert_eq!(cursor, 1);
    drop(lock);
    assert_eq!(push(&b, "competing").seq, 2);
    let page = a.query(cursor, 10, None, None);
    assert_eq!(page.events[0].message, "competing");
    assert_eq!(page.dropped_count, 3);
    let third = push(&b, "third");
    let lock = open_lock_file(&path).unwrap();
    lock.try_lock().unwrap();
    rewrite_ring_file_atomic(&path, &VecDeque::from([third]), 4).unwrap();
    drop(lock);
    assert_eq!(a.query(2, 1, None, None).next_cursor, 3);
    assert_eq!(a.dropped_count(), 2 + 4 + 3);
    assert_eq!(push(&a, "fourth").seq, 4);
    assert_eq!(b.query(3, 1, None, None).next_cursor, 4);
    assert_eq!(b.dropped_count(), 6);
    assert_eq!(
        a.take_uncommitted()
            .iter()
            .map(|r| r.message.as_str())
            .collect::<Vec<_>>(),
        ["local1", "local2"]
    );
}

#[test]
fn event_spool_lock_contention_times_out_and_degrades_gracefully() {
    let tmp = tempfile::tempdir().unwrap();
    let spool_path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file_timeout(&spool_path, 8, Duration::from_millis(40)).unwrap();
    spool.push(
        EventChannel::Runtime,
        EventLevel::Info,
        &EventStamp::default(),
        None,
        "persisted-before-lock",
        None,
    );

    let held_lock = open_lock_file(&spool_path).unwrap();
    held_lock.try_lock().unwrap();

    let started = std::time::Instant::now();
    let open_err = EventSpool::with_file_timeout(&spool_path, 8, Duration::from_millis(40))
        .err()
        .expect("contended with_file must time out");
    assert_eq!(open_err.kind(), io::ErrorKind::TimedOut);

    let record = spool.push(
        EventChannel::Runtime,
        EventLevel::Warning,
        &EventStamp::default(),
        None,
        "in-memory-under-contention",
        None,
    );
    assert_eq!(record.seq, 0);

    spool.record_external_drops(3);
    let page = spool.query(0, 16, None, None);
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.next_cursor, 1);
    assert_eq!(
        spool.take_uncommitted()[0].message,
        "in-memory-under-contention"
    );
    // 1 unpersisted push drop under contention + 3 explicit external drops.
    assert_eq!(page.dropped_count, 4);
    assert_eq!(spool.dropped_count(), 4);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "contended EventSpool operations must complete within bounded timeout (took {:?})",
        started.elapsed()
    );
    drop(held_lock);
}

#[test]
fn poisoned_memory_spool_fences_cursors_and_keeps_local_diagnostics() {
    let spool = EventSpool::in_memory(2);
    push_message(&spool, "before");
    let _ = std::panic::catch_unwind(|| {
        let mut state = spool.inner.lock().unwrap();
        state.next_seq = 1;
        panic!("torn cursor");
    });
    assert_eq!(push_message(&spool, "after").seq, 0);
    assert!(spool.query(0, 2, None, None).events.is_empty());
    assert_eq!(spool.take_uncommitted()[0].message, "after");
    assert_eq!(spool.dropped_count(), 2);
    assert_eq!(spool.durability_warnings(), 1);
}

#[test]
fn poisoned_disk_cache_and_gate_reconcile_before_reusing_cursors() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 8).unwrap();
    assert_eq!(push_message(&spool, "one").seq, 1);
    let _ = std::panic::catch_unwind(|| {
        let mut state = spool.inner.lock().unwrap();
        state.next_seq = u64::MAX;
        state.ring.clear();
        panic!("torn cache");
    });
    assert_eq!(push_message(&spool, "two").seq, 2);
    let _ = std::panic::catch_unwind(|| {
        let _gate = spool.write_gate.lock().unwrap();
        spool.state().ring.clear();
        panic!("interrupted writer");
    });
    assert_eq!(spool.query(0, 8, None, None).events.len(), 2);
    assert_eq!(push_message(&spool, "three").seq, 3);
    assert_eq!(spool.durability_warnings(), 2);
    assert_eq!(read_spool_file(&path).unwrap().len(), 3);
}

fn poison_cursor(spool: &EventSpool) {
    let _ = std::panic::catch_unwind(|| {
        let mut state = spool.inner.lock().unwrap();
        state.next_seq = 1;
        panic!("torn cursor");
    });
}

#[test]
fn admitted_memory_batch_rechecks_quarantine_before_each_commit() {
    let spool = EventSpool::in_memory(8);
    let first = push_message(&spool, "first");
    assert_eq!(first.seq, 1);
    let mut tail = [first.clone(), first];
    let (paused, ready) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    spool.state().after_admission = Some(Box::new(move || {
        paused.send(()).unwrap();
        wait.recv().unwrap();
    }));
    std::thread::scope(|scope| {
        scope.spawn(|| spool.append_batch(&mut tail, 3));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        poison_cursor(&spool);
        assert!(spool.state().read_only);
        resume.send(()).unwrap();
    });
    assert!(tail.iter().all(|event| event.seq == 0));
    assert_eq!(spool.take_uncommitted(), tail);
    assert_eq!(spool.dropped_count(), 3 + 1 + 2);
    assert!(spool.query(0, 8, None, None).events.is_empty());
}

fn assert_poisoned_disk_fenced(remove: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("events.jsonl");
    let spool = EventSpool::with_file(&path, 8).unwrap();
    assert_eq!(push_message(&spool, "first").seq, 1);
    poison_cursor(&spool);
    if remove {
        fs::remove_file(&path).unwrap();
    } else {
        File::create(&path).unwrap();
    }
    assert!(spool.query(0, 8, None, None).events.is_empty());
    assert_eq!(push_message(&spool, "second").seq, 0);
    assert_eq!(push_message(&spool, "third").seq, 0);
    assert_eq!(spool.take_uncommitted().len(), 2);
    assert_eq!(spool.dropped_count(), 2);
    assert_eq!(path.exists(), !remove);
}

#[test]
fn missing_history_after_poison_cannot_restart_cursors() {
    assert_poisoned_disk_fenced(true);
}

#[test]
fn empty_history_after_poison_cannot_restart_cursors() {
    assert_poisoned_disk_fenced(false);
}
