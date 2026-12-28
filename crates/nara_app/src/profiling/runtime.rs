use crate::{FixedTime, RealTime, RuntimeGeneration};
use bevy_platform::time::Instant;
use nara_ecs::World;
use nara_telemetry::*;
use std::collections::{BTreeMap, VecDeque};
#[cfg(feature = "profiling")]
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU32, AtomicU64, Ordering::*},
};
#[derive(Debug, Default, nara_ecs::Resource)]
pub struct RuntimeTelemetry {
    pub frame: Option<FrameKey>,
    pub history: VecDeque<FrameSample>,
    pub steps: Vec<RollbackStepKey>,
    pub revision: u64,
    current_step: u32,
    attempts: BTreeMap<u64, u32>,
    expired_through: Option<u64>,
    pub expired_steps: u64,
    pub spans: Vec<SpanRecord>,
    pub names: BTreeMap<u32, String>,
    pub gpu_details: VecDeque<GpuPassTree>,
    pub submissions: VecDeque<(FrameKey, SubmissionTicket, Measurement<u64>)>,
    pub last_present: Option<Instant>,
    pub capture_mode: bool,
    pub allocator: Option<(u64, u64, VramLedgerSnapshot)>,
    #[cfg(feature = "profiling")]
    pool: Arc<SpanRecorder>,
}
impl RuntimeTelemetry {
    pub fn presented(&mut self, key: FrameKey, wait: u64, at: Option<Instant>) {
        if let Some(f) = self.history.iter_mut().find(|f| f.key == key) {
            f.present_wait_ns = Measurement::Measured(wait);
            if let Some(now) = at
                && let Some(last) = self.last_present.replace(now)
            {
                f.present_interval_ns =
                    Measurement::Measured(now.saturating_duration_since(last).as_nanos() as u64);
            }
        }
    }
    pub fn capture(&self) -> PerfCapture {
        PerfCapture {
            capture_id: self.frame.map_or(0, |f| f.session_epoch),
            revision: self.revision,
            frames: self.history.iter().copied().collect(),
        }
    }
    pub(crate) fn open(world: &mut World) {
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
        t.frame = Some(key);
        t.steps.clear();
        t.current_step = 0;
        if t.history.len() >= 240 {
            t.history.pop_front();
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
        let ns = start.elapsed().as_nanos() as u64;
        let entities = super::RuntimeBudgetSnapshot::from_world(world, 0, 0.).entity_count;
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        if let Some(f) = t.history.back_mut() {
            f.cpu_work_ns = Measurement::Measured(ns);
            f.entity_count = Measurement::Measured(entities);
        }
        t.revision += 1;
        #[cfg(feature = "profiling")]
        {
            t.spans.clear();
            let pool = t.pool.clone();
            pool.drain(|s| {
                if s.frame_sequence == t.frame.map_or(0, |k| k.sequence) {
                    t.spans.push(s);
                }
            });
        }
    }
    pub(crate) fn step(world: &mut World) {
        let tick = world.resource::<FixedTime>().tick();
        let Some(mut t) = world.get_resource_mut::<Self>() else {
            return;
        };
        let Some(frame_key) = t.frame else { return };
        if t.expired_through.is_some_and(|n| tick <= n) {
            t.expired_steps += 1;
            return;
        }
        let n = t.attempts.entry(tick).or_default();
        let attempt = *n;
        *n = n.saturating_add(1);
        if t.attempts.len() > 4096 {
            t.expired_through = t.attempts.pop_first().map(|(n, _)| n);
        }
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
        if let Some(f) = t.history.back_mut() {
            f.fixed_tick = tick;
            f.fixed_steps += 1;
            f.replay_steps += u32::from(attempt > 0);
        }
    }
    pub(crate) fn end_step(world: &mut World, start: Instant) {
        if let Some(mut t) = world.get_resource_mut::<Self>() {
            t.current_step = 0;
        }
        if let Some(mut t) = world.get_resource_mut::<Self>()
            && let Some(f) = t.history.back_mut()
        {
            f.fixed_sim_ns = Measurement::Measured(
                f.fixed_sim_ns
                    .value()
                    .copied()
                    .unwrap_or_default()
                    .saturating_add(start.elapsed().as_nanos() as u64),
            );
        }
    }
}
#[cfg(feature = "profiling")]
#[derive(Default)]
pub(crate) struct Invocation {
    pool: OnceLock<Arc<SpanRecorder>>,
    frame: AtomicU64,
    context: AtomicU32,
    schedule: OnceLock<u32>,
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
        }
        id
    }
    pub fn publish(&self, world: &mut World) -> Option<SpanGuard<'_>> {
        let mut t = world.get_resource_mut::<RuntimeTelemetry>()?;
        self.pool.get_or_init(|| t.pool.clone());
        for (id, name) in self
            .names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            if t.names.len() < 8192 {
                t.names.insert(id, name);
            }
        }
        self.context.store(t.current_step, Relaxed);
        self.frame.store(t.frame?.sequence, Release);
        self.begin(*self.schedule.get()?, 0)
    }
    pub fn begin(&self, name_id: u32, flags: u32) -> Option<SpanGuard<'_>> {
        fn now() -> u64 {
            static ORIGIN: OnceLock<Instant> = OnceLock::new();
            ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() as u64
        }
        self.pool.get()?.begin(
            SpanRecord {
                frame_sequence: self.frame.load(Acquire),
                context_id: self.context.load(Relaxed),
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
        let t = app.world().resource::<RuntimeTelemetry>();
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
    }
}
