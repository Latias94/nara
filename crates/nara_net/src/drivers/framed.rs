//! NBK1 framing for a single transport, including a session-mapping fallback.
use super::chunked_bulk::*;
use crate::NetError;
use reelback_core::*;
use std::{collections::BTreeMap, iter::Peekable, sync::Arc};

struct Outgoing {
    bytes: usize,
    expires: Timestamp,
    parts: Peekable<OwnedBulkSender>,
}
pub struct FramedEndpoint<D> {
    pub(super) driver: D,
    outgoing: BTreeMap<(SessionId, u64), Outgoing>,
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
            blocked: 0,
            now: Timestamp::ZERO,
            outgoing: BTreeMap::new(),
        }
    }
    fn retire(&mut self, session: SessionId) {
        self.bulk.retire(session);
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
    /// Send at most one piece. Returns false when no cursor remains. Only
    /// transient pressure retains the exact rejected message for another tick.
    pub fn send_queued_chunk(&mut self, session: SessionId, id: u64) -> Result<bool, SendError> {
        let key = (session, id);
        let Some(mut cursor) = self.outgoing.remove(&key) else {
            return Ok(false);
        };
        let result = self.send_next_chunk(session, &mut cursor.parts);
        if result == Err(SendError::WouldBlock) || (result == Ok(true) && cursor.parts.len() != 0) {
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
    ) -> Result<bool, SendError> {
        let Some(payload) = parts.peek_mut() else {
            return Ok(false);
        };
        let message = OutboundMessage::reliable_bulk(std::mem::take(payload));
        if let Err(rejected) = self.try_send(session, message) {
            *payload = rejected.message.payload;
            return Err(rejected.error);
        }
        parts.next();
        Ok(true)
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
        self.outgoing.retain(|_, cursor| cursor.expires > self.now);
        for e in &events[start..] {
            if let TransportEvent::Disconnected { session, .. } = e {
                self.retire(*session)
            }
        }
        result
    }
    fn try_send(&mut self, s: SessionId, m: OutboundMessage) -> Result<(), RejectedMessage> {
        self.driver.try_send(s, m).inspect_err(|r| {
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
    fn telemetry(&self, s: SessionId) -> Option<TransportTelemetry> {
        self.driver.telemetry(s)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
