use std::{
    io::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use super::POLL_INTERVAL;
#[cfg(test)]
use std::io::Read;

pub const MAX_DEV_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DEV_FRAME_BYTES: usize = MAX_DEV_PAYLOAD_BYTES + FRAME_FIELDS_BYTES + MAX_TOPIC_BYTES;
pub const TOPIC_CONTROL: &str = "nara.control";
pub const TOPIC_TELEMETRY: &str = "nara.telemetry";
pub const TOPIC_BRIDGE: &str = "nara.bridge";
pub const TOPIC_SESSION_RPC: &str = "nara.session";
pub const TOPIC_EVENTS: &str = "nara.events";

const MAX_TOPIC_BYTES: usize = 128;
const FRAME_FIELDS_BYTES: usize = 12;
use crate::local_ipc::IO_CHUNK_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum DevFrameEncoding {
    Binary = 0,
    Json = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum DevFrameKind {
    Event = 0,
    Request = 2,
    Ack = 4,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevChannelFrame {
    pub sequence: u64,
    pub topic: String,
    pub encoding: DevFrameEncoding,
    pub kind: DevFrameKind,
    pub payload: Vec<u8>,
}

impl DevChannelFrame {
    /// The sender assigns an event its next local sequence number.
    pub fn event(topic: impl Into<String>, encoding: DevFrameEncoding, payload: Vec<u8>) -> Self {
        Self {
            sequence: 0,
            topic: topic.into(),
            encoding,
            kind: DevFrameKind::Event,
            payload,
        }
    }

    /// The sender assigns a request its next local sequence number.
    pub fn request(topic: impl Into<String>, encoding: DevFrameEncoding, payload: Vec<u8>) -> Self {
        Self {
            kind: DevFrameKind::Request,
            ..Self::event(topic, encoding, payload)
        }
    }

    /// An acknowledgment echoes the request's sequence on the same topic.
    pub fn ack(
        sequence: u64,
        topic: impl Into<String>,
        encoding: DevFrameEncoding,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            sequence,
            kind: DevFrameKind::Ack,
            ..Self::event(topic, encoding, payload)
        }
    }

    pub(super) fn validate(&self) -> io::Result<()> {
        if !valid_topic(self.topic.as_bytes()) {
            return Err(invalid("invalid development channel topic"));
        }
        if self.payload.len() > MAX_DEV_PAYLOAD_BYTES {
            return Err(invalid("development channel frame exceeds its size limit"));
        }
        if self.sequence == 0 && self.kind == DevFrameKind::Ack {
            return Err(invalid(
                "development channel acknowledgment has no sequence",
            ));
        }
        Ok(())
    }

    pub(super) fn write(&self, stream: &mut impl Write) -> io::Result<()> {
        let length = FRAME_FIELDS_BYTES + self.topic.len() + self.payload.len();
        let flags = self.encoding as u16 | self.kind as u16;
        let mut header = [0; 4 + FRAME_FIELDS_BYTES];
        header[..4].copy_from_slice(&(length as u32).to_le_bytes());
        header[4..12].copy_from_slice(&self.sequence.to_le_bytes());
        header[12..14].copy_from_slice(&(self.topic.len() as u16).to_le_bytes());
        header[14..].copy_from_slice(&flags.to_le_bytes());
        stream.write_all(&header)?;
        stream.write_all(self.topic.as_bytes())?;
        stream.write_all(&self.payload)
    }

    #[cfg(test)]
    pub(super) fn read(stream: &mut impl Read) -> io::Result<Option<Self>> {
        let never_closed = AtomicBool::new(false);
        Self::read_cancelable(|buf, _| stream.read(buf), &never_closed)
    }

    pub(super) fn read_cancelable(
        read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
        closed: &AtomicBool,
    ) -> io::Result<Option<Self>> {
        Self::read_until(read, closed, Duration::from_secs(5), Instant::now)
    }
    fn read_until(
        mut receive: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
        closed: &AtomicBool,
        timeout: Duration,
        now: impl Fn() -> Instant,
    ) -> io::Result<Option<Self>> {
        let mut length = [0; 4];
        loop {
            if closed.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match receive(&mut length[..1], POLL_INTERVAL) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        let deadline = now() + timeout;
        let mut read_exact =
            |buf: &mut [u8]| read_exact_cancelable(&mut receive, buf, closed, deadline, &now);
        read_exact(&mut length[1..])?;
        let length = u32::from_le_bytes(length) as usize;
        if !(FRAME_FIELDS_BYTES + 1..=MAX_DEV_FRAME_BYTES).contains(&length) {
            return Err(invalid("invalid development channel frame length"));
        }

        let mut sequence = [0; 8];
        let mut topic_len = [0; 2];
        let mut flags = [0; 2];
        read_exact(&mut sequence)?;
        read_exact(&mut topic_len)?;
        read_exact(&mut flags)?;
        let sequence = u64::from_le_bytes(sequence);
        let topic_len = u16::from_le_bytes(topic_len) as usize;
        let flags = u16::from_le_bytes(flags);
        if sequence == 0
            || !(1..=MAX_TOPIC_BYTES.min(length - FRAME_FIELDS_BYTES)).contains(&topic_len)
            || length - FRAME_FIELDS_BYTES - topic_len > MAX_DEV_PAYLOAD_BYTES
        {
            return Err(invalid("invalid development channel frame header"));
        }
        let kind = match flags & !1 {
            0 => DevFrameKind::Event,
            2 => DevFrameKind::Request,
            4 => DevFrameKind::Ack,
            _ => return Err(invalid("invalid development channel frame flags")),
        };
        let encoding = if flags & 1 == 0 {
            DevFrameEncoding::Binary
        } else {
            DevFrameEncoding::Json
        };
        let mut topic = vec![0; topic_len];
        read_exact(&mut topic)?;
        if !valid_topic(&topic) {
            return Err(invalid("invalid development channel topic"));
        }
        let topic =
            String::from_utf8(topic).map_err(|_| invalid("invalid development channel topic"))?;
        let payload_len = length - FRAME_FIELDS_BYTES - topic_len;
        let mut payload = Vec::new();
        let mut read = 0;
        while read < payload_len {
            let chunk_end = payload_len.min(read + IO_CHUNK_BYTES);
            payload
                .try_reserve(chunk_end - payload.len())
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::OutOfMemory, "frame allocation failed")
                })?;
            payload.resize(chunk_end, 0);
            read_exact(&mut payload[read..chunk_end])?;
            read = chunk_end;
        }
        Ok(Some(Self {
            sequence,
            topic,
            encoding,
            kind,
            payload,
        }))
    }
}

fn read_exact_cancelable(
    receive: &mut impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
    mut buf: &mut [u8],
    closed: &AtomicBool,
    deadline: Instant,
    now: impl Fn() -> Instant,
) -> io::Result<()> {
    loop {
        if closed.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "development frame completion deadline exceeded",
            ));
        }
        // Check completion after the final read as well, even if it filled the buffer.
        if buf.is_empty() {
            return Ok(());
        }
        match receive(buf, remaining.min(POLL_INTERVAL)) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => buf = &mut buf[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

fn valid_topic(topic: &[u8]) -> bool {
    (1..=MAX_TOPIC_BYTES).contains(&topic.len())
        && topic.first() != Some(&b'.')
        && topic.last() != Some(&b'.')
        && topic
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevControlCommand {
    Pause,
    Resume,
    StepFixed { ticks: u32 },
    Stop,
    StepHostFrame,
    QueryReadiness,
    AcquireLease { client_id: String },
    ReleaseLease { lease_id: u64 },
}

pub const MAX_STEP_FIXED_TICKS: u32 = 1_024;

impl DevControlCommand {
    pub fn into_frame(self) -> DevChannelFrame {
        DevControlRequest {
            command: self,
            lease_id: None,
        }
        .into_frame()
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        let request = DevControlRequest::from_frame(frame)?;
        if request.lease_id.is_some() {
            return Err(invalid("unexpected mutation lease"));
        }
        Ok(request.command)
    }
}

/// Session mutations carry the lease of the caller that issued the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevControlRequest {
    pub command: DevControlCommand,
    pub lease_id: Option<u64>,
}

impl DevControlRequest {
    pub fn into_frame(self) -> DevChannelFrame {
        let mut payload = Vec::new();
        if let Some(lease_id) = self.lease_id {
            payload.push(0xff);
            payload.extend(lease_id.to_le_bytes());
        }
        match self.command {
            DevControlCommand::Pause => payload.push(0),
            DevControlCommand::Resume => payload.push(1),
            DevControlCommand::StepFixed { ticks: 1 } => payload.push(2),
            DevControlCommand::Stop => payload.push(3),
            DevControlCommand::StepFixed { ticks } => {
                payload.push(4);
                payload.extend(ticks.to_le_bytes());
            }
            DevControlCommand::StepHostFrame => payload.push(5),
            DevControlCommand::QueryReadiness => payload.push(6),
            DevControlCommand::AcquireLease { client_id } => {
                payload.push(7);
                payload.extend(client_id.into_bytes());
            }
            DevControlCommand::ReleaseLease { lease_id } => {
                payload.push(8);
                payload.extend(lease_id.to_le_bytes());
            }
        }
        DevChannelFrame::request(TOPIC_CONTROL, DevFrameEncoding::Binary, payload)
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        if !matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Request) {
            return Err(invalid("expected a development control request"));
        }
        let payload = frame.payload.as_slice();
        let (lease_id, payload) = if let Some(leased) = payload.strip_prefix(&[0xff]) {
            let (id, command) = leased
                .split_at_checked(8)
                .ok_or_else(|| invalid("missing mutation lease identifier"))?;
            (Some(decode_lease(id)?), command)
        } else {
            (None, payload)
        };
        let command = match payload {
            [0] => DevControlCommand::Pause,
            [1] => DevControlCommand::Resume,
            [2] => DevControlCommand::StepFixed { ticks: 1 },
            [3] => DevControlCommand::Stop,
            [4, a, b, c, d]
                if (1..=MAX_STEP_FIXED_TICKS).contains(&u32::from_le_bytes([*a, *b, *c, *d])) =>
            {
                DevControlCommand::StepFixed {
                    ticks: u32::from_le_bytes([*a, *b, *c, *d]),
                }
            }
            [5] => DevControlCommand::StepHostFrame,
            [6] => DevControlCommand::QueryReadiness,
            [7, client_id @ ..] if !client_id.is_empty() && client_id.len() <= 128 => {
                DevControlCommand::AcquireLease {
                    client_id: control_text(client_id)?,
                }
            }
            [8, id @ ..] => DevControlCommand::ReleaseLease {
                lease_id: decode_lease(id)?,
            },
            _ => return Err(invalid("invalid development control command")),
        };
        Ok(Self { command, lease_id })
    }
}

fn decode_lease(bytes: &[u8]) -> io::Result<u64> {
    match <[u8; 8]>::try_from(bytes).map(u64::from_le_bytes) {
        Ok(id) if id != 0 => Ok(id),
        _ => Err(invalid("invalid mutation lease identifier")),
    }
}

fn control_text(bytes: &[u8]) -> io::Result<String> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| invalid("invalid development control text"))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevControlEvent {
    Ready,
    Paused,
    Running,
    ResumedPolicyPaused,
    Stepped,
    Stopped,
    Rejected { reason: String },
    Readiness(super::SessionReadiness),
    LeaseGranted { lease_id: u64 },
    LeaseRevoked { reason: String },
    UnsupportedTakeover { reason: String },
}

impl DevControlEvent {
    /// A zero sequence publishes readiness or lease revocation as an event.
    pub fn into_frame(self, sequence: u64) -> DevChannelFrame {
        let payload = match self {
            Self::Ready => {
                return DevChannelFrame::event(TOPIC_CONTROL, DevFrameEncoding::Binary, vec![0]);
            }
            Self::Paused => vec![1],
            Self::Running => vec![2],
            Self::ResumedPolicyPaused => vec![10],
            Self::Stepped => vec![3],
            Self::Stopped => vec![4],
            Self::Rejected { reason } => text_payload(5, reason),
            Self::Readiness(readiness) => vec![
                6,
                u8::from(readiness.simulation_ready)
                    | (u8::from(readiness.content_ready) << 1)
                    | (u8::from(readiness.first_output_ready) << 2)
                    | (u8::from(readiness.output_applicable) << 3),
                match readiness.active_mode {
                    super::DevLaunchMode::Headless => 0,
                    super::DevLaunchMode::Offscreen => 1,
                    super::DevLaunchMode::Windowed => 2,
                },
            ],
            Self::LeaseGranted { lease_id } => {
                let mut payload = vec![7];
                payload.extend(lease_id.to_le_bytes());
                payload
            }
            Self::LeaseRevoked { reason } => text_payload(8, reason),
            Self::UnsupportedTakeover { reason } => text_payload(9, reason),
        };
        if sequence == 0 && matches!(payload.first(), Some(6 | 8 | 9)) {
            DevChannelFrame::event(TOPIC_CONTROL, DevFrameEncoding::Binary, payload)
        } else {
            DevChannelFrame::ack(sequence, TOPIC_CONTROL, DevFrameEncoding::Binary, payload)
        }
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        let ack = matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Ack);
        let event = matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Event);
        match frame.payload.as_slice() {
            [0] if event => Ok(Self::Ready),
            [1] if ack => Ok(Self::Paused),
            [2] if ack => Ok(Self::Running),
            [10] if ack => Ok(Self::ResumedPolicyPaused),
            [3] if ack => Ok(Self::Stepped),
            [4] if ack => Ok(Self::Stopped),
            [5, reason @ ..] if ack => Ok(Self::Rejected {
                reason: control_text(reason)?,
            }),
            [6, bits, mode] if (ack || event) && bits & 0xf0 == 0 => {
                let active_mode = match mode {
                    0 => super::DevLaunchMode::Headless,
                    1 => super::DevLaunchMode::Offscreen,
                    2 => super::DevLaunchMode::Windowed,
                    _ => return Err(invalid("invalid active launch mode")),
                };
                let readiness = super::SessionReadiness {
                    active_mode,
                    simulation_ready: bits & 1 != 0,
                    content_ready: bits & 2 != 0,
                    first_output_ready: bits & 4 != 0,
                    output_applicable: bits & 8 != 0,
                };
                if active_mode.output_applicable() != readiness.output_applicable
                    || (readiness.first_output_ready
                        && (!readiness.output_applicable || !readiness.content_ready))
                    || (readiness.content_ready && !readiness.simulation_ready)
                {
                    return Err(invalid("inconsistent readiness stages"));
                }
                Ok(Self::Readiness(readiness))
            }
            [7, id @ ..] if ack => Ok(Self::LeaseGranted {
                lease_id: decode_lease(id)?,
            }),
            [8, reason @ ..] if ack || event => Ok(Self::LeaseRevoked {
                reason: control_text(reason)?,
            }),
            [9, reason @ ..] if ack || event => Ok(Self::UnsupportedTakeover {
                reason: control_text(reason)?,
            }),
            _ => Err(invalid("invalid development control event")),
        }
    }
}

fn text_payload(opcode: u8, text: String) -> Vec<u8> {
    let mut payload = vec![opcode];
    payload.extend(text.into_bytes());
    payload
}

#[test]
fn leased_controls_round_trip_and_preserve_editor_opcodes() {
    assert_eq!(
        DevControlCommand::StepFixed { ticks: 1 }
            .into_frame()
            .payload,
        [2]
    );
    assert_eq!(DevControlCommand::Stop.into_frame().payload, [3]);
    let request = DevControlRequest {
        command: DevControlCommand::StepFixed { ticks: 3 },
        lease_id: Some(42),
    };
    let mut frame = request.clone().into_frame();
    assert_eq!(DevControlRequest::from_frame(&frame).unwrap(), request);
    assert!(DevControlCommand::from_frame(&frame).is_err());
    frame.payload[1] = 0;
    assert!(DevControlRequest::from_frame(&frame).is_err());
    for ticks in [0, MAX_STEP_FIXED_TICKS, MAX_STEP_FIXED_TICKS + 1, u32::MAX] {
        let frame = DevControlCommand::StepFixed { ticks }.into_frame();
        assert_eq!(
            DevControlCommand::from_frame(&frame).is_ok(),
            ticks == MAX_STEP_FIXED_TICKS
        );
    }
}

/// The compact v1 telemetry sample has fixed-width little-endian fields.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DevTelemetrySample {
    pub frame_index: u64,
    pub fixed_tick: u64,
    pub paused: bool,
    pub frame_dt_ms: f32,
}

const TELEMETRY_BYTES: usize = 21;
const SUMMARY_TAG: &[u8] = b"NPF2";
const MAX_TELEMETRY_BYTES: usize = 1024;

impl DevTelemetrySample {
    pub fn into_frame(self) -> DevChannelFrame {
        let mut payload = Vec::with_capacity(TELEMETRY_BYTES);
        payload.extend(self.frame_index.to_le_bytes());
        payload.extend(self.fixed_tick.to_le_bytes());
        payload.push(u8::from(self.paused));
        payload.extend(self.frame_dt_ms.to_le_bytes());
        DevChannelFrame::event(TOPIC_TELEMETRY, DevFrameEncoding::Binary, payload)
    }

    pub(super) fn with_summary(
        self,
        summary: &super::PerfSummaryV2,
    ) -> io::Result<DevChannelFrame> {
        let mut frame = self.into_frame();
        frame.payload.extend_from_slice(SUMMARY_TAG);
        serde_json::to_writer(&mut frame.payload, summary)?;
        if frame.payload.len() > MAX_TELEMETRY_BYTES {
            return Err(invalid("oversized telemetry"));
        }
        Ok(frame)
    }

    // Parse the bounded binary envelope once. Only profiler consumers need to
    // deserialize the optional summary, including on paused-frame retries.
    pub(super) fn split(frame: &DevChannelFrame) -> io::Result<(Self, Option<&[u8]>)> {
        if !matches_frame(frame, TOPIC_TELEMETRY, DevFrameKind::Event) {
            return Err(invalid("expected a development telemetry event"));
        }
        let malformed = || invalid("invalid development telemetry sample");
        if frame.payload.len() > MAX_TELEMETRY_BYTES {
            return Err(malformed());
        }
        let (payload, tail) = frame
            .payload
            .split_at_checked(TELEMETRY_BYTES)
            .ok_or_else(malformed)?;
        let summary = if tail.is_empty() {
            None
        } else {
            Some(
                tail.strip_prefix(SUMMARY_TAG)
                    .filter(|json| !json.is_empty())
                    .ok_or_else(malformed)?,
            )
        };
        let (frame, remaining) = payload.split_first_chunk().ok_or_else(malformed)?;
        let (tick, [paused, dt1, dt2, dt3, dt4]) =
            remaining.split_first_chunk().ok_or_else(malformed)?
        else {
            return Err(malformed());
        };
        let frame_dt_ms = f32::from_le_bytes([*dt1, *dt2, *dt3, *dt4]);
        if *paused > 1 || !frame_dt_ms.is_finite() || frame_dt_ms < 0.0 {
            return Err(invalid("invalid development telemetry sample"));
        }
        Ok((
            Self {
                frame_index: u64::from_le_bytes(*frame),
                fixed_tick: u64::from_le_bytes(*tick),
                paused: *paused == 1,
                frame_dt_ms,
            },
            summary,
        ))
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        Self::split(frame).map(|(base, _)| base)
    }
}

fn matches_frame(frame: &DevChannelFrame, topic: &str, kind: DevFrameKind) -> bool {
    frame.topic == topic && frame.kind == kind && frame.encoding == DevFrameEncoding::Binary
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[test]
fn final_payload_read_must_finish_before_the_deadline() {
    let mut bytes = vec![];
    DevChannelFrame::ack(1, TOPIC_CONTROL, DevFrameEncoding::Binary, vec![42])
        .write(&mut bytes)
        .unwrap();
    let mut input = bytes.as_slice();
    let now = std::cell::Cell::new(Instant::now());
    let timeout = POLL_INTERVAL / 2;
    let result = DevChannelFrame::read_until(
        |buf, limit| {
            if input.len() == 1 {
                assert_eq!(limit, timeout);
                now.set(now.get() + limit);
            }
            input.read(buf)
        },
        &AtomicBool::new(false),
        timeout,
        || now.get(),
    );
    assert!(input.is_empty());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[test]
fn stalled_partial_frame_times_out() {
    struct Stalled(bool);
    impl Read for Stalled {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.0 {
                self.0 = true;
                buf[0] = 32;
                Ok(1)
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }
    }
    let mut stream = Stalled(false);
    let err = DevChannelFrame::read_until(
        |buf, _| stream.read(buf),
        &AtomicBool::new(false),
        Duration::from_millis(1),
        Instant::now,
    )
    .unwrap_err();
    assert!(stream.0);
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}
