//! Editor work queues. A project switch invalidates queued, executing and completed work
//! under the same lock that publishes completions.
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobLane {
    ExclusiveProcess,
    IoBounded,
    BackgroundCompute,
}

pub type CancellationFlag = Arc<AtomicBool>;

#[derive(Clone)]
pub struct JobContext {
    pub project_generation: u64,
    pub scope_key: Option<String>,
    pub request_id: u64,
    pub cancellation: CancellationFlag,
    progress: Arc<AtomicU32>,
}

impl JobContext {
    pub fn cancelled(&self) -> bool {
        self.cancellation.load(Ordering::Acquire)
    }

    pub fn set_progress(&self, fraction: f32) {
        if fraction.is_finite() {
            self.progress
                .store(fraction.clamp(0., 1.).to_bits(), Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobStatusItem {
    pub id: u64,
    pub lane: JobLane,
    pub label: String,
    pub progress: f32,
    pub cancellable: bool,
}

#[derive(Debug, Clone)]
pub struct JobProgressSnapshot {
    pub active_count: usize,
    pub queued_count: usize,
    pub items: Vec<JobStatusItem>,
}

pub struct JobCompletion<T> {
    pub project_generation: u64,
    pub scope_key: Option<String>,
    pub request_id: u64,
    pub result: std::thread::Result<T>,
}

#[derive(Clone)]
struct Entry {
    context: JobContext,
    lane: JobLane,
    label: String,
}

impl Entry {
    fn same_key(&self, other: &Entry) -> bool {
        self.context.scope_key.is_some()
            && self.lane == other.lane
            && self.context.scope_key == other.context.scope_key
    }
}

struct Task<T> {
    coalesceable: bool,
    entry: Entry,
    work: Box<dyn FnOnce(JobContext) -> T + Send>,
}

struct State<T> {
    generation: u64,
    next_id: u64,
    pending: VecDeque<Task<T>>,
    active: BTreeMap<u64, Entry>,
    ready: Vec<(JobContext, thread::Result<T>)>,
    closed: bool,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<T> State<T> {
    fn invalidate(&mut self) {
        self.generation += 1;
        for entry in self
            .active
            .values()
            .chain(self.pending.iter().map(|task| &task.entry))
        {
            entry.context.cancellation.store(true, Ordering::Release);
        }
        self.pending.clear();
        self.ready.clear();
    }

    fn next(&mut self, lane: JobLane) -> Option<Task<T>> {
        let index = self.pending.iter().position(|task| {
            task.entry.lane == lane
                && !self
                    .active
                    .values()
                    .any(|running| running.same_key(&task.entry))
        })?;
        let task = self.pending.remove(index)?;
        self.active
            .insert(task.entry.context.request_id, task.entry.clone());
        Some(task)
    }
}

struct Queue<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> Queue<T> {
    fn run(&self, lane: JobLane) {
        loop {
            let task = {
                let mut state = self.state.lock().unwrap();
                loop {
                    if state.closed {
                        return;
                    }
                    if let Some(task) = state.next(lane) {
                        break task;
                    }
                    state = self.changed.wait(state).unwrap();
                }
            };
            let context = task.entry.context;
            let result = (!context.cancelled()).then(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (task.work)(context.clone())
                }))
            });
            let wake = {
                let mut state = self.state.lock().unwrap();
                state.active.remove(&context.request_id);
                self.changed.notify_all();
                if state.generation == context.project_generation {
                    if let Some(result) = result
                        && !context.cancelled()
                    {
                        state.ready.push((context, result));
                    }
                    // A stopped supervisor may have closed its event stream before starting.
                    state.wake.clone()
                } else {
                    None
                }
            };
            if let Some(wake) = wake {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wake()));
            }
        }
    }
}

pub struct EditorJobScheduler<T> {
    queue: Arc<Queue<T>>,
    workers: Vec<JoinHandle<()>>,
}

impl<T: Send + 'static> EditorJobScheduler<T> {
    /// A single process supervisor, two disk workers and two compute workers.
    pub fn new() -> io::Result<Self> {
        let mut scheduler = Self {
            queue: Arc::new(Queue {
                changed: Condvar::new(),
                state: Mutex::new(State {
                    generation: 0,
                    next_id: 1,
                    pending: VecDeque::new(),
                    active: BTreeMap::new(),
                    ready: Vec::new(),
                    closed: false,
                    wake: None,
                }),
            }),
            workers: Vec::new(),
        };
        use JobLane::*;
        for lane in [
            ExclusiveProcess,
            IoBounded,
            IoBounded,
            BackgroundCompute,
            BackgroundCompute,
        ] {
            let queue = scheduler.queue.clone();
            scheduler.workers.push(
                thread::Builder::new()
                    .name(format!("nara-editor-{lane:?}"))
                    .spawn(move || queue.run(lane))?,
            );
        }
        Ok(scheduler)
    }

    pub fn set_wake(&self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.queue.state.lock().unwrap().wake = wake;
    }

    /// Jobs in the same lane with an equal nonempty scope run in submission order.
    pub fn submit(
        &self,
        lane: JobLane,
        scope_key: Option<String>,
        label: impl Into<String>,
        work: impl FnOnce(JobContext) -> T + Send + 'static,
    ) -> JobContext {
        self.enqueue(lane, scope_key, label.into(), false, Box::new(work))
    }

    /// Replace a pending snapshot without interrupting its running predecessor.
    pub fn submit_coalesced(
        &self,
        lane: JobLane,
        key: impl Into<String>,
        label: impl Into<String>,
        work: impl FnOnce(JobContext) -> T + Send + 'static,
    ) -> JobContext {
        self.enqueue(lane, Some(key.into()), label.into(), true, Box::new(work))
    }

    fn enqueue(
        &self,
        lane: JobLane,
        scope_key: Option<String>,
        label: String,
        coalesce: bool,
        work: Box<dyn FnOnce(JobContext) -> T + Send>,
    ) -> JobContext {
        let mut state = self.queue.state.lock().unwrap();
        let context = JobContext {
            project_generation: state.generation,
            request_id: state.next_id,
            scope_key,
            cancellation: Arc::default(),
            progress: Arc::default(),
        };
        state.next_id += 1;
        let entry = Entry {
            context: context.clone(),
            lane,
            label,
        };
        if coalesce
            && let Some(old) = state
                .pending
                .iter_mut()
                .rfind(|task| task.entry.same_key(&entry))
            && old.coalesceable
        {
            old.entry
                .context
                .cancellation
                .store(true, Ordering::Release);
            *old = Task {
                entry,
                work,
                coalesceable: coalesce,
            };
        } else {
            state.pending.push_back(Task {
                entry,
                work,
                coalesceable: coalesce,
            });
        }
        self.queue.changed.notify_all();
        context
    }

    pub fn advance_project_generation(&self) -> u64 {
        let mut state = self.queue.state.lock().unwrap();
        state.invalidate();
        self.queue.changed.notify_all();
        state.generation
    }

    pub fn cancel(&self, id: u64) {
        let mut state = self.queue.state.lock().unwrap();
        if let Some(job) = state.active.get(&id) {
            job.context.cancellation.store(true, Ordering::Release);
        }
        if let Some(index) = state
            .pending
            .iter()
            .position(|task| task.entry.context.request_id == id)
            && let Some(task) = state.pending.remove(index)
        {
            task.entry
                .context
                .cancellation
                .store(true, Ordering::Release);
        }
        state.ready.retain(|(context, _)| context.request_id != id);
        self.queue.changed.notify_all();
    }

    pub fn progress_snapshot(&self) -> JobProgressSnapshot {
        let state = self.queue.state.lock().unwrap();
        let items = state
            .active
            .values()
            .chain(state.pending.iter().map(|task| &task.entry))
            .map(|entry| JobStatusItem {
                id: entry.context.request_id,
                lane: entry.lane,
                label: entry.label.clone(),
                progress: f32::from_bits(entry.context.progress.load(Ordering::Relaxed)),
                cancellable: !entry.context.cancelled(),
            })
            .collect();
        JobProgressSnapshot {
            active_count: state.active.len(),
            queued_count: state.pending.len(),
            items,
        }
    }

    pub fn poll_completions(&self) -> Vec<JobCompletion<T>> {
        let mut state = self.queue.state.lock().unwrap();
        let generation = state.generation;
        state
            .ready
            .drain(..)
            .filter(|(ctx, _)| ctx.project_generation == generation && !ctx.cancelled())
            .map(|(context, result)| JobCompletion {
                request_id: context.request_id,
                project_generation: context.project_generation,
                scope_key: context.scope_key,
                result,
            })
            .collect()
    }

    /// An explicit barrier for tests and host teardown. Frame polling never waits.
    pub fn wait_for_lane(&self, lane: JobLane) {
        let mut state = self.queue.state.lock().unwrap();
        while state.active.values().any(|entry| entry.lane == lane)
            || state.pending.iter().any(|task| task.entry.lane == lane)
        {
            state = self.queue.changed.wait(state).unwrap();
        }
    }
}

impl<T> Drop for EditorJobScheduler<T> {
    fn drop(&mut self) {
        {
            let mut state = self.queue.state.lock().unwrap();
            state.closed = true;
            state.invalidate();
            self.queue.changed.notify_all();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use JobLane::*;
    use std::sync::mpsc;

    #[test]
    fn coalescing_never_overlaps_and_preserves_latest_and_progress() {
        let scheduler = EditorJobScheduler::new().unwrap();
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        scheduler.submit_coalesced(IoBounded, "scene", "first", move |job| {
            job.set_progress(0.5);
            started.send(()).unwrap();
            wait.recv().unwrap();
            0
        });
        ready.recv().unwrap();
        for i in 1..=100 {
            scheduler.submit_coalesced(IoBounded, "scene", "snapshot", move |_| i);
        }
        let status = scheduler.progress_snapshot();
        release.send(()).unwrap();
        assert_eq!((status.active_count, status.queued_count), (1, 1));
        assert_eq!(status.items[0].progress, 0.5);
        scheduler.wait_for_lane(IoBounded);
        assert_eq!(
            scheduler
                .poll_completions()
                .into_iter()
                .map(|c| c.result.unwrap())
                .collect::<Vec<_>>(),
            [0, 100]
        );
    }

    #[test]
    fn fifo_jobs_separate_coalescing_intervals() {
        let scheduler = EditorJobScheduler::new().unwrap();
        let (release, wait) = mpsc::channel();
        scheduler.submit(IoBounded, Some("s".into()), "gate", move |_| {
            wait.recv().unwrap();
            0
        });
        scheduler.submit_coalesced(IoBounded, "s", "before", |_| 1);
        scheduler.submit(IoBounded, Some("s".into()), "fifo", |_| 2);
        scheduler.submit_coalesced(IoBounded, "s", "old", |_| 3);
        scheduler.submit_coalesced(IoBounded, "s", "new", |_| 4);
        release.send(()).unwrap();
        scheduler.wait_for_lane(IoBounded);
        assert_eq!(
            scheduler
                .poll_completions()
                .into_iter()
                .map(|c| c.result.unwrap())
                .collect::<Vec<_>>(),
            [0, 1, 2, 4]
        );
    }

    #[test]
    fn generation_discards_ready_running_and_queued_work_and_cancel_fences_delivery() {
        let scheduler = EditorJobScheduler::new().unwrap();
        scheduler.submit(BackgroundCompute, None, "ready", |_| 1);
        scheduler.wait_for_lane(BackgroundCompute);
        let (started, ready) = mpsc::channel();
        let wait = Arc::new(std::sync::Barrier::new(3));
        let mut running = Vec::new();
        for key in ["import", "autosave"] {
            let notify = started.clone();
            let wait = wait.clone();
            running.push(
                scheduler.submit(IoBounded, Some(key.into()), key, move |_| {
                    notify.send(()).unwrap();
                    wait.wait();
                    2
                }),
            );
        }
        ready.recv().unwrap();
        ready.recv().unwrap();
        let queued = scheduler.submit(IoBounded, None, "queued", |_| 3);
        let generation = scheduler.advance_project_generation();
        wait.wait();
        assert!(queued.cancelled());
        assert!(running.iter().all(JobContext::cancelled));
        let cancel = scheduler.submit(BackgroundCompute, None, "cancel", |_| 4);
        scheduler.cancel(cancel.request_id);
        let new = scheduler.submit(IoBounded, None, "current", |_| 5);
        scheduler.wait_for_lane(IoBounded);
        scheduler.wait_for_lane(BackgroundCompute);
        let mut results = scheduler.poll_completions();
        assert_eq!(results.len(), 1);
        let result = results.pop().unwrap();
        assert_eq!(
            (result.project_generation, result.request_id),
            (generation, new.request_id)
        );
        assert_eq!(result.result.unwrap(), 5);
    }

    #[test]
    fn shutdown_cancels_and_joins_the_exclusive_worker() {
        let scheduler = EditorJobScheduler::new().unwrap();
        let (tx, rx) = mpsc::channel();
        scheduler.submit(ExclusiveProcess, None, "play", move |job| {
            tx.send("started").unwrap();
            while !job.cancelled() {
                thread::yield_now();
            }
            tx.send("stopped").unwrap();
        });
        assert_eq!(rx.recv().unwrap(), "started");
        let queued = scheduler.submit(ExclusiveProcess, None, "cook", |_| {
            panic!("must stay queued")
        });
        drop(scheduler);
        assert_eq!(rx.try_recv().unwrap(), "stopped");
        assert!(queued.cancelled());
    }
}
