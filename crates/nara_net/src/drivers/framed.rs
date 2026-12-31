//! NBK1 framing for a single transport, including a session-mapping fallback.
use super::chunked_bulk::*;
use crate::NetError;
use reelback_core::*;
use std::{
    collections::{BTreeMap, VecDeque},
    iter::Peekable,
    sync::Arc,
};

/// Outcome of one bulk send attempt. Only Sent and Completed spend a chunk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BulkSendStatus {
    /// Accepted one chunk, with more pending.
    Sent,
    /// Accepted the final chunk.
    Completed,
    /// The frame budget prevented a send attempt.
    Deferred,
    /// Poll released the queued payload at its deadline.
    Expired,
    /// No queued transfer or remaining chunk.
    UnknownTransfer,
}

struct Outgoing {
    bytes: usize,
    expires: Timestamp,
    parts: Peekable<OwnedBulkSender>,
}
pub struct FramedEndpoint<D> {
    pub(super) driver: D,
    outgoing: BTreeMap<(SessionId, u64), Outgoing>,
    expired: BTreeMap<SessionId, VecDeque<u64>>,
    bulk: ChunkedBulkReceiver,
    limits: BulkTransferLimits,
    blocked: u64,
    now: Timestamp,
}
impl<D: TransportDriver> FramedEndpoint<D> {
    pub fn wrap(driver: D, limits: BulkTransferLimits) -> Self {
        Self {
            driver,
            limits,
            bulk: ChunkedBulkReceiver::new(limits),
            expired: BTreeMap::new(),
            blocked: 0,
            now: Timestamp::ZERO,
            outgoing: BTreeMap::new(),
        }
    }
    fn retire(&mut self, session: SessionId) {
        self.bulk.retire(session);
        self.expired.remove(&session);
        self.outgoing.retain(|(s, _), _| *s != session);
    }
    pub fn bulk_limits(&self) -> BulkTransferLimits {
        self.limits
    }
    pub fn queued_bulk_bytes(&self, peer: Option<SessionId>) -> usize {
        self.outgoing
            .iter()
            .filter(|((s, _), _)| peer.is_none_or(|p| p == *s))
            .map(|(_, cursor)| cursor.bytes)
            .sum()
    }
    pub fn queue_bulk(
        &mut self,
        session: SessionId,
        anchor: BulkAnchor,
        bytes: Arc<[u8]>,
    ) -> Result<(), NetError> {
        let path = self
            .payload_limits(session)
            .ok_or(NetError::Malformed("retired session"))?;
        let key = (session, anchor.transfer_id);
        if self.outgoing.contains_key(&key)
            || self.outgoing.len() >= self.limits.max_transfers
            || bytes.len()
                > self
                    .limits
                    .peer_bytes
                    .saturating_sub(self.queued_bulk_bytes(Some(session)))
            || bytes.len()
                > self
                    .limits
                    .global_bytes
                    .saturating_sub(self.queued_bulk_bytes(None))
        {
            return Err(NetError::ChunkTransferFailed(
                "outbound budget or duplicate transfer".into(),
            ));
        }
        let len = bytes.len();
        let parts = OwnedBulkSender::new(anchor, bytes, path, self.limits)?.peekable();
        let expires = self.now.saturating_add_micros(self.limits.timeout_micros);
        if let Some(ids) = self.expired.get_mut(&session) {
            ids.retain(|id| *id != anchor.transfer_id);
        }
        self.outgoing.insert(
            key,
            Outgoing {
                bytes: len,
                parts,
                expires,
            },
        );
        Ok(())
    }
    /// Send at most one piece. Poll retains the last max_transfers expiry
    /// receipts per session until observed. WouldBlock keeps the exact chunk.
    pub fn send_queued_chunk(
        &mut self,
        session: SessionId,
        id: u64,
    ) -> Result<BulkSendStatus, SendError> {
        let key = (session, id);
        let Some(mut cursor) = self.outgoing.remove(&key) else {
            if let Some(ids) = self.expired.get_mut(&session)
                && let Some(index) = ids.iter().position(|item| *item == id)
            {
                ids.remove(index);
                return Ok(BulkSendStatus::Expired);
            }
            return Ok(BulkSendStatus::UnknownTransfer);
        };
        let result = self.send_next_chunk(session, &mut cursor.parts);
        if matches!(
            result,
            Err(SendError::WouldBlock) | Ok(BulkSendStatus::Sent)
        ) {
            self.outgoing.insert(key, cursor);
        }
        result
    }
    pub fn cancel_send(&mut self, session: SessionId, id: u64) -> bool {
        self.outgoing.remove(&(session, id)).is_some()
    }
    pub fn backpressure_count(&self) -> u64 {
        self.blocked
    }
    /// Bytes reserved for incomplete snapshots, across all peers or one session.
    pub fn bulk_in_flight_bytes(&self, session: Option<SessionId>) -> usize {
        self.bulk.in_flight(session)
    }
    pub fn chunks<'a>(
        &self,
        peer: SessionId,
        anchor: BulkAnchor,
        bytes: &'a [u8],
    ) -> Result<ChunkedBulkSender<'a>, NetError> {
        ChunkedBulkSender::new(
            anchor,
            bytes,
            self.payload_limits(peer)
                .ok_or(NetError::Malformed("retired session"))?,
            self.limits,
        )
    }
    pub fn cancel_bulk(&mut self, session: SessionId, id: u64) -> bool {
        self.bulk.cancel(session, id)
    }
    /// Enqueue one piece per call so gameplay can interleave. On rejection
    /// the iterator retains exactly the bytes the transport refused.
    pub fn send_next_chunk<B: AsRef<[u8]>>(
        &mut self,
        session: SessionId,
        parts: &mut Peekable<BulkChunks<B>>,
    ) -> Result<BulkSendStatus, SendError> {
        let Some(payload) = parts.peek_mut() else {
            return Ok(BulkSendStatus::UnknownTransfer);
        };
        let message = OutboundMessage::reliable_bulk(std::mem::take(payload));
        if let Err(rejected) = self.try_send(session, message, self.now) {
            *payload = rejected.message.payload.into_vec();
            return Err(rejected.error);
        }
        parts.next();
        Ok(if parts.len() == 0 {
            BulkSendStatus::Completed
        } else {
            BulkSendStatus::Sent
        })
    }
    pub fn receive_chunk(&mut self, m: &InboundMessage) -> Result<Option<BulkSnapshot>, NetError> {
        if m.lane != Lane::ReliableBulk {
            return Err(NetError::Malformed("wrong lane"));
        }
        let limits = self
            .payload_limits(m.session)
            .ok_or(NetError::Malformed("retired session"))?;
        self.bulk
            .receive(m.session, self.now.max(m.received_at), limits, &m.payload)
    }
}
impl<D: TransportDriver> TransportDriver for FramedEndpoint<D> {
    fn poll(
        &mut self,
        now: Timestamp,
        events: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        let start = events.len();
        let result = self.driver.poll(now, events, budget);
        self.now = self.now.max(now);
        self.bulk.expire(self.now);
        self.outgoing.retain(|&(session, id), cursor| {
            if cursor.expires > self.now {
                return true;
            }
            let ids = self.expired.entry(session).or_default();
            if ids.len() == self.limits.max_transfers {
                ids.pop_front();
            }
            ids.push_back(id);
            false
        });
        for e in &events[start..] {
            if let TransportEvent::Disconnected { session, .. } = e {
                self.retire(*session)
            }
        }
        result
    }
    fn try_send(
        &mut self,
        s: SessionId,
        m: OutboundMessage,
        now: Timestamp,
    ) -> Result<(), RejectedMessage> {
        self.driver.try_send(s, m, now).inspect_err(|r| {
            if r.error == SendError::WouldBlock {
                self.blocked = self.blocked.saturating_add(1)
            }
        })
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.retire(s);
        self.driver.disconnect(s, r)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.driver.payload_limits(s)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.driver.capabilities(s)
    }
    fn telemetry(&self, s: SessionId, now: Timestamp) -> Option<TransportTelemetry> {
        self.driver.telemetry(s, now)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
