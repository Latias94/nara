use super::*;

pub(in crate::gpu) enum GpuEvent {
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
pub(super) struct Inbox {
    pub(super) events: Vec<GpuEvent>,
    error: Option<(u64, String)>,
    wake: Option<WakeHook>,
    target_redraws: HashSet<RenderTarget>,
}

#[derive(Default)]
pub(in crate::gpu) struct CallbackIngress {
    pub(in crate::gpu) unavailable: Arc<AtomicBool>,
    lost: AtomicBool,
    pub(super) inbox: Mutex<Inbox>,
    pub(super) retired: Mutex<DeferredRetirement>,
    redraw: AtomicBool,
}

type RetiredResource = Box<dyn Send + Sync>;

#[derive(Default)]
pub(super) struct DeferredRetirement {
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
    pub(in crate::gpu) fn device_lost(&self) {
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

    pub(in crate::gpu) fn uncaptured_error(&self, error: wgpu::Error) {
        self.record_error(error.to_string());
    }

    pub(in crate::gpu) fn record_error(&self, error: String) {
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

    pub(in crate::gpu) fn enqueue(&self, event: GpuEvent) {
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
    pub(in crate::gpu) fn retire_resource(&self, resource: RetiredResource) {
        retire_on_worker(resource);
    }

    #[cfg(not(all(target_arch = "wasm32", not(feature = "wasm-retire"))))]
    pub(in crate::gpu) fn retire_resource(&self, resource: RetiredResource) {
        let mut retired = lock(&self.retired);
        if retired.closed {
            drop(retired);
            retire_on_worker(resource);
        } else {
            retired.resources.push(resource);
        }
    }

    pub(super) fn take_retired(&self, close: bool) -> Vec<RetiredResource> {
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

impl GpuCallbackHub {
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

    pub(in crate::gpu) fn check_live(&self) -> Result<(), WgpuRenderError> {
        if self.is_lost() {
            Err(WgpuRenderError::DeviceLost)
        } else if self.ingress.unavailable.load(Ordering::Acquire) {
            Err(WgpuRenderError::DeviceUnavailable)
        } else {
            Ok(())
        }
    }

    pub(in crate::gpu) fn observe_error(&self, cursor: &mut u64) -> Option<String> {
        let inbox = lock(&self.ingress.inbox);
        let (serial, error) = inbox.error.as_ref()?;
        (*serial != *cursor).then(|| {
            *cursor = *serial;
            error.clone()
        })
    }
}
