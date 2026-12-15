use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use super::{POLL_INTERVAL, WRITE_TIMEOUT, wire};

pub(super) const MAGIC: &[u8; 4] = b"NDC1";
pub(super) const TOKEN_BYTES: usize = 32;
pub(super) const TOKEN_LINE_BYTES: usize = TOKEN_BYTES * 2 + 1;
pub(super) const PROOF_BYTES: usize = TOKEN_BYTES / 2;
pub(super) const AUTH_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_BYTES: usize = MAGIC.len() + PROOF_BYTES;
const PENDING_CAPACITY: usize = 8;

pub(super) fn accept_peer(
    listener: TcpListener,
    token: &[u8; TOKEN_BYTES],
    cancelled: &AtomicBool,
) -> io::Result<TcpStream> {
    let mut pending = VecDeque::with_capacity(PENDING_CAPACITY);
    while !cancelled.load(Ordering::Relaxed) {
        for _ in 0..pending.len() {
            let Some(peer) = pending.pop_front() else {
                break;
            };
            if let Some(stream) = advance(peer, &mut pending, token) {
                return Ok(stream);
            }
        }
        for _ in 0..PENDING_CAPACITY {
            let stream = match listener.accept() {
                Ok((stream, address)) if address.ip().is_loopback() => stream,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            if let Some(stream) = advance(PendingProof::new(stream), &mut pending, token) {
                return Ok(stream);
            }
        }
        thread::park_timeout(POLL_INTERVAL);
    }
    Err(io::ErrorKind::Interrupted.into())
}

fn advance(
    mut peer: PendingProof,
    pending: &mut VecDeque<PendingProof>,
    token: &[u8; TOKEN_BYTES],
) -> Option<TcpStream> {
    let client_proof: &[u8; PROOF_BYTES] = token[..PROOF_BYTES]
        .try_into()
        .expect("token prefix matches proof length");
    let host_proof: &[u8; PROOF_BYTES] = token[PROOF_BYTES..]
        .try_into()
        .expect("token suffix matches proof length");
    match peer.read() {
        Ok(true) if matches_proof(&peer.bytes, client_proof) => {
            peer.stream.set_nonblocking(false).ok()?;
            send_proof(&mut peer.stream, host_proof).ok()?;
            Some(peer.stream)
        }
        Ok(false) => {
            if pending.len() == PENDING_CAPACITY {
                let evict_index = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, existing)| {
                        existing.received < peer.received
                            || (existing.received == 0 && peer.received == 0)
                    })
                    .min_by_key(|(_, existing)| existing.received)
                    .map(|(index, _)| index);
                let Some(index) = evict_index else {
                    return None;
                };
                pending.remove(index);
            }
            pending.push_back(peer);
            None
        }
        _ => None,
    }
}

struct PendingProof {
    stream: TcpStream,
    deadline: Instant,
    bytes: [u8; HANDSHAKE_BYTES],
    received: usize,
}

impl PendingProof {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            deadline: Instant::now() + AUTH_TIMEOUT,
            bytes: [0; HANDSHAKE_BYTES],
            received: 0,
        }
    }

    fn read(&mut self) -> io::Result<bool> {
        while self.received < HANDSHAKE_BYTES {
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.stream.read(&mut self.bytes[self.received..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => {
                    self.received += count;
                    let checked = self.received.min(MAGIC.len());
                    if self.bytes[..checked] != MAGIC[..checked] {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}

pub(super) fn authenticate_host(
    stream: &mut TcpStream,
    token: &[u8; TOKEN_BYTES],
) -> io::Result<()> {
    let client_proof: &[u8; PROOF_BYTES] = token[..PROOF_BYTES]
        .try_into()
        .expect("token prefix matches proof length");
    let host_proof: &[u8; PROOF_BYTES] = token[PROOF_BYTES..]
        .try_into()
        .expect("token suffix matches proof length");
    send_proof(stream, client_proof)?;
    let mut reply = [0; HANDSHAKE_BYTES];
    let mut remaining = reply.as_mut_slice();
    let deadline = Instant::now() + AUTH_TIMEOUT;
    while !remaining.is_empty() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(timeout))?;
        match stream.read(remaining) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => remaining = &mut remaining[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
    if !matches_proof(&reply, host_proof) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid development channel host proof",
        ));
    }
    Ok(())
}

fn send_proof(stream: &mut TcpStream, proof: &[u8; PROOF_BYTES]) -> io::Result<()> {
    let mut bytes = [0; HANDSHAKE_BYTES];
    bytes[..MAGIC.len()].copy_from_slice(MAGIC);
    bytes[MAGIC.len()..].copy_from_slice(proof);
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let result = stream.write_all(&bytes);
    zeroize_bytes(&mut bytes);
    result
}

fn matches_proof(handshake: &[u8; HANDSHAKE_BYTES], expected: &[u8; PROOF_BYTES]) -> bool {
    let mut presented_padded = [0u8; blake3::OUT_LEN];
    presented_padded[..HANDSHAKE_BYTES].copy_from_slice(handshake);
    let mut expected_padded = [0u8; blake3::OUT_LEN];
    expected_padded[..MAGIC.len()].copy_from_slice(MAGIC);
    expected_padded[MAGIC.len()..HANDSHAKE_BYTES].copy_from_slice(expected);
    let matches = blake3::Hash::from_bytes(presented_padded)
        == blake3::Hash::from_bytes(expected_padded);
    zeroize_bytes(&mut presented_padded);
    zeroize_bytes(&mut expected_padded);
    matches
}

pub(super) fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, aligned, exclusively borrowed byte in the slice.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

pub(super) fn read_token(mut input: impl Read) -> io::Result<[u8; TOKEN_BYTES]> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let invalid_token = || wire::invalid("invalid development channel bootstrap token");
    let mut line = [0; TOKEN_LINE_BYTES];
    input.read_exact(&mut line)?;
    let mut ending = line[TOKEN_LINE_BYTES - 1];
    if ending == b'\r' {
        input.read_exact(std::slice::from_mut(&mut ending))?;
    }
    if ending != b'\n' {
        return Err(invalid_token());
    }
    let mut token = [0; TOKEN_BYTES];
    for (byte, pair) in token.iter_mut().zip(line.as_chunks::<2>().0.iter()) {
        *byte = hex(pair[0]).ok_or_else(invalid_token)? << 4
            | hex(pair[1]).ok_or_else(invalid_token)?;
    }
    Ok(token)
}
