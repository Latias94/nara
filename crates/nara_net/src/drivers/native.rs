//! Preserve the host's auth type after Reelback moves the hook into its worker.
use reelback_core::*;
use std::marker::PhantomData;

pub struct NativeServer<D, A>(pub(super) D, PhantomData<fn(A)>);
impl<D, A> NativeServer<D, A> {
    pub(super) fn new(driver: D) -> Self {
        Self(driver, PhantomData)
    }
}
impl<D: TransportDriver, A> TransportDriver for NativeServer<D, A> {
    fn poll(
        &mut self,
        now: Timestamp,
        events: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        self.0.poll(now, events, budget)
    }
    fn try_send(&mut self, s: SessionId, m: OutboundMessage) -> Result<(), RejectedMessage> {
        self.0.try_send(s, m)
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.0.disconnect(s, r)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.0.payload_limits(s)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.0.capabilities(s)
    }
    fn telemetry(&self, s: SessionId) -> Option<TransportTelemetry> {
        self.0.telemetry(s)
    }
    fn flush(&mut self, now: Timestamp) {
        self.0.flush(now)
    }
}
