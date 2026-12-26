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
    /// Revoke all work synchronously. Run the returned join barrier off the UI thread.
    pub fn retire(&mut self) -> impl FnOnce() + use<T> {
        let mut state = self.queue.lock();
        state.closed = true;
        let retired = state.invalidate();
        let wake = state.wake.take();
        drop(state);
        self.queue.changed.notify_all();
        let workers = std::mem::take(&mut self.workers);
        move || {
            drop((retired, wake));
            for worker in workers {
                // A caller could pass the retirement barrier back to a running job.
                if worker.thread().id() != thread::current().id() {
                    let _ = worker.join();
                }
            }
        }
    }
}

impl<T> Drop for EditorJobScheduler<T> {
    fn drop(&mut self) {
        self.retire()();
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
        scheduler
            .submitter()
            .submit_coalesced(IoBounded, "scene", "first", move |job| {
                job.set_progress(0.5);
                started.send(()).unwrap();
                wait.recv().unwrap();
                0
            });
        ready.recv().unwrap();
        for i in 1..=100 {
            scheduler
                .submitter()
                .submit_coalesced(IoBounded, "scene", "snapshot", move |_| i);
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
        scheduler
            .submitter()
            .submit(IoBounded, Some("s".into()), "gate", move |_| {
                wait.recv().unwrap();
                0
            });
        scheduler
            .submitter()
            .submit_coalesced(IoBounded, "s", "before", |_| 1);
        scheduler
            .submitter()
            .submit(IoBounded, Some("s".into()), "fifo", |_| 2);
        scheduler
            .submitter()
            .submit_coalesced(IoBounded, "s", "old", |_| 3);
        scheduler
            .submitter()
            .submit_coalesced(IoBounded, "s", "new", |_| 4);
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
    fn stale_submitter_cannot_enqueue_in_a_new_project() {
        let scheduler = EditorJobScheduler::new().unwrap();
        let old = scheduler.submitter();
        scheduler.advance_project_generation();
        let rejected = old.clone().submit(IoBounded, None, "stale", |_| 1);
        assert!(rejected.cancelled());
        assert_eq!(rejected.project_generation, 0);
        scheduler.wait_for_lane(IoBounded);
        assert!(scheduler.poll_completions().is_empty());
    }

    #[test]
    fn generation_discards_ready_running_and_queued_work_and_cancel_fences_delivery() {
        let scheduler = EditorJobScheduler::new().unwrap();
        scheduler
            .submitter()
            .submit(BackgroundCompute, None, "ready", |_| 1);
        scheduler.wait_for_lane(BackgroundCompute);
        let (started, ready) = mpsc::channel();
        let wait = Arc::new(std::sync::Barrier::new(3));
        let mut running = Vec::new();
        for key in ["import", "autosave"] {
            let notify = started.clone();
            let wait = wait.clone();
            running.push(scheduler.submitter().submit(
                IoBounded,
                Some(key.into()),
                key,
                move |_| {
                    notify.send(()).unwrap();
                    wait.wait();
                    2
                },
            ));
        }
        ready.recv().unwrap();
        ready.recv().unwrap();
        let queued = scheduler
            .submitter()
            .submit(IoBounded, None, "queued", |_| 3);
        let generation = scheduler.advance_project_generation();
        wait.wait();
        assert!(queued.cancelled());
        assert!(running.iter().all(JobContext::cancelled));
        let cancel = scheduler
            .submitter()
            .submit(BackgroundCompute, None, "cancel", |_| 4);
        scheduler.cancel(cancel.request_id);
        let new = scheduler
            .submitter()
            .submit(IoBounded, None, "current", |_| 5);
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
        scheduler
            .submitter()
            .submit(ExclusiveProcess, None, "play", move |job| {
                tx.send("started").unwrap();
                while !job.cancelled() {
                    thread::yield_now();
                }
                tx.send("stopped").unwrap();
            });
        assert_eq!(rx.recv().unwrap(), "started");
        let queued = scheduler
            .submitter()
            .submit(ExclusiveProcess, None, "cook", |_| {
                panic!("must stay queued")
            });
        drop(scheduler);
        assert_eq!(rx.try_recv().unwrap(), "stopped");
        assert!(queued.cancelled());
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    struct Probe(Box<dyn Fn() + Send + Sync>);
    impl Drop for Probe {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    #[test]
    fn callbacks_pending_tasks_and_results_reenter_unlocked_queue() {
        // No workers race the probe for the mutex during this test.
        let scheduler = EditorJobScheduler::<Probe>::with_lanes([]).unwrap();
        let probe = || {
            let submitter = scheduler.submitter();
            Probe(Box::new(move || {
                assert!(submitter.queue.state.try_lock().is_ok());
                submitter.submit(JobLane::IoBounded, None, "reentrant", |_| unreachable!());
            }))
        };
        let callback = probe();
        scheduler.set_wake(Some(Arc::new(move || {
            let _ = &callback;
        })));
        scheduler.set_wake(None);
        let submitter = scheduler.submitter();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let captured = probe();
            ids.push(
                submitter
                    .submit_coalesced(JobLane::IoBounded, "same", "test", move |_| captured)
                    .request_id,
            );
        }
        scheduler.cancel(ids[1]);
        let ctx = submitter.submit(JobLane::IoBounded, None, "test", |_| unreachable!());
        let result = probe();
        scheduler.queue.lock().ready.push((ctx, Ok(result)));
        scheduler.advance_project_generation();
    }

    #[test]
    fn poisoned_shutdown_revokes_cloned_submitter() {
        let scheduler = EditorJobScheduler::<()>::new().unwrap();
        let handle = scheduler.submitter().clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = handle.queue.state.lock().unwrap();
            panic!("poison");
        }));
        drop(scheduler);
        assert!(
            handle
                .submit(JobLane::IoBounded, None, "late", |_| unreachable!())
                .cancelled()
        );
    }

    #[test]
    fn cancelled_capture_and_result_panicking_on_drop_preserve_lane_and_scope() {
        struct PanicOnDrop(bool);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                if self.0 {
                    panic!("capture drop panicked");
                }
            }
        }

        let scheduler =
            EditorJobScheduler::<PanicOnDrop>::with_lanes([JobLane::ExclusiveProcess]).unwrap();
        let submitter = scheduler.submitter();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // 1. Block the single lane worker so the next task is dequeued already cancelled.
        submitter.submit(
            JobLane::ExclusiveProcess,
            Some("scope".into()),
            "blocker",
            move |_| {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
                PanicOnDrop(false)
            },
        );
        started_rx.recv().unwrap();

        let captured = PanicOnDrop(true);
        let doomed = submitter.submit(
            JobLane::ExclusiveProcess,
            Some("scope".into()),
            "cancelled-capture",
            move |_| {
                let _keep = captured;
                PanicOnDrop(false)
            },
        );
        // Flip the cancellation flag directly (leaving the task queued until the blocker releases)
        // so Queue::run hits the cancelled-before-run branch and drops `task.work`.
        doomed.cancellation.store(true, Ordering::Release);

        // 2. Also test a task whose result value panics on drop when cancelled mid-execution.
        submitter.submit(
            JobLane::ExclusiveProcess,
            Some("scope".into()),
            "cancelled-result",
            move |ctx| {
                ctx.cancellation.store(true, Ordering::Release);
                PanicOnDrop(true)
            },
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        submitter.submit(
            JobLane::ExclusiveProcess,
            Some("scope".into()),
            "survivor",
            move |_| {
                done_tx.send(()).unwrap();
                PanicOnDrop(false)
            },
        );

        drop(release_tx);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("lane worker must survive panic-on-drop captures and results");
        scheduler.wait_for_lane(JobLane::ExclusiveProcess);
    }
}
