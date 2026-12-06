use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use nara_core::editor_ipc::EditorIpcErrorCode;
use nara_reflect::runtime_wire::{decode_json, encode_json_to_writer};
use serde::{Serialize, de::DeserializeOwned};

use super::{EditorIpcError, Stream, io_error};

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
    pub(super) fn started(&self) -> bool {
        self.prefix_read != 0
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
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

pub(super) struct FrameWriter {
    bytes: Vec<u8>,
    written: usize,
}

impl FrameWriter {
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
    mut frame: FrameWriter,
    deadline: Instant,
) -> Result<(), EditorIpcError> {
    loop {
        stream
            .set_write_timeout(remaining(deadline)?)
            .map_err(|error| io_error("set control write timeout", error))?;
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
        if let Some(value) = reader.advance(stream, limit)? {
            return Ok(value);
        }
    }
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, EditorIpcError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io_error(
            "control deadline expired",
            io::ErrorKind::TimedOut.into(),
        ));
    }
    Ok(remaining)
}
