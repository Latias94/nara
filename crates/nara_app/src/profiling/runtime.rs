use crate::{FixedTime, RealTime, RuntimeGeneration};
use bevy_platform::time::Instant;
use nara_ecs::World;
use nara_telemetry::*;
use std::collections::{BTreeMap, VecDeque};
#[cfg(feature = "profiling")]
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*},
};

fn duration_ns(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

const TELEMETRY_HISTORY_CAP: usize = 240;
const TELEMETRY_ATTEMPT_WINDOW: usize = 4096;

/// Every writer, including late renderer reports, invalidates cached captures.
#[derive(Debug)]
pub struct FrameHistory {
    samples: VecDeque<FrameSample>,
    revision: u64,
    observed: std::sync::atomic::AtomicBool,
}
impl FrameHistory {
    fn change(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        *self.observed.get_mut() = false;
    }
    // Opening a frame starts one revision. Fixed steps and finish can keep
    // writing it until a capture exposes an intermediate sample.
    fn current_mut(&mut self) -> Option<&mut FrameSample> {
        if *self.observed.get_mut() {
            self.change();
        }
        self.samples.back_mut()
    }
    fn capture_revision(&self) -> u64 {
        self.observed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.revision
    }
}
impl std::ops::Deref for FrameHistory {
    type Target = VecDeque<FrameSample>;
    fn deref(&self) -> &Self::Target {
        &self.samples
    }
}
impl std::ops::DerefMut for FrameHistory {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.change();
        &mut self.samples
    }
}

#[derive(Debug, nara_ecs::Resource)]
pub struct RuntimeTelemetry {
    pub frame: Option<FrameKey>,
    pub history: FrameHistory,
    pub steps: Vec<RollbackStepKey>,
    gpu_epochs: GpuEpochs,
    current_step: u32,
    attempts_ring: Box<[Option<(u64, u32)>]>,
    attempts_max_tick: Option<u64>,
    expired_through: Option<u64>,
    pub expired_steps: u64,
    pub spans: Vec<SpanRecord>,
    /// Spans dropped during the most recently finished frame.
    pub overflow_count: u64,
    #[cfg(feature = "profiling")]
    overflow_start: Option<u64>,
    display_ring: VecDeque<((u64, u64), FrameKey)>,
    pub names: BTreeMap<u32, String>,
    pub gpu_details: VecDeque<GpuPassTree>,
    pub submissions: VecDeque<(FrameKey, SubmissionTicket, Measurement<u64>)>,
    pub last_present: Option<Instant>,
    pub capture_mode: bool,
    /// Device epoch, sample sequence and optional allocator (active, reserved) bytes.
    pub allocator: Option<AllocatorSample>,
    gpu_owners: BTreeMap<(u64, SubmissionTicket), u64>,
    gpu_totals: BTreeMap<FrameKey, GpuTotal>,
    evicted_through: BTreeMap<(u64, u64), u64>,
    pub last_gpu_eviction: Option<(FrameKey, SubmissionTicket, Measurement<u64>)>,
    #[cfg(feature = "profiling")]
    pool: Arc<SpanRecorder>,
}

impl Default for RuntimeTelemetry {
    fn default() -> Self {
        Self {
            frame: None,
            history: FrameHistory {
                samples: VecDeque::with_capacity(TELEMETRY_HISTORY_CAP),
                revision: 0,
                observed: Default::default(),
            },
            steps: Vec::with_capacity(16),
            gpu_epochs: Default::default(),
            current_step: 0,
            attempts_ring: vec![None; TELEMETRY_ATTEMPT_WINDOW].into_boxed_slice(),
            attempts_max_tick: None,
            expired_through: None,
            expired_steps: 0,
            spans: Vec::new(),
            overflow_count: 0,
            #[cfg(feature = "profiling")]
            overflow_start: None,
            display_ring: VecDeque::with_capacity(TELEMETRY_HISTORY_CAP),
            names: BTreeMap::new(),
            gpu_details: VecDeque::new(),
            submissions: VecDeque::new(),
            last_present: None,
            capture_mode: false,
            allocator: None,
            gpu_owners: BTreeMap::new(),
            gpu_totals: BTreeMap::new(),
            evicted_through: BTreeMap::new(),
            last_gpu_eviction: None,
            #[cfg(feature = "profiling")]
            pool: Arc::default(),
        }
    }
}
#[derive(Default, Debug)]
struct GpuTotal {
    completed: u64,
    pending: usize,
    incomplete: Option<Measurement<u64>>,
}
impl RuntimeTelemetry {
    fn refresh_gpu(&mut self, key: FrameKey) {
        let Some(total) = self.gpu_totals.get(&key) else {
            return;
        };
        let next = total.incomplete.unwrap_or(if total.pending > 0 {
            Measurement::Pending
        } else {
            Measurement::Measured(total.completed)
        });
        if let Some(i) = self
            .history
            .iter()
            .position(|f| f.key == key && f.gpu_ns != next)
        {
            self.history[i].gpu_ns = next;
        }
    }
    fn expire_retired_gpu(&mut self) {
        self.evicted_through
            .retain(|&k, _| !self.gpu_epochs.retired(k));
        for i in 0..self.submissions.len() {
            let (key, ticket, status) = self.submissions[i];
            if status == Measurement::Pending
                && self.gpu_epochs.retired((key.session_epoch, ticket.epoch))
            {
                let state = Measurement::Expired(ReasonCode::EpochReplaced);
                self.submissions[i].2 = state;
                self.gpu_owners.remove(&(key.session_epoch, ticket));
                self.credit_gpu(key, state);
            }
        }
    }
    /// Retires a single GPU device epoch after all of its owners exit.
    pub fn retire_gpu_through(&mut self, session: u64, epoch: u64) {
        self.gpu_epochs.retire((session, epoch));
        self.expire_retired_gpu();
    }
    /// Closes an entire session epoch, expiring every pending or late GPU submission in it.
    pub fn retire_gpu_session(&mut self, session: u64) {
        self.gpu_epochs.retire_session(session);
        self.expire_retired_gpu();
    }
    /// Admit a report once. Keep the public ticket history independent of frame totals.
    pub fn register_gpu(&mut self, owner: u64, key: FrameKey, ticket: SubmissionTicket) -> bool {
        let session = key.session_epoch;
        if self.gpu_epochs.retired((session, ticket.epoch))
            || !self.history.iter().any(|f| f.key == key)
            || self
                .evicted_through
                .get(&(session, ticket.epoch))
                .is_some_and(|&n| ticket.serial <= n)
            || self
                .submissions
                .iter()
                .any(|(k, id, _)| k.session_epoch == session && *id == ticket)
        {
            return false;
        }
        if !self.gpu_epochs.admit((session, ticket.epoch), 1024) {
            return false;
        }
        while self.submissions.len() >= 1024 {
            let index = self
                .submissions
                .iter()
                .position(|(_, _, s)| *s != Measurement::Pending)
                .unwrap_or(0);
            let (old, id, status) = self.submissions.remove(index).unwrap();
            self.gpu_owners.remove(&(old.session_epoch, id));
            if self.gpu_epochs.retired((old.session_epoch, id.epoch)) {
                continue;
            }
            let watermark = self
                .evicted_through
                .entry((old.session_epoch, id.epoch))
                .or_default();
            *watermark = (*watermark).max(id.serial);
            if status == Measurement::Pending {
                let state = Measurement::Overflowed(ReasonCode::SlotExhausted);
                self.last_gpu_eviction = Some((old, id, state));
                self.credit_gpu(old, state);
            }
        }
        self.gpu_owners.insert((session, ticket), owner);
        self.submissions
            .push_back((key, ticket, Measurement::Pending));
        self.gpu_totals.entry(key).or_default().pending += 1;
        self.refresh_gpu(key);
        true
    }
    fn credit_gpu(&mut self, key: FrameKey, state: Measurement<u64>) {
        let Some(total) = self.gpu_totals.get_mut(&key) else {
            return;
        };
        total.pending = total.pending.saturating_sub(1);
        if let Measurement::Measured(ns) = state {
            if let Some(sum) = total.completed.checked_add(ns) {
                total.completed = sum;
            } else {
                total.incomplete = Some(Measurement::Overflowed(ReasonCode::InvalidSample));
            }
        } else {
            total.incomplete = Some(state);
        }
        self.refresh_gpu(key);
    }
    /// Only the query pool that issued a ticket may resolve it, including on device retirement.
    pub fn resolve_gpu(
        &mut self,
        owner: u64,
        epoch: u64,
        mut resolve: impl FnMut(FrameKey, SubmissionTicket) -> Measurement<u64>,
    ) {
        for index in 0..self.submissions.len() {
            let (key, ticket, status) = self.submissions[index];
            if status != Measurement::Pending
                || ticket.epoch != epoch
                || self.gpu_owners.get(&(key.session_epoch, ticket)) != Some(&owner)
            {
                continue;
            }
            let next = resolve(key, ticket);
            if next != Measurement::Pending {
                self.submissions[index].2 = next;
                self.gpu_owners.remove(&(key.session_epoch, ticket));
                self.credit_gpu(key, next);
            }
        }
    }
    pub fn presented(&mut self, key: FrameKey, wait: u64, at: Option<Instant>) {
        let Some(i) = self.history.iter().position(|f| f.key == key) else {
            return;
        };
        let mut frame = self.history[i];
        frame.present_wait_ns = Measurement::Measured(wait);
        if let Some(now) = at
            && let Some(last) = self.last_present.replace(now)
        {
            frame.present_interval_ns =
                Measurement::Measured(duration_ns(now.saturating_duration_since(last)));
        }
        if frame != self.history[i] {
            self.history[i] = frame;
        }
    }
    pub fn capture(&self) -> PerfCapture {
        PerfCapture {
            capture_id: self.frame.map_or(0, |f| f.session_epoch),
            revision: self.history.capture_revision(),
            frames: self.history.iter().copied().collect(),
        }
    }
    /// Resolve the immutable real-frame index captured during extraction. Fixed-only drives
    /// share that index but never publish a display frame.
    pub fn display_key(&self, generation: u64, index: u64) -> Option<FrameKey> {
        self.display_ring
            .iter()
            .rev()
            .find(|(id, _)| *id == (generation, index))
            .map(|(_, key)| *key)
    }
    pub(crate) fn open(world: &mut World) {
        // Exact drives advance RealTime but leave the last display sample in the world.
        let display = world
            .get_resource::<crate::FrameExecutionStart>()
            .zip(world.get_resource::<RealTime>())
            .is_some_and(|(start, time)| start.frame() == time.frame);
        Self::open_frame(world, display);
    }
    pub(crate) fn open_fixed(world: &mut World) {
        Self::open_frame(world, false);
    }
    fn open_frame(world: &mut World, display: bool) {
        let epoch = world
            .get_resource::<RuntimeGeneration>()
            .map_or(0, |g| g.get());
        let runtime_frame = world.get_resource::<RealTime>().map_or(0, |t| t.frame);
        let fixed_tick = world.get_resource::<FixedTime>().map_or(0, FixedTime::tick);
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        let key = FrameKey {
            session_epoch: epoch,
            source: FrameSource::Runtime(epoch),
            sequence: t.frame.map_or(1, |f| f.sequence + 1),
        };
        if let Some(old) = t.frame
            && old.session_epoch < epoch
        {
            t.retire_gpu_session(old.session_epoch);
        }
        t.frame = Some(key);
        t.steps.clear();
        t.current_step = 0;
        #[cfg(feature = "profiling")]
        {
            t.overflow_start = Some(t.pool.overflow_count());
        }
        if t.history.len() >= TELEMETRY_HISTORY_CAP
            && let Some(old) = t.history.samples.pop_front()
        {
            t.gpu_totals.remove(&old.key);
            while t
                .display_ring
                .front()
                .is_some_and(|(_, key)| *key == old.key)
            {
                t.display_ring.pop_front();
            }
        }
        if display {
            if t.display_ring.len() >= TELEMETRY_HISTORY_CAP {
                t.display_ring.pop_front();
            }
            t.display_ring.push_back(((epoch, runtime_frame), key));
        }
        t.history.push_back(FrameSample {
            key,
            runtime_frame,
            fixed_tick,
            fixed_sim_ns: Measurement::Measured(0),
            ..Default::default()
        });
    }
    pub(crate) fn finish(world: &mut World, start: Instant) {
        let ns = duration_ns(start.elapsed());
        let entities = super::RuntimeBudgetSnapshot::from_world(world, 0, 0.).entity_count;
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        if let Some(f) = t.history.current_mut() {
            f.cpu_work_ns = Measurement::Measured(ns);
            f.entity_count = Measurement::Measured(entities);
        }

        #[cfg(feature = "profiling")]
        {
            let Some(start) = t.overflow_start.take() else {
                return;
            };
            t.overflow_count = t.pool.overflow_count().saturating_sub(start);
            t.spans.clear();
            let pool = t.pool.clone();
            pool.drain(|s| {
                if s.frame_sequence == t.frame.map_or(0, |k| k.sequence) {
                    t.spans.push(s);
                }
            });
        }
    }
    fn observe_tick(&mut self, tick: u64) -> bool {
        if self.attempts_max_tick.is_none_or(|max| tick > max) {
            self.attempts_max_tick = Some(tick);
            self.expired_through = tick.checked_sub(TELEMETRY_ATTEMPT_WINDOW as u64);
        }
        self.expired_through.is_none_or(|end| tick > end)
    }
    pub(crate) fn step(world: &mut World) {
        let Some(tick) = world.get_resource::<FixedTime>().map(FixedTime::tick) else {
            return;
        };
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        let Some(frame_key) = t.frame else { return };
        let expired = !t.observe_tick(tick);
        t.current_step = 0;
        if let Some(f) = t.history.current_mut() {
            f.fixed_tick = tick;
            f.fixed_steps += 1;
            f.replay_history_incomplete |= expired;
        }
        if expired {
            t.expired_steps += 1;
            return;
        }
        let slot = &mut t.attempts_ring[(tick as usize) & (TELEMETRY_ATTEMPT_WINDOW - 1)];
        let attempt = match *slot {
            Some((stored_tick, count)) if stored_tick == tick => {
                *slot = Some((tick, count.saturating_add(1)));
                count
            }
            _ => {
                *slot = Some((tick, 1));
                0
            }
        };
        if t.steps.len() < 4096 {
            t.current_step = t.steps.len() as u32 + 1;
            t.steps.push(RollbackStepKey {
                sim_tick: tick,
                attempt,
                frame_key,
            });
        } else {
            t.expired_steps += 1;
        }
        if let Some(f) = t.history.current_mut() {
            f.replay_steps += u32::from(attempt > 0);
        }
    }
    pub(crate) fn end_step(world: &mut World, start: Instant) {
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        t.current_step = 0;
        if let Some(f) = t.history.current_mut() {
            f.fixed_sim_ns = Measurement::Measured(
                f.fixed_sim_ns
                    .value()
                    .copied()
                    .unwrap_or_default()
                    .saturating_add(duration_ns(start.elapsed())),
            );
        }
    }
}
#[cfg(feature = "profiling")]
#[derive(Default)]
pub(crate) struct Invocation {
    pool: std::sync::RwLock<Option<Arc<SpanRecorder>>>,
    frame: AtomicU64,
    context: AtomicU32,
    schedule: OnceLock<u32>,
    parent: AtomicU32,
    names_dirty: AtomicBool,
    names: Mutex<Vec<(u32, String)>>,
}
#[cfg(feature = "profiling")]
impl Invocation {
    pub fn schedule(&self, name: String) {
        self.schedule.get_or_init(|| self.intern(name));
    }
    pub fn intern(&self, name: String) -> u32 {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Relaxed);
        let mut names = self.names.lock().unwrap_or_else(|e| e.into_inner());
        if names.len() < 8192 {
            names.push((id, name));
            self.names_dirty.store(true, Release);
        }
        id
    }
    pub fn publish(&self, world: &mut World) -> Option<SpanGuard<'_>> {
        let mut binding = self.pool.write().unwrap_or_else(|e| e.into_inner());
        let mut telemetry = world.get_resource_mut::<RuntimeTelemetry>();
        // The public frame key remains available after finish for capture and display.
        let Some((t, sequence)) = telemetry.as_deref_mut().and_then(|t| {
            let sequence = t.frame.as_ref()?.sequence;
            t.overflow_start.map(|_| (t, sequence))
        }) else {
            *binding = None;
            self.parent.store(0, Release);
            return None;
        };
        let Some(&schedule_name) = self.schedule.get() else {
            *binding = None;
            self.parent.store(0, Release);
            return None;
        };
        let changed = binding.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &t.pool));
        if changed {
            *binding = Some(t.pool.clone());
        }
        drop(binding);
        if changed || self.names_dirty.load(Acquire) {
            let names = self.names.lock().unwrap_or_else(|e| e.into_inner());
            self.names_dirty.store(false, Release);
            for (id, name) in names.iter() {
                if t.names.len() < 8192 {
                    t.names.entry(*id).or_insert_with(|| name.clone());
                }
            }
        }
        self.context.store(t.current_step, Relaxed);
        self.frame.store(sequence, Release);
        let guard = self.begin(schedule_name, 0);
        self.parent
            .store(guard.as_ref().map_or(0, SpanGuard::span_id), Release);
        guard
    }
    pub fn begin(&self, name_id: u32, flags: u32) -> Option<SpanGuard<'_>> {
        fn now() -> u64 {
            static ORIGIN: OnceLock<Instant> = OnceLock::new();
            duration_ns(ORIGIN.get_or_init(Instant::now).elapsed())
        }
        self.pool
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?
            .begin_owned(
                SpanRecord {
                    frame_sequence: self.frame.load(Acquire),
                    context_id: self.context.load(Relaxed),
                    parent_id: if flags == 0 {
                        0
                    } else {
                        self.parent.load(Acquire)
                    },
                    name_id,
                    flags,
                    ..Default::default()
                },
                now,
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_same_tick_multiple_attempts() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        world.init_resource::<FixedTime>();
        for attempt in 0..3 {
            RuntimeTelemetry::open(&mut world);
            RuntimeTelemetry::step(&mut world);
            let key = world.resource::<RuntimeTelemetry>().steps[0];
            assert_eq!(key.attempt, attempt);
            assert_eq!(key.frame_key.sequence, 1 + u64::from(attempt));
        }
    }
    #[cfg(feature = "profiling")]
    #[test]
    fn worker_invocation_matches_display_and_fixed_tick() {
        use crate::{App, CoreStage};
        let mut app = App::new();
        #[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
        app.set_execution_profile(crate::ExecutionProfile::Parallel)
            .unwrap();
        app.add_systems(CoreStage::FixedUpdate, (|| {}, || {}))
            .unwrap();
        app.add_systems(CoreStage::Update, || {}).unwrap();
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let assert_spans = |app: &App| {
            let t = app.world().resource::<RuntimeTelemetry>();
            assert!(!t.names.is_empty());
            let key = t.frame.unwrap();
            assert!(t.spans.iter().all(|s| s.frame_sequence == key.sequence));
            assert!(
                t.spans
                    .iter()
                    .filter(|s| s.context_id == 1 && s.flags == 1)
                    .count()
                    >= 2
            );
            assert!(t.spans.iter().any(|s| s.context_id == 0 && s.flags == 1));
        };
        assert_spans(&app);
        let first = app.world().resource::<RuntimeTelemetry>().pool.clone();
        app.world_mut()
            .unwrap()
            .insert_resource(RuntimeTelemetry::default());
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
        first.drain(|_| panic!("span published to retired recorder"));
        assert_spans(&app);
    }
}

#[cfg(test)]
mod regression {
    use super::*;
    #[test]
    fn frame_revision_batches_unobserved_writes_and_seals_intermediate_captures() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        world.init_resource::<FixedTime>();
        RuntimeTelemetry::open(&mut world);
        RuntimeTelemetry::step(&mut world);
        RuntimeTelemetry::finish(&mut world, Instant::now());
        assert_eq!(world.resource::<RuntimeTelemetry>().capture().revision, 1);
        RuntimeTelemetry::open(&mut world);
        let opened = world.resource::<RuntimeTelemetry>().capture();
        assert_eq!(opened.revision, 2);
        RuntimeTelemetry::step(&mut world);
        assert_eq!(world.resource::<RuntimeTelemetry>().capture().revision, 3);
        RuntimeTelemetry::finish(&mut world, Instant::now());
        assert_eq!(world.resource::<RuntimeTelemetry>().capture().revision, 4);
    }
    #[test]
    fn late_present_changes_capture_revision() {
        let mut t = RuntimeTelemetry::default();
        t.history.push_back(FrameSample::default());
        let before = t.capture();
        t.presented(FrameKey::default(), 12, Some(Instant::now()));
        let after = t.capture();
        assert!(after.revision > before.revision);
        assert_eq!(after.frames[0].present_wait_ns, Measurement::Measured(12));
        assert_eq!(after.revision, t.capture().revision);
    }
    #[test]
    fn first_high_tick_protects_its_ring_slot() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        RuntimeTelemetry::open(&mut world);
        for tick in [5000, 904, 5000] {
            let mut fixed = FixedTime::default();
            for _ in 0..tick {
                fixed.advance_tick(FixedTime::DEFAULT_TIMESTEP);
            }
            world.insert_resource(fixed);
            RuntimeTelemetry::step(&mut world);
        }
        let t = world.resource::<RuntimeTelemetry>();
        assert_eq!(t.expired_steps, 1);
        assert_eq!(t.steps[1].attempt, 1);
    }
    #[test]
    fn gpu_less_closed_session_rejects_its_first_late_ticket() {
        let mut t = RuntimeTelemetry::default();
        t.history.push_back(FrameSample::default());
        t.retire_gpu_session(0);
        assert!(!t.register_gpu(
            1,
            FrameKey::default(),
            SubmissionTicket {
                epoch: 1,
                serial: 1
            }
        ));
    }
    #[test]
    fn live_old_device_survives_short_lived_device_churn() {
        let mut t = RuntimeTelemetry::default();
        t.history.push_back(FrameSample::default());
        let key = FrameKey::default();
        let ticket = |epoch| SubmissionTicket { epoch, serial: 1 };
        assert!(t.register_gpu(1, key, ticket(1)));
        for epoch in 2..2100 {
            assert!(t.register_gpu(2, key, ticket(epoch)));
            t.retire_gpu_through(0, epoch);
        }
        assert_eq!(t.submissions[0].2, Measurement::Pending);
        t.resolve_gpu(1, 1, |_, _| Measurement::Measured(8));
        assert_eq!(t.submissions[0].2, Measurement::Measured(8));
        assert!(t.register_gpu(
            1,
            key,
            SubmissionTicket {
                epoch: 1,
                serial: 2
            }
        ));
    }
    #[test]
    fn retired_gpu_prefix_cannot_reopen_from_late_reports() {
        let mut t = RuntimeTelemetry::default();
        t.history.push_back(FrameSample::default());
        for epoch in 1..1100 {
            assert!(t.register_gpu(
                1,
                FrameKey::default(),
                SubmissionTicket { epoch, serial: 1 }
            ));
            t.retire_gpu_through(0, epoch);
        }
        assert!(t.evicted_through.is_empty() && t.gpu_owners.is_empty());
        assert!(!t.register_gpu(
            1,
            FrameKey::default(),
            SubmissionTicket {
                epoch: 1,
                serial: 2
            }
        ));
    }
    #[test]
    fn two_query_owners_share_world_and_only_retire_their_own_epoch() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        RuntimeTelemetry::open(&mut world);
        let mut t = world.resource_mut::<RuntimeTelemetry>();
        let key = t.frame.unwrap();
        for (owner, epoch, serial) in [(1, 7, 1), (2, 7, 2), (2, 8, 1)] {
            assert!(t.register_gpu(owner, key, SubmissionTicket { epoch, serial }));
        }
        t.resolve_gpu(1, 7, |_, _| Measurement::Measured(4));
        assert_eq!(t.submissions[1].2, Measurement::Pending);
        assert_eq!(t.submissions[2].2, Measurement::Pending);
        t.resolve_gpu(2, 7, |_, _| Measurement::Expired(ReasonCode::EpochReplaced));
        assert_eq!(t.submissions[2].2, Measurement::Pending);
        t.resolve_gpu(2, 8, |_, _| Measurement::Measured(7));
        assert_eq!(t.submissions[2].2, Measurement::Measured(7));
    }
    #[test]
    fn repeated_redraw_keeps_totals_and_marks_pending_eviction() {
        let mut t = RuntimeTelemetry::default();
        let key = FrameKey::default();
        t.history.push_back(FrameSample::default());
        let id = |serial| SubmissionTicket { epoch: 1, serial };
        for serial in 1..=1030 {
            assert!(t.register_gpu(1, key, id(serial)));
            t.resolve_gpu(1, 1, |_, _| Measurement::Measured(2));
        }
        assert_eq!(t.history[0].gpu_ns, Measurement::Measured(2060));
        assert!(!t.register_gpu(1, key, id(1)));
        for serial in 1031..=2055 {
            assert!(t.register_gpu(1, key, id(serial)));
        }
        t.resolve_gpu(1, 1, |_, _| Measurement::Measured(1));
        let overflow = Measurement::Overflowed(ReasonCode::SlotExhausted);
        assert_eq!(t.last_gpu_eviction, Some((key, id(1031), overflow)));
        assert_eq!(t.history[0].gpu_ns, overflow);
    }
    #[test]
    fn rollback_beyond_attempt_window_counts_ticks_without_claiming_zero_replay() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        world.init_resource::<FixedTime>();
        RuntimeTelemetry::open(&mut world);
        for _ in 0..4098 {
            world
                .resource_mut::<FixedTime>()
                .advance_tick(FixedTime::DEFAULT_TIMESTEP);
            RuntimeTelemetry::step(&mut world);
        }
        world.insert_resource(FixedTime::default());
        RuntimeTelemetry::open_fixed(&mut world);
        world
            .resource_mut::<FixedTime>()
            .advance_tick(FixedTime::DEFAULT_TIMESTEP);
        RuntimeTelemetry::step(&mut world);
        let f = *world.resource::<RuntimeTelemetry>().history.back().unwrap();
        assert_eq!((f.fixed_steps, f.fixed_tick), (1, 1));
        let spec = PerfBudgetSpec {
            limits: vec![MetricLimit {
                metric: PerfMetric::ReplaySteps,
                aggregation: Aggregation::Sum,
                maximum: 0,
            }],
            ..Default::default()
        };
        assert_eq!(
            evaluate_budget(
                &PerfCapture {
                    frames: vec![f],
                    ..Default::default()
                },
                &spec
            )
            .verdict,
            BudgetVerdict::InsufficientEvidence
        );
    }
    #[cfg(feature = "profiling")]
    #[test]
    fn off_frame_invocation_detaches_the_previous_schedule() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        let invocation = Invocation::default();
        invocation.schedule("schedule".into());
        let worker = invocation.intern("worker".into());
        RuntimeTelemetry::open(&mut world);
        drop(invocation.publish(&mut world).unwrap());
        RuntimeTelemetry::finish(&mut world, Instant::now());
        for reset in [false, true] {
            if reset {
                world.insert_resource(RuntimeTelemetry::default());
            }
            assert!(invocation.publish(&mut world).is_none());
            assert_eq!(invocation.parent.load(Acquire), 0);
            assert!(invocation.begin(worker, 1).is_none());
            world
                .resource::<RuntimeTelemetry>()
                .pool
                .drain(|_| panic!("off-frame span"));
        }
    }
    #[cfg(feature = "profiling")]
    #[test]
    fn schedule_parent_reaches_worker_and_clean_names_need_no_lock() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        RuntimeTelemetry::open(&mut world);
        let invocation = Invocation::default();
        invocation.schedule("schedule".into());
        let name = invocation.intern("worker".into());
        drop(invocation.publish(&mut world));
        let _locked = invocation.names.lock().unwrap();
        let parent = invocation.publish(&mut world).unwrap();
        let id = parent.span_id();
        std::thread::scope(|s| {
            s.spawn(|| drop(invocation.begin(name, 1)));
        });
        drop(parent);
        RuntimeTelemetry::finish(&mut world, Instant::now());
        let spans = &world.resource::<RuntimeTelemetry>().spans;
        let child = spans.iter().find(|s| s.name_id == name).unwrap();
        assert_eq!(child.parent_id, id);
        assert_ne!(
            child.thread_id,
            spans.iter().find(|s| s.span_id == id).unwrap().thread_id
        );
    }
    #[cfg(feature = "profiling")]
    #[test]
    fn span_loss_is_a_per_frame_delta() {
        let mut world = World::new();
        world.init_resource::<RuntimeTelemetry>();
        RuntimeTelemetry::open(&mut world);
        let pool = world.resource::<RuntimeTelemetry>().pool.clone();
        for _ in 0..pool.slab_capacity() + 3 {
            drop(pool.begin(Default::default(), || 1));
        }
        RuntimeTelemetry::finish(&mut world, Instant::now());
        assert_eq!(world.resource::<RuntimeTelemetry>().overflow_count, 3);
        RuntimeTelemetry::open(&mut world);
        RuntimeTelemetry::finish(&mut world, Instant::now());
        assert_eq!(world.resource::<RuntimeTelemetry>().overflow_count, 0);
    }
}

#[test]
fn telemetry_tolerates_missing_clocks_and_saturates_long_intervals() {
    let mut world = World::new();
    world.init_resource::<RuntimeTelemetry>();
    RuntimeTelemetry::step(&mut world);
    assert_eq!(duration_ns(std::time::Duration::MAX), u64::MAX);
}
