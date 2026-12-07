use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use super::{
    GpuCallbackHub, GpuEpoch, GpuMap, GpuSubmission, GpuWorkStatus, WgpuImageOutput,
    WgpuRenderError,
    work::{GpuBoundary, GpuEvent},
};

/// Observes the callbacks installed by the owner of a shared device.
pub trait GpuDeviceErrors: Send + Sync {
    /// Returns the latest uncaptured error once for each observer's cursor.
    fn observe_error(&self, cursor: &mut u64) -> Option<String>;

    /// Registers a weak observer for device loss, invoking it immediately if already lost.
    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>);

    /// Registers a weak observer when the host can forward errors directly from its callback.
    /// Hosts without callback forwarding can expose errors through `observe_error` instead.
    fn on_uncaptured_error(&self, _observer: &Arc<SharedGpuErrorObserver>) -> bool {
        false
    }
}

pub type SharedGpuErrorObserver = dyn Fn(String) + Send + Sync;

struct SharedSignals {
    source: Arc<dyn GpuDeviceErrors>,
    _loss_observer: Arc<dyn Fn() + Send + Sync>,
    error_observer: Option<Arc<SharedGpuErrorObserver>>,
    cursor: AtomicU64,
}

struct DeviceBinding {
    queue: wgpu::Queue,
    device: wgpu::Device,
    adapter: wgpu::Adapter,
    instance: wgpu::Instance,
    hub: Arc<GpuCallbackHub>,
    shared: Option<SharedSignals>,
}

/// The device, queue, and error callbacks used by a renderer for its entire lifetime.
#[derive(Clone)]
pub struct GpuContext {
    binding: Arc<DeviceBinding>,
}

/// Buffer allocated by the context and eligible for managed mapping in its epoch.
#[derive(Debug)]
pub struct GpuMapBuffer {
    buffer: wgpu::Buffer,
    epoch: GpuEpoch,
}

impl GpuMapBuffer {
    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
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
    /// Imports a host-owned device once. Clone the returned context to share the device binding,
    /// callbacks, tickets, and owner boundary with additional renderers and host consumers.
    /// The host forwards loss notifications and exposes uncaptured errors through its observer.
    pub fn from_shared(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        errors: Arc<dyn GpuDeviceErrors>,
    ) -> Self {
        let epoch = GpuEpoch::next().expect("GPU epoch counter exhausted");
        let hub = Arc::new(GpuCallbackHub::new(epoch));
        let ingress = Arc::downgrade(&hub.ingress);
        let loss_observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(ingress) = ingress.upgrade() {
                ingress.device_lost();
            }
        });
        errors.on_device_lost(&loss_observer);
        let ingress = Arc::downgrade(&hub.ingress);
        let error_observer: Arc<SharedGpuErrorObserver> = Arc::new(move |error| {
            if let Some(ingress) = ingress.upgrade() {
                ingress.record_error(error);
            }
        });
        let error_observer = errors
            .on_uncaptured_error(&error_observer)
            .then_some(error_observer);
        Self {
            binding: Arc::new(DeviceBinding {
                instance,
                adapter,
                device,
                queue,
                hub,
                shared: Some(SharedSignals {
                    source: errors,
                    _loss_observer: loss_observer,
                    error_observer,
                    cursor: AtomicU64::new(0),
                }),
            }),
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
        Self::request_for_epoch(
            GpuEpoch::next()?,
            instance,
            compatible_surface,
            requirements,
            None,
        )
        .await
    }

    pub(super) async fn request_for_epoch(
        epoch: GpuEpoch,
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
            requirements.required_features |= supported_features
                & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::MULTI_DRAW_INDIRECT_COUNT);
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

        let binding = Arc::new(DeviceBinding {
            instance,
            adapter,
            device,
            queue,
            hub: Arc::new(GpuCallbackHub::new(epoch)),
            shared: None,
        });
        binding.hub.set_wake_hook(wake);
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding.device.set_device_lost_callback(move |_, _| {
            if let Some(hub) = hub.upgrade() {
                hub.device_lost();
            }
        });
        let hub = Arc::downgrade(&binding.hub.ingress);
        binding
            .device
            .on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if let Some(hub) = hub.upgrade() {
                    hub.uncaptured_error(error);
                }
            }));

        Ok(Self { binding })
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.binding.instance
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.binding.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.binding.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.binding.queue
    }

    pub fn is_lost(&self) -> bool {
        self.callbacks().is_lost()
    }

    pub fn epoch(&self) -> GpuEpoch {
        self.callbacks().epoch()
    }

    pub fn callbacks(&self) -> &GpuCallbackHub {
        &self.binding.hub
    }

    pub(super) fn unavailable_signal(&self) -> &Arc<AtomicBool> {
        &self.callbacks().ingress.unavailable
    }

    pub(super) fn owner(&self) -> Result<GpuBoundary<'_>, WgpuRenderError> {
        self.callbacks().owner()
    }

    /// Polls once to service native callbacks. Resource retirement uses the hub's verified
    /// completion events, including on browsers where the returned poll status is stateless.
    pub fn poll(&self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.bridge_shared_error();
        self.owner()?
            .poll_once(|| self.device_removed(), |mode| self.device().poll(mode))
    }

    pub(super) fn collect(&self, owner: &GpuBoundary<'_>) -> Result<(), WgpuRenderError> {
        self.bridge_shared_error();
        owner.collect_checking(|| self.device_removed())
    }

    #[cfg(feature = "winit")]
    pub(super) fn check_device_health(
        &self,
        owner: &GpuBoundary<'_>,
    ) -> Result<(), WgpuRenderError> {
        owner.check_live()?;
        if self.device_removed() {
            self.callbacks().ingress.device_lost();
        }
        owner.check_live()
    }

    fn device_removed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            dx12_device_removed(self.device())
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Closes the epoch at the owner boundary, cancelling any remaining work and revoking
    /// its leases. A borrowed context leaves destruction of the raw device to its host.
    pub fn retire(&self) -> Result<(), WgpuRenderError> {
        self.owner()?.close();
        Ok(())
    }

    /// Submits work on the epoch's queue, retaining any same-epoch external images through
    /// verified consumer retirement. The producer must already have submitted its output.
    pub fn submit(
        &self,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        images: &[WgpuImageOutput],
    ) -> Result<GpuSubmission, WgpuRenderError> {
        let owner = self.owner()?;
        self.collect(&owner)?;
        for image in images {
            let producer = image.producer().ok_or(WgpuRenderError::StaleSubmission)?;
            if producer.ticket().epoch != self.epoch()
                || matches!(
                    producer.status(),
                    GpuWorkStatus::Failed | GpuWorkStatus::Cancelled
                )
                || image.native_texture().is_none()
            {
                return Err(WgpuRenderError::StaleSubmission);
            }
        }
        let retained = images
            .iter()
            .cloned()
            .map(|image| Box::new(image) as Box<dyn Send + Sync>)
            .collect();
        self.submit_owned(&owner, commands, retained)
            .map(|(submission, _)| submission)
    }

    pub(super) fn submit_owned(
        &self,
        owner: &GpuBoundary<'_>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<(GpuSubmission, wgpu::SubmissionIndex), WgpuRenderError> {
        self.collect(owner)?;
        #[cfg(target_arch = "wasm32")]
        let (commands, proof) = {
            let proof = self.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_submission_proof"),
                size: 4,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: true,
            });
            proof
                .get_mapped_range_mut(..)
                .map_err(|error| WgpuRenderError::Device(error.to_string()))?
                .copy_from_slice(&[1; 4]);
            proof.unmap();
            let mut encoder = self.device().create_command_encoder(&Default::default());
            encoder.clear_buffer(&proof, 0, None);
            let commands = commands.into_iter().chain([encoder.finish()]);
            (commands, proof)
        };
        owner.check_live()?;
        let submission = owner.reserve_submission(retained)?;
        let ticket = submission.ticket();
        #[cfg(not(target_arch = "wasm32"))]
        let raw = {
            let (raw, error) =
                submit_in_error_scopes(self.device(), || self.queue().submit(commands));
            if let Some(error) = error {
                self.collect(owner)?;
                owner.reject_submission(ticket);
                return Err(error);
            }
            raw
        };
        #[cfg(target_arch = "wasm32")]
        let raw = self.queue().submit(commands);
        self.collect(owner)?;
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        self.queue().on_submitted_work_done(move || {
            if let Some(hub) = hub.upgrade() {
                #[cfg(not(target_arch = "wasm32"))]
                hub.enqueue(GpuEvent::Verified(ticket));
                #[cfg(target_arch = "wasm32")]
                hub.enqueue(GpuEvent::Wake);
            }
        });
        #[cfg(target_arch = "wasm32")]
        {
            owner.set_web_proof(ticket, proof.clone());
            let hub = Arc::downgrade(&self.binding.hub.ingress);
            proof.map_async(wgpu::MapMode::Read, .., move |result| {
                if let Some(hub) = hub.upgrade() {
                    hub.enqueue(GpuEvent::VerifyWeb {
                        ticket,
                        ok: result.is_ok(),
                    });
                }
            });
        }
        Ok((submission, raw))
    }

    /// Requests a map whose callback result is delivered through the epoch's owner boundary.
    pub fn map_buffer(
        &self,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        let owner = self.owner()?;
        self.map_buffer_owned(&owner, submission, buffer, mode)
    }

    pub(super) fn map_buffer_owned(
        &self,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        let epoch = self.epoch();
        if buffer.epoch != epoch {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let (mapping, map) = owner.reserve_map(submission)?;
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        buffer.buffer().map_async(mode, .., move |result| {
            if let Some(hub) = hub.upgrade() {
                hub.enqueue(GpuEvent::Mapped {
                    epoch,
                    map,
                    ok: result.is_ok(),
                });
            }
        });
        Ok(mapping)
    }

    pub fn create_map_buffer(&self, descriptor: &wgpu::BufferDescriptor<'_>) -> GpuMapBuffer {
        GpuMapBuffer {
            buffer: self.device().create_buffer(descriptor),
            epoch: self.epoch(),
        }
    }

    /// Observes a lost device or the latest error after the caller's last observation.
    pub fn check_signal(&self, cursor: &mut u64) -> Result<(), WgpuRenderError> {
        self.callbacks().check_live()?;
        self.bridge_shared_error();
        self.callbacks()
            .observe_error(cursor)
            .map_or(Ok(()), |error| Err(WgpuRenderError::Device(error)))
    }

    fn bridge_shared_error(&self) {
        if let Some(shared) = &self.binding.shared
            && shared.error_observer.is_none()
        {
            let previous = shared.cursor.load(Ordering::Acquire);
            let mut cursor = previous;
            if let Some(error) = shared.source.observe_error(&mut cursor)
                && shared
                    .cursor
                    .compare_exchange(previous, cursor, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.binding.hub.ingress.record_error(error);
            }
        }
    }

    #[cfg(feature = "winit")]
    pub(super) fn retire_on_worker(self, resources: impl Send + 'static) {
        super::work::retire_on_worker((resources, self));
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn submit_in_error_scopes<T>(
    device: &wgpu::Device,
    submit: impl FnOnce() -> T,
) -> (T, Option<WgpuRenderError>) {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = submit();
    let mut context = Context::from_waker(Waker::noop());
    let mut error = None;
    for scope in [validation, internal, oom] {
        let outcome = match pin!(scope.pop()).poll(&mut context) {
            Poll::Ready(Some(wgpu::Error::Validation { description, .. })) => {
                Some(WgpuRenderError::Validation(description))
            }
            Poll::Ready(Some(error)) => Some(WgpuRenderError::Device(error.to_string())),
            Poll::Ready(None) => None,
            Poll::Pending => Some(WgpuRenderError::Device(
                "native submission error scope pending".into(),
            )),
        };
        error = error.or(outcome);
    }
    (result, error)
}

#[cfg(target_os = "windows")]
fn dx12_device_removed(device: &wgpu::Device) -> bool {
    unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }
        .is_some_and(|device| unsafe { device.raw_device().GetDeviceRemovedReason().is_err() })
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn context() -> GpuContext {
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap()
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn independent_instances_have_distinct_bindings_and_reject_old_map_buffers() {
        let first = context();
        let second = context();
        assert!(!Arc::ptr_eq(&first.binding, &second.binding));
        assert!(!std::ptr::eq(first.callbacks(), second.callbacks()));
        assert!(second.epoch() > first.epoch());
        assert!(Arc::ptr_eq(&first.binding, &first.clone().binding));
        let stale = first.create_map_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let ticket = second.submit([], &[]).unwrap();
        assert!(matches!(
            second.map_buffer(&ticket, &stale, wgpu::MapMode::Read),
            Err(WgpuRenderError::StaleSubmission)
        ));
        first.retire().unwrap();
        assert!(second.submit([], &[]).is_ok());
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn rejected_submit_surfaces_under_a_caller_scope_and_leaves_no_ticket_hole() {
        let gpu = context();
        let buffer = gpu.create_map_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let outer = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.clear_buffer(buffer.buffer(), 0, None);
        let commands = encoder.finish();
        buffer.buffer().destroy();
        assert!(matches!(
            gpu.submit([commands], &[]),
            Err(WgpuRenderError::Validation(_))
        ));
        assert!(pollster::block_on(outer.pop()).is_none());
        assert!(!gpu.callbacks().has_pending_work());
        let owner = gpu.owner().unwrap();
        let (next, raw) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
        drop(owner);
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(raw),
                timeout: Some(std::time::Duration::from_secs(2)),
            })
            .unwrap();
        gpu.poll().unwrap();
        assert_eq!(next.status(), GpuWorkStatus::Complete);
    }
}
