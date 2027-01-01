use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use super::{POLL_INTERVAL, wire};
pub(super) use crate::local_ipc::zeroize_bytes;
use crate::local_ipc::{ZeroizingArray, decode_hex_nibble, remaining_io_time};

pub(super) const MAGIC: &[u8; 4] = b"NDC1";
pub(super) const TOKEN_BYTES: usize = 32;
pub(super) const TOKEN_LINE_BYTES: usize = TOKEN_BYTES * 2 + 1;
pub(super) const PROOF_BYTES: usize = TOKEN_BYTES / 2;
// Fixed-size Play authentication is quick; framed editor IPC allows a longer polling budget.
pub(super) const AUTH_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_BYTES: usize = MAGIC.len() + PROOF_BYTES;
const PENDING_CAPACITY: usize = 8;

pub(super) fn accept_peer(
    listener: TcpListener,
    token: &[u8; TOKEN_BYTES],
    cancelled: &AtomicBool,
) -> io::Result<TcpStream> {
    let mut pending = VecDeque::with_capacity(PENDING_CAPACITY);
    while !cancelled.load(Ordering::Acquire) {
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
    if Instant::now() >= peer.deadline {
        return None;
    }
    if peer.read().ok()? {
        if !matches_proof(&peer.bytes, client_proof) {
            return None;
        }
        if advance_reply(&mut peer.stream, host_proof, &mut peer.sent).ok()? {
            remaining_io_time(peer.deadline).ok()?;
            peer.stream.set_nonblocking(false).ok()?;
            return Some(peer.stream);
        }
    }
    if pending.len() == PENDING_CAPACITY {
        let evict_index = pending
            .iter()
            .enumerate()
            .filter(|(_, existing)| {
                existing.received < peer.received || (existing.received == 0 && peer.received == 0)
            })
            .min_by_key(|(_, existing)| existing.received)
            .map(|(index, _)| index);
        let index = evict_index?;
        pending.remove(index);
    }
    pending.push_back(peer);
    None
}

struct PendingProof {
    stream: TcpStream,
    deadline: Instant,
    bytes: ZeroizingArray<HANDSHAKE_BYTES>,
    sent: usize,
    received: usize,
}

impl PendingProof {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            deadline: Instant::now() + AUTH_TIMEOUT,
            bytes: ZeroizingArray::new([0; HANDSHAKE_BYTES]),
            sent: 0,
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
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(false),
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
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let mut sent = 0;
    loop {
        stream.set_write_timeout(Some(remaining_io_time(deadline)?))?;
        if advance_reply(stream, client_proof, &mut sent)? {
            break;
        }
    }
    let mut reply = ZeroizingArray::new([0; HANDSHAKE_BYTES]);
    let mut remaining = reply.as_mut_slice();
    while !remaining.is_empty() {
        stream.set_read_timeout(Some(remaining_io_time(deadline)?))?;
        match stream.read(remaining) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => remaining = &mut remaining[count..],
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
    remaining_io_time(deadline)?;
    if !matches_proof(&reply, host_proof) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid development channel host proof",
        ));
    }
    Ok(())
}

fn proof_bytes(proof: &[u8; PROOF_BYTES]) -> ZeroizingArray<HANDSHAKE_BYTES> {
    let mut bytes = ZeroizingArray::new([0; HANDSHAKE_BYTES]);
    bytes[..MAGIC.len()].copy_from_slice(MAGIC);
    bytes[MAGIC.len()..].copy_from_slice(proof);
    bytes
}

// Keep the accept loop nonblocking through partial writes, under the original deadline.
fn advance_reply(
    output: &mut impl Write,
    proof: &[u8; PROOF_BYTES],
    sent: &mut usize,
) -> io::Result<bool> {
    let bytes = proof_bytes(proof);
    match output.write(&bytes[*sent..]) {
        Ok(0) => Err(io::ErrorKind::WriteZero.into()),
        Ok(n) => {
            *sent += n;
            Ok(*sent == HANDSHAKE_BYTES)
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

fn matches_proof(handshake: &[u8; HANDSHAKE_BYTES], expected: &[u8; PROOF_BYTES]) -> bool {
    let mut presented_padded = ZeroizingArray::new([0u8; blake3::OUT_LEN]);
    presented_padded[..HANDSHAKE_BYTES].copy_from_slice(handshake);
    let mut expected_padded = ZeroizingArray::new([0u8; blake3::OUT_LEN]);
    expected_padded[..MAGIC.len()].copy_from_slice(MAGIC);
    expected_padded[MAGIC.len()..HANDSHAKE_BYTES].copy_from_slice(expected);
    blake3::Hash::from_bytes(*presented_padded) == blake3::Hash::from_bytes(*expected_padded)
}

pub(super) fn read_token(mut input: impl Read) -> io::Result<[u8; TOKEN_BYTES]> {
    let invalid_token = || wire::invalid("invalid development channel bootstrap token");
    let mut line = ZeroizingArray::new([0; TOKEN_LINE_BYTES]);
    input.read_exact(&mut *line)?;
    let mut ending = line[TOKEN_LINE_BYTES - 1];
    if ending == b'\r' {
        input.read_exact(std::slice::from_mut(&mut ending))?;
    }
    if ending != b'\n' {
        return Err(invalid_token());
    }
    let mut token = ZeroizingArray::new([0; TOKEN_BYTES]);
    for (byte, pair) in token.iter_mut().zip(line.as_chunks::<2>().0.iter()) {
        *byte = decode_hex_nibble(pair[0]).ok_or_else(invalid_token)? << 4
            | decode_hex_nibble(pair[1]).ok_or_else(invalid_token)?;
    }
    Ok(*token)
}

#[test]
fn partial_host_reply_resumes_at_first_unwritten_byte() {
    struct Blocked(io::ErrorKind);
    impl Write for Blocked {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let proof = [7; PROOF_BYTES];
    let mut wire = [0; HANDSHAKE_BYTES];
    let mut sent = 0;
    assert!(!advance_reply(&mut &mut wire[..3], &proof, &mut sent).unwrap());
    for kind in [
        io::ErrorKind::Interrupted,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::TimedOut,
    ] {
        assert!(!advance_reply(&mut Blocked(kind), &proof, &mut sent).unwrap());
    }
    assert_eq!(
        advance_reply(&mut &mut [][..], &proof, &mut sent)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WriteZero
    );
    assert_eq!(
        remaining_io_time(Instant::now()).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(sent, 3);
    assert!(advance_reply(&mut &mut wire[3..], &proof, &mut sent).unwrap());
    assert!(matches_proof(&wire, &proof));
}
