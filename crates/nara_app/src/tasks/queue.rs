use std::{
    collections::{
        HashMap, VecDeque,
        hash_map::{Entry, RandomState},
    },
    hash::{BuildHasher, Hash},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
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

/// Terminal failures on targets supporting panic unwinding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TaskFailure {
    #[error("task builder panicked")]
    BuildPanicked,
    #[error("task panicked during polling or destruction")]
    Panicked,
}

fn drop_isolated<T>(value: T) -> Result<(), TaskFailure> {
    catch_unwind(AssertUnwindSafe(|| drop(value))).map_err(|_| TaskFailure::Panicked)
}

// Keep the guard on the executor's result too. Cancellation can race a successful poll
// before the queue ever receives the value. Only delivery transfers ownership to the caller.
struct TaskOutput<T>(Option<T>);

impl<T> TaskOutput<T> {
    fn into_inner(mut self) -> T {
        self.0.take().expect("task output delivered once")
    }
}

impl<T> Drop for TaskOutput<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            let _ = drop_isolated(value);
        }
    }
}

type TaskResult<T> = Result<TaskOutput<T>, TaskFailure>;

// async-task can also destroy a cancelled future outside the poll boundary.
struct ContainedFuture<F>(Option<Pin<Box<F>>>);

impl<F> ContainedFuture<F> {
    fn dispose(&mut self) -> Result<(), TaskFailure> {
        if let Some(future) = self.0.take() {
            drop_isolated(future)?;
        }
        Ok(())
    }
}

impl<F: Future> Future for ContainedFuture<F> {
    type Output = TaskResult<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let future = self.0.as_mut().expect("polled after completion");
        let result = match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(value)) => Ok(TaskOutput(Some(value))),
            Err(_) => Err(TaskFailure::Panicked),
        };
        Poll::Ready(self.dispose().and(result))
    }
}

impl<F> Drop for ContainedFuture<F> {
    fn drop(&mut self) {
        let _ = self.dispose();
    }
}

/// A result delivered to the owner of a task queue.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedTask<T, K = ()> {
    pub id: TaskId,
    pub key: Option<K>,
    pub generation: u64,
    pub result: Result<T, TaskFailure>,
}

struct Request<K> {
    id: TaskId,
    key: Option<K>,
    key_hash: Option<u64>,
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

type TaskEntries<K, V> = VecDeque<(Request<K>, V)>;

fn discard_entry<K, V>((request, value): (Request<K>, V)) {
    let _ = drop_isolated(request);
    let _ = drop_isolated(value);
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
    poll_budget: std::num::NonZeroUsize,
    last_polls: usize,
    in_flight: TaskEntries<K, Task<TaskResult<T>>>,
    // Results leave through &mut self, so even Send-only values can travel through a Resource.
    ready: TaskEntries<K, SyncCell<TaskResult<T>>>,
    key_hasher: RandomState,
    key_hashes: HashMap<u64, usize>,
}

impl<T, K> Default for ScopedTaskQueue<T, K> {
    fn default() -> Self {
        Self {
            generation: 0,
            next_id: 0,
            capacity: 1024,
            poll_budget: std::num::NonZeroUsize::new(64).unwrap(),
            last_polls: 0,
            in_flight: VecDeque::new(),
            ready: VecDeque::new(),
            key_hasher: RandomState::new(),
            key_hashes: HashMap::new(),
        }
    }
}

impl<T: ConditionalSend + 'static, K> ScopedTaskQueue<T, K> {
    pub fn spawn_compute<Fut>(
        &mut self,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.spawn(TaskPoolKind::AsyncCompute, None, build)
    }
    pub fn spawn_io<Fut>(
        &mut self,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        self.spawn(TaskPoolKind::Io, None, build)
    }
    pub fn spawn_keyed<Fut>(
        &mut self,
        pool: TaskPoolKind,
        key: K,
        build: impl FnOnce(CancellationToken) -> Fut,
    ) -> Result<TaskId, TaskCapacityError>
    where
        K: Eq + Hash,
        Fut: ConditionalSendFuture<Output = T> + 'static,
    {
        let hash = self.hash_key(&key);
        self.cancel_key_with_hash(&key, hash);
        self.spawn(pool, Some((key, hash)), build)
    }

    fn spawn<Fut>(
        &mut self,
        pool: TaskPoolKind,
        key: Option<(K, u64)>,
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
        let (key, key_hash) = match key {
            Some((key, hash)) => (Some(key), Some(hash)),
            None => (None, None),
        };
        let request = Request {
            id,
            key,
            key_hash,
            generation: self.generation,
            token: CancellationToken::new(),
        };
        let Ok(future) = catch_unwind(AssertUnwindSafe(|| build(request.token.clone()))) else {
            self.insert_key_hash(key_hash);
            self.ready
                .push_back((request, SyncCell::new(Err(TaskFailure::BuildPanicked))));
            return Ok(id);
        };
        let future = ContainedFuture(Some(Box::pin(future)));
        let pool: &TaskPool = match pool {
            TaskPoolKind::AsyncCompute => async_compute_pool(),
            TaskPoolKind::Io => io_pool(),
        };
        #[cfg(not(target_arch = "wasm32"))]
        let task = pool.spawn(future);
        #[cfg(target_arch = "wasm32")]
        let task = pool.spawn_local(future);
        self.insert_key_hash(key_hash);
        self.in_flight.push_back((request, task));
        Ok(id)
    }
}

impl<T, K> ScopedTaskQueue<T, K> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(capacity: usize, poll_budget: std::num::NonZeroUsize) -> Self {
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
        self.last_polls = self.poll_budget.get().min(self.in_flight.len());
        for _ in 0..self.last_polls {
            let (request, mut task) = self.in_flight.pop_front().expect("one entry per poll");
            if request.generation != self.generation || request.token.is_cancelled() {
                request.token.cancel();
                self.remove_key_hash(request.key_hash);
                discard_entry((request, task));
                continue;
            }
            let Some(value) = block_on(poll_once(&mut task)) else {
                self.in_flight.push_back((request, task));
                continue;
            };
            if request.token.is_cancelled() {
                self.remove_key_hash(request.key_hash);
                discard_entry((request, value));
            } else {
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
        let mut drained = Vec::new();
        while drained.len() < max_results
            && let Some((request, value)) = self.ready.pop_front()
        {
            self.remove_key_hash(request.key_hash);
            if request.generation != self.generation || request.token.is_cancelled() {
                request.token.cancel();
                discard_entry((request, value));
                continue;
            }
            drained.push(CompletedTask {
                id: request.id,
                key: request.key,
                generation: request.generation,
                result: SyncCell::to_inner(value).map(TaskOutput::into_inner),
            });
        }
        drained
    }

    /// Cancels a request if the queue still owns its handle or result.
    pub fn cancel(&mut self, id: TaskId) -> bool {
        self.cancel_one(|request| request.id == id)
    }

    /// Cancels the current request for a key, including a buffered result.
    pub fn cancel_key(&mut self, key: &K) -> bool
    where
        K: Eq + Hash,
    {
        if self.key_hashes.is_empty() {
            return false;
        }
        let hash = self.hash_key(key);
        self.cancel_key_with_hash(key, hash)
    }

    fn hash_key(&self, key: &K) -> u64
    where
        K: Hash,
    {
        self.key_hasher.hash_one(key)
    }

    fn insert_key_hash(&mut self, hash: Option<u64>) {
        if let Some(hash) = hash {
            *self.key_hashes.entry(hash).or_insert(0) += 1;
        }
    }

    fn remove_key_hash(&mut self, hash: Option<u64>) {
        if let Some(hash) = hash
            && let Entry::Occupied(mut entry) = self.key_hashes.entry(hash)
        {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }

    fn cancel_key_with_hash(&mut self, key: &K, hash: u64) -> bool
    where
        K: Eq,
    {
        if !self.key_hashes.contains_key(&hash) {
            return false;
        }
        self.cancel_one(|request| {
            request.key_hash == Some(hash) && request.key.as_ref() == Some(key)
        })
    }

    fn cancel_one(&mut self, matches: impl Fn(&Request<K>) -> bool) -> bool {
        if let Some(index) = self
            .in_flight
            .iter()
            .position(|(request, _)| matches(request))
        {
            let (request, task) = self.in_flight.remove(index).expect("located entry");
            request.token.cancel();
            self.remove_key_hash(request.key_hash);
            discard_entry((request, task));
            return true;
        }
        if let Some(index) = self.ready.iter().position(|(request, _)| matches(request)) {
            let (request, output) = self.ready.remove(index).expect("located entry");
            request.token.cancel();
            self.remove_key_hash(request.key_hash);
            discard_entry((request, output));
            return true;
        }
        false
    }

    fn cancel_all(&mut self) {
        // Finish both queue updates and signal every token before releasing any result.
        let tasks = std::mem::take(&mut self.in_flight);
        let outputs = std::mem::take(&mut self.ready);
        self.key_hashes.clear();
        for (request, _) in &tasks {
            request.token.cancel();
        }
        for (request, _) in &outputs {
            request.token.cancel();
        }
        tasks.into_iter().for_each(discard_entry);
        outputs.into_iter().for_each(discard_entry);
    }

    /// Cancels all outstanding requests and returns the new generation.
    pub fn invalidate_scope(&mut self) -> u64 {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("task generations exhausted");
        self.cancel_all();
        self.generation
    }
}

impl<T, K> Drop for ScopedTaskQueue<T, K> {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

#[test]
fn bounded_rotation_and_combined_admission() {
    let mut q = ScopedTaskQueue::<()>::with_limits(3, std::num::NonZeroUsize::MIN);
    let ids: Vec<_> = (0..3)
        .map(|_| q.spawn_compute(|_| std::future::pending()).unwrap())
        .collect();
    assert!(q.drain_ready(0).is_empty());
    assert_eq!(q.backlog().last_polls, 0);
    for i in 1..=3 {
        assert!(q.drain_ready(1).is_empty());
        assert_eq!(q.backlog().last_polls, 1);
        assert_eq!(q.in_flight[0].0.id, ids[i % 3]);
    }
    let (r, _) = q.in_flight.pop_front().unwrap();
    q.ready
        .push_back((r, SyncCell::new(Ok(TaskOutput(Some(()))))));
    assert_eq!(
        q.spawn_io(|_| std::future::ready(())),
        Err(TaskCapacityError { capacity: 3 })
    );
}

#[test]
fn panicking_key_drop_cannot_interrupt_scope_invalidation() {
    #[derive(PartialEq, Eq, Hash)]
    struct Key(u8);
    impl Drop for Key {
        fn drop(&mut self) {
            assert_ne!(self.0, 0, "key destructor");
        }
    }
    for drop_queue in [false, true] {
        for ready_first in [false, true] {
            let mut queue = ScopedTaskQueue::<(), Key>::new();
            let mut tokens = Vec::new();
            for i in 0..4 {
                queue
                    .spawn_keyed(TaskPoolKind::AsyncCompute, Key(i), |token| {
                        tokens.push(token);
                        std::future::pending()
                    })
                    .unwrap();
                if (i % 2 == 0) == ready_first {
                    let (request, _) = queue.in_flight.pop_back().unwrap();
                    queue
                        .ready
                        .push_back((request, SyncCell::new(Ok(TaskOutput(Some(()))))));
                }
            }
            if drop_queue {
                drop(queue);
            } else {
                assert_eq!(queue.invalidate_scope(), 1);
                assert!(queue.is_empty());
                assert!(queue.drain_ready(4).is_empty());
            }
            assert!(tokens.iter().all(CancellationToken::is_cancelled));
        }
    }
}

#[test]
fn drain_skips_stale_generation_even_with_a_live_token() {
    let mut queue = ScopedTaskQueue::<()>::new();
    queue.spawn_compute(|_| std::future::pending()).unwrap();
    let (request, _) = queue.in_flight.pop_back().unwrap();
    queue
        .ready
        .push_back((request, SyncCell::new(Ok(TaskOutput(Some(()))))));
    queue.generation += 1;
    assert!(queue.drain_ready(1).is_empty());
}

#[test]
fn distinct_keyed_spawns_preserve_fifo_capacity_collisions_and_drop_isolation() {
    use std::hash::{Hash, Hasher};

    // 1,024 distinct keyed tasks maintain exact FIFO order and clean index bookkeeping.
    let mut queue = ScopedTaskQueue::<(), usize>::new();
    let ids: Vec<_> = (0..1024)
        .map(|key| {
            queue
                .spawn_keyed(TaskPoolKind::AsyncCompute, key, |_| std::future::pending())
                .unwrap()
        })
        .collect();
    assert_eq!(queue.in_flight_count(), 1024);
    assert_eq!(queue.key_hashes.values().sum::<usize>(), 1024);
    for (index, &expected_id) in ids.iter().enumerate() {
        assert_eq!(queue.in_flight[index].0.id, expected_id);
        assert_eq!(queue.in_flight[index].0.key, Some(index));
    }

    // Full-capacity replacement succeeds for an existing key and rejects a new key.
    let mut replaced_token = None;
    let first_id = queue.in_flight[0].0.id;
    let replacement = queue
        .spawn_keyed(TaskPoolKind::AsyncCompute, 0, |token| {
            replaced_token = Some(token);
            std::future::pending()
        })
        .unwrap();
    assert_ne!(replacement, first_id);
    assert_eq!(queue.in_flight_count(), 1024);
    assert_eq!(queue.in_flight.front().unwrap().0.key, Some(1));
    assert_eq!(queue.in_flight.back().unwrap().0.key, Some(0));
    assert_eq!(
        queue.spawn_keyed(TaskPoolKind::AsyncCompute, 9999, |_| {
            std::future::pending()
        }),
        Err(TaskCapacityError { capacity: 1024 })
    );
    assert_eq!(queue.key_hashes.values().sum::<usize>(), 1024);

    // Cancelling all keys empties the hash index cleanly.
    for key in 0..1024 {
        assert!(queue.cancel_key(&key));
    }
    assert!(queue.is_empty());
    assert!(queue.key_hashes.is_empty());

    // Hash-colliding keys coexist and cancel independently without losing siblings.
    #[derive(PartialEq, Eq, Debug)]
    struct CollidingKey(u8);
    impl Hash for CollidingKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            0u8.hash(state);
        }
    }
    let mut colliding = ScopedTaskQueue::<(), CollidingKey>::new();
    let mut token_a = None;
    let mut token_b = None;
    let a = colliding
        .spawn_keyed(TaskPoolKind::AsyncCompute, CollidingKey(1), |t| {
            token_a = Some(t);
            std::future::pending()
        })
        .unwrap();
    let b = colliding
        .spawn_keyed(TaskPoolKind::AsyncCompute, CollidingKey(2), |t| {
            token_b = Some(t);
            std::future::pending()
        })
        .unwrap();
    assert_eq!(colliding.in_flight_count(), 2);
    assert_eq!(colliding.key_hashes.len(), 1);
    assert_eq!(colliding.key_hashes.values().sum::<usize>(), 2);
    assert!(colliding.cancel_key(&CollidingKey(1)));
    assert!(token_a.unwrap().is_cancelled());
    assert!(!token_b.as_ref().unwrap().is_cancelled());
    assert_eq!(colliding.in_flight_count(), 1);
    assert_eq!(colliding.in_flight[0].0.id, b);
    assert!(!colliding.cancel(a));
    assert!(colliding.cancel_key(&CollidingKey(2)));
    assert!(token_b.unwrap().is_cancelled());
    assert!(colliding.key_hashes.is_empty());

    // Panicking Drop on K during duplicate-key replacement and cancel_key is isolated.
    struct PanicKey {
        id: u8,
        panic_on_drop: bool,
    }
    impl PartialEq for PanicKey {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for PanicKey {}
    impl Hash for PanicKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }
    impl Drop for PanicKey {
        fn drop(&mut self) {
            assert!(!self.panic_on_drop, "panicking key drop");
        }
    }
    let mut isolated = ScopedTaskQueue::<(), PanicKey>::new();
    let mut old_token = None;
    isolated
        .spawn_keyed(
            TaskPoolKind::AsyncCompute,
            PanicKey {
                id: 0,
                panic_on_drop: true,
            },
            |t| {
                old_token = Some(t);
                std::future::pending()
            },
        )
        .unwrap();
    let mut next_token = None;
    isolated
        .spawn_keyed(
            TaskPoolKind::AsyncCompute,
            PanicKey {
                id: 0,
                panic_on_drop: true,
            },
            |t| {
                next_token = Some(t);
                std::future::pending()
            },
        )
        .unwrap();
    assert!(old_token.unwrap().is_cancelled());
    assert!(!next_token.as_ref().unwrap().is_cancelled());
    assert_eq!(isolated.in_flight_count(), 1);
    assert!(isolated.cancel_key(&PanicKey {
        id: 0,
        panic_on_drop: false,
    }));
    assert!(next_token.unwrap().is_cancelled());
    assert!(isolated.is_empty());
    assert!(isolated.key_hashes.is_empty());
}
