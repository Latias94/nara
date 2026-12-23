#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    env,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_dev_runtime::{DevLaunchConfig as RuntimeConfig, DevLaunchPlugin, SimulationRunner};
use nara_dev_session::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec, DevSessionStop,
};

const CHILD_MODE: &str = "NARA_TEST_SESSION_CHILD";
const DESCENDANT_ADDR: &str = "NARA_TEST_SESSION_DESCENDANT";

#[test]
fn game_child() {
    let Ok(mode) = env::var(CHILD_MODE) else {
        return;
    };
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
        let _descendant = descendant.spawn().unwrap();
    }
    let launch = RuntimeConfig::from_env().unwrap().unwrap();
    let mut app = App::new();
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
                thread::sleep(Duration::from_millis(5))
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
