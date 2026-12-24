use super::*;
use nara_input::replay::{
    RecordedActions, ReplayDivergence, ReplayMetadata, ReplayObservation, ReplayQuantity,
    ReplayQuantityMismatch, ReplayQuantityValue, ReplaySample,
};

fn journal(sample: Option<ReplaySample>, digest: u8) -> ReplayLog {
    let mut log = ReplayLog::default();
    log.push_tick(
        1,
        Duration::from_nanos(16),
        RecordedActions::default(),
        ReplayObservation {
            digest: [digest; 32],
            sample,
        },
    )
    .unwrap();
    log
}

#[test]
fn matched_native_tolerance_reports_require_sample_and_policy_coverage() {
    let quantity = |unit| ReplaySample {
        events: Vec::new(),
        quantities: vec![ReplayQuantity::new("position", unit, 0.0)],
    };
    let mut policy = ReplayTolerancePolicy::default();
    policy
        .add_quantity("position".into(), Some("m".into()), 0.1)
        .unwrap();
    let verification = ReplayVerification::CrossIsaTolerance(policy);
    for (sample, valid) in [
        (None, false),
        (Some(ReplaySample::default()), false),
        (Some(quantity("px")), false),
        (Some(quantity("m")), true),
    ] {
        let log = journal(sample, 0xab);
        let mut report = log.compare(&log);
        report.tier = verification.tier();
        assert_eq!(valid_report(&report, &log, &verification), valid);
        if !valid {
            assert!(valid_report(
                &log.compare_with(&log, &verification),
                &log,
                &verification
            ));
        }
    }
}

#[test]
fn native_reports_validate_quantity_arithmetic_and_compare_hex_as_bytes() {
    let log = |value, digest| {
        journal(
            Some(ReplaySample {
                events: Vec::new(),
                quantities: vec![ReplayQuantity::new(
                    "position",
                    "m",
                    ReplayQuantityValue::Vec2([0.0, value]),
                )],
            }),
            digest,
        )
    };
    let expected = log(0.0, 0xab);
    let actual = log(0.5, 0xcd);
    let mut policy = ReplayTolerancePolicy::default();
    policy.set_default(0.25).unwrap();
    let verification = ReplayVerification::CrossIsaTolerance(policy);
    let mut report = expected.compare_with(&actual, &verification);
    let entry = report.divergence.as_mut().unwrap();
    entry.expected_digest = Some("AB".repeat(32));
    entry.actual_digest = Some("CD".repeat(32));
    assert!(valid_report(&report, &expected, &verification));
    for index in 0..4 {
        let mut forged = report.clone();
        let Some(ReplayDivergenceDetail::Quantity {
            reason,
            component,
            absolute_error,
            actual,
            ..
        }) = &mut forged.divergence.as_mut().unwrap().detail
        else {
            panic!("missing quantity divergence");
        };
        match index {
            0 => *reason = ReplayQuantityMismatch::Shape,
            1 => *component = Some(0),
            2 => *absolute_error = Some(0.75),
            _ => actual.as_mut().unwrap().value = ReplayQuantityValue::Vec2([0.0, 0.125]),
        }
        assert!(!valid_report(&forged, &expected, &verification));
    }
    let mut exact = expected.compare(&actual);
    exact.divergence.as_mut().unwrap().expected_digest = Some("AB".repeat(32));
    assert!(valid_report(
        &exact,
        &expected,
        &ReplayVerification::BitExact
    ));
    exact.divergence.as_mut().unwrap().actual_digest = Some("ab".repeat(32));
    assert!(!valid_report(
        &exact,
        &expected,
        &ReplayVerification::BitExact
    ));
}

#[test]
fn native_tolerance_reports_accept_insufficient_observation_evidence() {
    let expected = journal(Some(ReplaySample::default()), 1);
    let actual = journal(Some(ReplaySample::default()), 2);
    let mut policy = ReplayTolerancePolicy::default();
    policy.set_default(0.1).unwrap();
    let verification = ReplayVerification::CrossIsaTolerance(policy);
    let report = expected.compare_with(&actual, &verification);
    assert_eq!(
        report.divergence.as_ref().unwrap().kind,
        ReplayDivergenceKind::InsufficientObservation
    );
    assert!(valid_report(&report, &expected, &verification));
}

#[test]
fn replay_keeps_a_one_shot_cancellation() {
    let fixture = tempfile::tempdir().unwrap();
    let log = fixture.path().join("input.json");
    std::fs::write(
        &log,
        serde_json::to_vec(&serde_json::json!({"schema_version": 1, "ticks": [{
            "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
            "actions": {"held": [], "edges": []},
        }]}))
        .unwrap(),
    )
    .unwrap();
    let mut requested = Some(true);
    let report = run_project(
        fixture.path(),
        &log,
        &ReplayRunOptions::default(),
        ProjectTrust::Trusted,
        || requested.take().unwrap_or(false),
        |_| panic!("project built after cancellation"),
        |_| {},
    );
    assert!(report.interrupted);
    assert_eq!(report.diagnostics[0].code, "nara.replay.interrupted");
}

#[test]
fn native_probe_spawn_failure_has_a_stable_diagnostic() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let log = root.join("input.json");
    std::fs::write(&log, serde_json::to_vec(&journal(None, 0)).unwrap()).unwrap();
    let baseline = Baseline::read(&log).unwrap();
    let diagnostic = run_probe(
        root,
        &root.join("missing-probe"),
        &baseline,
        &[],
        &ReplayVerification::BitExact,
        || false,
        |_| {},
    )
    .unwrap_err();
    assert_eq!(diagnostic.code, "nara.replay.probe_failed");
}

#[test]
fn cancelling_an_active_native_probe_releases_its_lock() {
    use std::{cell::Cell, fs};

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let log = root.join("input.json");
    fs::write(&log, serde_json::to_vec(&journal(None, 0)).unwrap()).unwrap();
    let baseline = Baseline::read(&log).unwrap();
    let lock = fs::File::create(root.join("probe.lock")).unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let ready = Cell::new(false);
    let started = Instant::now();
    let diagnostic = run_probe(
        root,
        &std::env::current_exe().unwrap(),
        &baseline,
        &[
            "--ignored".into(),
            "--nocapture".into(),
            "--exact".into(),
            format!("{module}::native_probe_helper").into(),
        ],
        &ReplayVerification::BitExact,
        || ready.get() || started.elapsed() >= Duration::from_secs(15),
        |line| {
            if line.text == "native probe ready" {
                assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
                ready.set(true);
            }
        },
    )
    .unwrap_err();
    assert!(ready.get(), "the probe did not signal readiness");
    assert_eq!(diagnostic.code, "nara.replay.interrupted");
    lock.try_lock()
        .expect("replay must release the probe's lock");
}

#[test]
#[ignore = "launched as a contained subprocess by the replay test"]
fn native_probe_helper() {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("probe.lock")
        .unwrap();
    lock.lock().unwrap();
    eprintln!("native probe ready");
    // Keep the child alive across spurious wakes, with a finite orphan watchdog.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        std::thread::park_timeout(remaining);
    }
}

#[test]
fn validation_rejects_contradictory_incomplete_and_exhausted_reports() {
    let log: ReplayLog =
        serde_json::from_value(serde_json::json!({"schema_version": 1, "ticks": [{
            "tick": 1, "delta": {"secs": 0, "nanos": 16}, "digest": vec![0; 32],
            "actions": {"held": [], "edges": []},
        }]}))
        .unwrap();
    let mut report = ReplayVerificationReport {
        schema_version: REPLAY_REPORT_SCHEMA_VERSION,
        tier: ReplayVerificationTier::BitExact,
        status: ReplayVerificationStatus::Incomplete,
        verified_ticks: 0,
        expected_tick_count: 1,
        actual_tick_count: 0,
        divergence: Some(ReplayDivergence {
            kind: ReplayDivergenceKind::Incomplete,
            tick: Some(1),
            expected_tick: Some(1),
            actual_tick: None,
            expected_digest: Some("00".repeat(32)),
            actual_digest: None,
            expected_delta_ns: Some(16),
            actual_delta_ns: None,
            detail: None,
        }),
        expected_metadata: ReplayMetadata::default(),
        actual_metadata: ReplayMetadata::default(),
        metadata_mismatches: vec![],
    };
    assert!(valid_report(&report, &log, &ReplayVerification::BitExact));
    report.divergence.as_mut().unwrap().actual_digest = Some("00".repeat(32));
    assert!(!valid_report(&report, &log, &ReplayVerification::BitExact));
    report.status = ReplayVerificationStatus::Exhausted;
    report.verified_ticks = 1;
    report.actual_tick_count = 2;
    report.divergence = Some(ReplayDivergence {
        kind: ReplayDivergenceKind::Exhausted,
        tick: Some(2),
        expected_tick: None,
        actual_tick: Some(2),
        expected_digest: None,
        actual_digest: None,
        expected_delta_ns: None,
        actual_delta_ns: None,
        detail: None,
    });
    assert!(valid_report(&report, &log, &ReplayVerification::BitExact));
    report.divergence.as_mut().unwrap().expected_delta_ns = Some(16);
    assert!(!valid_report(&report, &log, &ReplayVerification::BitExact));
}

#[test]
fn native_reports_validate_empty_frame_divergence_against_the_baseline() {
    let expected = journal(None, 0);
    let mut actual = serde_json::to_value(&expected).unwrap();
    actual["ticks"][0]["preceding_empty_frames"] = serde_json::json!(["active"]);
    let actual: ReplayLog = serde_json::from_value(actual).unwrap();
    let verification = ReplayVerification::BitExact;
    let mut report = expected.compare_execution(&actual, &verification);
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert!(valid_report(&report, &expected, &verification));
    let Some(ReplayDivergenceDetail::EmptyFrames { actual_count, .. }) =
        report.divergence.as_mut().unwrap().detail.as_mut()
    else {
        panic!("expected an empty-frame mismatch");
    };
    *actual_count = 0;
    assert!(!valid_report(&report, &expected, &verification));
}

#[cfg(unix)]
#[test]
fn exchange_is_private_and_fifo_logs_are_rejected() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    };

    let exchange = private_exchange().unwrap();
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(exchange.path()), 0o700);
    let input = exchange.path().join("input.json");
    create_input(&input).unwrap();
    assert_eq!(mode(&input), 0o600);
    assert_eq!(
        create_input(&input).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    let fifo = exchange.path().join("input.fifo");
    let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert_eq!(
        read_json::<ReplayLog>(&fifo).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}
