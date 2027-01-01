#![cfg(feature = "workflow")]
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    env,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use nara_app::{App, CoreStage};
use nara_dev_protocol::dev_channel::{DevChannelClient, DevControlEvent, SessionReadiness};
use nara_dev_runtime::DevRuntimeHost;
use nara_dev_runtime::{DevLaunchConfig as RuntimeConfig, DevLaunchPlugin, SimulationRunner};
use nara_project::dev_session::MAX_STEP_FIXED_TICKS;
use nara_project::dev_session::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec, DevSessionStop,
};

const CHILD_MODE: &str = "NARA_TEST_SESSION_CHILD";
const DESCENDANT_ADDR: &str = "NARA_TEST_SESSION_DESCENDANT";

#[test]
fn game_child() {
    let Ok(mode) = env::var(CHILD_MODE) else {
        return;
    };
    if mode == "hold-ready" {
        std::fs::write("spawned", b"").unwrap();
        loop {
            thread::park();
        }
    }
    if mode == "plain" {
        return;
    }
    if mode == "descendant" {
        let mut peer = TcpStream::connect(env::var(DESCENDANT_ADDR).unwrap()).unwrap();
        peer.write_all(b"x").unwrap();
        loop {
            thread::park();
        }
    }
    if env::var_os(DESCENDANT_ADDR).is_some() {
        let mut descendant = Command::new(env::current_exe().unwrap());
        descendant
            .args(["--exact", "game_child"])
            .env(CHILD_MODE, "descendant");
        // The supervisor's process tree owns the descendant even when the game exits first.
        #[allow(clippy::zombie_processes)]
        let _descendant = descendant.spawn().unwrap();
    }
    let launch = RuntimeConfig::from_env().unwrap().unwrap();
    let mut app = App::new();
    if mode == "slow-step" {
        app.add_systems(CoreStage::FixedUpdate, || {
            // The parent arms the gate only after the runtime acknowledges Pause.
            if std::path::Path::new("step.lock").try_exists().unwrap() {
                let gate = std::fs::File::open("step.lock").unwrap();
                std::fs::write("step.entered", []).unwrap();
                gate.lock().unwrap();
            }
        })
        .unwrap();
    }
    if matches!(mode.as_str(), "logs" | "late" | "wrong-mode") {
        let peer = DevChannelClient::connect_from_env().unwrap().unwrap();
        let active = match (mode.as_str(), launch.mode) {
            ("wrong-mode", DevLaunchMode::Windowed) => DevLaunchMode::Offscreen,
            ("wrong-mode", _) => DevLaunchMode::Windowed,
            _ => DevLaunchMode::Headless,
        };
        let ready = SessionReadiness {
            simulation_ready: true,
            content_ready: true,
            first_output_ready: active.output_applicable(),
            ..SessionReadiness::starting(active)
        };
        let signal = (mode == "logs")
            .then(|| TcpStream::connect(env::var("NARA_TEST_LOG_ADDR").unwrap()).unwrap());
        let gate = (mode == "late")
            .then(|| TcpStream::connect(env::var("NARA_LEASE_GATE").unwrap()).unwrap());
        peer.sender()
            .send_frame(DevControlEvent::Readiness(ready).into_frame(0))
            .unwrap();
        peer.flush(Duration::from_secs(1)).unwrap();
        if let Some(mut signal) = signal {
            signal.read_exact(&mut [0]).unwrap();
            let log = vec![b'x'; 512 * 1024];
            io::stdout().write_all(&log).unwrap();
            io::stdout().flush().unwrap();
            io::stderr().write_all(&log).unwrap();
            signal.write_all(b"!").unwrap();
        } else if let Some(mut gate) = gate {
            // The parent releases the guest only after observing the lease timeout.
            gate.set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            gate.read_exact(&mut [0]).unwrap();
        }
        SimulationRunner::start(app, DevRuntimeHost::new(active, Some(peer)))
            .unwrap()
            .run()
            .unwrap();
        return;
    }
    app.add_plugin(DevLaunchPlugin::new(
        Ok(launch),
        Some(SimulationRunner::run_app),
        move |_| true,
    ))
    .unwrap();
    app.run().unwrap();
}

fn spec(mode: &str) -> DevSessionSpec {
    DevSessionSpec {
        executable: env::current_exe().unwrap(),
        args: vec!["--exact".into(), "game_child".into()],
        working_dir: env::current_dir().unwrap(),
        launch: DevLaunchConfig::new(DevLaunchMode::Headless),
        startup_timeout: Duration::from_secs(10),
        extra_env: vec![(CHILD_MODE.into(), mode.into())],
    }
}

#[test]
fn session_starts_controls_and_retires_the_real_process_tree() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut spec = spec("game");
    spec.extra_env.push((
        DESCENDANT_ADDR.into(),
        listener.local_addr().unwrap().to_string().into(),
    ));
    let mut session = DevSession::spawn(spec).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut descendant, _) = loop {
        match listener.accept() {
            Ok(peer) => break peer,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(2))
            }
            Err(error) => panic!("descendant did not start: {error}"),
        }
    };
    descendant
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut byte = [0];
    descendant.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"x");
    let readiness = session.readiness().unwrap();
    assert!(readiness.is_ready() && !readiness.output_applicable && !readiness.first_output_ready);
    assert!(matches!(
        session.pause(),
        Err(DevSessionError::LeaseRequired)
    ));
    let first = session.acquire_mutation_lease("first").unwrap();
    assert!(matches!(
        session.acquire_mutation_lease("second"),
        Err(DevSessionError::Rejected(_))
    ));
    session.pause().unwrap();
    session.step_fixed(3).unwrap();
    session.step_host_frame().unwrap();
    session.release_mutation_lease(first).unwrap();
    let next = session.acquire_mutation_lease("second").unwrap();
    assert_ne!(first, next);
    assert!(matches!(
        session.release_mutation_lease(first),
        Err(DevSessionError::Rejected(_))
    ));
    session.resume().unwrap();
    assert_eq!(session.stop().unwrap(), DevSessionStop::Graceful);
    assert_eq!(session.stop().unwrap(), DevSessionStop::AlreadyStopped);
    let closed = descendant.read(&mut byte);
    assert!(
        matches!(closed, Ok(0))
            || closed.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
    );
}

#[test]
fn executable_without_runtime_hook_is_reported_as_unsupported() {
    assert!(matches!(
        DevSession::spawn(spec("plain")),
        Err(DevSessionError::UnsupportedTakeover { .. } | DevSessionError::ExitedEarly(_))
    ));
}

#[test]
fn authenticated_child_rejects_a_mismatched_output_mode() {
    let mut spec = spec("game");
    spec.launch.mode = DevLaunchMode::Offscreen;
    spec.startup_timeout = Duration::from_millis(500);
    // A headless runner authenticates but cannot claim output for this launch.
    assert!(matches!(
        DevSession::spawn(spec),
        Err(DevSessionError::UnsupportedTakeover { .. })
    ));
}

#[test]
fn idle_supervisor_drains_both_pipes_after_readiness() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut spec = spec("logs");
    spec.extra_env.push((
        "NARA_TEST_LOG_ADDR".into(),
        listener.local_addr().unwrap().to_string().into(),
    ));
    let mut session = DevSession::spawn(spec).unwrap();
    let (mut signal, _) = listener.accept().unwrap();
    signal
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    signal.write_all(b"!").unwrap();
    // Neither a control call nor a session poll may be needed to unblock the writer.
    let mut done = [0];
    signal.read_exact(&mut done).unwrap();
    assert_eq!(done, *b"!");
    session.acquire_mutation_lease("logs").unwrap();
    session.pause().unwrap();
    assert_eq!(session.stop().unwrap(), DevSessionStop::Graceful);
}

#[test]
fn late_lease_ack_recovers_and_can_stop() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut spec = spec("late");
    spec.extra_env.push((
        "NARA_LEASE_GATE".into(),
        listener.local_addr().unwrap().to_string().into(),
    ));
    let mut session = DevSession::spawn(spec).unwrap();
    assert!(matches!(
        session.acquire_mutation_lease("late"),
        Err(DevSessionError::ControlTimedOut)
    ));
    // The guest connects before announcing readiness.
    listener.set_nonblocking(true).unwrap();
    listener.accept().unwrap().0.write_all(b"!").unwrap();
    session.readiness().unwrap();
    session.pause().unwrap();
    let lease = session.acquire_mutation_lease("late").unwrap();
    assert_eq!(session.acquire_mutation_lease("late").unwrap(), lease);
    assert_eq!(session.stop().unwrap(), DevSessionStop::Graceful);
}

#[test]
fn fixed_batches_are_bounded_and_run_without_per_tick_delays() {
    let mut session = DevSession::spawn(spec("game")).unwrap();
    session.acquire_mutation_lease("fixed").unwrap();
    session.pause().unwrap();
    for ticks in [0, MAX_STEP_FIXED_TICKS + 1] {
        assert!(matches!(
            session.step_fixed(ticks),
            Err(DevSessionError::InvalidSpec(_))
        ));
    }
    let started = Instant::now();
    session
        .step_fixed_with_timeout(MAX_STEP_FIXED_TICKS, Duration::from_secs(3))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(session.stop().unwrap(), DevSessionStop::Graceful);
}

#[test]
fn step_timeout_retires_the_session_before_returning() {
    let root = tempfile::tempdir().unwrap();
    let mut game = spec("slow-step");
    game.working_dir = root.path().to_owned();
    let mut session = DevSession::spawn(game).unwrap();
    session.acquire_mutation_lease("fixed").unwrap();
    session.pause().unwrap();
    let gate = std::fs::File::create(root.path().join("step.lock")).unwrap();
    gate.lock().unwrap();
    // Stop runs on the blocked simulation thread. The independent process pump must reap it.
    assert!(matches!(
        session.step_fixed_with_timeout(MAX_STEP_FIXED_TICKS, Duration::from_millis(80)),
        Err(DevSessionError::ControlTimedOut)
    ));
    drop(gate);
    assert!(root.path().join("step.entered").is_file());
    assert_eq!(session.stop().unwrap(), DevSessionStop::AlreadyStopped);
}

#[test]
fn output_modes_are_not_interchangeable() {
    for mode in [DevLaunchMode::Windowed, DevLaunchMode::Offscreen] {
        let mut spec = spec("wrong-mode");
        spec.launch.mode = mode;
        assert!(matches!(
            DevSession::spawn(spec),
            Err(DevSessionError::UnsupportedTakeover { .. })
        ));
    }
}

#[test]
fn cancellation_interrupts_startup_and_reaps_the_pending_process() {
    let pending = DevSession::spawn_process(spec("game")).unwrap();
    let mut checks = 0;
    let result = pending.wait_ready_cancellable(Duration::from_secs(30), || {
        checks += 1;
        true
    });
    assert!(matches!(result, Err(DevSessionError::Cancelled)));
    assert_eq!(checks, 1);
}

#[test]
fn cancelled_supervised_and_replay_startup_reap_unready_children() {
    use nara_project::dev_session::{events::EventSpool, rebuild::CandidateRebuildCoordinator};
    for staged in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut game = spec("hold-ready");
        game.working_dir = root.path().to_owned();
        let cancel = || root.path().join("spawned").exists();
        let result = if staged {
            CandidateRebuildCoordinator::start_cancellable(game, EventSpool::in_memory(8), cancel)
                .map(drop)
        } else {
            DevSession::spawn_supervised(game, "replay", cancel).map(drop)
        };
        assert!(
            matches!(result, Err(DevSessionError::Cancelled)),
            "{result:?}"
        );
        assert!(
            !nara_core::ProjectWorkspaceLayout::new(root.path())
                .rebuild_generation_dir(1)
                .exists()
        );
    }
}
