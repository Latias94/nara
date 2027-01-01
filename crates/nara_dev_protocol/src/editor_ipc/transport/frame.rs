use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{from_slice as decode_json, to_writer as encode_json_to_writer};

use super::super::{EditorControlEnvelope, EditorIpcErrorCode, MAX_EDITOR_IPC_FRAME_BYTES};
use super::{EditorIpcError, FRAME_TIMEOUT, IDLE_TIMEOUT, MAX_FRAME_TIME, Stream, io_error};
use crate::local_ipc::{IO_CHUNK_BYTES, zeroize_bytes};

const PREFIX_BYTES: usize = size_of::<u32>();
// Leave enough calls for a full-size frame on a ready socket, while bounding
// work per editor poll even when a peer transfers one byte per syscall.
const MAX_IO_CALLS: usize = MAX_EDITOR_IPC_FRAME_BYTES.div_ceil(IO_CHUNK_BYTES) + PREFIX_BYTES;

#[derive(Default)]
pub(super) struct FrameReader {
    prefix: [u8; PREFIX_BYTES],
    prefix_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.body);
    }
}

impl FrameReader {
    pub(super) fn bytes_read(&self) -> usize {
        self.prefix_read + self.body_read
    }

    fn reset(&mut self) {
        zeroize_bytes(&mut self.body);
        self.body.clear();
        self.prefix = [0; PREFIX_BYTES];
        self.prefix_read = 0;
        self.body_read = 0;
    }

    /// Drains ready bytes in a bounded loop up to `limit` bytes per call, stopping on
    /// `WouldBlock`/`TimedOut` or as soon as a complete frame is decoded.
    pub(super) fn advance<T: DeserializeOwned>(
        &mut self,
        input: &mut impl Read,
        limit: usize,
    ) -> Result<Option<T>, EditorIpcError> {
        for _ in 0..MAX_IO_CALLS {
            if self.prefix_read < PREFIX_BYTES {
                let count = read_chunk(input, &mut self.prefix[self.prefix_read..])?;
                if count == 0 {
                    return Ok(None);
                }
                self.prefix_read += count;
                if self.prefix_read < PREFIX_BYTES {
                    continue;
                }
                check_length(u32::from_le_bytes(self.prefix) as usize, limit)?;
                continue;
            }

            let length = u32::from_le_bytes(self.prefix) as usize;
            let chunk_end = length.min(self.body_read + IO_CHUNK_BYTES);
            if chunk_end > self.body.len() {
                self.body
                    .try_reserve(chunk_end - self.body.len())
                    .map_err(|_| {
                        EditorIpcError::new(
                            EditorIpcErrorCode::Internal,
                            "insufficient memory for control frame",
                        )
                    })?;
                self.body.resize(chunk_end, 0);
            }
            let count = read_chunk(input, &mut self.body[self.body_read..chunk_end])?;
            if count == 0 {
                return Ok(None);
            }
            self.body_read += count;
            if self.body_read == length {
                let result = decode_json(&self.body).map_err(|_| {
                    EditorIpcError::new(
                        EditorIpcErrorCode::InvalidFrame,
                        "invalid control frame JSON",
                    )
                });
                self.reset();
                return result.map(Some);
            }
        }
        Ok(None)
    }
}

pub(super) struct RequestReader {
    frame: FrameReader,
    idle_deadline: Instant,
    frame_deadline: Option<Instant>,
}

impl RequestReader {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            frame: FrameReader::default(),
            idle_deadline: now + IDLE_TIMEOUT,
            frame_deadline: None,
        }
    }

    pub(super) fn advance(
        &mut self,
        input: &mut impl Read,
        may_dispatch: bool,
        now: Instant,
    ) -> Result<Option<EditorControlEnvelope>, EditorIpcError> {
        check_deadline(now, self.idle_deadline)?;
        if let Some(deadline) = self.frame_deadline {
            check_deadline(now, deadline)?;
        }
        if !may_dispatch {
            return Ok(None);
        }
        let before = self.frame.bytes_read();
        let envelope = self.frame.advance(input, MAX_EDITOR_IPC_FRAME_BYTES)?;
        if self.frame.bytes_read() > before {
            self.idle_deadline = now + FRAME_TIMEOUT;
            self.frame_deadline.get_or_insert(now + MAX_FRAME_TIME);
        }
        Ok(envelope)
    }
}

fn check_length(length: usize, limit: usize) -> Result<(), EditorIpcError> {
    if length == 0 {
        return Err(EditorIpcError::new(
            EditorIpcErrorCode::InvalidFrame,
            "empty control frame",
        ));
    }
    if length > limit {
        return Err(oversized());
    }
    Ok(())
}

fn read_chunk(input: &mut impl Read, buffer: &mut [u8]) -> Result<usize, EditorIpcError> {
    match input.read(buffer) {
        Ok(0) => Err(EditorIpcError::new(
            EditorIpcErrorCode::InvalidFrame,
            "control connection closed while reading a frame",
        )),
        Ok(count) => Ok(count),
        Err(error) if retryable(&error) => Ok(0),
        Err(error) => Err(io_error("read control frame", error)),
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
    )
}

pub(super) struct FrameWriter {
    bytes: Vec<u8>,
    written: usize,
}

impl Drop for FrameWriter {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.bytes);
    }
}

impl FrameWriter {
    pub(super) fn bytes_written(&self) -> usize {
        self.written
    }

    pub(super) fn encode(value: &impl Serialize, limit: usize) -> Result<Self, EditorIpcError> {
        let mut output = BoundedBody {
            bytes: vec![0; PREFIX_BYTES],
            limit,
            overflow: false,
        };
        if encode_json_to_writer(&mut output, value).is_err() {
            zeroize_bytes(&mut output.bytes);
            return Err(if output.overflow {
                oversized()
            } else {
                EditorIpcError::new(
                    EditorIpcErrorCode::Internal,
                    "cannot encode control frame JSON",
                )
            });
        }
        let length = output.bytes.len() - PREFIX_BYTES;
        let length = u32::try_from(length).map_err(|_| {
            zeroize_bytes(&mut output.bytes);
            oversized()
        })?;
        output.bytes[..PREFIX_BYTES].copy_from_slice(&length.to_le_bytes());
        Ok(Self {
            bytes: output.bytes,
            written: 0,
        })
    }

    /// Writes ready chunks in a bounded loop until the frame completes or the stream would block.
    pub(super) fn advance(&mut self, output: &mut impl Write) -> Result<bool, EditorIpcError> {
        for _ in 0..MAX_IO_CALLS {
            if self.written == self.bytes.len() {
                break;
            }
            let end = self.bytes.len().min(self.written + IO_CHUNK_BYTES);
            match output.write(&self.bytes[self.written..end]) {
                Ok(0) => {
                    return Err(io_error(
                        "write control frame",
                        io::ErrorKind::WriteZero.into(),
                    ));
                }
                Ok(count) => self.written += count,
                Err(error) if retryable(&error) => return Ok(false),
                Err(error) => return Err(io_error("write control frame", error)),
            }
        }
        Ok(self.written == self.bytes.len())
    }
}

struct BoundedBody {
    bytes: Vec<u8>,
    limit: usize,
    overflow: bool,
}

impl Write for BoundedBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let length = self.bytes.len() - PREFIX_BYTES;
        if bytes.len() > self.limit - length {
            self.overflow = true;
            return Err(io::Error::other("encoded control frame exceeds its limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn oversized() -> EditorIpcError {
    EditorIpcError::new(
        EditorIpcErrorCode::PayloadTooLarge,
        "control frame exceeds its size limit",
    )
}

// An advance can drain many fragments. Refresh the socket budget at the syscall
// boundary, including retries and the transition from prefix to body.
struct DeadlineStream<'a> {
    stream: &'a mut Stream,
    deadline: Instant,
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(budget(self.deadline)?)?;
        self.stream.read(bytes)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(budget(self.deadline)?)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.set_write_timeout(budget(self.deadline)?)?;
        self.stream.flush()
    }
}

pub(super) fn transmit(
    stream: &mut Stream,
    frame: &mut FrameWriter,
    deadline: Instant,
) -> Result<(), EditorIpcError> {
    let mut stream = DeadlineStream { stream, deadline };
    complete_frame(deadline, || Ok(frame.advance(&mut stream)?.then_some(())))
}

pub(super) fn receive<T: DeserializeOwned>(
    stream: &mut Stream,
    limit: usize,
    deadline: Instant,
) -> Result<T, EditorIpcError> {
    let mut stream = DeadlineStream { stream, deadline };
    let mut reader = FrameReader::default();
    complete_frame(deadline, || reader.advance(&mut stream, limit))
}

// DeadlineStream checks before each syscall. Only an incomplete frame needs
// another time check here, even if decoding the final bytes took time.
fn complete_frame<T>(
    deadline: Instant,
    mut advance: impl FnMut() -> Result<Option<T>, EditorIpcError>,
) -> Result<T, EditorIpcError> {
    loop {
        if let Some(value) = advance()? {
            return Ok(value);
        }
        check_deadline(Instant::now(), deadline)?;
    }
}

fn budget(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, EditorIpcError> {
    budget(deadline).map_err(|error| io_error("control deadline expired", error))
}

pub(super) fn check_deadline(now: Instant, deadline: Instant) -> Result<(), EditorIpcError> {
    if now >= deadline {
        return Err(io_error(
            "control deadline expired",
            io::ErrorKind::TimedOut.into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_wins_over_a_deadline_crossed_during_io() {
        let deadline = Instant::now();
        let mut bytes = Vec::new();
        let mut writer = FrameWriter::encode(&"ok", 128).unwrap();
        complete_frame(deadline, || Ok(writer.advance(&mut bytes)?.then_some(()))).unwrap();
        let mut reader = FrameReader::default();
        let mut input = bytes.as_slice();
        assert_eq!(
            complete_frame(deadline, || reader.advance::<String>(&mut input, 128)).unwrap(),
            "ok"
        );
        assert!(
            complete_frame::<()>(deadline, || Ok(None))
                .unwrap_err()
                .is_timeout()
        );
    }

    #[test]
    fn fragmented_prefix_and_body_share_one_deadline() {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = Stream::Tcp(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_nodelay(true).unwrap();
        let sender = std::thread::spawn(move || {
            let frame = FrameWriter::encode(&"slow response", 128).unwrap();
            for byte in &frame.bytes {
                if peer.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
        });
        let start = Instant::now();
        let result = receive::<String>(&mut client, 128, start + Duration::from_millis(180));
        let elapsed = start.elapsed();
        drop(client);
        sender.join().unwrap();
        assert!(result.unwrap_err().is_timeout());
        assert!(elapsed < Duration::from_millis(450), "elapsed {elapsed:?}");
    }

    #[test]
    fn expired_write_never_touches_the_socket() {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = Stream::Tcp(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let (mut peer, _) = listener.accept().unwrap();
        let mut frame = FrameWriter::encode(&"payload", 128).unwrap();
        assert!(
            transmit(&mut client, &mut frame, Instant::now())
                .unwrap_err()
                .is_timeout()
        );
        assert_eq!(frame.bytes_written(), 0);
        drop(client);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    struct FlakyTimeoutIo {
        data: Vec<u8>,
        cursor: usize,
        fail_next: bool,
    }

    impl Read for FlakyTimeoutIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.fail_next {
                self.fail_next = false;
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = buf.len().min(self.data.len() - self.cursor);
            buf[..count].copy_from_slice(&self.data[self.cursor..self.cursor + count]);
            self.cursor += count;
            Ok(count)
        }
    }

    impl Write for FlakyTimeoutIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_next {
                self.fail_next = false;
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.data.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn frame_reader_and_writer_treat_windows_timed_out_as_retryable() {
        let mut writer = FrameWriter::encode(&"ok", 1024).unwrap();
        let mut io = FlakyTimeoutIo {
            data: Vec::new(),
            cursor: 0,
            fail_next: true,
        };
        assert!(!writer.advance(&mut io).unwrap());
        assert!(writer.advance(&mut io).unwrap());

        io.fail_next = true;
        let mut reader = FrameReader::default();
        assert_eq!(reader.advance::<String>(&mut io, 1024).unwrap(), None);
        assert_eq!(
            reader.advance::<String>(&mut io, 1024).unwrap().as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn single_byte_progress_yields_and_resumes_in_both_directions() {
        #[derive(Default)]
        struct Fragmented(std::collections::VecDeque<u8>);
        impl Read for Fragmented {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(&mut buf[..1])
            }
        }
        impl Write for Fragmented {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.push_back(buf[0]);
                Ok(1)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut io = Fragmented::default();
        let value = "a".repeat(MAX_IO_CALLS);
        let mut writer = FrameWriter::encode(&value, 1024).unwrap();
        assert!(!writer.advance(&mut io).unwrap());
        assert_eq!(writer.bytes_written(), MAX_IO_CALLS);
        assert!(writer.advance(&mut io).unwrap());
        let mut reader = FrameReader::default();
        assert_eq!(reader.advance::<String>(&mut io, 1024).unwrap(), None);
        assert_eq!(reader.bytes_read(), MAX_IO_CALLS);
        assert_eq!(
            reader.advance::<String>(&mut io, 1024).unwrap(),
            Some(value)
        );
    }
}
