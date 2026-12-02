use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::WgpuRenderError;

/// Observes the callbacks installed by the owner of a shared device.
pub trait GpuDeviceErrors: Send + Sync {
    /// Returns the latest uncaptured error once for each observer's cursor.
    fn observe_error(&self, cursor: &mut u64) -> Option<String>;

    /// Registers a weak observer for device loss, invoking it immediately if already lost.
    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>);
}

enum ErrorSource {
    Owned(Arc<Mutex<(u64, String)>>),
    Shared {
        source: Arc<dyn GpuDeviceErrors>,
        _loss_observer: Arc<dyn Fn() + Send + Sync>,
    },
}

/// The device, queue, and error callbacks used by a renderer for its entire lifetime.
#[derive(Clone)]
pub struct GpuContext {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    errors: Arc<ErrorSource>,
    lost: Arc<AtomicBool>,
}

/// Device capabilities requested by a renderer when opening its own device.
#[derive(Clone, Debug, Default, nara_ecs::Resource)]
pub struct GpuDeviceRequirements {
    pub required_features: wgpu::Features,
    pub required_limits: wgpu::Limits,
    /// Enable immediate data at this byte limit when the selected adapter supports it.
    pub optional_immediate_size: u32,
}

impl GpuContext {
    /// Uses the application's handles and observes its existing callbacks.
    /// Pass the adapter that created the device so format capability queries match that device.
    pub fn from_shared(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        errors: Arc<dyn GpuDeviceErrors>,
    ) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let loss_observer: Arc<dyn Fn() + Send + Sync> = {
            let lost = Arc::clone(&lost);
            Arc::new(move || lost.store(true, Ordering::Release))
        };
        errors.on_device_lost(&loss_observer);
        Self {
            instance,
            adapter,
            device,
            queue,
            errors: Arc::new(ErrorSource::Shared {
                source: errors,
                _loss_observer: loss_observer,
            }),
            lost,
        }
    }

    /// Requests an application-owned GPU context before starting native rendering.
    #[cfg(not(target_family = "wasm"))]
    pub fn request(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async(instance, compatible_surface))
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::request_async_with_requirements(
            instance,
            compatible_surface,
            requirements,
        ))
    }

    /// Requests a native device and enables the given immediate byte limit when supported.
    #[cfg(not(target_family = "wasm"))]
    pub fn request_with_optional_immediates(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        immediate_size: u32,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements {
                optional_immediate_size: immediate_size,
                ..Default::default()
            },
        )
    }

    pub async fn request_async(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_async_with_requirements(
            instance,
            compatible_surface,
            GpuDeviceRequirements::default(),
        )
        .await
    }

    pub async fn request_async_with_requirements(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        requirements: GpuDeviceRequirements,
    ) -> Result<Self, WgpuRenderError> {
        Self::request_with_device_wake(instance, compatible_surface, requirements, None).await
    }

    pub(super) async fn request_with_device_wake(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
        mut requirements: GpuDeviceRequirements,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, WgpuRenderError> {
        #[cfg(target_family = "wasm")]
        let force_fallback_adapter = false;
        #[cfg(not(target_family = "wasm"))]
        let force_fallback_adapter = match std::env::var("NARA_WGPU_FORCE_FALLBACK").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(std::env::VarError::NotPresent) => false,
            _ => {
                return Err(WgpuRenderError::Device(
                    "NARA_WGPU_FORCE_FALLBACK must be either 0 or 1".into(),
                ));
            }
        };
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface,
                force_fallback_adapter,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
        let supported_features = adapter.features();
        requirements.required_features |=
            supported_features & wgpu::Features::TEXTURE_COMPRESSION_BC;
        #[cfg(not(target_family = "wasm"))]
        {
            let optional_immediate_size = requirements.optional_immediate_size;
            if optional_immediate_size > requirements.required_limits.max_immediate_size
                && supported_features.contains(wgpu::Features::IMMEDIATES)
                && adapter.limits().max_immediate_size >= optional_immediate_size
            {
                requirements
                    .required_features
                    .insert(wgpu::Features::IMMEDIATES);
                requirements.required_limits.max_immediate_size = optional_immediate_size;
            }
            #[cfg(feature = "gpu-timestamps")]
            if supported_features.contains(super::timing::FEATURES) {
                requirements
                    .required_features
                    .insert(super::timing::FEATURES);
            }
        }
        #[cfg(target_family = "wasm")]
        {
            requirements.required_features &=
                supported_features & wgpu::Features::all_webgpu_mask();
            requirements
                .required_features
                .remove(wgpu::Features::IMMEDIATES);
            requirements.required_limits = requirements
                .required_limits
                .or_worse_values_from(&adapter.limits());
            requirements.required_limits.zero_native_only();
            requirements.required_limits.max_immediate_size = 0;
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nara_render"),
                required_features: requirements.required_features,
                required_limits: requirements.required_limits,
                ..Default::default()
            })
            .await
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;

        let lost = Arc::new(AtomicBool::new(false));
        let loss_signal = Arc::clone(&lost);
        let loss_wake = wake.clone();
        device.set_device_lost_callback(move |_, _| {
            loss_signal.store(true, Ordering::Release);
            if let Some(wake) = &loss_wake {
                wake();
            }
        });
        let errors = Arc::new(Mutex::new((0_u64, String::new())));
        let error_signal = Arc::clone(&errors);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            {
                let mut latest = error_signal
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                latest.0 = latest.0.wrapping_add(1);
                latest.1 = error.to_string();
            }
            if let Some(wake) = &wake {
                wake();
            }
        }));

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            errors: Arc::new(ErrorSource::Owned(errors)),
            lost,
        })
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    pub(super) fn loss_signal(&self) -> &Arc<AtomicBool> {
        &self.lost
    }

    /// Observes a lost device or the latest error after the caller's last observation.
    pub fn check_signal(&self, cursor: &mut u64) -> Result<(), WgpuRenderError> {
        if self.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        let error = match self.errors.as_ref() {
            ErrorSource::Owned(latest) => {
                let latest = latest.lock().unwrap_or_else(|error| error.into_inner());
                (latest.0 != *cursor).then(|| {
                    *cursor = latest.0;
                    latest.1.clone()
                })
            }
            ErrorSource::Shared { source, .. } => source.observe_error(cursor),
        };
        error.map_or(Ok(()), |error| Err(WgpuRenderError::Device(error)))
    }
}

/// Uses a validation scope only for application-supplied shader code and its pipeline.
#[cfg(not(target_family = "wasm"))]
pub fn validate_custom_pipeline<T>(
    device: &wgpu::Device,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = create();
    let mut context = Context::from_waker(Waker::noop());
    match pin!(scope.pop()).poll(&mut context) {
        Poll::Ready(None) => Ok(result),
        Poll::Ready(Some(error)) => Err(WgpuRenderError::Validation(error.to_string())),
        Poll::Pending => Err(WgpuRenderError::Validation(
            "shader or pipeline validation is still pending".into(),
        )),
    }
}

/// Browser pipeline errors reach the device observer asynchronously after Naga validation.
#[cfg(target_family = "wasm")]
pub fn validate_custom_pipeline<T>(
    _device: &wgpu::Device,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    Ok(create())
}
