use crate::*;
use std::collections::{HashMap, VecDeque};
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum ClockAlignment {
    RelativeOnly,
    EstimatedSubmission,
    Calibrated,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuScope {
    #[cfg_attr(feature = "serde", serde(default))]
    pub has_missing_children: bool,
    pub index: u16,
    pub parent: Option<u16>,
    pub name: String,
    pub start_ns: u64,
    pub duration_ns: u64,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuPassTree {
    pub ticket: SubmissionTicket,
    pub frame_key: FrameKey,
    pub gpu_duration_ns: Measurement<u64>,
    pub scopes: Vec<GpuScope>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub complete: bool,
    pub dropped_scopes: u32,
    pub alignment: ClockAlignment,
}
impl GpuPassTree {
    pub fn exclusive_ns(&self, index: u16) -> Option<u64> {
        let parent = self.scopes.iter().find(|s| s.index == index)?;
        // Older captures can report overflow without identifying the affected parents.
        if parent.has_missing_children
            || (self.dropped_scopes != 0 && !self.scopes.iter().any(|s| s.has_missing_children))
        {
            return None;
        }
        let end = parent.start_ns.checked_add(parent.duration_ns)?;
        let mut spans = Vec::new();
        for child in self.scopes.iter().filter(|s| s.parent == Some(index)) {
            spans.push((
                child.start_ns.max(parent.start_ns),
                child.start_ns.checked_add(child.duration_ns)?.min(end),
            ));
        }
        spans.sort_unstable();
        let mut next = parent.start_ns;
        let mut exclusive = parent.duration_ns;
        for (start, stop) in spans {
            exclusive -= stop.saturating_sub(start.max(next));
            next = next.max(stop);
        }
        Some(exclusive)
    }
}
#[derive(Debug, Clone)]
pub struct Completion {
    pub frame: FrameKey,
    pub ticket: SubmissionTicket,
    pub targets: Vec<u64>,
    pub duration: Measurement<u64>,
}
type Key = (u64, SubmissionTicket);
#[derive(Debug)]
pub struct SubmissionCorrelator {
    capacity: usize,
    // Serials are issued monotonically per session/device. Completions can arrive in any order.
    retired_through: Option<(u64, u64)>,
    registered: HashMap<(u64, u64), u64>,
    pending: HashMap<Key, (FrameKey, Vec<u64>)>,
    recent: HashMap<Key, Completion>,
    order: VecDeque<Key>,
    stream: VecDeque<Completion>,
    pub rejected: u64,
    pub dropped: u64,
}
impl SubmissionCorrelator {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            registered: HashMap::new(),
            retired_through: None,
            pending: HashMap::new(),
            recent: HashMap::new(),
            order: VecDeque::new(),
            stream: VecDeque::new(),
            rejected: 0,
            dropped: 0,
        }
    }
    pub fn register(
        &mut self,
        frame: FrameKey,
        ticket: SubmissionTicket,
        targets: &[u64],
    ) -> Measurement<u64> {
        let key = (frame.session_epoch, ticket);
        let stream = (frame.session_epoch, ticket.epoch);
        if self.retired_through.is_some_and(|end| stream <= end)
            || self
                .registered
                .get(&stream)
                .is_some_and(|&n| n >= ticket.serial)
        {
            self.rejected += 1;
            return Measurement::Unavailable(ReasonCode::InvalidSample);
        }
        if self.pending.len() >= self.capacity
            || targets.len() > 256
            || (self.registered.len() >= self.capacity && !self.registered.contains_key(&stream))
        {
            self.dropped += 1;
            return Measurement::Overflowed(ReasonCode::SlotExhausted);
        }
        self.registered.insert(stream, ticket.serial);
        self.pending.insert(key, (frame, targets.to_vec()));
        Measurement::Pending
    }
    pub fn complete(
        &mut self,
        session: u64,
        ticket: SubmissionTicket,
        duration: Measurement<u64>,
    ) -> Option<FrameKey> {
        let key = (session, ticket);
        if duration == Measurement::Pending {
            return None;
        }
        let Some((frame, targets)) = self.pending.remove(&key) else {
            self.rejected += 1;
            return None;
        };
        let record = Completion {
            frame,
            ticket,
            targets,
            duration,
        };
        if self.stream.len() == self.capacity {
            self.stream.pop_front();
            self.dropped += 1;
        }
        if self.order.len() == self.capacity
            && let Some(old) = self.order.pop_front()
        {
            self.recent.remove(&old);
        }
        self.order.push_back(key);
        self.stream.push_back(record.clone());
        self.recent.insert(key, record);
        Some(frame)
    }
    pub fn retire_session(&mut self, session: u64) {
        self.expire_epoch(session, u64::MAX);
    }
    /// Retire through this session/device in issue order. Late registrations are rejected.
    pub fn expire_epoch(&mut self, session: u64, epoch: u64) {
        let end = (session, epoch);
        if self.retired_through.is_some_and(|prior| prior >= end) {
            return;
        }
        self.retired_through = Some(end);
        self.registered.retain(|&stream, _| stream > end);
        let mut keys: Vec<_> = self
            .pending
            .keys()
            .filter(|(s, t)| (*s, t.epoch) <= end)
            .copied()
            .collect();
        keys.sort_unstable_by_key(|&(s, t)| (t, s));
        for (s, t) in keys {
            self.complete(s, t, Measurement::Expired(ReasonCode::EpochReplaced));
        }
    }
    pub fn lookup(&self, session: u64, ticket: SubmissionTicket) -> Option<&Completion> {
        self.recent.get(&(session, ticket))
    }
    pub fn drain_completed(&mut self) -> impl Iterator<Item = Completion> + '_ {
        self.stream.drain(..)
    }
}

#[test]
fn epoch_retirement_prunes_and_orders_pending_tickets() {
    let mut c = SubmissionCorrelator::new(8);
    for session_epoch in 0..100 {
        let key = FrameKey {
            session_epoch,
            ..Default::default()
        };
        let ticket = |serial| SubmissionTicket { epoch: 1, serial };
        for serial in 1..=8 {
            assert_eq!(c.register(key, ticket(serial), &[]), Measurement::Pending);
        }
        c.retire_session(session_epoch);
        assert!(c.registered.is_empty());
        assert!(c.drain_completed().map(|r| r.ticket.serial).eq(1..=8));
        assert!(matches!(
            c.register(key, ticket(9), &[]),
            Measurement::Unavailable(_)
        ));
    }
}
