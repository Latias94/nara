#[cfg(feature = "gpu-resource-stats")]
use std::cell::RefCell;

pub use nara_render_settings::WgpuNativeWorkStats;

/// Combine independent encoder observations, including direct upload accounting.
#[cfg(any(not(target_family = "wasm"), feature = "gpu-resource-stats"))]
pub fn merge_work_stats(dst: &mut WgpuNativeWorkStats, src: WgpuNativeWorkStats) {
    macro_rules! add {
        ($($field:ident),+ $(,)?) => {
            $(dst.$field = dst.$field.saturating_add(src.$field);)+
        };
    }
    add!(
        pass_allocation_bytes,
        created_buffer_calls,
        created_texture_calls,
        created_geometry_bind_group_calls,
        created_post_process_bind_group_calls,
        created_other_bind_group_calls,
        created_pipeline_calls,
        issued_buffer_write_calls,
        issued_texture_write_calls,
        total_uploaded_bytes,
        static_morph_uploaded_bytes,
        draw_data_uploaded_bytes,
        dirty_draw_slots
    );
}

/// Scoped tasks may run on the calling thread. Always restore its previous observer.
#[cfg(not(target_family = "wasm"))]
pub fn record_with_work_scope<T>(
    _device: &wgpu::Device,
    f: impl FnOnce() -> T,
) -> (T, WgpuNativeWorkStats) {
    #[cfg(feature = "gpu-resource-stats")]
    let scope = FrameWorkScope::begin(_device);
    let result = f();
    #[cfg(feature = "gpu-resource-stats")]
    {
        let mut stats = WgpuNativeWorkStats::default();
        scope.collect(&mut stats);
        (result, stats)
    }
    #[cfg(not(feature = "gpu-resource-stats"))]
    (result, WgpuNativeWorkStats::default())
}

#[cfg(all(test, feature = "gpu-resource-stats", not(target_family = "wasm")))]
#[test]
fn worker_scopes_restore_parent_and_merge_once() {
    let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
        label: Some("nara_test_work"),
        ..Default::default()
    });
    let ((), stats) = record_with_work_scope(&device, || {
        observe_bind_group(&device, BindGroupKind::Geometry);
        let workers = nara_app::tasks::compute_pool().scope(|scope| {
            for size in [4, 8] {
                let device = &device;
                scope.spawn(async move {
                    record_with_work_scope(device, || {
                        observe_bind_group(device, BindGroupKind::PostProcess);
                        observe_work(device, |work| {
                            work.record_upload(size);
                            work.dirty_draw_slots += 1;
                        });
                    })
                    .1
                });
            }
        });
        for worker in workers {
            observe_work(&device, |parent| merge_work_stats(parent, worker));
        }
        observe_bind_group(&device, BindGroupKind::Other);
    });
    assert_eq!(stats.total_bind_group_calls(), 4);
    assert_eq!(stats.created_post_process_bind_group_calls, 2);
    assert_eq!(stats.total_uploaded_bytes, 12);
    assert_eq!(stats.dirty_draw_slots, 2);
}

/// The renderer budget charged for a bind group allocation.
#[derive(Clone, Copy, Debug, Default)]
pub enum BindGroupKind {
    Geometry,
    PostProcess,
    #[default]
    Other,
}

// Shared descriptor helpers take a device and are used by passes in several crates. Attribute
// their calls to the active render submission on its recording thread, including cache misses.
#[cfg(feature = "gpu-resource-stats")]
thread_local! {
    static FRAME_WORK: RefCell<Option<ObservedWork>> = const { RefCell::new(None) };
}

#[cfg(feature = "gpu-resource-stats")]
struct ObservedWork {
    device: wgpu::Device,
    stats: WgpuNativeWorkStats,
    next_kind: BindGroupKind,
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) struct FrameWorkScope(Option<ObservedWork>);

#[cfg(feature = "gpu-resource-stats")]
impl FrameWorkScope {
    pub(super) fn begin(device: &wgpu::Device) -> Self {
        Self(FRAME_WORK.replace(Some(ObservedWork {
            device: device.clone(),
            stats: WgpuNativeWorkStats::default(),
            next_kind: BindGroupKind::Other,
        })))
    }

    pub(super) fn collect(self, work: &mut WgpuNativeWorkStats) {
        let observed = FRAME_WORK.with_borrow(|active| active.as_ref().unwrap().stats);
        merge_work_stats(work, observed);
    }
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) fn classify_next_bind_group(device: &wgpu::Device, kind: BindGroupKind) {
    FRAME_WORK.with_borrow_mut(|active| {
        if let Some(active) = active.as_mut().filter(|active| &active.device == device) {
            active.next_kind = kind;
        }
    });
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) fn next_bind_group(device: &wgpu::Device) -> BindGroupKind {
    FRAME_WORK.with_borrow_mut(|active| {
        active
            .as_mut()
            .filter(|active| &active.device == device)
            .map_or(BindGroupKind::Other, |active| {
                std::mem::take(&mut active.next_kind)
            })
    })
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) fn observe_bind_group(device: &wgpu::Device, kind: BindGroupKind) {
    observe_work(device, |work| match kind {
        BindGroupKind::Geometry => work.created_geometry_bind_group_calls += 1,
        BindGroupKind::PostProcess => work.created_post_process_bind_group_calls += 1,
        BindGroupKind::Other => work.created_other_bind_group_calls += 1,
    });
}

#[cfg(feature = "gpu-resource-stats")]
impl Drop for FrameWorkScope {
    fn drop(&mut self) {
        FRAME_WORK.replace(self.0.take());
    }
}

#[cfg(feature = "gpu-resource-stats")]
pub(super) fn observe_work(device: &wgpu::Device, record: impl FnOnce(&mut WgpuNativeWorkStats)) {
    FRAME_WORK.with_borrow_mut(|active| {
        if let Some(active) = active.as_mut().filter(|active| &active.device == device) {
            record(&mut active.stats);
        }
    });
}

#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(super) fn classify_next_bind_group(_: &wgpu::Device, _: BindGroupKind) {}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(super) fn next_bind_group(_: &wgpu::Device) -> BindGroupKind {
    BindGroupKind::Other
}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(super) fn observe_bind_group(_: &wgpu::Device, _: BindGroupKind) {}
#[cfg(not(feature = "gpu-resource-stats"))]
#[inline(always)]
pub(super) fn observe_work(_: &wgpu::Device, _: impl FnOnce(&mut WgpuNativeWorkStats)) {}

/// Logs a GPU resource allocation when `NARA_TRACE_GPU_ALLOCS=1` is set on native builds
/// with `gpu-resource-stats`. Compiles to a no-op otherwise.
#[inline]
pub fn trace_gpu_alloc(kind: &str, label: Option<&str>, detail: std::fmt::Arguments<'_>) {
    #[cfg(all(feature = "gpu-resource-stats", not(target_family = "wasm")))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ENABLED
            .get_or_init(|| std::env::var_os("NARA_TRACE_GPU_ALLOCS").is_some_and(|v| v == "1"))
        {
            eprintln!(
                "[nara_gpu_alloc] kind={kind} label={} {detail}",
                label.unwrap_or("<unnamed>")
            );
        }
    }
    #[cfg(not(all(feature = "gpu-resource-stats", not(target_family = "wasm"))))]
    let _ = (kind, label, detail);
}

/// Creates a compute pipeline and records the call during a Nara render submission.
pub fn create_compute_pipeline(
    device: &wgpu::Device,
    descriptor: &wgpu::ComputePipelineDescriptor<'_>,
) -> wgpu::ComputePipeline {
    observe_work(device, |work| work.created_pipeline_calls += 1);
    device.create_compute_pipeline(descriptor)
}
use std::{
    collections::{BTreeMap, HashSet},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};

use std::sync::atomic::AtomicUsize;

use super::WgpuRenderError;
use crate::RenderTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpuEpoch(NonZeroU64);

impl GpuEpoch {
    pub(super) fn next() -> Result<Self, WgpuRenderError> {
        static LATEST: AtomicU64 = AtomicU64::new(0);
        LATEST
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()
            .and_then(|previous| NonZeroU64::new(previous + 1))
            .map(Self)
            .ok_or(WgpuRenderError::Capacity("GPU epochs"))
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    pub const fn nonzero(self) -> NonZeroU64 {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DeviceLifecycleState {
    #[default]
    Starting,
    Live(GpuEpoch),
    Lost(GpuEpoch),
    Retiring(GpuEpoch),
    Closed,
}

/// Owner-side device request and recovery state. Request identities are also the resulting epochs.
#[derive(Default)]
pub struct DeviceLifecycle {
    state: DeviceLifecycleState,
    request: Option<GpuEpoch>,
}

impl DeviceLifecycle {
    pub const fn state(&self) -> DeviceLifecycleState {
        self.state
    }

    pub fn begin_request(&mut self) -> Result<GpuEpoch, WgpuRenderError> {
        if self.state != DeviceLifecycleState::Starting || self.request.is_some() {
            return Err(WgpuRenderError::DeviceUnavailable);
        }
        let epoch = GpuEpoch::next()?;
        self.request = Some(epoch);
        Ok(epoch)
    }

    pub fn pending_request(&self) -> Option<GpuEpoch> {
        self.request
    }

    /// Release only this request. Late callbacks cannot cancel its successor.
    pub fn cancel_request(&mut self, epoch: GpuEpoch) -> bool {
        if self.request != Some(epoch) {
            return false;
        }
        self.request = None;
        true
    }

    pub fn install(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Starting || self.request != Some(epoch) {
            return false;
        }
        self.request = None;
        self.state = DeviceLifecycleState::Live(epoch);
        true
    }

    pub fn lose(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Live(epoch) {
            return false;
        }
        self.state = DeviceLifecycleState::Lost(epoch);
        true
    }

    pub fn retire(&mut self, epoch: GpuEpoch) -> bool {
        if !matches!(self.state, DeviceLifecycleState::Live(current) | DeviceLifecycleState::Lost(current) if current == epoch)
        {
            return false;
        }
        self.state = DeviceLifecycleState::Retiring(epoch);
        true
    }

    pub fn restart(&mut self, epoch: GpuEpoch) -> bool {
        if self.state != DeviceLifecycleState::Retiring(epoch) {
            return false;
        }
        self.state = DeviceLifecycleState::Starting;
        true
    }

    pub fn close(&mut self) {
        self.request = None;
        self.state = DeviceLifecycleState::Closed;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubmissionTicket {
    pub epoch: GpuEpoch,
    pub serial: u64,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuWorkStatus {
    Pending,
    Complete,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Default)]
struct Settlement(Arc<AtomicU8>);

impl Settlement {
    fn status(&self) -> GpuWorkStatus {
        match self.0.load(Ordering::Acquire) {
            0 => GpuWorkStatus::Pending,
            1 => GpuWorkStatus::Complete,
            2 => GpuWorkStatus::Failed,
            _ => GpuWorkStatus::Cancelled,
        }
    }

    fn settle(&self, status: GpuWorkStatus) {
        let _ = self
            .0
            .compare_exchange(0, status as u8, Ordering::Release, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct GpuSubmission {
    clock: Arc<SubmissionClock>,
    ticket: SubmissionTicket,
    result: Settlement,
}

#[derive(Debug)]
struct SubmissionClock {
    submitted: nara_app::Instant,
    last_poll_ns: AtomicU64,
    unqualified: AtomicBool,
    elapsed: std::sync::OnceLock<std::time::Duration>,
}
impl SubmissionClock {
    fn observe(&self, elapsed: std::time::Duration) {
        // Native wgpu may deliver work-done only inside poll/submit. Require
        // continuous servicing within four host polling intervals. Browser
        // callbacks are dispatched by the WebGPU promise queue instead.
        let now = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        let prior = self.last_poll_ns.fetch_max(now, Ordering::Relaxed);
        if !cfg!(target_family = "wasm") && now.saturating_sub(prior) > 8_000_000 {
            self.unqualified.store(true, Ordering::Release);
        }
    }
}
impl GpuSubmission {
    pub(super) fn mark_completed(&self) {
        let elapsed = self.clock.submitted.elapsed();
        self.clock.observe(elapsed);
        let _ = self.clock.elapsed.set(elapsed);
    }
    /// Queue latency to the work-done callback, including scheduling and poll latency.
    pub fn completion_latency(&self) -> Option<std::time::Duration> {
        if self.status() != GpuWorkStatus::Complete {
            return None;
        }
        let latency = self.clock.elapsed.get().copied()?;
        (!self.clock.unqualified.load(Ordering::Acquire)).then_some(latency)
    }
    pub const fn ticket(&self) -> SubmissionTicket {
        self.ticket
    }

    pub fn status(&self) -> GpuWorkStatus {
        self.result.status()
    }
}

/// Map result of an operation associated with a logical submission. Read the buffer on the owner.
#[derive(Debug)]
pub struct GpuMap {
    ticket: SubmissionTicket,
    result: Settlement,
    unavailable: Arc<AtomicBool>,
}

impl GpuMap {
    pub const fn ticket(&self) -> SubmissionTicket {
        self.ticket
    }

    pub fn status(&self, current: GpuEpoch) -> GpuWorkStatus {
        if self.ticket().epoch != current || self.unavailable.load(Ordering::Acquire) {
            return GpuWorkStatus::Cancelled;
        }
        self.result.status()
    }
}

pub(super) enum GpuEvent {
    #[cfg(test)]
    Wake,
    #[cfg(any(test, not(target_arch = "wasm32")))]
    Verified(SubmissionTicket),
    #[cfg(any(test, target_arch = "wasm32"))]
    QueueDrained(SubmissionTicket),
    Mapped {
        epoch: GpuEpoch,
        map: u64,
        ok: bool,
    },
    #[cfg(target_arch = "wasm32")]
    VerifyWeb {
        ticket: SubmissionTicket,
        ok: bool,
    },
}

type WakeHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Inbox {
    events: Vec<GpuEvent>,
    error: Option<(u64, String)>,
    wake: Option<WakeHook>,
    target_redraws: HashSet<RenderTarget>,
}

#[derive(Default)]
pub(super) struct CallbackIngress {
    pub(super) unavailable: Arc<AtomicBool>,
    lost: AtomicBool,
    inbox: Mutex<Inbox>,
    retired: Mutex<DeferredRetirement>,
    redraw: AtomicBool,
}

type RetiredResource = Box<dyn Send + Sync>;

#[derive(Default)]
struct DeferredRetirement {
    #[cfg(not(all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
    closed: bool,
    resources: Vec<RetiredResource>,
}

struct RedrawWake(std::sync::Weak<CallbackIngress>);

impl std::task::Wake for RedrawWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(ingress) = self.0.upgrade()
            && !ingress.unavailable.load(Ordering::Acquire)
            && !ingress.redraw.swap(true, Ordering::AcqRel)
        {
            let wake = lock(&ingress.inbox).wake.clone();
            if let Some(wake) = wake {
                wake();
            }
        }
    }
}

/// Wakes the host to redraw targets waiting on asynchronous pipeline validation.
#[cfg(any(test, target_family = "wasm"))]
#[derive(Default)]
pub struct ValidationRedraw(Arc<Mutex<HashSet<RenderTarget>>>);

#[cfg(any(test, target_family = "wasm"))]
impl ValidationRedraw {
    /// Records `target` to be redrawn when the validation future completes.
    pub fn insert(&self, target: RenderTarget) {
        lock(&self.0).insert(target);
    }

    /// Returns a waker that schedules recorded targets on `hub`.
    pub fn waker(&self, hub: &GpuCallbackHub) -> std::task::Waker {
        std::task::Waker::from(Arc::new(ValidationWake {
            ingress: Arc::downgrade(&hub.ingress),
            targets: Arc::downgrade(&self.0),
        }))
    }
}

#[cfg(any(test, target_family = "wasm"))]
struct ValidationWake {
    ingress: std::sync::Weak<CallbackIngress>,
    targets: std::sync::Weak<Mutex<HashSet<RenderTarget>>>,
}

#[cfg(any(test, target_family = "wasm"))]
impl std::task::Wake for ValidationWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let (Some(ingress), Some(targets)) = (self.ingress.upgrade(), self.targets.upgrade())
        else {
            return;
        };
        let wake = {
            let mut inbox = lock(&ingress.inbox);
            if ingress.unavailable.load(Ordering::Acquire) {
                return;
            }
            let was_empty = inbox.target_redraws.is_empty();
            inbox.target_redraws.extend(lock(&targets).iter().copied());
            (was_empty && !inbox.target_redraws.is_empty())
                .then(|| inbox.wake.clone())
                .flatten()
        };
        if let Some(wake) = wake {
            wake();
        }
    }
}

impl CallbackIngress {
    pub(super) fn device_lost(&self) {
        let wake = {
            let mut inbox = lock(&self.inbox);
            if self.unavailable.swap(true, Ordering::AcqRel) {
                return;
            }
            self.lost.store(true, Ordering::Release);
            inbox.events.clear();
            inbox.wake.clone()
        };
        if let Some(wake) = wake {
            wake();
        }
    }

    pub(super) fn uncaptured_error(&self, error: wgpu::Error) {
        self.record_error(error.to_string());
    }

    pub(super) fn record_error(&self, error: String) {
        let wake = {
            let mut inbox = lock(&self.inbox);
            if self.unavailable.load(Ordering::Acquire) {
                return;
            }
            let serial = inbox
                .error
                .as_ref()
                .map_or(1, |(serial, _)| serial.wrapping_add(1));
            inbox.error = Some((serial, error));
            inbox.wake.clone()
        };
        if let Some(wake) = wake {
            wake();
        }
    }

    pub(super) fn enqueue(&self, event: GpuEvent) {
        let wake = {
            let mut inbox = lock(&self.inbox);
            if self.unavailable.load(Ordering::Acquire) {
                return;
            }
            inbox.events.push(event);
            inbox.wake.clone()
        };
        if let Some(wake) = wake {
            wake();
        }
    }

    #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
    pub(super) fn retire_resource(&self, resource: RetiredResource) {
        retire_on_worker(resource);
    }

    #[cfg(not(all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
    pub(super) fn retire_resource(&self, resource: RetiredResource) {
        let mut retired = lock(&self.retired);
        if retired.closed {
            drop(retired);
            retire_on_worker(resource);
        } else {
            retired.resources.push(resource);
        }
    }

    fn take_retired(&self, close: bool) -> Vec<RetiredResource> {
        let mut retired = lock(&self.retired);
        #[cfg(not(all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
        {
            retired.closed |= close;
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        let _ = close;
        std::mem::take(&mut retired.resources)
    }
}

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
pub(super) fn retire_on_worker<T: 'static>(resource: T) {
    wasm_bindgen_futures::spawn_local(async move { drop(resource) });
}

#[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
pub(super) fn retire_on_worker<T: 'static>(resource: T) {
    browser_retirement::defer(resource);
}

// Non-async-retire Wasm hosts use synchronous owner boundaries. Drain at the outermost boundary
// exit, including close and device loss, and immediately when a lease outlives every boundary.
// Ingress callbacks only deliver events. GPU resources are dropped outside owner locks.
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
mod browser_retirement {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static OWNERS: Cell<usize> = const { Cell::new(0) };
        static RETIRED: RefCell<Vec<Box<dyn std::any::Any>>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn enter() {
        OWNERS.set(OWNERS.get() + 1);
    }

    pub(super) fn leave() {
        OWNERS.set(OWNERS.get() - 1);
        if OWNERS.get() == 0 {
            drop(RETIRED.with_borrow_mut(std::mem::take));
        }
    }

    pub(super) fn defer<T: 'static>(resource: T) {
        if OWNERS.get() == 0 {
            drop(resource);
        } else {
            RETIRED.with_borrow_mut(|retired| retired.push(Box::new(resource)));
        }
    }
}

struct PendingSubmission {
    #[cfg(not(target_family = "wasm"))]
    clock: Arc<SubmissionClock>,
    result: Settlement,
    verified: bool,
    failed: bool,
    pending_maps: usize,
    retained: Vec<Box<dyn Send + Sync>>,
    #[cfg(target_arch = "wasm32")]
    proof: Option<wgpu::Buffer>,
}

struct PendingMap {
    submission: GpuSubmission,
    result: Settlement,
    mapped: Option<bool>,
    gates_submission: bool,
}

#[derive(Default)]
struct PendingWork {
    serial: u64,
    map_serial: u64,
    completed_through: u64,
    submissions: BTreeMap<u64, PendingSubmission>,
    maps: BTreeMap<u64, PendingMap>,
}

impl PendingWork {
    fn cancel(&mut self) {
        let submissions = std::mem::take(&mut self.submissions);
        for submission in submissions.values() {
            submission.result.settle(GpuWorkStatus::Cancelled);
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        if !submissions.is_empty() {
            retire_on_worker(submissions);
        }
        for (_, map) in std::mem::take(&mut self.maps) {
            map.result.settle(GpuWorkStatus::Cancelled);
        }
    }
}

/// One callback ingress and logical work ledger for an owned or borrowed WGPU device epoch.
pub struct GpuCallbackHub {
    epoch: GpuEpoch,
    owner_active: AtomicBool,
    pub(super) ingress: Arc<CallbackIngress>,
    work: Mutex<PendingWork>,
    surface_images: Arc<AtomicUsize>,
}

impl GpuCallbackHub {
    /// Creates a new callback hub for a GPU epoch.
    pub fn new(epoch: GpuEpoch) -> Self {
        Self {
            epoch,
            owner_active: AtomicBool::new(false),
            ingress: Arc::default(),
            work: Mutex::default(),
            surface_images: Arc::default(),
        }
    }

    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    /// Installs a non-reentrant wake signal. It can run on a WGPU callback stack.
    /// Only enqueue an event or signal a notifier here. Schedule all GPU and application work
    /// after the callback returns. The hook and its captures must also be safe to drop there.
    pub fn set_wake_hook(&self, wake: Option<WakeHook>) {
        let previous = std::mem::replace(&mut lock(&self.ingress.inbox).wake, wake);
        drop(previous);
    }

    /// A coalesced request to redraw the latest frame through the host's wake hook.
    pub fn redraw_waker(&self) -> Option<std::task::Waker> {
        lock(&self.ingress.inbox).wake.as_ref()?;
        Some(std::task::Waker::from(Arc::new(RedrawWake(
            Arc::downgrade(&self.ingress),
        ))))
    }

    /// Acknowledges a redraw request at the host's presentation boundary.
    pub fn take_redraw_request(&self) -> bool {
        let (all, targets) = self.take_redraws();
        all || !targets.is_empty()
    }

    /// Takes and clears the global and per-target redraw flags.
    pub fn take_redraws(&self) -> (bool, HashSet<RenderTarget>) {
        let all = self.ingress.redraw.swap(false, Ordering::AcqRel);
        let targets = std::mem::take(&mut lock(&self.ingress.inbox).target_redraws);
        (all, targets)
    }

    pub fn is_lost(&self) -> bool {
        self.ingress.lost.load(Ordering::Acquire)
    }

    pub(super) fn check_live(&self) -> Result<(), WgpuRenderError> {
        if self.is_lost() {
            Err(WgpuRenderError::DeviceLost)
        } else if self.ingress.unavailable.load(Ordering::Acquire) {
            Err(WgpuRenderError::DeviceUnavailable)
        } else {
            Ok(())
        }
    }

    pub(super) fn observe_error(&self, cursor: &mut u64) -> Option<String> {
        let inbox = lock(&self.ingress.inbox);
        let (serial, error) = inbox.error.as_ref()?;
        (*serial != *cursor).then(|| {
            *cursor = *serial;
            error.clone()
        })
    }

    /// Acquires the exclusive owner boundary for this hub.
    pub fn owner(&self) -> Result<GpuBoundary<'_>, WgpuRenderError> {
        if self.owner_active.swap(true, Ordering::AcqRel) {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        browser_retirement::enter();
        Ok(GpuBoundary(self))
    }

    pub fn has_pending_work(&self) -> bool {
        let work = lock(&self.work);
        !work.submissions.is_empty() || !work.maps.is_empty()
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub(super) fn work_counts(&self) -> (usize, usize, u64) {
        let work = lock(&self.work);
        (
            work.submissions.len(),
            work.maps.len(),
            work.completed_through,
        )
    }
    /// Returns the highest completed submission serial observed by this hub.
    pub fn completed_serial(&self) -> u64 {
        lock(&self.work).completed_through
    }

    pub(super) fn check_submission_capacity(&self) -> Result<(), WgpuRenderError> {
        if lock(&self.work).submissions.len() >= 256 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }
}

impl Drop for GpuCallbackHub {
    fn drop(&mut self) {
        self.ingress.unavailable.store(true, Ordering::Release);
        self.work
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
        let retired = self.ingress.take_retired(true);
        if !retired.is_empty() {
            retire_on_worker(retired);
        }
    }
}

/// Exclusive GPU owner boundary. Callbacks can deliver events while a boundary is active.
pub struct GpuBoundary<'hub>(&'hub GpuCallbackHub);

impl GpuBoundary<'_> {
    pub(super) fn belongs_to(&self, hub: &GpuCallbackHub) -> bool {
        std::ptr::eq(self.0, hub)
    }

    /// Checks that the owning epoch has neither been lost nor closed.
    pub fn check_live(&self) -> Result<(), WgpuRenderError> {
        self.0.check_live()
    }

    pub(super) fn reserve_submission(
        &self,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<GpuSubmission, WgpuRenderError> {
        self.check_live()?;
        let mut work = lock(&self.0.work);
        if work.submissions.len() >= 256 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        work.serial = next_serial(work.serial)?;
        let serial = work.serial;
        let result = Settlement::default();
        let clock = Arc::new(SubmissionClock {
            submitted: nara_app::Instant::now(),
            last_poll_ns: AtomicU64::new(0),
            // Include preceding upload and compute work, even when it was
            // submitted outside the presentation host.
            unqualified: AtomicBool::new(!work.submissions.is_empty()),
            elapsed: Default::default(),
        });
        work.submissions.insert(
            serial,
            PendingSubmission {
                #[cfg(not(target_family = "wasm"))]
                clock: clock.clone(),
                result: result.clone(),
                verified: false,
                failed: false,
                pending_maps: 0,
                retained,
                #[cfg(target_arch = "wasm32")]
                proof: None,
            },
        );
        Ok(GpuSubmission {
            clock,
            ticket: SubmissionTicket {
                epoch: self.0.epoch,
                serial,
            },
            result,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn reject_submission(&self, ticket: SubmissionTicket) {
        let rejected = lock(&self.0.work).submissions.remove(&ticket.serial);
        if let Some(rejected) = rejected {
            rejected.result.settle(GpuWorkStatus::Failed);
        }
    }

    /// Tracks an acquired swapchain image so surfaces are not reconfigured while it is live.
    pub fn track_surface_image(&self) -> SurfaceImageLease {
        self.0.surface_images.fetch_add(1, Ordering::Relaxed);
        SurfaceImageLease(Arc::clone(&self.0.surface_images))
    }

    /// Fails with [`WgpuRenderError::GpuBoundaryBusy`] if any swapchain image lease is still live.
    pub fn require_no_surface_images(&self) -> Result<(), WgpuRenderError> {
        self.check_live()?;
        if self.0.surface_images.load(Ordering::Acquire) == 0 {
            Ok(())
        } else {
            Err(WgpuRenderError::GpuBoundaryBusy)
        }
    }

    pub(super) fn reserve_map(
        &self,
        submission: &GpuSubmission,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.reserve_map_inner(submission, false)
    }

    pub(super) fn reserve_submission_map(
        &self,
        submission: &GpuSubmission,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.reserve_map_inner(submission, true)
    }

    fn reserve_map_inner(
        &self,
        submission: &GpuSubmission,
        gates_submission: bool,
    ) -> Result<(GpuMap, u64), WgpuRenderError> {
        self.check_live()?;
        let ticket = submission.ticket();
        if ticket.epoch != self.0.epoch
            || matches!(
                submission.status(),
                GpuWorkStatus::Cancelled | GpuWorkStatus::Failed
            )
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let mut work = lock(&self.0.work);
        let serial = next_serial(work.map_serial)?;
        let gates_submission = if gates_submission {
            let Some(pending) = work.submissions.get_mut(&ticket.serial) else {
                return Err(WgpuRenderError::StaleSubmission);
            };
            pending.pending_maps = pending
                .pending_maps
                .checked_add(1)
                .ok_or(WgpuRenderError::Capacity("GPU submission maps"))?;
            true
        } else {
            false
        };
        work.map_serial = serial;
        let result = Settlement::default();
        work.maps.insert(
            serial,
            PendingMap {
                submission: submission.clone(),
                result: result.clone(),
                mapped: None,
                gates_submission,
            },
        );
        Ok((
            GpuMap {
                ticket,
                result,
                unavailable: Arc::clone(&self.0.ingress.unavailable),
            },
            serial,
        ))
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn set_web_proof(&self, ticket: SubmissionTicket, proof: wgpu::Buffer) {
        if let Some(pending) = lock(&self.0.work).submissions.get_mut(&ticket.serial) {
            pending.proof = Some(proof);
        }
    }

    pub(super) fn poll_once(
        &self,
        loss_probe: impl Fn() -> bool,
        poll: impl FnOnce(wgpu::PollType) -> Result<wgpu::PollStatus, wgpu::PollError>,
    ) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.collect_checking(&loss_probe)?;
        #[cfg(not(target_family = "wasm"))]
        {
            let now = nara_app::Instant::now();
            for pending in lock(&self.0.work).submissions.values() {
                let clock = &pending.clock;
                if clock.elapsed.get().is_none() {
                    clock.observe(now.saturating_duration_since(clock.submitted));
                }
            }
        }
        let polled = poll(wgpu::PollType::Poll);
        self.collect_checking(loss_probe)?;
        polled.map_err(|error| WgpuRenderError::Device(error.to_string()))
    }

    pub(super) fn collect_checking(
        &self,
        loss_probe: impl FnOnce() -> bool,
    ) -> Result<(), WgpuRenderError> {
        if self.check_live().is_ok() && loss_probe() {
            self.0.ingress.device_lost();
        }
        self.collect()
    }

    pub(super) fn collect(&self) -> Result<(), WgpuRenderError> {
        let events = std::mem::take(&mut lock(&self.0.ingress.inbox).events);
        self.check_live().inspect_err(|_| self.cancel())?;
        for event in events {
            self.check_live().inspect_err(|_| self.cancel())?;
            match event {
                #[cfg(any(test, not(target_arch = "wasm32")))]
                GpuEvent::Verified(ticket) if ticket.epoch == self.0.epoch => {
                    self.verify(ticket, true)
                }
                #[cfg(any(test, target_arch = "wasm32"))]
                GpuEvent::QueueDrained(ticket) if ticket.epoch == self.0.epoch => {
                    let mut work = lock(&self.0.work);
                    work.completed_through = work.completed_through.max(ticket.serial);
                    drop(work);
                    self.retire_completed();
                }
                GpuEvent::Mapped { epoch, map, ok } if epoch == self.0.epoch => {
                    let mut retire = false;
                    {
                        let mut work = lock(&self.0.work);
                        if let Some(pending) = work.maps.get_mut(&map)
                            && pending.mapped.is_none()
                        {
                            pending.mapped = Some(ok);
                            if pending.gates_submission {
                                let serial = pending.submission.ticket().serial;
                                if let Some(submission) = work.submissions.get_mut(&serial) {
                                    submission.pending_maps =
                                        submission.pending_maps.saturating_sub(1);
                                    retire = submission.verified && submission.pending_maps == 0;
                                }
                            }
                        }
                    }
                    if retire {
                        self.retire_completed();
                    }
                }
                #[cfg(target_arch = "wasm32")]
                GpuEvent::VerifyWeb { ticket, ok } if ticket.epoch == self.0.epoch => {
                    let proof = lock(&self.0.work)
                        .submissions
                        .get_mut(&ticket.serial)
                        .and_then(|pending| pending.proof.take());
                    if let Some(proof) = proof {
                        let verified = ok
                            && proof
                                .get_mapped_range(..)
                                .is_ok_and(|bytes| bytes.iter().all(|byte| *byte == 0));
                        self.check_live().inspect_err(|_| self.cancel())?;
                        self.verify(ticket, verified);
                    }
                }
                _ => {}
            }
        }
        self.settle_maps().inspect_err(|_| self.cancel())?;
        drop(self.0.ingress.take_retired(false));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn verify_for_test(&self, ticket: SubmissionTicket, ok: bool) {
        self.verify(ticket, ok);
    }

    fn verify(&self, ticket: SubmissionTicket, succeeded: bool) {
        let mut work = lock(&self.0.work);
        if self.check_live().is_err() {
            return;
        }
        if succeeded {
            work.completed_through = work.completed_through.max(ticket.serial);
            if let Some(pending) = work.submissions.get_mut(&ticket.serial) {
                pending.verified = true;
            }
        } else if let Some(pending) = work.submissions.get_mut(&ticket.serial)
            && !pending.verified
        {
            pending.failed = true;
            let _inbox = lock(&self.0.ingress.inbox);
            if self.check_live().is_ok() {
                pending.result.settle(GpuWorkStatus::Failed);
            }
        }
        drop(work);
        self.retire_completed();
    }

    fn retire_completed(&self) {
        let mut work = lock(&self.0.work);
        while work
            .submissions
            .first_key_value()
            .is_some_and(|(&serial, pending)| {
                (pending.verified && pending.pending_maps == 0)
                    || (pending.failed && serial <= work.completed_through)
            })
        {
            let inbox = lock(&self.0.ingress.inbox);
            if self.check_live().is_err() {
                break;
            }
            let Some((_, done)) = work.submissions.pop_first() else {
                break;
            };
            done.result.settle(if done.failed {
                GpuWorkStatus::Failed
            } else {
                GpuWorkStatus::Complete
            });
            drop(inbox);
            drop(work);
            drop(done.retained);
            work = lock(&self.0.work);
        }
    }

    fn settle_maps(&self) -> Result<(), WgpuRenderError> {
        let mut work = lock(&self.0.work);
        let _inbox = lock(&self.0.ingress.inbox);
        self.check_live()?;
        work.maps.retain(|_, pending| {
            let status = match (pending.submission.status(), pending.mapped) {
                (GpuWorkStatus::Complete, Some(true)) => GpuWorkStatus::Complete,
                (GpuWorkStatus::Complete, Some(false)) => GpuWorkStatus::Failed,
                (status @ (GpuWorkStatus::Failed | GpuWorkStatus::Cancelled), _) => status,
                _ => return true,
            };
            pending.result.settle(status);
            false
        });
        Ok(())
    }

    fn cancel(&self) {
        let mut work = lock(&self.0.work);
        let mut pending = PendingWork {
            submissions: std::mem::take(&mut work.submissions),
            maps: std::mem::take(&mut work.maps),
            ..Default::default()
        };
        drop(work);
        for submission in pending.submissions.values() {
            submission.result.settle(GpuWorkStatus::Cancelled);
        }
        for map in pending.maps.values() {
            map.result.settle(GpuWorkStatus::Cancelled);
        }
        let retired = self.0.ingress.take_retired(true);
        if !pending.submissions.is_empty() || !retired.is_empty() {
            retire_on_worker((std::mem::take(&mut pending.submissions), retired));
        }
    }

    pub(super) fn close(&self) {
        self.0.ingress.unavailable.store(true, Ordering::Release);
        lock(&self.0.ingress.inbox).events.clear();
        self.cancel();
    }
}

/// RAII lease keeping a swapchain image counted as active against its [`GpuCallbackHub`].
pub struct SurfaceImageLease(Arc<AtomicUsize>);

impl Drop for SurfaceImageLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl Drop for GpuBoundary<'_> {
    fn drop(&mut self) {
        self.0.owner_active.store(false, Ordering::Release);
        #[cfg(all(target_arch = "wasm32", not(feature = "wasm-retire")))]
        browser_retirement::leave();
    }
}

fn next_serial(serial: u64) -> Result<u64, WgpuRenderError> {
    serial
        .checked_add(1)
        .ok_or(WgpuRenderError::Capacity("GPU work serials"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// A second value in this namespace makes the disabled test build fail if
// the production TLS declaration ever loses its feature gate.
#[cfg(all(test, not(feature = "gpu-resource-stats")))]
const FRAME_WORK: () = ();
#[cfg(all(test, not(feature = "gpu-resource-stats")))]
#[test]
fn disabled_profiler_has_no_frame_work_tls() {
    let () = FRAME_WORK;
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/work.rs"]
mod tests;
