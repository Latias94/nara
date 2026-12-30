//! Reliable lanes use the room's own demux and transport generation.
use super::*;
use crate::{
    drivers::{BulkAnchor, BulkSendStatus, BulkSnapshot, FramedEndpoint},
    input::NetworkInput,
    rollback::{DesyncForensicsRecorder, DesyncForensicsReport, NaraSimulation, RollbackFrame},
};
use std::sync::Arc;

impl<I: NetworkInput, D: TransportDriver, P: InputPredictor<I>>
    ArenaHost<NaraSimulation<I>, I, D, P>
{
    /// Compare this host's local recording with a peer recording at an online desync notice.
    pub fn compare_desync(
        &self,
        remote: &DesyncForensicsRecorder,
        notice: &DesyncReport,
    ) -> Option<DesyncForensicsReport> {
        Some(DesyncForensicsReport::compare_notice(
            self.forensics()?,
            remote,
            notice,
        ))
    }
}

impl<S, I, D, P> ArenaHost<S, I, D, P>
where
    S: ArenaBackend + RollbackBackend<Input = I>,
    I: InputCodec<I> + Clone + PartialEq,
    D: TransportDriver,
    P: InputPredictor<I>,
{
    /// Pumps and flushes the room once, even in WaitingForInputs. The next
    /// frame can poll again without a zero-progress loop in this one.
    pub fn poll_paced(
        &mut self,
        frame: &mut RollbackFrame,
        mut clock: impl FnMut() -> Timestamp,
    ) -> Option<ArenaPoll<NetError>> {
        let budget = frame.take_poll()?;
        let result = self.poll(clock(), budget);
        let (events, bytes) = self.demux().poll_cost;
        frame.record_poll(events, bytes, clock());
        Some(result)
    }
    /// Sample before entering Reelback and after the complete transaction,
    /// including a replay or a send failure following an actual commit.
    pub fn advance_paced(
        &mut self,
        frame: &mut RollbackFrame,
        mut clock: impl FnMut() -> Timestamp,
        input: impl FnOnce() -> I,
    ) -> Result<Option<AdvanceOutcome>, NetError> {
        let now = clock();
        if !frame.can_advance(now) {
            return Ok(None);
        }
        let before = self.session().current_frame();
        let replay = self.session().total_replay_steps();
        let result = self.advance_lazy(input, now);
        frame.record_step(
            clock(),
            self.session().current_frame() > before,
            self.session().total_replay_steps().saturating_sub(replay),
            matches!(result, Ok(AdvanceOutcome::WaitingForInputs)),
            result.is_err(),
        );
        result.map(Some)
    }
}

pub(super) struct Checkpoint {
    frame: BeforeFrame,
    anchor: CheckpointAnchor,
    bytes: Arc<[u8]>,
}
impl<S, I, D, P> ArenaHost<S, I, FramedEndpoint<D>, P>
where
    S: ArenaBackend + RollbackBackend<Input = I>,
    I: InputCodec<I> + Clone + PartialEq,
    D: TransportDriver,
    P: InputPredictor<I>,
{
    fn require_peer(&mut self, id: SessionId) -> Result<(), NetError> {
        if !self.demux().connected.contains(&id) {
            return Err(NetError::Malformed("retired session"));
        }
        Ok(())
    }
    pub fn queue_bulk(
        &mut self,
        id: SessionId,
        anchor: BulkAnchor,
        bytes: Arc<[u8]>,
    ) -> Result<(), NetError> {
        self.require_peer(id)?;
        self.demux().driver.queue_bulk(id, anchor, bytes)
    }
    /// One accepted chunk per call. Retry WouldBlock next frame.
    pub fn send_bulk_chunk(
        &mut self,
        id: SessionId,
        transfer: u64,
    ) -> Result<BulkSendStatus, SendError> {
        if !self.demux().connected.contains(&id) {
            return Err(SendError::NotConnected);
        }
        self.demux().driver.send_queued_chunk(id, transfer)
    }
    pub fn send_bulk_paced(
        &mut self,
        frame: &mut RollbackFrame,
        mut clock: impl FnMut() -> Timestamp,
        id: SessionId,
        transfer: u64,
    ) -> Result<BulkSendStatus, SendError> {
        if !frame.can_send_bulk(clock()) {
            return Ok(BulkSendStatus::Deferred);
        }
        let result = self.send_bulk_chunk(id, transfer);
        frame.record_bulk(
            clock(),
            matches!(result, Ok(BulkSendStatus::Sent | BulkSendStatus::Completed)),
            result == Err(SendError::WouldBlock),
        );
        result
    }
    pub fn cancel_bulk_send(&mut self, id: SessionId, transfer: u64) -> bool {
        self.demux().driver.cancel_send(id, transfer)
    }
    pub fn cancel_bulk_receive(&mut self, id: SessionId, transfer: u64) -> bool {
        self.demux().driver.cancel_bulk(id, transfer)
    }
    /// Feed only messages returned in ArenaPoll::bulk, including across ticks.
    pub fn receive_bulk(
        &mut self,
        message: &InboundMessage,
    ) -> Result<Option<BulkSnapshot>, NetError> {
        self.require_peer(message.session)?;
        self.demux().driver.receive_chunk(message)
    }
    /// Drain at most the remaining shared chunk budget, stopping on the first
    /// completed snapshot. Retain the iterator across ticks when deferred.
    pub fn receive_bulk_paced(
        &mut self,
        frame: &mut RollbackFrame,
        mut clock: impl FnMut() -> Timestamp,
        pending: &mut impl Iterator<Item = InboundMessage>,
    ) -> Result<Option<BulkSnapshot>, NetError> {
        while frame.can_process_bulk(clock()) {
            let Some(message) = pending.next() else {
                break;
            };
            let result = self.receive_bulk(&message);
            frame.record_bulk(clock(), true, false);
            if let Some(snapshot) = result? {
                return Ok(Some(snapshot));
            }
        }
        Ok(None)
    }
    /// (outbound, inbound) bytes reserved for this generation.
    pub fn bulk_reservations(&mut self, id: SessionId) -> (usize, usize) {
        let driver = &self.demux().driver;
        (
            driver.queued_bulk_bytes(Some(id)),
            driver.bulk_in_flight_bytes(Some(id)),
        )
    }
}
impl<I: NetworkInput, D: TransportDriver, P: InputPredictor<I>>
    ArenaHost<NaraSimulation<I>, I, FramedEndpoint<D>, P>
{
    /// Capture after settlement, before the next prediction. A failed refresh
    /// leaves the last canonical envelope available for a backgrounded peer.
    pub fn cache_settled_checkpoint(
        &mut self,
    ) -> Result<(BeforeFrame, CheckpointAnchor), NetError> {
        let mut bytes = vec![];
        let (frame, anchor) = self.export_confirmed_portable_checkpoint(&mut bytes)?;
        if bytes.len() > self.demux().driver.bulk_limits().max_snapshot_bytes() {
            return Err(NetError::ChunkTransferFailed(
                "checkpoint exceeds bulk limit".into(),
            ));
        }
        self.cached = Some(Checkpoint {
            frame,
            anchor,
            bytes: bytes.into(),
        });
        Ok((frame, anchor))
    }
    /// Send the frozen cut, even when the current live world is predicting.
    /// Negotiate the returned anchor and delay bridge on ReliableOrdered.
    pub fn queue_cached_checkpoint(
        &mut self,
        id: SessionId,
        transfer_id: u64,
    ) -> Result<(BeforeFrame, CheckpointAnchor), NetError> {
        let cached = self
            .cached
            .as_ref()
            .filter(|c| {
                self.simulation().is_some()
                    && matches!(
                        self.session().status(),
                        SessionStatus::Running | SessionStatus::WaitingForInputs
                    )
                    && c.anchor.basis == self.session().basis()
                    && c.frame.get() <= self.settlement.delivered_through()
            })
            .ok_or_else(|| {
                NetError::PortableCheckpoint("no settled checkpoint for this timeline".into())
            })?;
        let (frame, anchor) = (cached.frame, cached.anchor);
        self.queue_bulk(
            id,
            BulkAnchor {
                frame,
                basis: anchor.basis,
                transfer_id,
            },
            cached.bytes.clone(),
        )?;
        Ok((frame, anchor))
    }
    /// Validate both the outer NBK1 cut and the canonical envelope before resume.
    pub fn resume_bulk(
        &mut self,
        snapshot: &BulkSnapshot,
        policy: &ArenaRosterPolicy<I>,
    ) -> Result<BeforeFrame, NetError> {
        self.require_peer(snapshot.session)?;
        if snapshot.anchor.frame != policy.frame || snapshot.anchor.basis != policy.anchor.basis {
            return Err(NetError::PortableCheckpoint("bulk anchor mismatch".into()));
        }
        self.resume(&snapshot.bytes, policy)
    }
}
