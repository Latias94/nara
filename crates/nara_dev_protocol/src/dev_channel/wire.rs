use std::{
    io::{self, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
};

pub const MAX_DEV_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DEV_FRAME_BYTES: usize = MAX_DEV_PAYLOAD_BYTES + FRAME_FIELDS_BYTES + MAX_TOPIC_BYTES;
pub const TOPIC_CONTROL: &str = "nara.control";
pub const TOPIC_TELEMETRY: &str = "nara.telemetry";
pub const TOPIC_BRIDGE: &str = "nara.bridge";

const MAX_TOPIC_BYTES: usize = 128;
const FRAME_FIELDS_BYTES: usize = 12;
const IO_CHUNK_BYTES: usize = 64 * 1024;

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

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn read(stream: &mut impl Read) -> io::Result<Option<Self>> {
        let never_closed = AtomicBool::new(false);
        Self::read_cancelable(stream, &never_closed)
    }

    pub(super) fn read_cancelable(
        stream: &mut impl Read,
        closed: &AtomicBool,
    ) -> io::Result<Option<Self>> {
        let mut length = [0; 4];
        loop {
            if closed.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match stream.read(&mut length[..1]) {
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
        read_exact_cancelable(stream, &mut length[1..], closed)?;
        let length = u32::from_le_bytes(length) as usize;
        if !(FRAME_FIELDS_BYTES + 1..=MAX_DEV_FRAME_BYTES).contains(&length) {
            return Err(invalid("invalid development channel frame length"));
        }

        let mut sequence = [0; 8];
        let mut topic_len = [0; 2];
        let mut flags = [0; 2];
        read_exact_cancelable(stream, &mut sequence, closed)?;
        read_exact_cancelable(stream, &mut topic_len, closed)?;
        read_exact_cancelable(stream, &mut flags, closed)?;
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
        read_exact_cancelable(stream, &mut topic, closed)?;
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
            read_exact_cancelable(stream, &mut payload[read..chunk_end], closed)?;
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
    stream: &mut impl Read,
    mut buf: &mut [u8],
    closed: &AtomicBool,
) -> io::Result<()> {
    while !buf.is_empty() {
        if closed.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match stream.read(buf) {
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
    Ok(())
}

fn valid_topic(topic: &[u8]) -> bool {
    (1..=MAX_TOPIC_BYTES).contains(&topic.len())
        && topic.first() != Some(&b'.')
        && topic.last() != Some(&b'.')
        && topic
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DevControlCommand {
    Pause = 0,
    Resume = 1,
    Step = 2,
    Shutdown = 3,
}

impl DevControlCommand {
    pub fn into_frame(self) -> DevChannelFrame {
        DevChannelFrame::request(TOPIC_CONTROL, DevFrameEncoding::Binary, vec![self as u8])
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        if !matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Request) {
            return Err(invalid("expected a development control request"));
        }
        match frame.payload.as_slice() {
            [0] => Ok(Self::Pause),
            [1] => Ok(Self::Resume),
            [2] => Ok(Self::Step),
            [3] => Ok(Self::Shutdown),
            _ => Err(invalid("invalid development control command")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevControlEvent {
    Ready,
    Paused,
    Running,
    Stepped,
    Stopped,
    Rejected { reason: String },
}

impl DevControlEvent {
    /// Ready starts a new event. Other variants acknowledge the supplied request sequence.
    pub fn into_frame(self, sequence: u64) -> DevChannelFrame {
        let payload = match self {
            Self::Ready => {
                return DevChannelFrame::event(TOPIC_CONTROL, DevFrameEncoding::Binary, vec![0]);
            }
            Self::Paused => vec![1],
            Self::Running => vec![2],
            Self::Stepped => vec![3],
            Self::Stopped => vec![4],
            Self::Rejected { reason } => {
                let mut payload = vec![5];
                payload.extend(reason.into_bytes());
                payload
            }
        };
        DevChannelFrame::ack(sequence, TOPIC_CONTROL, DevFrameEncoding::Binary, payload)
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        if matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Event) && frame.payload == [0] {
            return Ok(Self::Ready);
        }
        if !matches_frame(frame, TOPIC_CONTROL, DevFrameKind::Ack) {
            return Err(invalid("expected a development control acknowledgment"));
        }
        match frame.payload.as_slice() {
            [1] => Ok(Self::Paused),
            [2] => Ok(Self::Running),
            [3] => Ok(Self::Stepped),
            [4] => Ok(Self::Stopped),
            [5, reason @ ..] => Ok(Self::Rejected {
                reason: std::str::from_utf8(reason)
                    .map_err(|_| invalid("development control rejection is not UTF-8"))?
                    .to_owned(),
            }),
            _ => Err(invalid("invalid development control event")),
        }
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

impl DevTelemetrySample {
    pub fn into_frame(self) -> DevChannelFrame {
        let mut payload = Vec::with_capacity(21);
        payload.extend(self.frame_index.to_le_bytes());
        payload.extend(self.fixed_tick.to_le_bytes());
        payload.push(u8::from(self.paused));
        payload.extend(self.frame_dt_ms.to_le_bytes());
        DevChannelFrame::event(TOPIC_TELEMETRY, DevFrameEncoding::Binary, payload)
    }

    pub fn from_frame(frame: &DevChannelFrame) -> io::Result<Self> {
        if !matches_frame(frame, TOPIC_TELEMETRY, DevFrameKind::Event) {
            return Err(invalid("expected a development telemetry event"));
        }
        let malformed = || invalid("invalid development telemetry sample");
        let (frame, remaining) = frame.payload.split_first_chunk().ok_or_else(malformed)?;
        let (tick, [paused, dt1, dt2, dt3, dt4]) =
            remaining.split_first_chunk().ok_or_else(malformed)?
        else {
            return Err(malformed());
        };
        let frame_dt_ms = f32::from_le_bytes([*dt1, *dt2, *dt3, *dt4]);
        if *paused > 1 || !frame_dt_ms.is_finite() || frame_dt_ms < 0.0 {
            return Err(invalid("invalid development telemetry sample"));
        }
        Ok(Self {
            frame_index: u64::from_le_bytes(*frame),
            fixed_tick: u64::from_le_bytes(*tick),
            paused: *paused == 1,
            frame_dt_ms,
        })
    }
}

fn matches_frame(frame: &DevChannelFrame, topic: &str, kind: DevFrameKind) -> bool {
    frame.topic == topic && frame.kind == kind && frame.encoding == DevFrameEncoding::Binary
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
