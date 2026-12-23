use std::thread;

use nara_dev_protocol::dev_channel::{
    DevChannelHost, DevFrameEncoding, TOPIC_BRIDGE, TOPIC_TELEMETRY,
};

use super::{
    super::{DEFAULT_NATIVE_RETIREMENT_BUDGET, NoPresentationDriver, WinitApp},
    *,
};
use crate::WindowPlugin;

fn session() -> WinitSession {
    let mut app = App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    session_with_app(app)
}

fn session_with_app(app: App) -> WinitSession {
    let mut app = WinitApp::new(
        RuntimeInstance::start(app).unwrap(),
        Box::new(NoPresentationDriver),
        WinitControlFlow::Poll,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.set_native_resumed(true);
    WinitSession {
        app: Some(app),
        event_loop: None,
        executed: false,
    }
}

#[derive(Default)]
struct TestHooks {
    ready: bool,
    announced: usize,
}

impl SupervisedPlayHooks for TestHooks {
    fn is_ready(&mut self, _world: &World) -> bool {
        self.ready
    }

    fn on_ready(&mut self, _world: &World) {
        self.announced += 1;
    }

    fn on_channel_frame(
        &mut self,
        _session: &mut WinitSession,
        frame: DevChannelFrame,
        responder: &DevChannelSender,
    ) -> Result<bool, Box<dyn Error>> {
        if matches!(frame.topic.as_str(), "test.flood" | TOPIC_TELEMETRY) {
            return Ok(true);
        }
        assert!(matches!(frame.topic.as_str(), TOPIC_BRIDGE | "test.echo"));
        assert_eq!(frame.kind, DevFrameKind::Request);
        responder.send_frame(DevChannelFrame::ack(
            frame.sequence,
            frame.topic,
            frame.encoding,
            frame.payload,
        ))?;
        Ok(true)
    }
}

fn pump(session: &mut WinitSession) -> WinitRunProgress {
    session.poll_with(|app, _, _| {
        let now = Instant::now();
        if app.shutdown.is_started() {
            app.poll_native_shutdown_once(now);
        } else {
            app.service_boundary_transition(now);
        }
        false
    })
}

fn receive(
    host: &mut DevChannelHost,
    session: &mut WinitSession,
    protocol: &mut PlayProtocol<'_>,
    hooks: &mut impl SupervisedPlayHooks,
    mut matches: impl FnMut(&DevChannelFrame) -> bool,
) -> DevChannelFrame {
    let start = Instant::now();
    loop {
        let progress = pump(session);
        protocol.advance(session, progress, hooks).unwrap();
        while let Some(frame) = host.try_recv().unwrap() {
            if matches(&frame) {
                return frame;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "no matching channel frame"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn installed_bridge_receives_authoritative_pause_and_step_boundaries_over_loopback() {
    #[derive(nara_ecs::Resource)]
    struct LiveValue {
        epoch: u64,
        value: u8,
    }

    let endpoint = LiveBridgePlugin::new(
        |world, epoch| {
            world.insert_resource(LiveValue { epoch, value: 3 });
            Ok(())
        },
        |world, stamp, encoding, bytes| {
            assert_eq!(encoding, DevFrameEncoding::Binary);
            assert_eq!(stamp.sample_phase, LiveSamplePhase::Paused);
            let mut live = world.resource_mut::<LiveValue>();
            assert_eq!(stamp.session_epoch, live.epoch);
            if let &[generation, value] = bytes {
                let accepted = u64::from(generation) == stamp.control_gen;
                if accepted {
                    live.value = value;
                }
                Ok((vec![u8::from(accepted)], accepted))
            } else {
                let mut reply = vec![live.value];
                reply.extend(stamp.session_epoch.to_le_bytes());
                reply.extend(stamp.control_gen.to_le_bytes());
                reply.extend(stamp.fixed_tick.to_le_bytes());
                Ok((reply, false))
            }
        },
    );
    let mut app = App::new();
    app.add_plugins((WindowPlugin::default(), endpoint))
        .unwrap();
    let mut session = session_with_app(app);
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let mut protocol = PlayProtocol::new(Some(&client));
    let mut hooks = TestHooks {
        ready: true,
        ..Default::default()
    };
    receive(
        &mut host,
        &mut session,
        &mut protocol,
        &mut hooks,
        |frame| frame.topic == TOPIC_CONTROL,
    );
    let mut round_trip = |frame: DevChannelFrame| {
        let topic = frame.topic.clone();
        let sequence = host.send_frame(frame).unwrap();
        receive(
            &mut host,
            &mut session,
            &mut protocol,
            &mut hooks,
            |frame| frame.topic == topic && frame.sequence == sequence,
        )
    };
    let read = || DevChannelFrame::request(TOPIC_BRIDGE, DevFrameEncoding::Binary, vec![]);
    let write = |generation, value| {
        DevChannelFrame::request(
            TOPIC_BRIDGE,
            DevFrameEncoding::Binary,
            vec![generation, value],
        )
    };
    let decode = |bytes: &[u8]| {
        let number = |offset| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        (bytes[0], number(1), number(9), number(17))
    };
    let pause = round_trip(DevControlCommand::Pause.into_frame());
    assert_eq!(
        DevControlEvent::from_frame(&pause).unwrap(),
        DevControlEvent::Paused
    );
    let (value, epoch, pause_gen, paused_tick) = decode(&round_trip(read()).payload);
    assert_eq!(value, 3);
    assert_ne!(epoch, 0);
    let step = round_trip(DevControlCommand::StepFixed { ticks: 1 }.into_frame());
    assert_eq!(
        DevControlEvent::from_frame(&step).unwrap(),
        DevControlEvent::Stepped
    );
    let (value, same_epoch, step_gen, stepped_tick) = decode(&round_trip(read()).payload);
    assert_eq!(
        (value, same_epoch, step_gen, stepped_tick),
        (3, epoch, pause_gen + 1, paused_tick + 1)
    );
    assert_eq!(round_trip(write(pause_gen as u8, 9)).payload, [0]);
    assert_eq!(decode(&round_trip(read()).payload).0, 3);
    assert_eq!(round_trip(write(step_gen as u8, 9)).payload, [1]);
    assert_eq!(decode(&round_trip(read()).payload).0, 9);

    struct StepFromHook(Option<RuntimeControlTicket>);
    impl SupervisedPlayHooks for StepFromHook {
        fn on_running(&mut self, session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
            if self.0.is_none() {
                let RuntimeControlRequestResult::Accepted(ticket) =
                    session.request_control(RuntimeControl::StepFixedTick)
                else {
                    panic!("hook step was rejected")
                };
                self.0 = Some(ticket);
            }
            Ok(())
        }
    }
    let mut hook = StepFromHook(None);
    let sequence = host.send_frame(write(step_gen as u8, 44)).unwrap();
    protocol
        .advance(&mut session, WinitRunProgress::Running, &mut hook)
        .unwrap();
    assert_eq!(
        session.control_status(hook.0.unwrap()),
        Some(RuntimeControlStatus::Pending)
    );
    assert_eq!(session.runtime().world().resource::<LiveValue>().value, 9);
    let reply = receive(&mut host, &mut session, &mut protocol, &mut hook, |frame| {
        frame.topic == TOPIC_BRIDGE && frame.sequence == sequence
    });
    assert_eq!(reply.payload, [0]);
    let sequence = host.send_frame(read()).unwrap();
    let reply = receive(&mut host, &mut session, &mut protocol, &mut hook, |frame| {
        frame.topic == TOPIC_BRIDGE && frame.sequence == sequence
    });
    assert_eq!(
        decode(&reply.payload),
        (9, epoch, step_gen + 1, stepped_tick + 1)
    );
    assert!(session.paused_frame_complete());
}

#[test]
fn uninstalled_bridge_echoes_unavailable_on_both_codecs() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let mut session = session();
    let mut protocol = PlayProtocol::new(Some(&client));
    struct NoHooks;
    impl SupervisedPlayHooks for NoHooks {}
    let mut hooks = NoHooks;
    receive(
        &mut host,
        &mut session,
        &mut protocol,
        &mut hooks,
        |frame| frame.topic == TOPIC_CONTROL,
    );
    for (encoding, expected) in [
        (
            DevFrameEncoding::Json,
            br#"{"error":"bridge_unavailable"}"#.as_slice(),
        ),
        (DevFrameEncoding::Binary, &[4, 10][..]),
    ] {
        let sequence = host
            .send_frame(DevChannelFrame::request(TOPIC_BRIDGE, encoding, vec![]))
            .unwrap();
        let frame = receive(
            &mut host,
            &mut session,
            &mut protocol,
            &mut hooks,
            |frame| frame.topic == TOPIC_BRIDGE,
        );
        assert_eq!(
            frame,
            DevChannelFrame::ack(sequence, TOPIC_BRIDGE, encoding, expected.to_vec())
        );
    }
}

#[test]
fn sample_phase_requires_an_executed_fixed_tick_or_published_frame() {
    let mut session = session();
    let app = session.app.as_mut().unwrap();
    app.run_frame_transition(Duration::ZERO);
    assert_eq!(app.bridge_phase, LiveSamplePhase::PreFixed);
    app.run_frame_transition(Duration::from_millis(100));
    assert_eq!(app.bridge_phase, LiveSamplePhase::PostFixed);
    app.run_frame_transition(Duration::ZERO);
    assert_eq!(app.bridge_phase, LiveSamplePhase::PreFixed);
}

#[test]
fn framed_controls_follow_runtime_tickets_alongside_plugin_and_telemetry_frames() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut token = Vec::new();
    host.write_bootstrap(&mut token).unwrap();
    let client = DevChannelClient::connect(host.address(), token.as_slice()).unwrap();
    let mut protocol = PlayProtocol::new(Some(&client));
    let mut session = session();
    let mut hooks = TestHooks::default();
    let progress = pump(&mut session);
    protocol
        .advance(&mut session, progress, &mut hooks)
        .unwrap();
    assert_eq!(hooks.announced, 0);
    assert!(host.try_recv().unwrap().is_none());
    hooks.ready = true;
    let ready = receive(
        &mut host,
        &mut session,
        &mut protocol,
        &mut hooks,
        |frame| frame.topic == TOPIC_CONTROL,
    );
    assert_eq!(
        DevControlEvent::from_frame(&ready).unwrap(),
        DevControlEvent::Ready
    );
    assert_eq!(hooks.announced, 1);

    for (command, expected, state) in [
        (
            DevControlCommand::Pause,
            DevControlEvent::Paused,
            RuntimeState::Paused,
        ),
        (
            DevControlCommand::StepFixed { ticks: 1 },
            DevControlEvent::Stepped,
            RuntimeState::Paused,
        ),
        (
            DevControlCommand::Resume,
            DevControlEvent::Running,
            RuntimeState::Running,
        ),
        (
            DevControlCommand::Stop,
            DevControlEvent::Stopped,
            RuntimeState::Stopped,
        ),
    ] {
        let tick_before = session.runtime().world().resource::<FixedTime>().tick();
        let sequence = host.send_frame(command.clone().into_frame()).unwrap();
        let echo_topic = match &command {
            DevControlCommand::Pause => Some(TOPIC_BRIDGE),
            DevControlCommand::Resume => Some("test.echo"),
            _ => None,
        };
        let echo = echo_topic.map(|topic| {
            let frame = DevChannelFrame::request(topic, DevFrameEncoding::Json, b"{}".to_vec());
            let sequence = host.send_frame(frame).unwrap();
            DevChannelFrame::ack(sequence, topic, DevFrameEncoding::Json, b"{}".to_vec())
        });
        let mut echoed = false;
        let reply = receive(
            &mut host,
            &mut session,
            &mut protocol,
            &mut hooks,
            |frame| {
                echoed |= Some(frame) == echo.as_ref();
                frame.topic == TOPIC_CONTROL && frame.sequence == sequence
            },
        );
        assert_eq!(DevControlEvent::from_frame(&reply).unwrap(), expected);
        assert_eq!(session.runtime().state(), state);
        if let Some(echo) = echo
            && !echoed
        {
            receive(
                &mut host,
                &mut session,
                &mut protocol,
                &mut hooks,
                |frame| frame == &echo,
            );
        }
        if matches!(command, DevControlCommand::StepFixed { ticks: 1 }) {
            let sample = receive(
                &mut host,
                &mut session,
                &mut protocol,
                &mut hooks,
                |frame| frame.topic == TOPIC_TELEMETRY,
            );
            let sample = DevTelemetrySample::from_frame(&sample).unwrap();
            assert!(sample.paused);
            assert_eq!(sample.fixed_tick, tick_before + 1);
        }
    }
    assert_eq!(hooks.announced, 1);
    assert!(session.is_retired());
}

#[test]
fn authenticated_disconnect_retires_the_session_even_before_readiness() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut token = Vec::new();
    host.write_bootstrap(&mut token).unwrap();
    let client = DevChannelClient::connect(host.address(), token.as_slice()).unwrap();
    client
        .sender()
        .send_frame(DevChannelFrame::event(
            "test.connected",
            DevFrameEncoding::Binary,
            vec![],
        ))
        .unwrap();
    let start = Instant::now();
    while host.try_recv().unwrap().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "peer did not authenticate"
        );
        thread::sleep(Duration::from_millis(1));
    }
    drop(host);
    let mut protocol = PlayProtocol::new(Some(&client));
    let mut hooks = TestHooks::default();
    let mut session = session();
    let start = Instant::now();
    while !session.is_retired() {
        let progress = pump(&mut session);
        protocol
            .advance(&mut session, progress, &mut hooks)
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "session did not retire"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(hooks.announced, 0);
    assert_eq!(session.runtime().state(), RuntimeState::Stopped);
}

#[test]
fn saturated_telemetry_and_plugin_lanes_leave_runtime_controls_available() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut token = Vec::new();
    host.write_bootstrap(&mut token).unwrap();
    let client = DevChannelClient::connect(host.address(), token.as_slice()).unwrap();
    let mut protocol = PlayProtocol::new(Some(&client));
    let mut session = session();
    let mut hooks = TestHooks {
        ready: true,
        ..TestHooks::default()
    };
    receive(
        &mut host,
        &mut session,
        &mut protocol,
        &mut hooks,
        |frame| frame.topic == TOPIC_CONTROL,
    );

    for (command, event) in [
        (DevControlCommand::Pause, DevControlEvent::Paused),
        (
            DevControlCommand::StepFixed { ticks: 1 },
            DevControlEvent::Stepped,
        ),
        (DevControlCommand::Resume, DevControlEvent::Running),
    ] {
        for _ in 0..16 {
            for topic in [TOPIC_TELEMETRY, "test.flood"] {
                let frame = DevChannelFrame::event(topic, DevFrameEncoding::Binary, vec![42; 512]);
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match client.sender().send_frame(frame.clone()) {
                        Ok(_) => break,
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(1));
                        }
                        result => panic!("flood disconnected the channel: {result:?}"),
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match host.send_frame(frame.clone()) {
                        Ok(_) => break,
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(1));
                        }
                        result => panic!("host flood disconnected the channel: {result:?}"),
                    }
                }
            }
        }
        client.flush(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        let sequence = host.send_frame(command.into_frame()).unwrap();
        let ack = receive(
            &mut host,
            &mut session,
            &mut protocol,
            &mut hooks,
            |frame| frame.topic == TOPIC_CONTROL && frame.sequence == sequence,
        );
        assert_eq!(DevControlEvent::from_frame(&ack).unwrap(), event);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}

#[test]
fn a_full_control_lane_keeps_the_same_pending_acknowledgment() {
    let mut pending = Some((42, DevControlEvent::Stepped));
    assert!(
        send_pending_reply(&mut pending, |_| Err(io::ErrorKind::WouldBlock.into()))
            .unwrap()
            .is_none()
    );
    assert_eq!(pending, Some((42, DevControlEvent::Stepped)));
    let sent = send_pending_reply(&mut pending, |frame| {
        assert_eq!(frame.sequence, 42);
        assert_eq!(
            DevControlEvent::from_frame(&frame).unwrap(),
            DevControlEvent::Stepped
        );
        Ok(frame.sequence)
    })
    .unwrap();
    assert_eq!(sent, Some(DevControlEvent::Stepped));
    assert!(pending.is_none());
}

#[test]
fn hook_io_errors_propagate_without_becoming_a_disconnect() {
    struct FailingHooks(bool);

    impl SupervisedPlayHooks for FailingHooks {
        fn on_running(&mut self, _session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
            if self.0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
            }
            Ok(())
        }

        fn on_channel_frame(
            &mut self,
            _session: &mut WinitSession,
            _frame: DevChannelFrame,
            _responder: &DevChannelSender,
        ) -> Result<bool, Box<dyn Error>> {
            Err(io::Error::from(io::ErrorKind::ConnectionReset).into())
        }
    }

    let mut host = DevChannelHost::bind().unwrap();
    let mut token = Vec::new();
    host.write_bootstrap(&mut token).unwrap();
    let client = DevChannelClient::connect(host.address(), token.as_slice()).unwrap();
    let mut protocol = PlayProtocol::new(Some(&client));
    let mut session = session();
    let progress = pump(&mut session);
    let error = protocol
        .advance(&mut session, progress, &mut FailingHooks(true))
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::BrokenPipe
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !host.is_connected().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    host.send_frame(DevChannelFrame::event(
        "test.hook",
        DevFrameEncoding::Binary,
        vec![],
    ))
    .unwrap();
    loop {
        let progress = pump(&mut session);
        if let Err(error) = protocol.advance(&mut session, progress, &mut FailingHooks(false)) {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::ConnectionReset
            );
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(protocol.channel.is_some());
}
