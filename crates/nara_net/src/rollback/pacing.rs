//! One budget per presentation frame. The host supplies a monotonic clock so
//! admission has the same semantics on native, Wasm and deterministic test runs.
use reelback_core::{PollBudget, Timestamp};

#[derive(Clone, Copy, Debug)]
pub struct RollbackFrameBudget {
    pub max_live_steps: usize,
    pub max_poll_events: usize,
    pub max_poll_bytes: usize,
    pub max_bulk_chunks: usize,
    pub max_work_micros: u64,
}
impl Default for RollbackFrameBudget {
    fn default() -> Self {
        let poll = PollBudget::default();
        Self {
            max_live_steps: 4,
            max_poll_events: poll.max_events,
            max_poll_bytes: poll.max_bytes,
            max_bulk_chunks: 4,
            max_work_micros: 8_000,
        }
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackFrameMetrics {
    pub live_steps: usize,
    pub replay_steps: u64,
    pub poll_events: usize,
    pub poll_bytes: usize,
    pub bulk_chunks: usize,
    pub bulk_backpressure: usize,
    pub waiting_for_inputs: bool,
    pub work_micros: u64,
    pub atomic_overruns: usize,
    pub replay_overruns: usize,
}

pub struct RollbackFrame {
    budget: RollbackFrameBudget,
    started: Timestamp,
    metrics: RollbackFrameMetrics,
    polled: bool,
    stopped: bool,
}
impl RollbackFrameBudget {
    pub fn begin(self, now: Timestamp) -> RollbackFrame {
        RollbackFrame {
            budget: self,
            started: now,
            metrics: Default::default(),
            polled: false,
            stopped: false,
        }
    }
}
impl RollbackFrame {
    pub fn metrics(&self) -> RollbackFrameMetrics {
        self.metrics
    }
    fn sample(&mut self, now: Timestamp) -> bool {
        self.metrics.work_micros = self
            .metrics
            .work_micros
            .max(now.0.saturating_sub(self.started.0));
        self.metrics.work_micros < self.budget.max_work_micros
    }
    pub fn can_advance(&mut self, now: Timestamp) -> bool {
        self.sample(now)
            && !self.stopped
            && !self.metrics.waiting_for_inputs
            && self.metrics.live_steps < self.budget.max_live_steps
    }
    pub fn can_process_bulk(&mut self, now: Timestamp) -> bool {
        self.sample(now) && self.metrics.bulk_chunks < self.budget.max_bulk_chunks
    }
    pub fn can_send_bulk(&mut self, now: Timestamp) -> bool {
        self.can_process_bulk(now) && self.metrics.bulk_backpressure == 0
    }
    // One bounded network pump per frame, even if the prediction horizon is full.
    pub(crate) fn take_poll(&mut self) -> Option<PollBudget> {
        if std::mem::replace(&mut self.polled, true) {
            return None;
        }
        Some(PollBudget {
            max_events: self.budget.max_poll_events,
            max_bytes: self.budget.max_poll_bytes,
        })
    }
    pub(crate) fn record_poll(&mut self, events: usize, bytes: usize, now: Timestamp) {
        self.metrics.poll_events = events;
        self.metrics.poll_bytes = bytes;
        self.sample(now);
    }
    pub(crate) fn record_step(
        &mut self,
        now: Timestamp,
        advanced: bool,
        replayed: u64,
        waiting: bool,
        failed: bool,
    ) {
        self.metrics.live_steps += usize::from(advanced);
        self.metrics.replay_steps = self.metrics.replay_steps.saturating_add(replayed);
        self.metrics.waiting_for_inputs = waiting;
        self.stopped = failed;
        self.finish_atomic(now, replayed > 0);
    }
    pub(crate) fn record_bulk(&mut self, now: Timestamp, processed: bool, blocked: bool) {
        self.metrics.bulk_chunks += usize::from(processed);
        self.metrics.bulk_backpressure += usize::from(blocked);
        self.finish_atomic(now, false);
    }
    fn finish_atomic(&mut self, now: Timestamp, replayed: bool) {
        self.sample(now);
        if self.metrics.work_micros > self.budget.max_work_micros {
            self.metrics.atomic_overruns += 1;
            self.metrics.replay_overruns += usize::from(replayed);
        }
    }
}
