use crate::{NetError, schema::Reader};
use reelback_core::{BeforeFrame, ChecksumBasis, PayloadLimits, SessionId, Timestamp};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
const HEADER: usize = 84;
const MAGIC: &[u8; 4] = b"NBK1";
#[derive(Clone, Copy, Debug)]
pub struct BulkTransferLimits {
    pub transfer_bytes: usize,
    pub peer_bytes: usize,
    pub global_bytes: usize,
    pub timeout_micros: u64,
    pub max_transfers: usize,
}
impl BulkTransferLimits {
    pub fn max_snapshot_bytes(&self) -> usize {
        self.transfer_bytes
            .min(self.peer_bytes)
            .min(self.global_bytes)
            .min(u32::MAX as usize)
    }
}
impl Default for BulkTransferLimits {
    fn default() -> Self {
        Self {
            transfer_bytes: 8 << 20,
            peer_bytes: 16 << 20,
            global_bytes: 64 << 20,
            timeout_micros: 30_000_000,
            max_transfers: 256,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BulkAnchor {
    /// Allocate increasing IDs per session. Active transfers may complete out of order.
    pub transfer_id: u64,
    pub basis: ChecksumBasis,
    pub frame: BeforeFrame,
}
#[derive(Debug)]
pub struct BulkSnapshot {
    pub session: SessionId,
    pub anchor: BulkAnchor,
    pub bytes: Vec<u8>,
}
fn err(s: &str) -> NetError {
    NetError::ChunkTransferFailed(s.into())
}
fn prefix(a: BulkAnchor, total: usize, stride: usize) -> Vec<u8> {
    let mut o = MAGIC.to_vec();
    for x in [
        a.transfer_id,
        a.basis.token,
        a.basis.origin_frame.get(),
        a.frame.get(),
    ] {
        o.extend(x.to_le_bytes())
    }
    for x in [total, stride, total.div_ceil(stride)] {
        o.extend((x as u32).to_le_bytes())
    }
    o
}
fn checksum(header: &[u8], data: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new()
        .update(header)
        .update(data)
        .finalize()
        .as_bytes()
}
/// Borrowed and owned cursors share the same lazy encoder.
pub type ChunkedBulkSender<'a> = BulkChunks<&'a [u8]>;
pub type OwnedBulkSender = BulkChunks<Arc<[u8]>>;
pub struct BulkChunks<B> {
    header: Vec<u8>,
    data: B,
    stride: usize,
    next_chunk_index: usize,
}
impl<B: AsRef<[u8]>> BulkChunks<B> {
    pub fn new(
        anchor: BulkAnchor,
        bytes: B,
        path: PayloadLimits,
        limits: BulkTransferLimits,
    ) -> Result<Self, NetError> {
        let data = bytes.as_ref();
        let stride = path
            .max_reliable_message
            .saturating_sub(HEADER)
            .min(path.preferred_bulk_chunk.max(4096))
            .min(data.len());
        if limits.max_transfers == 0
            || limits.timeout_micros == 0
            || stride == 0
            || data.len() > limits.max_snapshot_bytes()
            || data.len().div_ceil(stride) > 65536
            || anchor.frame < anchor.basis.origin_frame
        {
            return Err(err("snapshot or path limits"));
        }
        let mut header = prefix(anchor, data.len(), stride);
        header.extend(checksum(&header, data));
        Ok(Self {
            header,
            data: bytes,
            stride,
            next_chunk_index: 0,
        })
    }
}
impl<B: AsRef<[u8]>> Iterator for BulkChunks<B> {
    type Item = Vec<u8>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.len() == 0 {
            return None;
        }
        let i = self.next_chunk_index;
        let tail = &self.data.as_ref()[i * self.stride..];
        let mut packet = Vec::with_capacity(HEADER + tail.len().min(self.stride));
        packet.extend_from_slice(&self.header);
        packet.extend((i as u32).to_le_bytes());
        packet.extend_from_slice(&tail[..tail.len().min(self.stride)]);
        self.next_chunk_index += 1;
        Some(packet)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.data.as_ref().len().div_ceil(self.stride) - self.next_chunk_index;
        (n, Some(n))
    }
}
impl<B: AsRef<[u8]>> ExactSizeIterator for BulkChunks<B> {}
struct Pending {
    header: [u8; 80],
    data: Vec<u8>,
    received: Vec<bool>,
    remaining: usize,
    expires: Timestamp,
}
type Key = (SessionId, u64);
pub struct ChunkedBulkReceiver {
    limits: BulkTransferLimits,
    active: BTreeMap<Key, Pending>,
    closed: BTreeMap<SessionId, ClosedTransfers>,
}
#[derive(Default)]
struct ClosedTransfers {
    recent: BTreeSet<u64>,
    retired_through: Option<u64>,
}
impl ChunkedBulkReceiver {
    pub fn new(limits: BulkTransferLimits) -> Self {
        Self {
            limits,
            active: BTreeMap::new(),
            closed: BTreeMap::new(),
        }
    }
    pub fn in_flight(&self, peer: Option<SessionId>) -> usize {
        self.active
            .iter()
            .filter(|((p, _), _)| peer.is_none_or(|v| v == *p))
            .map(|(_, x)| x.data.len())
            .sum()
    }
    // Keep a bounded reordering window independent of the active quota. A
    // canceled/completed transfer must release its slot immediately. Older
    // packets below the compacted floor can only finish an already active ID.
    fn close(&mut self, (peer, id): Key) {
        let closed = self.closed.entry(peer).or_default();
        if closed.retired_through.is_some_and(|floor| id <= floor) {
            return;
        }
        closed.recent.insert(id);
        // Compact by ID, never by arrival order or activity on a different session.
        if closed.recent.len() > self.limits.max_transfers {
            closed.retired_through = closed.recent.pop_first();
        }
    }
    pub fn expire(&mut self, now: Timestamp) -> Vec<Key> {
        let mut expired = vec![];
        self.active.retain(|k, v| {
            if now >= v.expires {
                expired.push(*k);
                false
            } else {
                true
            }
        });
        for k in &expired {
            self.close(*k);
        }
        expired
    }
    pub fn cancel(&mut self, peer: SessionId, id: u64) -> bool {
        if self.active.remove(&(peer, id)).is_some() {
            self.close((peer, id));
            true
        } else {
            false
        }
    }
    pub fn retire(&mut self, peer: SessionId) {
        self.closed.remove(&peer);
        self.active.retain(|(p, _), _| *p != peer);
    }
    pub fn receive(
        &mut self,
        peer: SessionId,
        now: Timestamp,
        path: PayloadLimits,
        packet: &[u8],
    ) -> Result<Option<BulkSnapshot>, NetError> {
        self.expire(now);
        let mut r = Reader(packet);
        if packet.len() < HEADER || packet.len() > path.max_reliable_message || r.take(4)? != MAGIC
        {
            return Err(err("invalid framing"));
        }
        let anchor = BulkAnchor {
            transfer_id: r.u64()?,
            basis: ChecksumBasis {
                token: r.u64()?,
                origin_frame: BeforeFrame(r.u64()?),
            },
            frame: BeforeFrame(r.u64()?),
        };
        let key = (peer, anchor.transfer_id);
        let len = r.u32()? as usize;
        let stride = r.u32()? as usize;
        let parts = r.u32()? as usize;
        let digest = r.array::<32>()?;
        let i = r.u32()? as usize;
        if self.limits.timeout_micros == 0
            || len == 0
            || len > self.limits.transfer_bytes
            || stride == 0
            || stride > len
            || stride > path.max_reliable_message - HEADER
            || parts != len.div_ceil(stride)
            || parts > 65536
            || i >= parts
            || r.0.len() != stride.min(len - i * stride)
            || anchor.frame < anchor.basis.origin_frame
        {
            return Err(err("invalid chunk geometry"));
        }
        let header = Reader(packet).array::<80>()?;
        let expires = now.saturating_add_micros(self.limits.timeout_micros);
        if !self.active.contains_key(&key) {
            if self.closed.get(&peer).is_some_and(|closed| {
                closed.recent.contains(&anchor.transfer_id)
                    || closed
                        .retired_through
                        .is_some_and(|id| anchor.transfer_id <= id)
            }) {
                return Ok(None);
            }
            if self.active.len() >= self.limits.max_transfers
                || len
                    > self
                        .limits
                        .peer_bytes
                        .saturating_sub(self.in_flight(Some(peer)))
                || len
                    > self
                        .limits
                        .global_bytes
                        .saturating_sub(self.in_flight(None))
            {
                return Err(err("in-flight budget"));
            }
            self.active.insert(
                key,
                Pending {
                    header,
                    data: vec![0; len],
                    received: vec![false; parts],
                    remaining: parts,
                    expires,
                },
            );
        }
        let p = self
            .active
            .get_mut(&key)
            .ok_or_else(|| err("missing transfer"))?;
        if p.header != header {
            return Err(err("conflicting header"));
        }
        let dest = &mut p.data[i * stride..i * stride + r.0.len()];
        if p.received[i] {
            if dest != r.0 {
                return Err(err("conflicting duplicate"));
            }
            return Ok(None);
        }
        dest.copy_from_slice(r.0);
        p.received[i] = true;
        p.remaining -= 1;
        if p.remaining != 0 {
            return Ok(None);
        }
        let data = std::mem::take(&mut p.data);
        self.active.remove(&key);
        self.close(key);
        if checksum(&header[..48], &data) != digest {
            return Err(err("checksum"));
        }
        Ok(Some(BulkSnapshot {
            session: peer,
            anchor,
            bytes: data,
        }))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_reassembly() {
        let peer = SessionId::new(1, 1);
        let path = PayloadLimits::default();
        let limits = BulkTransferLimits {
            peer_bytes: 4 << 20,
            ..Default::default()
        };
        let mut rx = ChunkedBulkReceiver::new(limits);
        let data = vec![55; 4 << 20];
        let chunks = |id| {
            ChunkedBulkSender::new(
                BulkAnchor {
                    transfer_id: id,
                    basis: Default::default(),
                    frame: BeforeFrame(4),
                },
                &data,
                path,
                limits,
            )
            .unwrap()
            .collect::<Vec<_>>()
        };
        let mut parts = chunks(1);
        let first = parts.pop().unwrap();
        for _ in 0..2 {
            assert!(
                rx.receive(peer, Timestamp(0), path, &first)
                    .unwrap()
                    .is_none()
            )
        }
        assert!(rx.receive(peer, Timestamp(0), path, &chunks(2)[0]).is_err());
        let mut got = None;
        for p in parts.iter().rev() {
            got = rx.receive(peer, Timestamp(0), path, p).unwrap()
        }
        assert_eq!(got.unwrap().bytes, data);
        let mut bad = chunks(2);
        bad[0][HEADER] ^= 1;
        assert!(
            bad.iter()
                .try_for_each(|p| rx.receive(peer, Timestamp(1), path, p).map(drop))
                .is_err()
        );
        rx.receive(peer, Timestamp(1), path, &chunks(3)[0]).unwrap();
        assert!(rx.cancel(peer, 3));
        rx.receive(peer, Timestamp(1), path, &chunks(4)[0]).unwrap();
        assert_eq!(rx.expire(Timestamp(u64::MAX)), vec![(peer, 4)]);
        assert_eq!(rx.in_flight(None), 0);
    }
}
