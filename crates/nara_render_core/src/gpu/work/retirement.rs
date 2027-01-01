#[cfg(not(target_arch = "wasm32"))]
use super::lock;

#[cfg(not(target_arch = "wasm32"))]
mod native_retirement {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{Arc, Condvar, Mutex, mpsc},
    };

    type Retirement = Box<dyn FnOnce() + Send>;

    const MAX_PENDING_RETIREMENTS: usize = 256;

    #[derive(Default)]
    struct Queue {
        pending: Mutex<Vec<Retirement>>,
        capacity: Condvar,
    }

    #[derive(Clone)]
    struct RetirementWorker {
        queue: Arc<Queue>,
        wake: mpsc::SyncSender<()>,
        thread: std::thread::ThreadId,
    }

    impl RetirementWorker {
        fn start() -> Option<Self> {
            let (wake, receiver) = mpsc::sync_channel(1);
            let queue = Arc::new(Queue::default());
            let consumer = queue.clone();
            let handle = std::thread::Builder::new()
                .name("nara-gpu-retirement".into())
                .spawn(move || {
                    let mut batch = Vec::new();
                    for () in receiver {
                        std::mem::swap(&mut batch, &mut *super::lock(&consumer.pending));
                        consumer.capacity.notify_all();
                        batch.drain(..).for_each(run);
                    }
                })
                .ok()?;
            Some(Self {
                queue,
                wake,
                thread: handle.thread().id(),
            })
        }

        // Destructors may enqueue additional drops. Never wait for our own drain.
        fn submit(&self, job: Retirement) -> bool {
            let mut pending = super::lock(&self.queue.pending);
            while pending.len() >= MAX_PENDING_RETIREMENTS
                && std::thread::current().id() != self.thread
            {
                pending = self
                    .queue
                    .capacity
                    .wait(pending)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            pending.push(job);
            if matches!(
                self.wake.try_send(()),
                Err(mpsc::TrySendError::Disconnected(()))
            ) {
                let batch = std::mem::take(&mut *pending);
                drop(pending);
                self.queue.capacity.notify_all();
                batch.into_iter().for_each(run);
                return false;
            }
            true
        }
    }

    #[test]
    fn full_queue_blocks_external_but_allows_recursive_retirement() {
        use std::time::Duration;
        let worker = RetirementWorker::start().unwrap();
        let inner = worker.clone();
        let (start, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (done, rx) = mpsc::channel();
        worker.submit(Box::new(move || {
            start.send(()).unwrap();
            gate.recv().unwrap();
            inner.submit(Box::new(move || done.send(()).unwrap()));
        }));
        started.recv().unwrap();
        for _ in 0..MAX_PENDING_RETIREMENTS {
            worker.submit(Box::new(|| {}));
        }
        let (accepted, wait) = mpsc::channel();
        let external = std::thread::spawn(move || {
            worker.submit(Box::new(|| {}));
            accepted.send(()).unwrap()
        });
        assert!(wait.recv_timeout(Duration::from_millis(30)).is_err());
        release.send(()).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        external.join().unwrap();
    }

    #[test]
    fn burst_coalesces_and_drains_after_sender_shutdown() {
        use std::time::Duration;
        let worker = RetirementWorker::start().unwrap();
        let (release, gate) = mpsc::channel();
        let (done, results) = mpsc::channel();
        worker.submit(Box::new(move || {
            gate.recv_timeout(Duration::from_secs(10)).unwrap()
        }));
        let caller = std::thread::current().id();
        for i in 0..256 {
            let done = done.clone();
            worker.submit(Box::new(move || {
                done.send((i, std::thread::current().id())).unwrap()
            }));
        }
        drop(done);
        drop(worker);
        assert!(results.try_recv().is_err());
        release.send(()).unwrap();
        for i in 0..256 {
            let (index, thread) = results.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(index, i);
            assert_ne!(thread, caller);
        }
    }

    fn run(retire: Retirement) {
        if catch_unwind(AssertUnwindSafe(retire)).is_err() {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "GPU resource retirement panicked");
        }
    }

    #[test]
    fn unwind_notifies_completion_and_worker_runs_the_next_job() {
        use std::time::Duration;

        struct Completion(mpsc::Sender<bool>);
        impl Drop for Completion {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::panicking());
            }
        }

        let worker = RetirementWorker::start().unwrap();
        let (sender, receiver) = mpsc::channel();
        let first = Completion(sender.clone());
        let second = Completion(sender);
        let jobs: [Retirement; 2] = [
            Box::new(move || {
                let _completion = first;
                panic!("surface drop");
            }),
            Box::new(move || drop(second)),
        ];
        for job in jobs {
            worker.submit(job);
        }
        for expected in [true, false] {
            assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(expected));
        }
    }

    pub(super) fn enqueue(retire: impl FnOnce() + Send + 'static) {
        static WORKER: Mutex<Option<RetirementWorker>> = Mutex::new(None);
        dispatch(&WORKER, RetirementWorker::start, Box::new(retire));
    }

    fn dispatch(
        slot: &Mutex<Option<RetirementWorker>>,
        start: impl FnOnce() -> Option<RetirementWorker>,
        job: Retirement,
    ) {
        // Do not hold the registry while waiting for capacity or running a fallback.
        let worker = {
            let mut current = super::lock(slot);
            if current.is_none() {
                *current = start();
            }
            current.clone()
        };
        let Some(worker) = worker else {
            return run(job);
        };
        if !worker.submit(job) {
            let mut current = super::lock(slot);
            if current
                .as_ref()
                .is_some_and(|w| Arc::ptr_eq(&w.queue, &worker.queue))
            {
                *current = None;
            }
        }
    }

    #[test]
    fn retries_after_spawn_failure_and_disconnect() {
        let slot = Mutex::new(None);
        dispatch(&slot, || None, Box::new(|| {}));
        assert!(super::lock(&slot).is_none());
        let (wake, rx) = mpsc::sync_channel(1);
        drop(rx);
        dispatch(
            &slot,
            || {
                Some(RetirementWorker {
                    queue: Arc::default(),
                    wake,
                    thread: std::thread::current().id(),
                })
            },
            Box::new(|| {}),
        );
        let (tx, rx) = mpsc::channel();
        dispatch(
            &slot,
            RetirementWorker::start,
            Box::new(move || tx.send(std::thread::current().id()).unwrap()),
        );
        assert_ne!(rx.recv().unwrap(), std::thread::current().id());
    }
}

/// Drops `resource` on the shared native retirement worker thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn retire_on_worker(resource: impl Send + 'static) {
    native_retirement::enqueue(move || drop(resource));
}

/// Executes a retirement closure on the shared native retirement worker thread.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn retire_on_worker_with(retire: impl FnOnce() + Send + 'static) {
    native_retirement::enqueue(retire);
}

#[cfg(all(target_arch = "wasm32", feature = "wasm-retire"))]
pub(in crate::gpu) fn retire_on_worker<T: 'static>(resource: T) {
    wasm_bindgen_futures::spawn_local(async move { drop(resource) });
}

#[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
pub(in crate::gpu) fn retire_on_worker<T: 'static>(resource: T) {
    browser_retirement::defer(resource);
}

// Non-async-retire Wasm hosts use synchronous owner boundaries. Drain at the outermost boundary
// exit, including close and device loss, and immediately when a lease outlives every boundary.
// Ingress callbacks only deliver events. GPU resources are dropped outside owner locks.
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
pub(super) mod browser_retirement {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static OWNERS: Cell<usize> = const { Cell::new(0) };
        static RETIRED: RefCell<Vec<Box<dyn std::any::Any>>> = const { RefCell::new(Vec::new()) };
    }

    pub(in crate::gpu::work) fn enter() {
        OWNERS.set(OWNERS.get() + 1);
    }

    pub(in crate::gpu::work) fn leave() {
        OWNERS.set(OWNERS.get() - 1);
        if OWNERS.get() == 0 {
            drop(RETIRED.with_borrow_mut(std::mem::take));
        }
    }

    pub(in crate::gpu::work) fn defer<T: 'static>(resource: T) {
        if OWNERS.get() == 0 {
            drop(resource);
        } else {
            RETIRED.with_borrow_mut(|retired| retired.push(Box::new(resource)));
        }
    }
}
