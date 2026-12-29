use super::replay::{recording, spec, stamp};
use nara_dev_protocol::rebuild::{
    RebuildHandoverStatus as Status, RebuildStage, ReplayExecutionMode,
};
use nara_project::dev_session::{
    events::{EventChannel, EventSpool},
    rebuild::{CandidateRebuildCoordinator, CandidateRebuildRequest},
};
use std::{env, fs};
#[test]
fn presentation_modes_keep_their_readiness_contract_on_cutover() {
    use nara_project::dev_session::DevLaunchMode;
    for mode in [DevLaunchMode::Offscreen, DevLaunchMode::Windowed] {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = spec(dir.path());
        launch.launch.mode = mode;
        launch.launch.initially_paused = false;
        let mut owner =
            CandidateRebuildCoordinator::start(launch, EventSpool::in_memory(32)).unwrap();
        let outcome = owner.rebuild(
            request(),
            &mut || false,
            |_| Ok(env::current_exe().unwrap()),
        );
        assert_eq!(
            outcome.report.status,
            Status::Switched,
            "{:?}",
            outcome.diagnostics
        );
        let ready = owner.active().readiness().unwrap();
        assert_eq!(ready.active_mode, mode);
        assert!(ready.output_applicable && ready.first_output_ready);
        assert_eq!(stamp(owner.active()).fixed_tick, 5);
        owner.active().stop().unwrap();
    }
}
fn request() -> CandidateRebuildRequest {
    CandidateRebuildRequest {
        replay: recording().into(),
        target_tick: Some(4),
        ..Default::default()
    }
}
#[test]
fn immutable_generations_survive_compiler_launch_and_regression_failures() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let events = EventSpool::in_memory(128);
    let mut owner = CandidateRebuildCoordinator::start(spec(root), events.clone()).unwrap();
    let a = stamp(owner.active());
    let path_a = owner.executable().to_owned();
    assert!(path_a.parent().unwrap().ends_with("gen-1"));
    let failed = owner.rebuild(request(), &mut || false, |ds| {
        ds.push(nara_cook::diagnostics::Diagnostic::error(
            "E0001",
            "build",
            "fixture compiler error",
        ));
        Err("failed".into())
    });
    assert_eq!(failed.report.status, Status::CompileFailedKeptPrevious);
    assert_eq!(failed.diagnostics[0].code, "E0001");
    assert_eq!(stamp(owner.active()).session_epoch, a.session_epoch);
    owner.active().step_fixed(1).unwrap();
    assert_eq!(stamp(owner.active()).fixed_tick, 1);
    let source = root.join(if cfg!(windows) { "game.exe" } else { "game" });
    fs::copy(env::current_exe().unwrap(), &source).unwrap();
    fs::write(source.with_extension("pdb"), b"symbols").unwrap();
    let b = owner.rebuild(request(), &mut || false, |_| Ok(source.clone()));
    assert_eq!(b.report.status, Status::Switched, "{:?}", b.diagnostics);
    assert_eq!(b.report.generation, 2);
    assert_eq!(
        b.report.stages.iter().map(|t| t.stage).collect::<Vec<_>>(),
        RebuildStage::ALL
    );
    let path_b = owner.executable().to_owned();
    assert_eq!(
        path_b,
        root.join(b.report.candidate_binary.unwrap())
            .canonicalize()
            .unwrap()
    );
    assert_eq!(fs::read(path_b.with_extension("pdb")).unwrap(), b"symbols");
    assert_eq!(
        b.report.candidate_binary_digest.unwrap(),
        blake3::hash(&fs::read(&path_b).unwrap())
            .to_hex()
            .to_string()
    );
    let epoch_b = stamp(owner.active()).session_epoch;
    assert_ne!(epoch_b, a.session_epoch);
    fs::write(&source, b"broken executable").unwrap();
    let broken = owner.rebuild(request(), &mut || false, |_| Ok(source.clone()));
    assert_eq!(broken.report.status, Status::LaunchFailedKeptPrevious);
    assert_eq!(stamp(owner.active()).session_epoch, epoch_b);
    owner.active().step_fixed(1).unwrap();
    assert_eq!(stamp(owner.active()).fixed_tick, 6);
    fs::write(root.join("fail_handshake"), []).unwrap();
    let early = owner.rebuild(
        request(),
        &mut || false,
        |_| Ok(env::current_exe().unwrap()),
    );
    assert_eq!(early.report.status, Status::LaunchFailedKeptPrevious);
    assert_eq!(
        early.report.stages.last().unwrap().stage,
        RebuildStage::HandshakeReady
    );
    fs::remove_file(root.join("fail_handshake")).unwrap();
    assert_eq!(stamp(owner.active()).session_epoch, epoch_b);
    fs::write(root.join("changed"), []).unwrap();
    let bad = owner.rebuild(
        request(),
        &mut || false,
        |_| Ok(env::current_exe().unwrap()),
    );
    assert_eq!(bad.report.status, Status::ReplayDivergedKeptPrevious);
    assert!(bad.diagnostics.iter().any(|d| d.message.contains("tick 3")));
    assert_eq!(stamp(owner.active()).session_epoch, epoch_b);
    let c = owner.rebuild(
        CandidateRebuildRequest {
            mode: ReplayExecutionMode::Reconstruction,
            ..request()
        },
        &mut || false,
        |_| Ok(env::current_exe().unwrap()),
    );
    assert_eq!(c.report.status, Status::Switched, "{:?}", c.diagnostics);
    assert_eq!(c.report.generation, 3);
    assert_eq!(c.report.resumed_tick, 5);
    assert!(c.report.t_plus_one_verified);
    assert_eq!(c.replay.unwrap().diverged_ticks, [3]);
    assert_ne!(stamp(owner.active()).session_epoch, epoch_b);
    assert!(!path_a.exists() && path_b.exists());
    assert_eq!(c.report.latency_summary.len(), 8);
    for s in c.report.latency_summary {
        assert!(s.samples >= 2 && s.p50_ms <= s.p95_ms && s.p95_ms <= s.max_ms)
    }
    let page = events.query(0, 128, Some(&[EventChannel::BuildStage]), None);
    assert!(page.events.len() >= 32);
    assert!(page.events.iter().any(|e| e.message == "Compile failed"));
    owner.active().stop().unwrap();
}

#[test]
fn advanced_session_requires_coverage_before_compile_and_explicit_reset() {
    let dir = tempfile::tempdir().unwrap();
    let mut owner =
        CandidateRebuildCoordinator::start(spec(dir.path()), EventSpool::in_memory(32)).unwrap();
    owner.active().step_fixed(7).unwrap();
    let before = stamp(owner.active());
    for replay in [Default::default(), recording().into()] {
        let result = owner.rebuild(
            CandidateRebuildRequest {
                replay,
                ..Default::default()
            },
            &mut || false,
            |_| panic!("must not compile"),
        );
        assert_eq!(result.report.stages.len(), 1);
        assert_eq!(result.report.stages[0].stage, RebuildStage::Prepare);
        assert_eq!(result.report.target_tick, 7);
        assert_eq!(result.report.resumed_tick, 7);
        assert!(result.diagnostics[0].message.contains("--target-tick 0"));
        assert_eq!(stamp(owner.active()).session_epoch, before.session_epoch);
    }
    let cancelled = std::cell::Cell::new(false);
    let result = owner.rebuild(request(), &mut || cancelled.get(), |_| {
        cancelled.set(true);
        Ok(env::current_exe().unwrap())
    });
    assert_eq!(result.report.status, Status::Cancelled);
    assert_eq!(stamp(owner.active()).fixed_tick, 7);
    let reset = owner.rebuild(
        CandidateRebuildRequest {
            target_tick: Some(0),
            ..Default::default()
        },
        &mut || false,
        |_| Ok(env::current_exe().unwrap()),
    );
    assert_eq!(reset.report.status, Status::Switched);
    assert_eq!(stamp(owner.active()).fixed_tick, 1);
    let path = owner.executable().to_owned();
    owner.stop_and_cleanup().unwrap();
    assert!(!path.parent().unwrap().exists());
}

#[test]
fn cutover_protects_the_previous_generation_until_process_exit() {
    use nara_project::dev_session::rebuild::CleanupGuard;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut owner =
        CandidateRebuildCoordinator::start(spec(root), EventSpool::in_memory(16)).unwrap();
    let lease = owner.executable().with_file_name(".active");
    fs::write(root.join("hold_retirement"), []).unwrap();
    std::thread::scope(|scope| {
        let cleanup = scope.spawn(|| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !root.join("retiring").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::park_timeout(std::time::Duration::from_millis(5));
            }
            let _guard = CleanupGuard::acquire(root).unwrap();
            let probe = fs::File::open(&lease).unwrap();
            let blocked = matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock));
            fs::remove_file(root.join("hold_retirement")).unwrap();
            assert!(blocked);
        });
        let outcome = owner.rebuild(
            request(),
            &mut || false,
            |_| Ok(env::current_exe().unwrap()),
        );
        assert_eq!(outcome.report.status, Status::Switched);
        cleanup.join().unwrap();
    });
    fs::File::open(lease).unwrap().try_lock().unwrap();
    owner.stop_and_cleanup().unwrap();
}

#[test]
fn cancellation_during_candidate_observe_preserves_the_original_and_releases_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let mut owner =
        CandidateRebuildCoordinator::start(spec(dir.path()), EventSpool::in_memory(16)).unwrap();
    let epoch = stamp(owner.active()).session_epoch;
    fs::write(dir.path().join("hold_initial_observe"), []).unwrap();
    let marker = dir.path().join("observing_candidate");
    let result = owner.rebuild(request(), &mut || marker.exists(), |_| {
        Ok(env::current_exe().unwrap())
    });
    assert_eq!(
        result.report.status,
        Status::Cancelled,
        "{:?}",
        result.diagnostics
    );
    assert_eq!(
        result.report.stages.last().unwrap().stage,
        RebuildStage::HandshakeReady
    );
    assert!(marker.exists());
    assert_eq!(stamp(owner.active()).session_epoch, epoch);
    assert!(
        !nara_core::ProjectWorkspaceLayout::new(dir.path())
            .rebuild_generation_dir(2)
            .exists()
    );
    owner.stop_and_cleanup().unwrap();
}
