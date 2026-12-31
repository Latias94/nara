use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy_platform::cell::SyncCell;
use bevy_tasks::{ConditionalSend, ConditionalSendFuture};
use nara_ecs::Resource;

use super::{Task, TaskPool, async_compute_pool, block_on, io_pool, poll_once};

/// A cooperative cancellation signal shared by all clones.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// The background pool used for a keyed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPoolKind {
    AsyncCompute,
    Io,
}

/// Identifies one request for the lifetime of its queue, across scope changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskId(u64);

/// A result delivered to the owner of a task queue.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedTask<T, K = ()> {
    pub id: TaskId,
    pub key: Option<K>,
    pub generation: u64,
    pub value: T,
}

struct Request<K> {
    id: TaskId,
    key: Option<K>,
    generation: u64,
    token: CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("task queue capacity {capacity} exhausted")]
pub struct TaskCapacityError {
    pub capacity: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskBacklog {
    pub in_flight: usize,
    pub ready: usize,
    pub capacity: usize,
    pub last_polls: usize,
}

/// Owns one generation of background work and its undelivered results.
///
/// Call [`Self::invalidate_scope`] when the owner changes scenes or reloads data.
/// Dropping the queue also signals cancellation and releases the task handles.
/// Long-running work should check its token between chunks of synchronous work.
#[derive(Resource)]
pub struct ScopedTaskQueue<T, K = ()> {
    generation: u64,
    next_id: u64,
    capacity: usize,
    poll_budget: usize,
    last_polls: usize,
    in_flight: VecDeque<(Request<K>, Task<T>)>,
    // Results leave through &mut self, so even Send-only values can travel through a Resource.
    ready: VecDeque<(Request<K>, SyncCell<T>)>,
}

impl<T, K> Default for ScopedTaskQueue<T, K> {
    fn default() -> Self {
        Self {
            generation: 0,
            next_id: 0,
            capacity: 1024,
            poll_budget: 64,
            last_polls: 0,
            in_flight: VecDeque::new(),
            ready: VecDeque::new(),
        }
    }
}

impl<T: ConditionalSend + 'static, K> ScopedTaskQueue<T, K> {
    /// Builds the future immediately and schedules it on the async compute pool.
    ///
    /// # Panics
    /// Panics on saturation. Use try_spawn_compute for fallible admission.
    pub fn spawn_compute<Fut>(&mut self, build: impl FnOnce(CancellationToken) -> Fut) -> TaskId
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.try_spawn_compute(build)
            .expect("task capacity exhausted")
    }

    /// Builds the future immediately and schedules it on the I/O pool.
    ///
    /// # Panics
    /// Panics on saturation. Use try_spawn_io for fallible admission.
    pub fn spawn_io<Fut>(&mut self, build: impl FnOnce(CancellationToken) -> Fut) -> TaskId
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.try_spawn_io(build).expect("task capacity exhausted")
    }

    /// Cancels any previous request for this key, including an undelivered result.
    ///
    /// # Panics
    /// Panics on saturation. Use try_spawn_keyed for fallible admission.
    pub fn spawn_keyed<Fut>(
        &mut self,
        pool: TaskPoolKind,
        key: K,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> TaskId
    where
        K: Eq,
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.try_spawn_keyed(pool, key, build)
            .expect("task capacity exhausted")
    }
    pub fn try_spawn_compute<Fut>(
        &mut self,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.spawn(TaskPoolKind::AsyncCompute, None, build)
    }
    pub fn try_spawn_io<Fut>(
        &mut self,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.spawn(TaskPoolKind::Io, None, build)
    }
    pub fn try_spawn_keyed<Fut>(
        &mut self,
        pool: TaskPoolKind,
        key: K,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        K: Eq,
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.cancel_key(&key);
        self.spawn(pool, Some(key), build)
    }

    fn spawn<Fut>(
        &mut self,
        pool: TaskPoolKind,
        key: Option<K>,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        if self.in_flight.len() + self.ready.len() >= self.capacity {
            return Err(TaskCapacityError {
                capacity: self.capacity,
            });
        }
        let id = TaskId(self.next_id);
        self.next_id = self.next_id.checked_add(1).expect("task IDs exhausted");
        let request = Request {
            id,
            key,
            generation: self.generation,
            token: CancellationToken::new(),
        };
        let future = build(request.token.clone());
        let pool: &TaskPool = match pool {
            TaskPoolKind::AsyncCompute => async_compute_pool(),
            TaskPoolKind::Io => io_pool(),
        };
        #[cfg(not(target_arch = "wasm32"))]
        let task = pool.spawn(future);
        #[cfg(target_arch = "wasm32")]
        let task = pool.spawn_local(future);
        self.in_flight.push_back((request, task));
        Ok(id)
    }
}

impl<T, K> ScopedTaskQueue<T, K> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(capacity: usize, poll_budget: usize) -> Self {
        let mut queue = Self::new();
        queue.capacity = capacity;
        queue.poll_budget = poll_budget;
        queue
    }
    pub fn backlog(&self) -> TaskBacklog {
        TaskBacklog {
            in_flight: self.in_flight.len(),
            ready: self.ready.len(),
            capacity: self.capacity,
            last_polls: self.last_polls,
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    pub fn is_empty(&self) -> bool {
        self.in_flight.is_empty() && self.ready.is_empty()
    }

    /// Rotates pending handles to the back, polling at most one budget. Earlier pending requests never block later results.
    pub fn poll_ready(&mut self) {
        self.last_polls = self.poll_budget.min(self.in_flight.len());
        for _ in 0..self.last_polls {
            let (request, mut task) = self.in_flight.pop_front().expect("one entry per poll");
            if request.generation != self.generation || request.token.is_cancelled() {
                continue;
            }
            let Some(value) = block_on(poll_once(&mut task)) else {
                self.in_flight.push_back((request, task));
                continue;
            };
            if !request.token.is_cancelled() {
                self.ready.push_back((request, SyncCell::new(value)));
            }
        }
    }

    /// Polls one budget and returns up to `max_results` in observed completion order.
    pub fn drain_ready(&mut self, max_results: usize) -> Vec<CompletedTask<T, K>> {
        if max_results == 0 {
            self.last_polls = 0;
            return Vec::new();
        }
        self.poll_ready();
        std::iter::from_fn(|| self.ready.pop_front())
            .filter(|(request, _)| !request.token.is_cancelled())
            .take(max_results)
            .map(|(request, value)| CompletedTask {
                id: request.id,
                key: request.key,
                generation: request.generation,
                value: SyncCell::to_inner(value),
            })
            .collect()
    }

    /// Cancels a request if the queue still owns its handle or result.
    pub fn cancel(&mut self, id: TaskId) -> bool {
        self.cancel_matching(|request| request.id == id)
    }

    /// Cancels the current request for a key, including a buffered result.
    pub fn cancel_key(&mut self, key: &K) -> bool
    where
        K: Eq,
    {
        self.cancel_matching(|request| request.key.as_ref() == Some(key))
    }

    fn cancel_matching(&mut self, matches: impl Fn(&Request<K>) -> bool) -> bool {
        let mut cancelled = false;
        let mut keep = |request: &Request<K>| {
            if matches(request) {
                request.token.cancel();
                cancelled = true;
                return false;
            }
            true
        };
        self.in_flight.retain(|(request, _)| keep(request));
        self.ready.retain(|(request, _)| keep(request));
        cancelled
    }

    /// Cancels all outstanding requests and returns the new generation.
    pub fn invalidate_scope(&mut self) -> u64 {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("task generations exhausted");
        self.cancel_matching(|_| true);
        self.generation
    }
}

impl<T, K> Drop for ScopedTaskQueue<T, K> {
    fn drop(&mut self) {
        self.cancel_matching(|_| true);
    }
}

#[test]
fn bounded_rotation_and_combined_admission() {
    let mut q = ScopedTaskQueue::<()>::with_limits(3, 1);
    let ids: Vec<_> = (0..3)
        .map(|_| q.try_spawn_compute(|_| std::future::pending()).unwrap())
        .collect();
    assert!(q.drain_ready(0).is_empty());
    assert_eq!(q.backlog().last_polls, 0);
    for i in 1..=3 {
        assert!(q.drain_ready(1).is_empty());
        assert_eq!(q.backlog().last_polls, 1);
        assert_eq!(q.in_flight[0].0.id, ids[i % 3]);
    }
    let (r, _) = q.in_flight.pop_front().unwrap();
    q.ready.push_back((r, SyncCell::new(())));
    assert_eq!(
        q.try_spawn_io(|_| std::future::ready(())),
        Err(TaskCapacityError { capacity: 3 })
    );
}
