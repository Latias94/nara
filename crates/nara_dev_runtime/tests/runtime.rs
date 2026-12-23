#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    thread,
    time::{Duration, Instant},
};

use nara_app::{App, AppExit, CoreStage, RuntimeInstance, RuntimeTimeSettings};
use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevChannelHost, DevControlCommand as Command, DevControlEvent as Event,
    DevControlRequest, DevFrameKind, DevLaunchConfig as LaunchDto,
};
use nara_dev_runtime::{
    DevAudioMode, DevLaunchConfig, DevLaunchMode, DevLaunchPlugin, DevRuntimeHost,
    DevRuntimeProviders, SimulationRunner,
};
use nara_ecs::{ResMut, Resource, World};

fn pair() -> (DevChannelHost, DevChannelClient) {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let peer = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    (host, peer)
}

fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "dev runtime did not make progress"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn launch_configuration_round_trips_and_checks_geometry() {
    let mut dto = LaunchDto::new(DevLaunchMode::Offscreen);
    for extent in [16_384, 16_385, u32::MAX] {
        for width in [true, false] {
            let mut config = dto;
            if width {
                config.logical_width = extent;
                config.physical_width = extent;
            } else {
                config.logical_height = extent;
                config.physical_height = extent;
            }
            assert_eq!(config.encode_env().is_ok(), extent == 16_384);
        }
    }
    assert_eq!(dto.audio_mode(), DevAudioMode::Mock);
    dto.scale_factor = 2.0;
    assert!(DevLaunchConfig::try_from(dto).is_err());
    dto.logical_width /= 2;
    dto.logical_height /= 2;
    dto.safe_area_insets.left = 12.0;
    let encoded = dto.encode_env().unwrap();
    let launch = DevLaunchConfig::try_from(LaunchDto::decode_env(&encoded).unwrap()).unwrap();
    assert_eq!(*launch, dto);
    let window = launch.virtual_window("HUD");
    assert_eq!(window.id, nara_window::WindowId::PRIMARY);
    assert_eq!(window.resolution.safe_area_insets.left, 12.0);
    assert_eq!(window.resolution.scale_factor, 2.0);
    assert!(LaunchDto::decode_env(&(encoded + ",unknown")).is_err());
    for invalid in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
        dto.scale_factor = invalid;
        assert!(DevLaunchConfig::try_from(dto).is_err());
    }
    assert_eq!(
        LaunchDto::new(DevLaunchMode::Windowed).audio_mode(),
        DevAudioMode::Device
    );
}

#[test]
fn window_only_verification_rejects_non_desktop_launch_modes() {
    for flag in [
        "--verify-first-present",
        "--verify-gameplay",
        "--verify-window",
    ] {
        DevLaunchMode::Windowed.require_windowed(flag).unwrap();
        for mode in [DevLaunchMode::Headless, DevLaunchMode::Offscreen] {
            let message = mode.require_windowed(flag).unwrap_err().to_string();
            assert!(
                message.contains(flag)
                    && message.contains("windowed")
                    && message.contains("NARA_DEV_LAUNCH_CONFIG")
            );
        }
    }
}

#[derive(Default, Resource)]
struct Counts {
    maintenance: u32,
    fixed: u32,
    updates: u32,
}

#[test]
fn headless_loopback_keeps_gameplay_paused_until_stepped() {
    let (mut channel, peer) = pair();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    let runner = thread::spawn(move || {
        let mut app = App::new();
        let mut dto = LaunchDto::new(DevLaunchMode::Headless);
        dto.initially_paused = true;
        app.add_plugin(DevLaunchPlugin::new(
            Ok(dto.try_into().unwrap()),
            None,
            |world| world.resource::<Counts>().maintenance >= 3,
        ))
        .unwrap();
        app.init_resource::<Counts>().unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<DevRuntimeProviders>()
            .maintain(|world: &mut World| {
                world.resource_mut::<Counts>().maintenance += 1;
            });
        app.add_systems(CoreStage::FixedUpdate, |mut c: ResMut<Counts>| c.fixed += 1)
            .unwrap();
        app.add_systems(CoreStage::Update, |mut c: ResMut<Counts>| c.updates += 1)
            .unwrap();
        app.add_systems(CoreStage::TaskUpdate, move |world: &mut World| {
            let counts = world.resource::<Counts>();
            if counts.updates > 0 && world.resource::<RuntimeTimeSettings>().paused() {
                let _ = done_tx.try_send((counts.fixed, counts.updates));
            }
        })
        .unwrap();
        SimulationRunner::start(
            app,
            DevRuntimeHost::new(DevLaunchMode::Headless, Some(peer)),
        )
        .unwrap()
        .run()
        .unwrap()
    });
    let readiness = wait_for(|| {
        let frame = channel.try_recv().unwrap()?;
        match Event::from_frame(&frame).unwrap() {
            Event::Readiness(ready) if ready.is_ready() => Some(ready),
            _ => None,
        }
    });
    assert!(!readiness.output_applicable && !readiness.first_output_ready);
    let mut send = |command: Command, lease_id: Option<u64>| {
        let sequence = wait_for(|| {
            channel
                .send_frame(
                    DevControlRequest {
                        command: command.clone(),
                        lease_id,
                    }
                    .into_frame(),
                )
                .ok()
        });
        wait_for(|| {
            let frame = channel.try_recv().unwrap()?;
            (frame.kind == DevFrameKind::Ack && frame.sequence == sequence)
                .then(|| Event::from_frame(&frame).unwrap())
        })
    };
    let Event::LeaseGranted { lease_id } = send(
        Command::AcquireLease {
            client_id: "one".into(),
        },
        None,
    ) else {
        panic!("lease not granted")
    };
    assert!(matches!(
        send(
            Command::AcquireLease {
                client_id: "two".into()
            },
            None
        ),
        Event::Rejected { .. }
    ));
    assert!(matches!(
        send(Command::StepHostFrame, None),
        Event::Rejected { .. }
    ));
    assert_eq!(
        send(Command::StepFixed { ticks: 3 }, Some(lease_id)),
        Event::Stepped
    );
    assert_eq!(send(Command::StepHostFrame, Some(lease_id)), Event::Stepped);
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        (3, 1)
    );
    assert!(matches!(
        send(Command::ReleaseLease { lease_id }, None),
        Event::LeaseRevoked { .. }
    ));
    assert!(matches!(
        send(Command::Resume, Some(lease_id)),
        Event::Rejected { .. }
    ));
    let Event::LeaseGranted { lease_id: next } = send(
        Command::AcquireLease {
            client_id: "two".into(),
        },
        None,
    ) else {
        panic!("replacement lease not granted")
    };
    assert_ne!(lease_id, next);
    assert_eq!(send(Command::Resume, Some(next)), Event::Running);
    assert_eq!(send(Command::Pause, Some(next)), Event::Paused);
    assert_eq!(send(Command::Stop, Some(next)), Event::Stopped);
    assert_eq!(runner.join().unwrap(), AppExit::Requested);
}

#[test]
fn readiness_requires_registered_content_and_output_evidence() {
    #[derive(Default, Resource)]
    struct Facts {
        content: bool,
        output: Option<u64>,
    }
    let mut app = App::new();
    app.init_resource::<Facts>()
        .unwrap()
        .init_resource::<DevRuntimeProviders>()
        .unwrap();
    let mut providers = app
        .world_mut()
        .unwrap()
        .resource_mut::<DevRuntimeProviders>();
    providers.observe(|world: &World| world.resource::<Facts>().content);
    providers.set_output(|world: &World| world.resource::<Facts>().output);
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Offscreen, None);
    host.poll_commands(&mut runtime).unwrap();
    assert!(host.readiness().simulation_ready);
    assert!(host.readiness().output_applicable);
    assert!(!host.readiness().is_ready());
    runtime.drive(Duration::ZERO).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<Facts>().output = Some(1))
        })
        .unwrap();
    host.poll_commands(&mut runtime).unwrap();
    assert!(!host.readiness().first_output_ready);
    // The renderer skipped the next submission, leaving the last successful frame intact.
    runtime.drive(Duration::ZERO).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<Facts>().content = true)
        })
        .unwrap();
    host.poll_commands(&mut runtime).unwrap();
    assert!(host.readiness().content_ready);
    assert!(!host.readiness().first_output_ready);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<Facts>().output = Some(2))
        })
        .unwrap();
    host.poll_commands(&mut runtime).unwrap();
    assert!(host.readiness().is_ready());
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<Facts>().output = None)
        })
        .unwrap();
    host.poll_commands(&mut runtime).unwrap();
    assert!(!host.readiness().is_ready());
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<Facts>().content = false)
        })
        .unwrap();
    host.poll_commands(&mut runtime).unwrap();
    assert!(!host.readiness().content_ready);
    runtime.finish().unwrap();
}
