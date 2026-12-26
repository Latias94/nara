use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use anyhow::Context as _;
use fret_host::{DeviceErrorState, SharedGpuConfig, SharedGpuContext};
use fret_render::{AlphaMode, ColorTransfer, TextureId};
use fret_wgpu::{ExternalTextureDesc, ExternalTextureHandle, TextureSamplerDesc, WgpuUiRenderer};
use nara_editor_viewport_wgpu::{ViewportDevice, ViewportError, ViewportGpu};
use nara_render_core::gpu::{
    GpuContext, GpuDeviceErrors, PipelineCacheConfig, SharedGpuErrorObserver, WgpuImageOutput,
    default_pipeline_cache_fingerprint,
};

pub const SCENE_TEXTURE_ID: TextureId = TextureId(1);

/// Bridges `fret_host::DeviceErrorState` to Nara's `GpuDeviceErrors` trait with instant
/// callback forwarding for both uncaptured errors and device loss.
struct NaraDeviceErrors {
    state: Arc<DeviceErrorState>,
    inner: Mutex<NaraErrorObservers>,
    _wake: Mutex<Option<fret_host::surface::DeviceWakeSubscription>>,
}

#[derive(Default)]
struct NaraErrorObservers {
    lost: bool,
    seq: u64,
    latest: Option<(u64, String)>,
    loss_observers: Vec<Weak<dyn Fn() + Send + Sync>>,
    error_observers: Vec<Weak<SharedGpuErrorObserver>>,
}

impl NaraDeviceErrors {
    fn new(state: Arc<DeviceErrorState>) -> Arc<Self> {
        let adapter = Arc::new(Self {
            state: Arc::clone(&state),
            inner: Mutex::new(NaraErrorObservers::default()),
            _wake: Mutex::new(None),
        });
        let weak = Arc::downgrade(&adapter);
        let sub = state.attach(Arc::new(move |_device, error, lost| {
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            let (loss_cbs, err_cbs) = {
                let mut guard = adapter.inner.lock().unwrap_or_else(PoisonError::into_inner);
                guard.seq += 1;
                guard.latest = Some((guard.seq, error.to_string()));
                let loss_cbs: Vec<_> = if lost {
                    guard.lost = true;
                    guard
                        .loss_observers
                        .drain(..)
                        .filter_map(|observer| observer.upgrade())
                        .collect()
                } else {
                    Vec::new()
                };
                guard.error_observers.retain(|w| w.strong_count() > 0);
                let err_cbs: Vec<_> = guard
                    .error_observers
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect();
                (loss_cbs, err_cbs)
            };
            for cb in err_cbs {
                cb(error.to_string());
            }
            for cb in loss_cbs {
                cb();
            }
        }));
        // attach can replay a pending loss synchronously. Reconcile after subscribing.
        {
            let mut guard = adapter.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.lost |= state.is_lost();
        }
        *adapter._wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(sub);
        adapter
    }
}

impl GpuDeviceErrors for NaraDeviceErrors {
    fn observe_error(&self, cursor: &mut u64) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((seq, msg)) = &guard.latest
            && *seq > *cursor
        {
            *cursor = *seq;
            return Some(msg.clone());
        }
        None
    }

    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.lost || self.state.is_lost() {
            guard.lost = true;
            drop(guard);
            observer();
        } else {
            guard.loss_observers.push(Arc::downgrade(observer));
        }
    }

    fn on_uncaptured_error(&self, observer: &Arc<SharedGpuErrorObserver>) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.error_observers.push(Arc::downgrade(observer));
        true
    }
}

/// Creates a shared WGPU instance, adapter, device, queue, and unified `DeviceErrorState`
/// satisfying both Nara's renderer and `fret-host`.
pub fn create_shared_gpu() -> anyhow::Result<(SharedGpuConfig, wgpu::Instance)> {
    let ViewportDevice {
        instance,
        adapter,
        device,
        queue,
        required_features,
        required_limits,
    } = nara_editor_viewport_wgpu::request_viewport_device()
        .context("Could not create shared WGPU device for Nara Editor")?;

    let errors = Arc::new(DeviceErrorState::default());
    {
        let err_state = Arc::clone(&errors);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            err_state.report_error(error.to_string());
        }));
        let lost_state = Arc::clone(&errors);
        device.set_device_lost_callback(move |reason, message| {
            lost_state.report_loss(reason, &message);
        });
    }

    let config = SharedGpuConfig::new(instance.clone(), adapter, device, queue, errors)
        .with_requirements(required_features, required_limits);
    Ok((config, instance))
}

pub(super) struct HostedViewportGpu {
    published: Option<PublishedTexture>,
    pub(super) renderer: ViewportGpu,
}

struct PublishedTexture {
    handle: ExternalTextureHandle,
    output: Arc<WgpuImageOutput>,
}

impl HostedViewportGpu {
    pub(super) fn new(
        instance: wgpu::Instance,
        shared: &SharedGpuContext,
    ) -> Result<Self, ViewportError> {
        let errors = NaraDeviceErrors::new(Arc::clone(&shared.errors));
        let gpu = GpuContext::from_shared(
            instance,
            shared.adapter.clone(),
            shared.device.clone(),
            shared.queue.clone(),
            errors,
        );
        gpu.install_pipeline_cache(&PipelineCacheConfig::from_env(
            "nara_editor",
            default_pipeline_cache_fingerprint("editor"),
        ));
        Ok(Self {
            published: None,
            renderer: ViewportGpu::new(gpu)?,
        })
    }

    /// Publish a same-device texture and keep its lease attached to Fret's queued GPU use.
    pub(super) fn publish(
        &mut self,
        renderer: &mut WgpuUiRenderer,
        output: &Arc<WgpuImageOutput>,
    ) -> anyhow::Result<bool> {
        let texture = output
            .native_texture()
            .filter(|texture| {
                texture.format() == WgpuImageOutput::FORMAT
                    && texture.usage().contains(
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                    )
            })
            .context("the renderer did not export a usable sRGB viewport texture")?;
        let owner: Arc<dyn std::any::Any + Send + Sync> = output.clone();
        // Sampling the sRGB texture already linearizes it in hardware.
        let desc = ExternalTextureDesc::from_texture(
            texture.clone(),
            ColorTransfer::Linear,
            AlphaMode::Premultiplied,
            TextureSamplerDesc::LINEAR,
        )
        .with_owner(owner);

        let context = "Fret could not register or update the external viewport texture";
        if let Some(published) = &mut self.published {
            published.handle.update(renderer, desc).context(context)?;
            published.handle.mark_updated(renderer);
            published.output = output.clone();
            Ok(false)
        } else {
            let handle = renderer
                .register_external_texture_handle(SCENE_TEXTURE_ID, desc)
                .context(context)?;
            handle.mark_updated(renderer);
            self.published = Some(PublishedTexture {
                handle,
                output: output.clone(),
            });
            Ok(true)
        }
    }

    pub(super) fn save_last_viewport_png(&self, path: &Path) -> anyhow::Result<()> {
        let published = self
            .published
            .as_ref()
            .context("No viewport image has been rendered yet")?;
        self.renderer.save_viewport_png(&published.output, path)
    }

    #[cfg(test)]
    pub(super) fn read_pixels(&mut self) -> Vec<u8> {
        let published = self.published.as_ref().unwrap();
        self.renderer.read_pixels(&published.output).unwrap()
    }
}

impl Drop for HostedViewportGpu {
    fn drop(&mut self) {
        self.renderer
            .gpu_context()
            .flush_pipeline_cache_best_effort("editor");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn loss_fires_once_and_late_subscribers_run_immediately() {
        let state = Arc::new(DeviceErrorState::default());
        let errors = NaraDeviceErrors::new(state.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let observer: Arc<dyn Fn() + Send + Sync> = {
            let calls = calls.clone();
            let errors = errors.clone();
            Arc::new(move || {
                assert!(errors.observe_error(&mut 0).is_some());
                calls.fetch_add(1, Ordering::Relaxed);
            })
        };
        errors.on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        state.request_recovery("loss");
        state.request_recovery("duplicate");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        errors.on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        NaraDeviceErrors::new(state).on_device_lost(&observer);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn concurrent_registration_cannot_miss_loss() {
        for _ in 0..64 {
            let state = Arc::new(DeviceErrorState::default());
            let errors = NaraDeviceErrors::new(state.clone());
            let calls = Arc::new(AtomicUsize::new(0));
            let observer: Arc<dyn Fn() + Send + Sync> = {
                let calls = calls.clone();
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                })
            };
            let start = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    state.request_recovery("loss");
                });
                start.wait();
                errors.on_device_lost(&observer);
            });
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn concurrent_reports_publish_increasing_sequences() {
        let state = Arc::new(DeviceErrorState::default());
        let errors = NaraDeviceErrors::new(state.clone());
        let start = Barrier::new(5);
        let mut cursor = 0;
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        for _ in 0..512 {
                            state.report_error("diagnostic");
                        }
                    })
                })
                .collect();
            start.wait();
            while writers.iter().any(|writer| !writer.is_finished()) {
                let previous = cursor;
                if errors.observe_error(&mut cursor).is_some() {
                    assert!(cursor > previous);
                }
                let mut latest = 0;
                errors.observe_error(&mut latest);
                assert!(latest >= cursor);
                std::thread::yield_now();
            }
        });
        errors.observe_error(&mut cursor);
        assert_eq!(cursor, 4 * 512);
        assert!(errors.observe_error(&mut cursor).is_none());
    }
}
