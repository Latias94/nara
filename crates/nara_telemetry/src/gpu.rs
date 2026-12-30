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
type Epoch = (u64, u64);
/// A stream reserves space for its own retirement on first use. Closed
/// adjacent epochs coalesce, even with a long-lived device below them.
#[derive(Default, Debug)]
pub struct GpuEpochs {
    live: std::collections::BTreeSet<Epoch>,
    retired: std::collections::BTreeMap<Epoch, Epoch>,
    through: Option<Epoch>,
}
impl GpuEpochs {
    pub fn retired(&self, key: Epoch) -> bool {
        self.through.is_some_and(|end| key <= end)
            || self
                .retired
                .range(..=key)
                .next_back()
                .is_some_and(|(_, end)| key <= *end)
    }
    pub fn admit(&mut self, key: Epoch, limit: usize) -> bool {
        if self.live.contains(&key) {
            return true;
        }
        if self.retired(key) || self.live.len() + self.retired.len() >= limit {
            return false;
        }
        self.live.insert(key)
    }
    /// Close one device, or all devices of a completed session.
    pub fn retire(&mut self, key: Epoch) {
        if key.1 == u64::MAX {
            // Ignore duplicate or unknown session exits. They own no reservation.
            let range = (key.0, 0)..=key;
            if self.live.range(range.clone()).next().is_none()
                && self.retired.range(range).next().is_none()
            {
                return;
            }
            self.live.retain(|k| k.0 != key.0);
            self.retired.retain(|k, _| k.0 != key.0);
        } else if !self.live.remove(&key) {
            return;
        }
        let mut start = if key.1 == u64::MAX { (key.0, 0) } else { key };
        let mut end = key;
        if let Some((&a, &b)) = self.retired.range(..start).next_back()
            && b.0 == start.0
            && b.1.checked_add(1) == Some(start.1)
        {
            start = a;
            self.retired.remove(&a);
        }
        if let Some(next) = end.1.checked_add(1)
            && let Some(b) = self.retired.remove(&(end.0, next))
        {
            end = b;
        }
        self.retired.insert(start, end);
        while let Some((&first, &last)) = self.retired.first_key_value() {
            if self.live.first().is_some_and(|k| *k < first) {
                break;
            }
            self.through = Some(self.through.map_or(last, |e| e.max(last)));
            self.retired.pop_first();
        }
    }
}
#[derive(Debug)]
pub struct SubmissionCorrelator {
    capacity: usize,
    // Serials are issued monotonically per session/device. Completions can arrive in any order.
    epochs: GpuEpochs,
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
            epochs: Default::default(),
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
        if self.epochs.retired(stream)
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
            || !self.epochs.admit(stream, self.capacity)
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
    /// Retire only the specified device. Other live devices remain independent.
    pub fn expire_epoch(&mut self, session: u64, epoch: u64) {
        self.epochs.retire((session, epoch));
        self.registered
            .retain(|&stream, _| !self.epochs.retired(stream));
        let mut keys: Vec<_> = self
            .pending
            .keys()
            .filter(|(s, t)| self.epochs.retired((*s, t.epoch)))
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

#[test]
fn older_device_survives_independent_epoch_retirement() {
    let mut c = SubmissionCorrelator::new(4);
    let key = FrameKey::default();
    let old = SubmissionTicket {
        epoch: 1,
        serial: 1,
    };
    assert_eq!(c.register(key, old, &[]), Measurement::Pending);
    for epoch in 2..2048 {
        let ticket = SubmissionTicket { epoch, serial: 1 };
        assert_eq!(c.register(key, ticket, &[]), Measurement::Pending);
        c.expire_epoch(0, epoch);
        assert_eq!(c.drain_completed().next().unwrap().ticket, ticket);
    }
    assert_eq!(c.complete(0, old, Measurement::Measured(7)), Some(key));
    assert_eq!(
        c.register(key, SubmissionTicket { serial: 2, ..old }, &[]),
        Measurement::Pending
    );
    c.expire_epoch(0, 1);
    assert!(c.epochs.retired.is_empty());
}

#[test]
fn sparse_retirements_backpressure_new_devices_without_displacing_live_streams() {
    let mut c = SubmissionCorrelator::new(3);
    let key = FrameKey::default();
    let ticket = |epoch, serial| SubmissionTicket { epoch, serial };
    for epoch in [1, 3, 5] {
        assert_eq!(c.register(key, ticket(epoch, 1), &[]), Measurement::Pending);
        if epoch != 1 {
            c.expire_epoch(0, epoch);
        }
    }
    assert_eq!(
        c.register(key, ticket(6, 1), &[]),
        Measurement::Overflowed(ReasonCode::SlotExhausted)
    );
    assert_eq!(c.register(key, ticket(1, 2), &[]), Measurement::Pending);
    assert_eq!(
        c.complete(0, ticket(1, 1), Measurement::Measured(1)),
        Some(key)
    );
    c.expire_epoch(0, 1);
    assert_eq!(c.register(key, ticket(6, 1), &[]), Measurement::Pending);
}
