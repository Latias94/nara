use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

use super::render_core::gpu::{
    GpuContext, GpuDeviceErrors, GpuDeviceRequirements, GpuSubmission, GpuWorkStatus,
    SharedGpuErrorObserver, poll_gpu, wgpu,
};

type LossObserver = dyn Fn() + Send + Sync;

#[derive(Default)]
struct DeviceSignals {
    lost: bool,
    loss: Vec<Weak<LossObserver>>,
    errors: Vec<Weak<SharedGpuErrorObserver>>,
}

#[derive(Default)]
struct DeviceEvents(Mutex<DeviceSignals>);

impl GpuDeviceErrors for DeviceEvents {
    fn observe_error(&self, _: &mut u64) -> Option<String> {
        None
    }

    fn on_device_lost(&self, observer: &Arc<LossObserver>) {
        let mut signals = self.0.lock().unwrap();
        if signals.lost {
            drop(signals);
            observer();
        } else {
            signals.loss.retain(|observer| observer.strong_count() != 0);
            signals.loss.push(Arc::downgrade(observer));
        }
    }

    fn on_uncaptured_error(&self, observer: &Arc<SharedGpuErrorObserver>) -> bool {
        let mut signals = self.0.lock().unwrap();
        signals
            .errors
            .retain(|observer| observer.strong_count() != 0);
        signals.errors.push(Arc::downgrade(observer));
        true
    }
}

pub(crate) struct SharedGpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    events: Arc<DeviceEvents>,
}

impl SharedGpu {
    fn new(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Self {
        let events = Arc::new(DeviceEvents::default());
        let loss = Arc::clone(&events);
        device.set_device_lost_callback(move |_, _| {
            let observers = {
                let mut signals = loss.0.lock().unwrap();
                signals.lost = true;
                std::mem::take(&mut signals.loss)
            };
            for observer in observers.iter().filter_map(Weak::upgrade) {
                observer();
            }
        });
        let errors = Arc::clone(&events);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            let message = error.to_string();
            let observers: Vec<_> = errors
                .0
                .lock()
                .unwrap()
                .errors
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            for observer in observers {
                observer(message.clone());
            }
        }));
        Self {
            instance,
            adapter,
            device,
            queue,
            events,
        }
    }

    pub(crate) fn context(&self) -> GpuContext {
        // Each test gets its own epoch, counters and submission callbacks on the pooled device.
        GpuContext::from_shared(
            self.instance.clone(),
            self.adapter.clone(),
            self.device.clone(),
            self.queue.clone(),
            self.events.clone(),
        )
    }
}

static DEFAULT_GPU: OnceLock<SharedGpu> = OnceLock::new();
static METAL_GPU: OnceLock<SharedGpu> = OnceLock::new();
static VULKAN_GPU: OnceLock<SharedGpu> = OnceLock::new();

pub(crate) fn shared_gpu(backends: Option<wgpu::Backends>) -> GpuContext {
    let descriptor = instance_descriptor(backends);
    let pool = match descriptor.backends {
        wgpu::Backends::METAL => &METAL_GPU,
        wgpu::Backends::VULKAN => &VULKAN_GPU,
        _ => &DEFAULT_GPU,
    };
    pool.get_or_init(|| request_shared_gpu(descriptor, None).unwrap())
        .context()
}

/// A fresh device for tests that destroy it, compare devices, or exercise device requirements.
pub(crate) fn isolated_gpu(
    backends: Option<wgpu::Backends>,
    mut requirements: GpuDeviceRequirements,
) -> GpuContext {
    if matches!(requirements.memory_hints, wgpu::MemoryHints::Performance) {
        requirements.memory_hints = wgpu::MemoryHints::MemoryUsage;
    }
    GpuContext::request_with_requirements(
        wgpu::Instance::new(instance_descriptor(backends)),
        None,
        requirements,
    )
    .unwrap()
}

pub(crate) fn wait_for_submission(gpu: &GpuContext, submission: &GpuSubmission, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    // Another test can submit between our queue submission and callback registration.
    // Drive the queue through those callbacks and wait for this context's ticket to settle.
    while submission.status() == GpuWorkStatus::Pending {
        assert!(Instant::now() < deadline, "GPU submission did not complete");
        poll_gpu(
            gpu,
            None,
            deadline.saturating_duration_since(Instant::now()),
        )
        .unwrap();
        std::thread::yield_now();
    }
    assert_eq!(submission.status(), GpuWorkStatus::Complete);
}

/// An explicit feature set exercises a device with exactly those features.
pub(crate) fn request_shared_gpu(
    descriptor: wgpu::InstanceDescriptor,
    exact_features: Option<wgpu::Features>,
) -> Option<SharedGpu> {
    let instance = wgpu::Instance::new(descriptor);
    let Some(features) = exact_features else {
        let gpu = GpuContext::request_with_requirements(
            instance,
            None,
            GpuDeviceRequirements {
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            },
        )
        .unwrap();
        return Some(SharedGpu::new(
            gpu.instance().clone(),
            gpu.adapter().clone(),
            gpu.device().clone(),
            gpu.queue().clone(),
        ));
    };
    let force_fallback_adapter = match std::env::var("NARA_WGPU_FORCE_FALLBACK").as_deref() {
        Ok("1") => true,
        Ok("0") | Err(std::env::VarError::NotPresent) => false,
        _ => panic!("NARA_WGPU_FORCE_FALLBACK must be either 0 or 1"),
    };
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter,
        ..Default::default()
    }))
    .expect("native WGPU adapter");
    if !adapter.features().contains(features) {
        return None;
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: features,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .expect("test device with exact feature set");
    Some(SharedGpu::new(instance, adapter, device, queue))
}

pub(crate) fn instance_descriptor(backends: Option<wgpu::Backends>) -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    if let Some(backends) = backends {
        descriptor.backends = backends;
    }
    descriptor
}
