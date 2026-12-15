use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use nara_dev_protocol::editor_ipc::{
    EditorControlEnvelope, EditorIpcErrorCode, MAX_EDITOR_IPC_FRAME_BYTES,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{from_slice as decode_json, to_writer as encode_json_to_writer};

use super::{EditorIpcError, FRAME_TIMEOUT, IDLE_TIMEOUT, MAX_FRAME_TIME, Stream, io_error};

const PREFIX_BYTES: usize = size_of::<u32>();
const IO_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct FrameReader {
    prefix: [u8; PREFIX_BYTES],
    prefix_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl FrameReader {
    pub(super) fn bytes_read(&self) -> usize {
        self.prefix_read + self.body_read
    }

    /// Performs at most one read, advancing either the prefix or a bounded body chunk.
    pub(super) fn advance<T: DeserializeOwned>(
        &mut self,
        input: &mut impl Read,
        limit: usize,
    ) -> Result<Option<T>, EditorIpcError> {
        if self.prefix_read < PREFIX_BYTES {
            self.prefix_read += read_chunk(input, &mut self.prefix[self.prefix_read..])?;
            if self.prefix_read == PREFIX_BYTES {
                check_length(u32::from_le_bytes(self.prefix) as usize, limit)?;
            }
            return Ok(None);
        }

        let length = u32::from_le_bytes(self.prefix) as usize;
        let chunk_end = length.min(self.body_read + IO_CHUNK_BYTES);
        self.body.resize(chunk_end, 0);
        self.body_read += read_chunk(input, &mut self.body[self.body_read..chunk_end])?;
        if self.body_read < length {
            return Ok(None);
        }
        let result = decode_json(&self.body).map_err(|_| {
            EditorIpcError::new(
                EditorIpcErrorCode::InvalidFrame,
                "invalid control frame JSON",
            )
        });
        *self = Self::default();
        result.map(Some)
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
        encode_json_to_writer(&mut output, value).map_err(|_| {
            if output.overflow {
                oversized()
            } else {
                EditorIpcError::new(
                    EditorIpcErrorCode::Internal,
                    "cannot encode control frame JSON",
                )
            }
        })?;
        let length = output.bytes.len() - PREFIX_BYTES;
        let length = u32::try_from(length).map_err(|_| oversized())?;
        output.bytes[..PREFIX_BYTES].copy_from_slice(&length.to_le_bytes());
        Ok(Self {
            bytes: output.bytes,
            written: 0,
        })
    }

    /// Performs at most one write of a bounded chunk.
    pub(super) fn advance(&mut self, output: &mut impl Write) -> Result<bool, EditorIpcError> {
        let end = self.bytes.len().min(self.written + IO_CHUNK_BYTES);
        match output.write(&self.bytes[self.written..end]) {
            Ok(0) => Err(io_error(
                "write control frame",
                io::ErrorKind::WriteZero.into(),
            )),
            Ok(count) => {
                self.written += count;
                Ok(self.written == self.bytes.len())
            }
            Err(error) if retryable(&error) => Ok(false),
            Err(error) => Err(io_error("write control frame", error)),
        }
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

pub(super) fn transmit(
    stream: &mut Stream,
    frame: &mut FrameWriter,
    deadline: Instant,
) -> Result<(), EditorIpcError> {
    loop {
        stream
            .set_write_timeout(remaining(deadline)?)
            .map_err(|error| io_error("set control write timeout", error))?;
        check_deadline(Instant::now(), deadline)?;
        if frame.advance(stream)? {
            return Ok(());
        }
    }
}

pub(super) fn receive<T: DeserializeOwned>(
    stream: &mut Stream,
    limit: usize,
    deadline: Instant,
) -> Result<T, EditorIpcError> {
    let mut reader = FrameReader::default();
    loop {
        stream
            .set_read_timeout(remaining(deadline)?)
            .map_err(|error| io_error("set control read timeout", error))?;
        check_deadline(Instant::now(), deadline)?;
        if let Some(value) = reader.advance(stream, limit)? {
            return Ok(value);
        }
    }
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, EditorIpcError> {
    let now = Instant::now();
    check_deadline(now, deadline)?;
    Ok(deadline - now)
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
        assert_eq!(reader.advance::<String>(&mut io, 1024).unwrap(), None);
        assert_eq!(
            reader.advance::<String>(&mut io, 1024).unwrap().as_deref(),
            Some("ok")
        );
    }
}
