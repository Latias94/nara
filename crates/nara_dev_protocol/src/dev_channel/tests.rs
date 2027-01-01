use super::handshake::{AUTH_TIMEOUT, MAGIC, PROOF_BYTES};
use super::*;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for_frame(
    mut poll: impl FnMut() -> io::Result<Option<DevChannelFrame>>,
) -> DevChannelFrame {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(frame) = poll().unwrap() {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "no development channel frame arrived"
        );
        // The multiplexed endpoint exposes a nonblocking poll across its lanes.
        thread::park_timeout(Duration::from_millis(1));
    }
}

#[test]
fn wrong_token_and_incomplete_handshake_leave_room_for_the_real_peer() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    assert_eq!(bootstrap.len(), TOKEN_LINE_BYTES);
    assert_eq!(bootstrap.last(), Some(&b'\n'));
    assert_eq!(
        host.write_bootstrap(Vec::new()).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );

    let mut wrong = TcpStream::connect(host.address()).unwrap();
    wrong.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    let mut wrong_handshake = [0; MAGIC.len() + PROOF_BYTES];
    wrong_handshake[..MAGIC.len()].copy_from_slice(MAGIC);
    wrong_handshake[MAGIC.len()..]
        .copy_from_slice(&read_token(bootstrap.as_slice()).unwrap()[..PROOF_BYTES]);
    wrong_handshake[MAGIC.len()] ^= 1;
    wrong.write_all(&wrong_handshake).unwrap();
    assert_eq!(wrong.read(&mut [0]).unwrap(), 0);
    assert!(host.try_recv().unwrap().is_none());

    let mut partial = TcpStream::connect(host.address()).unwrap();
    partial.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    partial.write_all(MAGIC).unwrap();
    let stalled: Vec<_> = (0..8)
        .map(|_| TcpStream::connect(host.address()).unwrap())
        .collect();
    let started = Instant::now();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    assert!(started.elapsed() < AUTH_TIMEOUT);
    client
        .sender()
        .send_frame(DevControlEvent::Ready.into_frame(0))
        .unwrap();
    let ready = wait_for_frame(|| host.try_recv());
    assert_eq!(
        DevControlEvent::from_frame(&ready).unwrap(),
        DevControlEvent::Ready
    );
    assert_eq!(partial.read(&mut [0]).unwrap(), 0);
    drop(stalled);
    assert!(TcpStream::connect_timeout(&host.address(), TEST_TIMEOUT).is_err());
}

#[test]
fn client_rejects_a_listener_without_the_host_proof() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let rogue = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut proof = [0; MAGIC.len() + PROOF_BYTES];
        stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        stream.read_exact(&mut proof).unwrap();
        assert_eq!(&proof[..4], MAGIC);
        assert_eq!(proof[4..], [0x12; PROOF_BYTES]);
        stream.write_all(&proof).unwrap();
    });
    let bootstrap = format!("{}{}\n", "12".repeat(PROOF_BYTES), "34".repeat(PROOF_BYTES));
    let result = DevChannelClient::connect(address, bootstrap.as_bytes());
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
    rogue.join().unwrap();
}

#[test]
fn control_telemetry_and_plugin_requests_share_one_connection() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let game_sender = client.sender();
    assert_eq!(
        game_sender
            .send_frame(DevControlEvent::Ready.into_frame(0))
            .unwrap(),
        1
    );
    wait_for_frame(|| host.try_recv());

    let pause_sequence = host
        .send_frame(DevControlCommand::Pause.into_frame())
        .unwrap();
    let plugin_sequence = host
        .send_frame(DevChannelFrame::request(
            "pilot.pose_3d-raw",
            DevFrameEncoding::Json,
            b"[4,2]".to_vec(),
        ))
        .unwrap();
    let pause = wait_for_frame(|| client.try_recv());
    assert_eq!(
        DevControlCommand::from_frame(&pause).unwrap(),
        DevControlCommand::Pause
    );
    let plugin = wait_for_frame(|| client.try_recv());
    assert_eq!(plugin.sequence, pause.sequence + 1);
    assert_eq!(plugin.encoding, DevFrameEncoding::Json);
    assert_eq!(plugin.payload, b"[4,2]");

    let telemetry = DevTelemetrySample {
        frame_index: 12,
        fixed_tick: 34,
        paused: true,
        frame_dt_ms: 16.0,
    };
    assert_eq!(game_sender.send_frame(telemetry.into_frame()).unwrap(), 2);
    game_sender
        .send_frame(DevControlEvent::Paused.into_frame(pause.sequence))
        .unwrap();
    game_sender
        .send_frame(DevChannelFrame::ack(
            plugin.sequence,
            plugin.topic,
            DevFrameEncoding::Binary,
            vec![4, 2],
        ))
        .unwrap();
    let mut frames = (0..3)
        .map(|_| wait_for_frame(|| host.try_recv()))
        .collect::<Vec<_>>();
    let paused = frames.remove(
        frames
            .iter()
            .position(|frame| frame.topic == TOPIC_CONTROL)
            .unwrap(),
    );
    assert_eq!(paused.sequence, pause_sequence);
    assert_eq!(
        DevControlEvent::from_frame(&paused).unwrap(),
        DevControlEvent::Paused
    );
    let sample = frames.remove(
        frames
            .iter()
            .position(|frame| frame.topic == TOPIC_TELEMETRY)
            .unwrap(),
    );
    assert_eq!(DevTelemetrySample::from_frame(&sample).unwrap(), telemetry);
    let plugin = frames.pop().unwrap();
    assert_eq!(
        plugin,
        DevChannelFrame::ack(
            plugin_sequence,
            "pilot.pose_3d-raw",
            DevFrameEncoding::Binary,
            vec![4, 2]
        )
    );

    let sender = game_sender.clone();
    drop(host);
    // The reader drops the lane senders after it publishes the socket error.
    assert!(matches!(
        client
            .incoming
            .get(Lane::Control)
            .recv_timeout(TEST_TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert_eq!(
        client.try_recv().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    drop(client);
    assert_eq!(
        sender
            .send_frame(DevControlEvent::Ready.into_frame(0))
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn endpoints_reject_invalid_bootstraps_and_frame_lengths() {
    let not_loopback = "192.0.2.1:43210".parse().unwrap();
    assert!(
        matches!(DevChannelClient::connect(not_loopback, &[][..]), Err(error) if error.kind() == io::ErrorKind::InvalidInput)
    );
    assert_eq!(
        read_token(&[b'a'; 64][..]).err().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
    );
    let oversized_token = [b'a'; TOKEN_LINE_BYTES + 1];
    assert_eq!(
        read_token(oversized_token.as_slice()).err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    for line_ending in ["\n", "\r\n"] {
        let (mut read, mut write) = io::pipe().unwrap();
        write
            .write_all(format!("{}{line_ending}", "aB".repeat(TOKEN_BYTES)).as_bytes())
            .unwrap();
        let (notify, finished) = mpsc::channel();
        let worker = thread::spawn(move || notify.send(read_token(&mut read)).unwrap());
        let read_with_open_pipe = finished.recv_timeout(TEST_TIMEOUT);
        drop(write);
        worker.join().unwrap();
        assert_eq!(
            read_with_open_pipe.unwrap().unwrap().as_slice(),
            &[0xab; TOKEN_BYTES]
        );
    }

    let mut frame =
        DevChannelFrame::ack(42, "test.topic", DevFrameEncoding::Json, b"null".to_vec());
    let mut bytes = Vec::new();
    frame.write(&mut bytes).unwrap();
    assert_eq!(
        &bytes[..16],
        &[26, 0, 0, 0, 42, 0, 0, 0, 0, 0, 0, 0, 10, 0, 5, 0]
    );
    assert_eq!(
        DevChannelFrame::read(&mut bytes.as_slice()).unwrap(),
        Some(frame.clone())
    );
    for (index, invalid) in [(12, 129), (14, 6), (15, 1), (16, b'.'), (25, b'/')] {
        let mut bad = bytes.clone();
        bad[index] = invalid;
        assert_eq!(
            DevChannelFrame::read(&mut bad.as_slice())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
    for length in [12, MAX_DEV_FRAME_BYTES as u32 + 1, u32::MAX] {
        assert_eq!(
            DevChannelFrame::read(&mut length.to_le_bytes().as_slice())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
    frame.payload.resize(MAX_DEV_FRAME_BYTES, 0);
    assert_eq!(
        frame.validate().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn a_full_bridge_payload_fits_with_its_framing() {
    let frame = DevChannelFrame::ack(
        1,
        TOPIC_BRIDGE,
        DevFrameEncoding::Binary,
        vec![0; MAX_DEV_PAYLOAD_BYTES],
    );
    frame.validate().unwrap();
    let mut encoded = Vec::new();
    frame.write(&mut encoded).unwrap();
    assert_eq!(
        DevChannelFrame::read(&mut encoded.as_slice()).unwrap(),
        Some(frame)
    );
}

#[test]
fn idle_peers_cannot_evict_a_progressed_handshake() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let token = read_token(bootstrap.as_slice()).unwrap();

    let mut legit = TcpStream::connect(host.address()).unwrap();
    legit.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    legit.write_all(MAGIC).unwrap();
    // A rejected peer is a fence in the listener's accept queue. Waiting for its EOF
    // proves that the host has processed all earlier connections, even under load.
    let address = host.address();
    let wait_for_accepts = || {
        let mut marker = TcpStream::connect_timeout(&address, TEST_TIMEOUT).unwrap();
        marker.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        marker.write_all(b"!").unwrap();
        assert_eq!(marker.read(&mut [0]).unwrap(), 0);
    };
    wait_for_accepts();

    let (ready, processed) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut idle: Vec<_> = (0..12)
            .map(|_| TcpStream::connect_timeout(&address, TEST_TIMEOUT).unwrap())
            .collect();
        // The first idle socket must actually have been evicted before proof completion.
        idle[0].set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        assert_eq!(idle[0].read(&mut [0]).unwrap(), 0);
        ready.send(idle).unwrap();
    });
    let _flood = processed.recv_timeout(TEST_TIMEOUT).unwrap();
    worker.join().unwrap();
    wait_for_accepts();

    legit.write_all(&token[..PROOF_BYTES]).unwrap();
    let mut reply = [0; MAGIC.len() + PROOF_BYTES];
    legit.read_exact(&mut reply).unwrap();
    assert_eq!(&reply[..MAGIC.len()], MAGIC);
    assert_eq!(&reply[MAGIC.len()..], &token[PROOF_BYTES..]);
}

#[test]
fn read_cancelable_retries_timeout_and_stops_when_closed() {
    struct TimeoutThenClose<'a> {
        closed: &'a AtomicBool,
        calls: usize,
    }
    impl Read for TimeoutThenClose<'_> {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls >= 3 {
                self.closed.store(true, Ordering::Relaxed);
            }
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    let closed = AtomicBool::new(false);
    let mut source = TimeoutThenClose {
        closed: &closed,
        calls: 0,
    };
    assert_eq!(
        DevChannelFrame::read_cancelable(|buf, _| source.read(buf), &closed).unwrap(),
        None
    );
    assert_eq!(source.calls, 3);
}

#[test]
fn unrelated_and_duplicate_acks_do_not_consume_rpc_slots() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    for seq in 1..=2 {
        let request = DevChannelFrame::request(TOPIC_SESSION_RPC, DevFrameEncoding::Json, vec![]);
        assert_eq!(client.sender().send_frame(request).unwrap(), seq);
        assert_eq!(wait_for_frame(|| host.try_recv()).sequence, seq);
    }
    for (seq, topic, value) in [
        (101, TOPIC_SESSION_RPC, 0),
        (1, TOPIC_BRIDGE, 0),
        (1, TOPIC_SESSION_RPC, 1),
        (1, TOPIC_SESSION_RPC, 0),
        (2, TOPIC_SESSION_RPC, 2),
    ] {
        host.send_frame(DevChannelFrame::ack(
            seq,
            topic,
            DevFrameEncoding::Json,
            vec![value],
        ))
        .unwrap();
    }
    for seq in 1..=2 {
        let reply = wait_for_frame(|| client.try_recv_rpc());
        assert_eq!(reply.sequence, seq);
        assert_eq!(reply.topic, TOPIC_SESSION_RPC);
        assert_eq!(reply.payload, [seq as u8]);
    }
    assert!(client.try_recv_rpc().unwrap().is_none());
}

#[test]
fn rpc_credits_survive_writer_drain_until_replies_are_consumed() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let request = || DevChannelFrame::request(TOPIC_SESSION_RPC, DevFrameEncoding::Json, vec![]);
    for n in 1..=lanes::RPC_CAPACITY as u64 {
        assert_eq!(client.sender().send_frame(request()).unwrap(), n);
        let frame = wait_for_frame(|| host.try_recv());
        host.send_frame(DevChannelFrame::ack(
            frame.sequence,
            TOPIC_SESSION_RPC,
            DevFrameEncoding::Json,
            vec![],
        ))
        .unwrap();
    }
    assert_eq!(
        client.sender().send_frame(request()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    for n in 1..=lanes::RPC_CAPACITY as u64 {
        assert_eq!(wait_for_frame(|| client.try_recv_rpc()).sequence, n);
    }
    assert!(client.sender().send_frame(request()).is_ok());
    assert_eq!(client.dropped_non_control_frames(), 0);
}

#[test]
fn alternating_busy_requests_cannot_starve_peer_replies() {
    let mut host = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    host.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(host.address(), bootstrap.as_slice()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.is_connected().unwrap() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let request = || DevChannelFrame::request(TOPIC_SESSION_RPC, DevFrameEncoding::Json, vec![]);
    for _ in 0..lanes::RPC_CAPACITY {
        host.send_frame(request()).unwrap();
        let frame = wait_for_frame(|| client.try_recv_rpc());
        client
            .sender()
            .send_frame(DevChannelFrame::ack(
                frame.sequence,
                TOPIC_SESSION_RPC,
                DevFrameEncoding::Json,
                vec![],
            ))
            .unwrap();
    }
    let mut replies = 0;
    while replies < lanes::RPC_CAPACITY {
        host.send_frame(request()).unwrap();
        if let Some(frame) = host.try_recv().unwrap()
            && frame.payload.is_empty()
        {
            replies += 1;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(host.send_frame(request()).is_ok());
}

fn connected_endpoint() -> (DevChannelClient, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    (DevChannelClient::from_stream(stream).unwrap(), peer)
}

fn observe(worker: &mut Option<Worker>) -> thread::JoinHandle<()> {
    worker.as_mut().unwrap().join.take().unwrap()
}

fn assert_exited(workers: impl IntoIterator<Item = thread::JoinHandle<()>>) {
    let deadline = Instant::now() + Duration::from_secs(1);
    for worker in workers {
        while !worker.is_finished() {
            assert!(
                Instant::now() < deadline,
                "worker still running: {:?}",
                worker.thread()
            );
            thread::yield_now();
        }
        worker.join().unwrap();
    }
}

#[test]
fn writer_failure_cannot_overtake_a_fully_read_reply() {
    let (mut client, mut peer) = connected_endpoint();
    let (read, ready) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    *client.link.before_enqueue.lock().unwrap() = Some(Box::new(move || {
        read.send(()).unwrap();
        paused.recv_timeout(TEST_TIMEOUT).unwrap();
    }));
    let request = DevChannelFrame::request(TOPIC_SESSION_RPC, DevFrameEncoding::Json, vec![]);
    let seq = client.sender().send_frame(request).unwrap();
    client.flush(TEST_TIMEOUT).unwrap();
    let ack = DevChannelFrame::ack(seq, TOPIC_SESSION_RPC, DevFrameEncoding::Json, vec![42]);
    ack.write(&mut peer).unwrap();
    ready.recv_timeout(TEST_TIMEOUT).unwrap();

    client.link.stream.shutdown(Shutdown::Write).unwrap();
    client
        .sender()
        .send_frame(DevControlEvent::Ready.into_frame(0))
        .unwrap();
    assert_exited([observe(&mut client.writer)]);
    assert!(client.link.closed.load(Ordering::Acquire));
    assert_eq!(client.try_recv().unwrap(), None);
    resume.send(()).unwrap();
    assert_exited([observe(&mut client.reader)]);
    assert_eq!(client.try_recv().unwrap(), Some(ack));
    assert_eq!(
        client.try_recv().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn reader_error_follows_the_last_queued_frame() {
    let (mut client, mut peer) = connected_endpoint();
    let mut frame = DevControlEvent::Ready.into_frame(0);
    frame.sequence = 1;
    frame.write(&mut peer).unwrap();
    peer.write_all(&u32::MAX.to_le_bytes()).unwrap();
    assert_exited([observe(&mut client.reader)]);
    assert_eq!(client.try_recv().unwrap(), Some(frame));
    assert_eq!(
        client.try_recv().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        client.try_recv().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn shutdown_interrupts_partial_frames_and_pending_authentication() {
    let (mut client, mut peer) = connected_endpoint();
    peer.write_all(&[0, 0]).unwrap();
    let mut host = DevChannelHost::bind().unwrap();
    let mut pending = TcpStream::connect(host.address()).unwrap();
    pending.write_all(MAGIC).unwrap();
    let workers = [
        observe(&mut client.reader),
        observe(&mut client.writer),
        observe(&mut host.accept_worker),
    ];
    let sender = client.sender().clone();
    let (done, wait) = mpsc::channel();
    let dropper = thread::spawn(move || {
        drop(client);
        drop(host);
        done.send(()).unwrap();
    });
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    dropper.join().unwrap();
    assert_exited(workers);
    assert_eq!(
        sender
            .send_frame(DevControlEvent::Ready.into_frame(0))
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn stalled_worker_cannot_hold_endpoint_drop() {
    let (mut client, _peer) = connected_endpoint();
    let (unblock, blocked) = mpsc::channel();
    let (released, finished) = mpsc::channel();
    let stalled = Worker::spawn("stalled", move || {
        let _ = blocked.recv();
        released.send(()).unwrap();
    })
    .unwrap();
    let reader = client.reader.replace(stalled);
    let (done, wait) = mpsc::channel();
    let dropper = thread::spawn(move || {
        drop(client);
        done.send(()).unwrap();
    });
    let result = wait.recv_timeout(Duration::from_secs(2));
    unblock.send(()).unwrap();
    finished.recv_timeout(TEST_TIMEOUT).unwrap();
    Worker::stop([reader]);
    dropper.join().unwrap();
    result.unwrap();
}

#[cfg(panic = "unwind")]
#[test]
fn poisoned_queues_close_both_directions() {
    fn poison<T>(state: &Mutex<T>) {
        let _ = std::panic::catch_unwind(|| {
            let _guard = state.lock().unwrap();
            panic!("injected queue poison");
        });
        assert!(state.is_poisoned());
    }
    for outgoing in [false, true] {
        let (mut client, _peer) = connected_endpoint();
        if outgoing {
            poison(&client.sender.outgoing);
            assert!(client.flush(TEST_TIMEOUT).is_err());
        } else {
            poison(&client.read_error);
            assert!(client.try_recv_control().is_err());
        }
        assert!(client.link.closed.load(Ordering::Acquire));
        assert_exited([observe(&mut client.reader)]);
        assert!(client.try_recv().is_err());
        assert!(client.try_recv_rpc().is_err());
        assert_eq!(
            client
                .sender()
                .send_frame(DevControlEvent::Ready.into_frame(0))
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}

#[cfg(panic = "unwind")]
#[test]
fn reader_panic_closes_link_and_publishes_broken_pipe() {
    let (client, mut peer) = connected_endpoint();
    *client.link.before_enqueue.lock().unwrap() =
        Some(Box::new(|| panic!("injected reader failure")));
    let mut frame = DevControlEvent::Ready.into_frame(0);
    frame.sequence = 1;
    frame.write(&mut peer).unwrap();
    assert_eq!(
        client
            .reader
            .as_ref()
            .unwrap()
            .finished
            .recv_timeout(TEST_TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(client.link.closed.load(Ordering::Acquire));
    assert_eq!(
        client.try_recv().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn uncredited_events_cannot_exhaust_request_slots() {
    for topic in [TOPIC_BRIDGE, DETAIL_TOPIC, TOPIC_SESSION_RPC] {
        let event = DevChannelFrame::event(topic, DevFrameEncoding::Binary, vec![]);
        assert!(Lane::for_frame(&event) == Lane::Data);
        let request = DevChannelFrame::request(topic, DevFrameEncoding::Binary, vec![]);
        assert!(Lane::for_frame(&request) == Lane::Rpc);
        let reply = DevChannelFrame::ack(1, topic, DevFrameEncoding::Json, vec![]);
        assert!(Lane::for_frame(&reply) == Lane::Reply);
    }
}

#[test]
fn overflowing_events_leave_the_next_request_deliverable() {
    let (client, mut peer) = connected_endpoint();
    for sequence in 1..=64 {
        let topic = if sequence % 2 == 0 {
            DETAIL_TOPIC
        } else {
            TOPIC_BRIDGE
        };
        let mut event = DevChannelFrame::event(topic, DevFrameEncoding::Binary, vec![]);
        event.sequence = sequence;
        event.write(&mut peer).unwrap();
    }
    let mut request = DevChannelFrame::request(DETAIL_TOPIC, DevFrameEncoding::Binary, vec![]);
    request.sequence = 65;
    request.write(&mut peer).unwrap();
    assert_eq!(wait_for_frame(|| client.try_recv_rpc()), request);
    assert!(client.lane_drops().data_frames > 0);
}
