//! Authenticated, single-peer loopback transport for native development sessions.

mod handshake;
mod lanes;
mod launch;
mod perf;
mod wire;
pub use perf::*;

use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

use handshake::{
    TOKEN_BYTES, TOKEN_LINE_BYTES, accept_peer, authenticate_host, read_token, zeroize_bytes,
};
use lanes::{Lane, Lanes, ORDER_CAPACITY};

pub use launch::{
    DEV_LAUNCH_CONFIG_ENV, DevAudioMode, DevLaunchConfig, DevLaunchMode, DevSafeAreaInsets,
    SessionReadiness,
};
pub use wire::{
    DevChannelFrame, DevControlCommand, DevControlEvent, DevControlRequest, DevFrameEncoding,
    DevFrameKind, DevTelemetrySample, MAX_DEV_FRAME_BYTES, MAX_DEV_PAYLOAD_BYTES,
    MAX_STEP_FIXED_TICKS, TOPIC_BRIDGE, TOPIC_CONTROL, TOPIC_EVENTS, TOPIC_SESSION_RPC,
    TOPIC_TELEMETRY,
};

pub const DEV_CHANNEL_ADDR_ENV: &str = "NARA_DEV_CHANNEL_ADDR";

const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const READ_CANCEL_INTERVAL: Duration = Duration::from_millis(50);

// The worker owns its socket and queues. Wait for their release on normal exit,
// but never block Drop on a stalled worker or thread-local destructor.
const STOP_TIMEOUT: Duration = Duration::from_millis(100);
struct Worker {
    thread: Thread,
    finished: Receiver<()>,
    #[cfg(test)]
    join: Option<thread::JoinHandle<()>>,
}
impl Worker {
    fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<Self> {
        let (exit, finished) = mpsc::sync_channel(0);
        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            let _exit = exit;
            run();
        })?;
        Ok(Self {
            thread: handle.thread().clone(),
            finished,
            #[cfg(test)]
            join: Some(handle),
        })
    }

    fn stop<const N: usize>(workers: [Option<Self>; N]) {
        let deadline = Instant::now() + STOP_TIMEOUT;
        for worker in workers.iter().flatten() {
            worker.thread.unpark();
        }
        for worker in workers.into_iter().flatten() {
            if worker.thread.id() != thread::current().id() {
                let _ = worker
                    .finished
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
    }
}

/// Generates a nonzero native Play epoch independent of the authentication token.
pub fn new_session_epoch() -> io::Result<u64> {
    loop {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let epoch = u64::from_le_bytes(bytes);
        if epoch != 0 {
            return Ok(epoch);
        }
    }
}

/// Owns a fresh loopback listener until exactly one peer authenticates.
pub struct DevChannelHost {
    address: SocketAddr,
    token: Option<[u8; TOKEN_BYTES]>,
    accepted: Receiver<io::Result<DevChannelClient>>,
    accept_worker: Option<Worker>,
    cancel_accept: Arc<AtomicBool>,
    peer: Option<DevChannelClient>,
    refusal: Option<DevChannelFrame>,
    refusal_due: bool,
}

impl DevChannelHost {
    pub fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let mut token = [0; TOKEN_BYTES];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        listener.set_nonblocking(true)?;
        let (notify, accepted) = mpsc::sync_channel(1);
        let cancel_accept = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel_accept);
        let accept_token = crate::local_ipc::ZeroizingArray::new(token);
        let accept_worker = Worker::spawn("nara-dev-accept", move || {
            let result = accept_peer(listener, &accept_token, &cancelled)
                .and_then(DevChannelClient::from_stream);
            drop(accept_token);
            let _ = notify.send(result);
        })?;
        Ok(Self {
            address,
            token: Some(token),
            accepted,
            accept_worker: Some(accept_worker),
            cancel_accept,
            peer: None,
            refusal: None,
            refusal_due: false,
        })
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    /// Transfers the one-use token to the child's stdin as a single hex line.
    /// Pass the owned pipe writer so it closes when this call returns.
    pub fn write_bootstrap(&mut self, mut output: impl Write) -> io::Result<()> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut token = self.token.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut line = [b'\n'; TOKEN_LINE_BYTES];
        for (byte, pair) in token.iter().zip(line.as_chunks_mut::<2>().0.iter_mut()) {
            pair[0] = HEX[(byte >> 4) as usize];
            pair[1] = HEX[(byte & 15) as usize];
        }
        let result = output.write_all(&line).and_then(|()| output.flush());
        zeroize_bytes(&mut token);
        zeroize_bytes(&mut line);
        result
    }

    /// Session requests that cannot be admitted get a local busy receipt. One
    /// dedicated refusal slot keeps this bounded without consuming a reply credit.
    pub fn send_frame(&mut self, frame: DevChannelFrame) -> io::Result<u64> {
        let can_refuse = self.refusal.is_none()
            && frame.topic == TOPIC_SESSION_RPC
            && frame.kind == DevFrameKind::Request;
        let sender = self.peer()?.ok_or(io::ErrorKind::WouldBlock)?.sender();
        match sender.try_send_owned(frame)? {
            Ok(seq) => Ok(seq),
            Err(_) if can_refuse => {
                let mut queue = sender.lock_queue()?;
                let seq = queue.next_sequence()?;
                let reply = crate::session_rpc::wire::encode_response(
                    seq,
                    &crate::session_rpc::SessionRpcResponse::Error {
                        code: "rpc_queue_full".into(),
                        message: "in-flight session RPC queue is full".into(),
                    },
                )?;
                queue.sequence = seq;
                drop(queue);
                self.refusal = Some(reply);
                Ok(seq)
            }
            Err(_) => Err(io::ErrorKind::WouldBlock.into()),
        }
    }

    /// Returns `Ok(None)` when no frame is ready, including while waiting for authentication.
    pub fn try_recv(&mut self) -> io::Result<Option<DevChannelFrame>> {
        if self.refusal_due {
            self.refusal_due = false;
            return Ok(self.refusal.take());
        }
        if let Some(peer) = self.peer()?
            && let Some(frame) = peer.try_recv()?
        {
            self.refusal_due = self.refusal.is_some();
            return Ok(Some(frame));
        }
        Ok(self.refusal.take())
    }

    /// Reports whether a peer has completed authentication, even before sending its first frame.
    pub fn is_connected(&mut self) -> io::Result<bool> {
        self.peer().map(|peer| peer.is_some())
    }

    /// Number of incoming non-control/non-RPC frames dropped due to lane backpressure.
    pub fn dropped_non_control_frames(&self) -> u64 {
        self.peer
            .as_ref()
            .map_or(0, DevChannelClient::dropped_non_control_frames)
    }

    pub fn lane_drops(&self) -> DevLaneDrops {
        self.peer
            .as_ref()
            .map_or_else(DevLaneDrops::default, DevChannelClient::lane_drops)
    }
    fn peer(&mut self) -> io::Result<Option<&DevChannelClient>> {
        if self.peer.is_none() {
            match self.accepted.try_recv() {
                Ok(result) => self.peer = Some(result?),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
        Ok(self.peer.as_ref())
    }
}

impl Drop for DevChannelHost {
    fn drop(&mut self) {
        if let Some(mut token) = self.token.take() {
            zeroize_bytes(&mut token);
        }
        self.cancel_accept.store(true, Ordering::Release);
        Worker::stop([self.accept_worker.take()]);
    }
}

#[derive(Default)]
struct DropMeter {
    frames: AtomicU64,
    bytes: AtomicU64,
}
impl DropMeter {
    fn record(&self, frame: &DevChannelFrame) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.bytes
            .fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
    }
    fn read(&self) -> (u64, u64) {
        (
            self.frames.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }
}
#[derive(Default)]
struct DropMeters {
    telemetry: DropMeter,
    data: DropMeter,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DevLaneDrops {
    pub telemetry_frames: u64,
    pub telemetry_bytes: u64,
    pub data_frames: u64,
    pub data_bytes: u64,
}

/// Owns a connected endpoint. Dropping it closes the socket and cancels its workers.
pub struct DevChannelClient {
    sender: DevChannelSender,
    link: Arc<Link>,
    incoming: Lanes<Receiver<DevChannelFrame>>,
    dropped_non_control: Arc<DropMeters>,
    read_error: Arc<Mutex<Option<io::Error>>>,
    reader: Option<Worker>,
    writer: Option<Worker>,
}

impl DevChannelClient {
    /// Connects a supervised game using the address in its environment and its one-use stdin.
    /// With no address, leaves stdin untouched and returns `None`.
    pub fn connect_from_env() -> io::Result<Option<Self>> {
        let Some(address) = env::var_os(DEV_CHANNEL_ADDR_ENV) else {
            return Ok(None);
        };
        let address = address
            .to_str()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| wire::invalid("invalid development channel address"))?;
        check_loopback(address)?;
        let stdin = io::stdin();
        if stdin.is_terminal() {
            return Err(wire::invalid(
                "development channel bootstrap requires piped stdin",
            ));
        }
        Self::connect(address, stdin.lock()).map(Some)
    }

    /// Reads one bounded token line and mutually authenticates a loopback connection.
    pub fn connect(address: SocketAddr, bootstrap: impl Read) -> io::Result<Self> {
        check_loopback(address)?;
        let mut token = read_token(bootstrap)?;
        let result = (|| {
            let mut stream = TcpStream::connect_timeout(&address, WRITE_TIMEOUT)?;
            authenticate_host(&mut stream, &token)?;
            Self::from_stream(stream)
        })();
        zeroize_bytes(&mut token);
        result
    }

    pub fn sender(&self) -> &DevChannelSender {
        &self.sender
    }

    /// Polls only the control lane when the application cannot take more data frames.
    pub fn try_recv_control(&self) -> io::Result<Option<DevChannelFrame>> {
        self.try_recv_lane(Lane::Control)
    }

    /// Polls only the reliable RPC lane (`nara.session` and `nara.bridge`).
    pub fn try_recv_rpc(&self) -> io::Result<Option<DevChannelFrame>> {
        self.try_recv_lane(Lane::Rpc)
    }

    /// Number of incoming non-control/non-RPC frames dropped due to lane backpressure.
    pub fn dropped_non_control_frames(&self) -> u64 {
        let stats = self.lane_drops();
        stats.telemetry_frames.saturating_add(stats.data_frames)
    }
    pub fn lane_drops(&self) -> DevLaneDrops {
        let (telemetry_frames, telemetry_bytes) = self.dropped_non_control.telemetry.read();
        let (data_frames, data_bytes) = self.dropped_non_control.data.read();
        DevLaneDrops {
            telemetry_frames,
            telemetry_bytes,
            data_frames,
            data_bytes,
        }
    }

    fn try_recv_lane(&self, lane: Lane) -> io::Result<Option<DevChannelFrame>> {
        let receive = || {
            if lane == Lane::Rpc
                && let Ok(reply) = self.incoming.get(Lane::Reply).try_recv()
            {
                return Some(reply);
            }
            self.incoming.get(lane).try_recv().ok()
        };
        self.poll_incoming(receive)
    }

    fn poll_incoming(
        &self,
        receive: impl Fn() -> Option<DevChannelFrame>,
    ) -> io::Result<Option<DevChannelFrame>> {
        if let Some(frame) = receive() {
            return self.consume(frame).map(Some);
        }
        let mut terminal = self.read_error.lock().map_err(|_| {
            self.link.close();
            io::Error::other("development channel receive state poisoned")
        })?;
        // Link cancellation can race a completed read. Only the reader publishes
        // termination, after its last enqueue. Recheck all requested lanes then.
        let Some(error) = terminal.as_mut() else {
            return Ok(None);
        };
        if let Some(frame) = receive() {
            drop(terminal);
            return self.consume(frame).map(Some);
        }
        Err(std::mem::replace(error, io::ErrorKind::BrokenPipe.into()))
    }

    fn consume(&self, frame: DevChannelFrame) -> io::Result<DevChannelFrame> {
        if Lane::for_frame(&frame) == Lane::Reply {
            let mut queue = self.sender.lock_queue()?;
            queue.credits.sent.remove(&frame.sequence);
        }
        Ok(frame)
    }
    /// Gives controls priority over telemetry and plugin frames. Reports disconnect after the
    /// queued frames have been read.
    pub fn try_recv(&self) -> io::Result<Option<DevChannelFrame>> {
        self.poll_incoming(|| self.incoming.try_recv())
    }

    /// Waits at most `timeout` for earlier queued frames to be written to the socket.
    pub fn flush(&self, timeout: Duration) -> io::Result<()> {
        let start = Instant::now();
        let (notify, flushed) = mpsc::sync_channel(1);
        let mut message = Outgoing::Flush(notify);
        loop {
            let result = self.sender.lock_queue()?.enqueue(Lane::Control, message);
            match result {
                Ok(()) => break,
                Err(QueueError::Full(returned)) if start.elapsed() < timeout => {
                    message = returned;
                    thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(start.elapsed())));
                }
                Err(QueueError::Full(_)) => return Err(io::ErrorKind::TimedOut.into()),
                Err(QueueError::Closed) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
        flushed
            .recv_timeout(timeout.saturating_sub(start.elapsed()))
            .map_err(|error| {
                match error {
                    mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                    mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
                }
                .into()
            })
    }

    fn from_stream(stream: TcpStream) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_CANCEL_INTERVAL))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut input = stream.try_clone()?;
        let mut output = stream.try_clone()?;
        let link = Arc::new(Link {
            stream,
            closed: AtomicBool::new(false),
            #[cfg(test)]
            before_enqueue: Mutex::default(),
        });
        let (send, send_queue) = lanes::channels();
        let (order, ordered) = mpsc::sync_channel(ORDER_CAPACITY);
        let (recv_queue, incoming) = lanes::channels();
        let read_error = Arc::new(Mutex::new(None));
        let dropped_non_control = Arc::new(DropMeters::default());
        let writer_link = Arc::clone(&link);
        let writer = Worker::spawn("nara-dev-write", move || {
            let _close = CloseOnExit(&writer_link);
            write_outgoing(&mut output, &send_queue, ordered, &writer_link);
        })?;
        let mut client = Self {
            sender: DevChannelSender {
                outgoing: Arc::new(Mutex::new(SendQueue {
                    credits: Credits::default(),
                    sequence: 0,
                    queue: send,
                    order,
                })),
                link: Arc::downgrade(&link),
            },
            link: Arc::clone(&link),
            incoming,
            dropped_non_control: Arc::clone(&dropped_non_control),
            read_error: Arc::clone(&read_error),
            reader: None,
            writer: Some(writer),
        };
        let reader_sender = client.sender.clone();
        client.reader = Some(Worker::spawn("nara-dev-read", move || {
            let _close = CloseOnExit(&link);
            let mut exit = ReaderExit {
                terminal: &read_error,
                error: None,
            };
            exit.error = read_incoming(
                &mut input,
                &recv_queue,
                &link,
                &dropped_non_control,
                &reader_sender,
            )
            .err();
        })?);
        Ok(client)
    }
}

impl Drop for DevChannelClient {
    fn drop(&mut self) {
        self.link.close();
        Worker::stop([self.reader.take(), self.writer.take()]);
    }
}

fn check_loopback(address: SocketAddr) -> io::Result<()> {
    if address.ip().is_loopback() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "development channel requires a loopback address",
        ))
    }
}

#[derive(Clone)]
pub struct DevChannelSender {
    outgoing: Arc<Mutex<SendQueue>>,
    link: Weak<Link>,
}

impl DevChannelSender {
    fn lock_queue(&self) -> io::Result<std::sync::MutexGuard<'_, SendQueue>> {
        self.outgoing.lock().map_err(|_| {
            if let Some(link) = self.link.upgrade() {
                link.close();
            }
            io::Error::other("development channel send queue poisoned")
        })
    }

    /// Queues a validated frame without waiting for socket I/O. Events and requests receive
    /// increasing local sequences. Acknowledgments echo the peer's request sequence.
    pub fn send_frame(&self, frame: DevChannelFrame) -> io::Result<u64> {
        self.try_send_owned(frame)?
            .map_err(|_| io::ErrorKind::WouldBlock.into())
    }
    /// A full lane returns the original allocation for a later retry.
    pub fn try_send_owned(
        &self,
        mut frame: DevChannelFrame,
    ) -> io::Result<Result<u64, DevChannelFrame>> {
        frame.validate()?;
        if self
            .link
            .upgrade()
            .is_none_or(|link| link.closed.load(Ordering::Relaxed))
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let mut outgoing = self.lock_queue()?;
        let originates_here = frame.kind != DevFrameKind::Ack;
        if originates_here {
            frame.sequence = outgoing.next_sequence()?;
        }
        let sequence = frame.sequence;
        let lane = Lane::for_frame(&frame);
        let request = lane == Lane::Rpc && frame.kind == DevFrameKind::Request;
        if request && outgoing.credits.sent.len() >= lanes::RPC_CAPACITY {
            return Ok(Err(frame));
        }
        let expected = request.then(|| frame.topic.clone());
        let fulfills_request =
            lane == Lane::Reply && outgoing.credits.accepted.get(&sequence) == Some(&frame.topic);
        match outgoing.enqueue(lane, Outgoing::Frame(frame)) {
            Ok(()) => (),
            Err(QueueError::Full(Outgoing::Frame(frame))) => return Ok(Err(frame)),
            Err(_) => return Err(io::ErrorKind::BrokenPipe.into()),
        }
        if let Some(topic) = expected {
            outgoing
                .credits
                .sent
                .insert(sequence, PendingReply::Awaiting(topic));
        }
        if fulfills_request {
            outgoing.credits.accepted.remove(&sequence);
        }
        if originates_here {
            outgoing.sequence = sequence;
        }
        Ok(Ok(sequence))
    }
}

struct ReaderExit<'a> {
    terminal: &'a Mutex<Option<io::Error>>,
    error: Option<io::Error>,
}

impl Drop for ReaderExit<'_> {
    fn drop(&mut self) {
        if let Ok(mut terminal) = self.terminal.lock() {
            *terminal = Some(
                self.error
                    .take()
                    .unwrap_or_else(|| io::ErrorKind::BrokenPipe.into()),
            );
        }
    }
}

struct CloseOnExit<'a>(&'a Link);
impl Drop for CloseOnExit<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Link {
    stream: TcpStream,
    closed: AtomicBool,
    #[cfg(test)]
    before_enqueue: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Link {
    fn close(&self) {
        if !self.closed.swap(true, Ordering::Release) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Default)]
struct Credits {
    // Requesters retain the slot until the application consumes the response.
    sent: std::collections::BTreeMap<u64, PendingReply>,
    accepted: std::collections::BTreeMap<u64, String>,
}
enum PendingReply {
    Awaiting(String),
    Queued,
}
struct SendQueue {
    credits: Credits,
    sequence: u64,
    queue: Lanes<SyncSender<Outgoing>>,
    order: SyncSender<Lane>,
}

impl SendQueue {
    fn next_sequence(&self) -> io::Result<u64> {
        self.sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("development channel sequence exhausted"))
    }
    /// Each order entry has a reserved lane slot until the writer takes it.
    fn enqueue(&self, lane: Lane, message: Outgoing) -> Result<(), QueueError> {
        self.queue
            .get(lane)
            .try_send(message)
            .map_err(|error| match error {
                TrySendError::Full(message) => QueueError::Full(message),
                TrySendError::Disconnected(_) => QueueError::Closed,
            })?;
        self.order.try_send(lane).map_err(|_| QueueError::Closed)
    }
}

enum QueueError {
    Full(Outgoing),
    Closed,
}

enum Outgoing {
    Frame(DevChannelFrame),
    Flush(SyncSender<()>),
}

fn write_outgoing(
    stream: &mut TcpStream,
    outgoing: &Lanes<Receiver<Outgoing>>,
    order: Receiver<Lane>,
    link: &Link,
) {
    while !link.closed.load(Ordering::Acquire) {
        let lane = match order.recv_timeout(POLL_INTERVAL) {
            Ok(lane) => lane,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match outgoing.get(lane).try_recv() {
            Ok(Outgoing::Frame(frame)) => {
                if frame.write(stream).is_err() {
                    break;
                }
            }
            Ok(Outgoing::Flush(flushed)) => {
                let _ = flushed.try_send(());
            }
            Err(_) => break,
        }
    }
}

fn read_incoming(
    stream: &mut TcpStream,
    incoming: &Lanes<SyncSender<DevChannelFrame>>,
    link: &Link,
    dropped_non_control: &DropMeters,
    outbound: &DevChannelSender,
) -> io::Result<()> {
    let mut previous = 0;
    while let Some(mut frame) = DevChannelFrame::read_cancelable(stream, &link.closed)? {
        if frame.kind != DevFrameKind::Ack {
            if frame.sequence <= previous {
                return Err(wire::invalid(
                    "development channel sequence did not increase",
                ));
            }
            previous = frame.sequence;
        }
        let lane = Lane::for_frame(&frame);
        if lane == Lane::Reply {
            // Late, duplicate and unrelated replies own no slot. Check before
            // enqueueing so they cannot evict a legitimate execution receipt.
            let mut queue = outbound.lock_queue()?;
            let Some(slot) = queue.credits.sent.get_mut(&frame.sequence) else {
                continue;
            };
            if !matches!(slot, PendingReply::Awaiting(topic) if *topic == frame.topic) {
                continue;
            }
            *slot = PendingReply::Queued;
        }
        if lane == Lane::Rpc && frame.kind == DevFrameKind::Request {
            let mut q = outbound.lock_queue()?;
            if q.credits.accepted.len() >= lanes::RPC_CAPACITY {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "RPC credit exceeded",
                ));
            }
            q.credits
                .accepted
                .insert(frame.sequence, frame.topic.clone());
        }
        #[cfg(test)]
        {
            let hook = link.before_enqueue.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        loop {
            match incoming.get(lane).try_send(frame) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return Ok(()),
                Err(TrySendError::Full(returned)) if !lane.blocks_reader_when_full() => {
                    if matches!(lane, Lane::Rpc | Lane::Reply) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "reliable RPC lane overflow",
                        ));
                    }
                    if lane == Lane::Telemetry {
                        dropped_non_control.telemetry.record(&returned);
                    } else {
                        dropped_non_control.data.record(&returned);
                    }
                    break;
                }
                Err(TrySendError::Full(returned)) => {
                    if link.closed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    frame = returned;
                    thread::park_timeout(POLL_INTERVAL);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
