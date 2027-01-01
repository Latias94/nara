use super::*;

fn test_limits() -> ProcessLimits {
    ProcessLimits {
        memory_bytes: Some(512 << 20),
        cpu_time_secs: None,
        wall_time: Duration::from_millis(500),
        max_active_processes: None,
        read_only_fs: false,
        max_stdout_bytes: 1,
        max_stderr_bytes: 1024,
    }
}

#[cfg(unix)]
#[test]
fn abort_requires_memory_pressure() {
    use std::os::unix::process::ExitStatusExt;
    let limits = test_limits();
    let classify = |peak_memory_bytes| {
        classify_exit_breach(
            ExitStatus::from_raw(libc::SIGABRT),
            &limits,
            ProcessResourceUsage {
                peak_memory_bytes,
                cpu_time_ms: None,
            },
        )
    };
    assert_eq!(classify(None), None);
    assert_eq!(classify(Some(4 << 20)), None);
    assert_eq!(classify(Some(500 << 20)), Some(IsolatedBreach::Memory));
}

#[cfg(unix)]
#[test]
fn output_cap_survives_wall_deadline_during_termination_grace() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new("/bin/sh");
    let args = [
        "-c".into(),
        "trap '' TERM; printf overflow; exec sleep 5".into(),
    ];
    let limits = test_limits();
    let run = exchange_isolated(dir.path(), exe, &args, &[], b"", &limits, || false).unwrap();
    assert_eq!(run.breach, Some(IsolatedBreach::OutputCap));

    #[cfg(feature = "delivery")]
    {
        let result = exchange_tool_frame(
            dir.path(),
            exe,
            &args,
            b"",
            [1, 1024],
            limits.wall_time,
            || false,
        );
        assert!(
            matches!(result, Err(ToolWaitError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge)
        );
    }
}

#[test]
fn expired_exchanges_never_spawn_even_with_an_invalid_executable() {
    let missing = Path::new("__missing_tool__");
    let dir = Path::new(".");
    let limits = ProcessLimits {
        wall_time: Duration::ZERO,
        ..test_limits()
    };
    let run = exchange_isolated(dir, missing, &[], &[], b"", &limits, || false).unwrap();
    assert_eq!(run.breach, Some(IsolatedBreach::WallTime));
    assert!(run.status.is_none());
    let error = capture_stdout_with_timeout(dir, missing, &[], 1, Duration::ZERO, || false, |_| {})
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    #[cfg(feature = "delivery")]
    assert!(matches!(
        exchange_tool_frame(dir, missing, &[], b"", [1, 1], Duration::ZERO, || false),
        Err(ToolWaitError::TimedOut)
    ));
}

#[test]
fn timed_capture_latches_one_shot_cancellation_after_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let mut polls = 0;
    let error = capture_stdout_with_timeout(
        dir.path(),
        &std::env::current_exe().unwrap(),
        &["--list".into(), "--exact".into(), "__no_test__".into()],
        4096,
        Duration::from_secs(10),
        || {
            polls += 1;
            polls == 2
        },
        |_| {},
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(polls, 2);
}

#[test]
fn cancellation_reaps_a_worker_that_never_reads_stdin() {
    const HELPER: &str = "NARA_COOK_BLOCKED_STDIN_TEST";
    if std::env::var_os(HELPER).is_some() {
        std::fs::write("ready", []).unwrap();
        loop {
            thread::park();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let args = [
        "--exact".into(),
        "process::tests::cancellation_reaps_a_worker_that_never_reads_stdin".into(),
    ];
    let limits = ProcessLimits {
        wall_time: Duration::from_secs(10),
        memory_bytes: None,
        max_stdout_bytes: 64 << 10,
        ..test_limits()
    };
    let run = exchange_isolated(
        dir.path(),
        &std::env::current_exe().unwrap(),
        &args,
        &[(HELPER, OsStr::new("1"))],
        &vec![0; 4 << 20],
        &limits,
        || ready.exists(),
    )
    .unwrap();
    assert_eq!(run.breach, Some(IsolatedBreach::Cancelled));
    assert!(run.status.is_some_and(|status| !status.success()));
}

#[test]
fn drain_timeout_preserves_a_confirmed_breach_and_measurements() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ProcessLimits {
        wall_time: Duration::from_secs(10),
        max_stdout_bytes: 64 << 10,
        ..test_limits()
    };
    for cause in [
        Some(IsolatedBreach::WallTime),
        Some(IsolatedBreach::Cancelled),
        None,
    ] {
        let (mut process, writer) = SupervisedProcess::spawn_piped(
            dir.path(),
            &std::env::current_exe().unwrap(),
            &["--list".into(), "--exact".into(), "__no_test__".into()],
            &[],
            Some(&limits),
        )
        .unwrap();
        // Keep a writer outside the supervised group, just like an inherited pipe.
        let (stderr, held_writer) = LinePipe::new(OutputStream::Stderr).unwrap();
        process.stderr = stderr;
        let started = if cause == Some(IsolatedBreach::WallTime) {
            Instant::now() - limits.wall_time
        } else {
            Instant::now()
        };
        let result = exchange_worker(
            process,
            RequestPipe::new(writer, b"").unwrap(),
            started,
            &limits,
            &mut || cause == Some(IsolatedBreach::Cancelled),
        );
        drop(held_writer);
        if cause.is_some() {
            let run = result.unwrap();
            assert_eq!(run.breach, cause);
            assert!(run.status.is_some());
            assert!(run.cpu_time_ms.is_some());
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
    }
}

#[test]
fn process_resource_usage_distinguishes_unavailable_from_measured_zero() {
    let mut usage = ProcessResourceUsage::default();
    assert_eq!(usage.peak_memory_bytes, None);
    assert_eq!(usage.cpu_time_ms, None);

    // Merging an unavailable sample keeps fields as `None`.
    usage.merge_max(ProcessResourceUsage::default());
    assert_eq!(usage.peak_memory_bytes, None);
    assert_eq!(usage.cpu_time_ms, None);

    // Merging a measured zero transitions from `None` to `Some(0)` and retains peaks.
    usage.merge_max(ProcessResourceUsage {
        peak_memory_bytes: Some(4096),
        cpu_time_ms: Some(0),
    });
    assert_eq!(usage.peak_memory_bytes, Some(4096));
    assert_eq!(usage.cpu_time_ms, Some(0));

    usage.merge_max(ProcessResourceUsage {
        peak_memory_bytes: Some(2048),
        cpu_time_ms: Some(15),
    });
    assert_eq!(usage.peak_memory_bytes, Some(4096));
    assert_eq!(usage.cpu_time_ms, Some(15));
}

#[test]
fn supervised_process_samples_resource_usage_before_dropping_reaped_child() {
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    // Produce minimal stdout so the child exits immediately without blocking on a full pipe.
    let args = vec![
        OsString::from("--list"),
        OsString::from("--exact"),
        OsString::from("__nonexistent_nara_process_probe__"),
    ];

    let mut process = SupervisedProcess::spawn(dir.path(), &exe, &args).unwrap();
    // Wait for the child to exit before calling `wait()` so `advance()` reaps and drops
    // `self.child` on its very first poll before any caller drain callback runs.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !process.leader_exited().unwrap() {
        assert!(
            Instant::now() < deadline,
            "test helper did not exit in time"
        );
        thread::sleep(POLL_INTERVAL);
    }
    let status = process.wait(|| false, &mut |_| {}).unwrap();
    assert!(status.success());

    let usage = process.resource_usage();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        assert!(
            usage.peak_memory_bytes.is_some_and(|bytes| bytes > 0),
            "reaped child must report positive peak memory on Windows/Linux/macOS, got {usage:?}"
        );
        assert!(
            usage.cpu_time_ms.is_some(),
            "reaped child must report explicit CPU measurement on Windows/Linux/macOS, got {usage:?}"
        );
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    assert_eq!(usage.peak_memory_bytes, None);
}

#[test]
fn successful_worker_cannot_discard_an_unwritten_request() {
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let limits = ProcessLimits {
        memory_bytes: None,
        cpu_time_secs: None,
        wall_time: Duration::from_secs(10),
        max_active_processes: None,
        read_only_fs: false,
        max_stdout_bytes: 256 * 1024,
        max_stderr_bytes: 64 * 1024,
    };
    // The test harness exits successfully without reading stdin. Use a request
    // larger than the pipe so the writer observes the closed reader.
    let args = ["--list".into(), "--exact".into(), "__no_test__".into()];
    let error = exchange_isolated(
        dir.path(),
        &exe,
        &args,
        &[],
        &vec![0; 4 << 20],
        &limits,
        || false,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn exchange_isolated_preserves_resource_usage_for_fast_exiting_worker() {
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let args = vec![
        OsString::from("--list"),
        OsString::from("--exact"),
        OsString::from("__nonexistent_nara_process_probe__"),
    ];
    let limits = ProcessLimits {
        memory_bytes: Some(512 * 1024 * 1024),
        cpu_time_secs: Some(5),
        wall_time: Duration::from_secs(10),
        max_active_processes: Some(4),
        read_only_fs: false,
        max_stdout_bytes: 256 * 1024,
        max_stderr_bytes: 64 * 1024,
    };
    let cancelled = exchange_isolated(dir.path(), &exe, &args, &[], b"", &limits, || true).unwrap();
    assert_eq!(cancelled.breach, Some(IsolatedBreach::Cancelled));
    assert_eq!(cancelled.peak_memory_bytes, None);
    assert_eq!(cancelled.cpu_time_ms, None);

    let run = exchange_isolated(dir.path(), &exe, &args, &[], b"", &limits, || false).unwrap();
    assert!(run.status.is_some_and(|status| status.success()));
    assert_eq!(run.breach, None);
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        assert!(
            run.peak_memory_bytes.is_some_and(|bytes| bytes > 0),
            "exchange_isolated must report positive peak memory after child exit, got {:?}",
            run.peak_memory_bytes
        );
        assert!(
            run.cpu_time_ms.is_some(),
            "exchange_isolated must report explicit CPU measurement after child exit"
        );
    }
}
