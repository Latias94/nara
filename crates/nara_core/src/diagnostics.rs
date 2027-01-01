//! Opt-in crash reporting and bounded runtime history. Installing a hook is a host decision.
use std::{
    collections::VecDeque,
    fmt, panic,
    sync::{Arc, Mutex, PoisonError, TryLockError},
};

#[cfg(not(target_family = "wasm"))]
mod rolling;
#[cfg(not(target_family = "wasm"))]
pub use rolling::RollingFileLogSink;

const MESSAGE_BYTES: usize = 256;
const MAX_ENTRIES: usize = 4096;

/// FIFO history with fixed retention and a lifetime count of discarded items.
#[derive(Debug, Clone)]
pub struct BoundedHistory<T> {
    capacity: usize,
    items: VecDeque<T>,
    dropped: u64,
}

impl<T> BoundedHistory<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            items: VecDeque::with_capacity(capacity),
            dropped: 0,
        }
    }

    /// Returns the oldest eviction, or the incoming item when retention is disabled.
    pub fn push(&mut self, item: T) -> Option<T> {
        let evicted = if self.items.len() == self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            if self.capacity == 0 {
                return Some(item);
            }
            self.items.pop_front()
        } else {
            None
        };
        self.items.push_back(item);
        evicted
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
    /// Includes losses while retention is disabled.
    pub fn overwritten(&self) -> u64 {
        self.dropped
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator {
        self.items.iter()
    }
    /// Discards retained items without changing the loss count.
    pub fn clear(&mut self) {
        self.items.clear();
    }
}

fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit.min(text.len()))]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breadcrumb {
    pub seq: u64,
    pub elapsed_ms: u64,
    pub category: &'static str,
    pub message: String,
}

#[derive(Debug, Default)]
struct History {
    seq: u64,
    entries: VecDeque<Breadcrumb>,
}

#[derive(Debug)]
pub struct BreadcrumbRing {
    capacity: usize,
    history: Mutex<History>,
    #[cfg(not(target_family = "wasm"))]
    start: std::time::Instant,
}

impl Default for BreadcrumbRing {
    fn default() -> Self {
        Self::new(64)
    }
}

impl BreadcrumbRing {
    /// Zero disables recording. Capacity is capped at 4096 entries.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.min(MAX_ENTRIES);
        Self {
            capacity,
            history: Mutex::new(History {
                seq: 0,
                entries: VecDeque::with_capacity(capacity),
            }),
            #[cfg(not(target_family = "wasm"))]
            start: std::time::Instant::now(),
        }
    }

    /// Browser Wasm has no std monotonic clock. Use record_at for host timestamps there.
    pub fn record(&self, category: &'static str, message: impl AsRef<str>) {
        #[cfg(not(target_family = "wasm"))]
        let elapsed = self.start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        #[cfg(target_family = "wasm")]
        let elapsed = 0;
        self.record_at(elapsed, category, message);
    }

    pub fn record_at(&self, elapsed_ms: u64, category: &'static str, message: impl AsRef<str>) {
        if self.capacity == 0 {
            return;
        }
        let message = prefix(message.as_ref(), MESSAGE_BYTES).to_owned();
        let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        if history.entries.len() == self.capacity {
            history.entries.pop_front();
        }
        history.seq = history.seq.saturating_add(1);
        let seq = history.seq;
        history.entries.push_back(Breadcrumb {
            seq,
            elapsed_ms,
            category: prefix(category, 64),
            message,
        });
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<Breadcrumb> {
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .iter()
            .cloned()
            .collect()
    }

    // A panic may interrupt code already holding this lock.
    fn panic_snapshot(&self) -> Vec<Breadcrumb> {
        let history = match self.history.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Vec::new(),
        };
        history.entries.iter().cloned().collect()
    }

    /// Discard entries without resetting the sequence number.
    pub fn clear(&self) {
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicReport {
    pub thread: String,
    pub location: Option<String>,
    pub payload: String,
    pub breadcrumbs: Vec<Breadcrumb>,
}

impl PanicReport {
    #[must_use]
    pub fn capture(info: &panic::PanicHookInfo<'_>, ring: &BreadcrumbRing) -> Self {
        let thread = std::thread::current();
        Self {
            thread: prefix(thread.name().unwrap_or("<unnamed>"), 256).to_owned(),
            location: info
                .location()
                .map(|p| format!("{}:{}:{}", prefix(p.file(), 1024), p.line(), p.column())),
            payload: prefix(info.payload_as_str().unwrap_or("<non-string panic>"), 4096).to_owned(),
            breadcrumbs: ring.panic_snapshot(),
        }
    }
}

impl fmt::Display for PanicReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "panic on {:?} at {}",
            self.thread,
            self.location.as_deref().unwrap_or("<unknown>")
        )?;
        writeln!(f, "payload: {:?}", self.payload)?;
        for entry in &self.breadcrumbs {
            writeln!(
                f,
                "#{} +{}ms [{}] {:?}",
                entry.seq, entry.elapsed_ms, entry.category, entry.message
            )?;
        }
        Ok(())
    }
}

pub type PanicCallback = Arc<dyn Fn(&PanicReport) + Send + Sync>;

#[derive(Default)]
pub struct PanicHookOptions {
    pub callback: Option<PanicCallback>,
    /// Trusted directory. The latest report replaces crash.log, capped at 64 KiB.
    #[cfg(not(target_family = "wasm"))]
    pub directory: Option<std::path::PathBuf>,
}

/// Only the first installation takes effect. The previous hook runs after best-effort reporting.
/// Native callbacks run on a worker so an unwinding callback cannot double-panic the
/// reporting thread. Busy workers skip reports. Wasm callbacks and prior hooks run
/// inline and must never panic. Do not call this function from a panicking thread.
pub fn install_panic_hook(ring: Arc<BreadcrumbRing>, options: PanicHookOptions) {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(move || {
        #[cfg(not(target_family = "wasm"))]
        let worker = options.callback.and_then(callback_worker);
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            #[cfg(not(target_family = "wasm"))]
            if worker
                .as_ref()
                .is_some_and(|w| w.handle.thread().id() == std::thread::current().id())
            {
                previous(info);
                return;
            }
            let report = PanicReport::capture(info, &ring);
            #[cfg(not(target_family = "wasm"))]
            {
                if let Some(dir) = &options.directory {
                    let _ = rolling::write_crash(dir, &report);
                }
                if let Some(worker) = &worker {
                    worker.notify(report);
                }
            }
            #[cfg(target_family = "wasm")]
            if let Some(callback) = &options.callback {
                callback(&report);
            }
            previous(info);
        }));
    });
}

#[cfg(not(target_family = "wasm"))]
use std::sync::mpsc;

#[cfg(not(target_family = "wasm"))]
struct CallbackWorker {
    // The installed hook owns the sender. Removing it closes the channel without
    // waiting for user code that may itself need the panic-hook lock.
    tx: mpsc::SyncSender<(PanicReport, mpsc::Sender<()>)>,
    handle: std::thread::JoinHandle<()>,
    busy: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(not(target_family = "wasm"))]
impl CallbackWorker {
    fn notify(&self, report: PanicReport) {
        use std::sync::atomic::Ordering;
        // A timed-out callback is still running. Do not queue a stale second
        // report or make a second panicking thread wait for the same callback.
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let (done, wait) = mpsc::channel();
        if self.tx.try_send((report, done)).is_ok() {
            // Never wait indefinitely on an application lock held by the panicking thread.
            let _ = wait.recv_timeout(std::time::Duration::from_millis(250));
        } else {
            self.busy.store(false, Ordering::Release);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn callback_worker(callback: PanicCallback) -> Option<CallbackWorker> {
    let (tx, rx) = mpsc::sync_channel::<(PanicReport, mpsc::Sender<()>)>(1);
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let active = busy.clone();
    let worker = std::thread::Builder::new()
        .name("nara-crash-report".into())
        .spawn(move || {
            while let Ok((report, done)) = rx.recv() {
                let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| callback(&report)));
                active.store(false, std::sync::atomic::Ordering::Release);
                let _ = done.send(());
            }
        })
        .ok()?;
    Some(CallbackWorker {
        handle: worker,
        tx,
        busy,
    })
}

#[cfg(test)]
mod tests;
