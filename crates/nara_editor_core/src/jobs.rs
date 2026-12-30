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

type Ready<T> = Vec<(JobContext, thread::Result<T>)>;

struct State<T> {
    generation: u64,
    next_id: u64,
    pending: VecDeque<Task<T>>,
    active: BTreeMap<u64, Entry>,
    ready: Ready<T>,
    closed: bool,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<T> State<T> {
    fn invalidate(&mut self) -> (VecDeque<Task<T>>, Ready<T>) {
        self.generation = self.generation.wrapping_add(1);
        for entry in self
            .active
            .values()
            .chain(self.pending.iter().map(|task| &task.entry))
        {
            entry.context.cancellation.store(true, Ordering::Release);
        }
        (
            std::mem::take(&mut self.pending),
            std::mem::take(&mut self.ready),
        )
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

struct ActiveJobGuard<'a, T> {
    queue: &'a Queue<T>,
    request_id: u64,
    completed: bool,
}

impl<T> Drop for ActiveJobGuard<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.queue.lock();
            state.active.remove(&self.request_id);
            self.queue.changed.notify_all();
        }
    }
}

impl<T> Queue<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn run(&self, lane: JobLane) {
        loop {
            let task = {
                let mut state = self.lock();
                loop {
                    if state.closed {
                        return;
                    }
                    if let Some(task) = state.next(lane) {
                        break task;
                    }
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            let context = task.entry.context;
            let mut active_guard = ActiveJobGuard {
                queue: self,
                request_id: context.request_id,
                completed: false,
            };
            let work = task.work;
            let mut result = if context.cancelled() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    drop(work);
                }));
                None
            } else {
                let run_context = context.clone();
                Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    move || work(run_context),
                )))
            };
            let wake = {
                let mut state = self.lock();
                state.active.remove(&context.request_id);
                active_guard.completed = true;
                self.changed.notify_all();
                if state.generation == context.project_generation {
                    if !context.cancelled()
                        && let Some(result) = result.take()
                    {
                        state.ready.push((context, result));
                    }
                    // A stopped supervisor may have closed its event stream before starting.
                    state.wake.clone()
                } else {
                    None
                }
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                drop(result);
            }));
            if let Some(wake) = wake {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wake()));
            }
        }
    }
}

/// Only the creating thread owns join handles. Workers may capture a submitter.
pub struct EditorJobScheduler<T> {
    owner: std::marker::PhantomData<std::rc::Rc<()>>,
    queue: Arc<Queue<T>>,
    workers: Vec<JoinHandle<()>>,
}

impl<T: Send + 'static> EditorJobScheduler<T> {
    /// A single process supervisor, two disk workers and two compute workers.
    pub fn new() -> io::Result<Self> {
        use JobLane::*;
        Self::with_lanes([
            ExclusiveProcess,
            IoBounded,
            IoBounded,
            BackgroundCompute,
            BackgroundCompute,
        ])
    }

    fn with_lanes(lanes: impl IntoIterator<Item = JobLane>) -> io::Result<Self> {
        let mut scheduler = Self {
            owner: std::marker::PhantomData,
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
        for lane in lanes {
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
        let old = std::mem::replace(&mut self.queue.lock().wake, wake);
        drop(old);
    }

    pub fn submitter(&self) -> JobSubmitter<T> {
        JobSubmitter {
            generation: self.queue.lock().generation,
            queue: self.queue.clone(),
        }
    }

    pub fn advance_project_generation(&self) -> u64 {
        let mut state = self.queue.lock();
        let retired = state.invalidate();
        let generation = state.generation;
        drop(state);
        self.queue.changed.notify_all();
        drop(retired);
        generation
    }

    pub fn cancel(&self, id: u64) {
        let mut state = self.queue.lock();
        if let Some(job) = state.active.get(&id) {
            job.context.cancellation.store(true, Ordering::Release);
        }
        let pending = state
            .pending
            .iter()
            .position(|t| t.entry.context.request_id == id)
            .and_then(|i| state.pending.remove(i));
        if let Some(task) = &pending {
            task.entry
                .context
                .cancellation
                .store(true, Ordering::Release);
        }
        let ready = state
            .ready
            .iter()
            .position(|(ctx, _)| ctx.request_id == id)
            .map(|i| state.ready.remove(i));
        drop(state);
        self.queue.changed.notify_all();
        drop((pending, ready));
    }

    pub fn progress_snapshot(&self) -> JobProgressSnapshot {
        let state = self.queue.lock();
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
        let mut state = self.queue.lock();
        let generation = state.generation;
        let ready = std::mem::take(&mut state.ready);
        drop(state);
        ready
            .into_iter()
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
        let mut state = self.queue.lock();
        while state.active.values().any(|entry| entry.lane == lane)
            || state.pending.iter().any(|task| task.entry.lane == lane)
        {
            state = self
                .queue
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// A revoked submitter returns cancelled contexts and never starts new jobs.
pub struct JobSubmitter<T> {
    generation: u64,
    queue: Arc<Queue<T>>,
}

impl<T> Clone for JobSubmitter<T> {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            queue: self.queue.clone(),
        }
    }
}

impl<T> JobSubmitter<T> {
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
        let mut state = self.queue.lock();
        let context = JobContext {
            project_generation: self.generation,
            request_id: state.next_id,
            scope_key,
            cancellation: Arc::default(),
            progress: Arc::default(),
        };
        if state.closed || state.generation != self.generation {
            context.cancellation.store(true, Ordering::Release);
            drop(state);
            return context;
        }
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
            let displaced = std::mem::replace(
                old,
                Task {
                    entry,
                    work,
                    coalesceable: coalesce,
                },
            );
            drop(state);
            drop(displaced);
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
}

impl<T> EditorJobScheduler<T> {
    /// Revoke all work synchronously. Run or drop the returned join barrier off the UI thread.
    pub fn retire(&mut self) -> impl FnOnce() + use<T> {
        let mut state = self.queue.lock();
        state.closed = true;
        let retired = state.invalidate();
        let wake = state.wake.take();
        drop(state);
        self.queue.changed.notify_all();
        // Drop queued captures before joining. The guard also runs if the host
        // drops the barrier without calling it or a captured destructor unwinds.
        let retirement = (
            retired,
            wake,
            WorkerJoins(std::mem::take(&mut self.workers)),
        );
        move || drop(retirement)
    }
}

struct WorkerJoins(Vec<JoinHandle<()>>);

impl Drop for WorkerJoins {
    fn drop(&mut self) {
        let current = thread::current().id();
        let in_pool = self.0.iter().any(|worker| worker.thread().id() == current);
        let workers = std::mem::take(&mut self.0);
        let join = move || {
            for worker in workers {
                let _ = worker.join();
            }
        };
        if in_pool {
            // A sibling may depend on a resource still held by this job. If spawning
            // fails, dropping the handles detaches them without blocking the worker.
            let _ = thread::Builder::new()
                .name("nara-editor-reaper".into())
                .spawn(join);
        } else {
            join();
        }
    }
}

impl<T> Drop for EditorJobScheduler<T> {
    fn drop(&mut self) {
        self.retire()();
    }
}

#[cfg(test)]
#[path = "../tests/unit/jobs.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/jobs_shutdown.rs"]
mod shutdown_tests;
